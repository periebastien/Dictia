//! IA de réflexion du mode Réunion : Claude (API Messages d'Anthropic) si
//! une clé est connue, sinon l'IA de transformation de Dictia.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use super::Prompt;
use crate::transcription::sse::SseParser;
use crate::transcription::standard::api_error_message;
use crate::transform::Transformer;

pub const CLAUDE_URL: &str = "https://api.anthropic.com/v1/messages";
pub const CLAUDE_VERSION: &str = "2026-10-21";
pub const CLAUDE_MODEL: &str = "claude-opus-5-5";
/// Repli automatique sur un autre modèle si Claude décline une demande.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
pub const KEY_ENV: &str = "ANTHROPIC_API_KEY";

/// Profondeur de réflexion demandée à Claude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    /// Analyse en continu et Aide-moi : réponse rapide.
    Fast,
    /// Compte rendu de fin de réunion.
    Careful,
}

/// Corps de la requête Messages : consigne fixe et tranches de la
/// conversation mises en cache, puis la demande du moment.
pub fn claude_body(model: &str, prompt: &Prompt, effort: &str, max_tokens: u32) -> Value {
    let mut content: Vec<Value> = prompt
        .chunks
        .iter()
        .filter(|c| !c.is_empty())
        .map(|c| json!({ "type": "text", "text": c }))
        .collect();
    if content.is_empty() {
        content.push(json!({ "type": "text", "text": "(La réunion vient de commencer : rien n'a encore été dit.)" }));
    }
    // Point de cache sur la dernière tranche : au prochain appel, tout ce qui
    // précède est relu depuis le cache (plus rapide, moins cher).
    if let Some(last) = content.last_mut() {
        last["cache_control"] = json!({ "type": "ephemeral" });
    }
    content.push(json!({ "type": "text", "text": prompt.request }));
    json!({
        "model": model,
        "max_tokens": max_tokens,
        "stream": true,
        "system": [{
            "type": "text",
            "text": prompt.system,
            "cache_control": { "type": "ephemeral" }
        }],
        "messages": [{ "role": "user", "content": content }],
        "output_config": { "effort": effort },
        "fallbacks": "default"
    })
}

/// Texte d'un événement du flux de Claude ; erreur si le flux en signale une.
pub fn claude_delta(data: &str) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Event {
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        delta: Option<Value>,
        #[serde(default)]
        error: Option<Value>,
    }
    let event: Event = serde_json::from_str(data).context("réponse de Claude illisible")?;
    match event.kind.as_str() {
        "content_block_delta" => Ok(event
            .delta
            .as_ref()
            .filter(|d| d["type"] == "text_delta")
            .and_then(|d| d["text"].as_str())
            .map(str::to_owned)),
        "error" => {
            let e = event.error.unwrap_or_default();
            bail!(
                "Claude a renvoyé une erreur : {}",
                e["message"].as_str().unwrap_or("inconnue")
            )
        }
        "message_delta" => {
            if event.delta.as_ref().map(|d| &d["stop_reason"]) == Some(&json!("refusal")) {
                bail!("Claude a décliné cette demande");
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

/// Client de l'API Messages.
pub struct Claude {
    client: reqwest::Client,
    api_key: String,
    model: String,
}

impl Claude {
    pub fn new(api_key: String, model: String) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("Dictia/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(180))
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(600))
            .build()
            .context("initialisation du client HTTP")?;
        Ok(Self {
            client,
            api_key,
            model,
        })
    }

    async fn run(
        &self,
        prompt: &Prompt,
        effort: Effort,
        on_delta: &mut (dyn FnMut(&str) + Send),
    ) -> Result<String> {
        let (effort, max_tokens) = match effort {
            Effort::Fast => ("low", 4000),
            Effort::Careful => ("medium", 16000),
        };
        let mut response = self
            .client
            .post(CLAUDE_URL)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", CLAUDE_VERSION)
            .header("anthropic-beta", FALLBACK_BETA)
            .json(&claude_body(&self.model, prompt, effort, max_tokens))
            .send()
            .await
            .context("envoi à Claude")?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("Claude : {}", api_error_message(status.as_u16(), &body));
        }
        let mut parser = SseParser::default();
        let mut out = String::new();
        while let Some(chunk) = response.chunk().await.context("lecture de Claude")? {
            for data in parser.push(&chunk) {
                if let Some(delta) = claude_delta(&data)? {
                    on_delta(&delta);
                    out.push_str(&delta);
                }
            }
        }
        for data in parser.finish() {
            if let Some(delta) = claude_delta(&data)? {
                on_delta(&delta);
                out.push_str(&delta);
            }
        }
        Ok(out.trim().to_owned())
    }
}

/// IA utilisée par le mode Réunion.
pub enum Assistant {
    Claude(Claude),
    Transformer(Arc<Transformer>),
}

impl Assistant {
    pub fn name(&self) -> String {
        match self {
            Self::Claude(c) => c.model.clone(),
            Self::Transformer(t) => t.model.clone(),
        }
    }

    /// Envoie la consigne ; `on_delta` reçoit chaque fragment de la réponse.
    pub async fn run(
        &self,
        prompt: &Prompt,
        effort: Effort,
        mut on_delta: impl FnMut(&str) + Send,
    ) -> Result<String> {
        match self {
            Self::Claude(c) => c.run(prompt, effort, &mut on_delta).await,
            Self::Transformer(t) => {
                let text = format!("{}\n\n{}", prompt.chunks.concat(), prompt.request);
                t.run(&prompt.system, &text, on_delta).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(chunks: &[&str]) -> Prompt {
        Prompt {
            system: "S".into(),
            chunks: chunks.iter().map(|c| (*c).to_owned()).collect(),
            request: "R".into(),
        }
    }

    #[test]
    fn body_caches_the_conversation() {
        let b = claude_body("claude-opus-5-5", &prompt(&["a", "b"]), "low", 4000);
        assert_eq!(b["model"], "claude-opus-5-5");
        assert_eq!(b["stream"], true);
        assert_eq!(b["output_config"]["effort"], "low");
        assert_eq!(b["system"][0]["cache_control"]["type"], "ephemeral");
        let content = b["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        assert!(content[0].get("cache_control").is_none());
        assert_eq!(content[1]["cache_control"]["type"], "ephemeral");
        assert_eq!(content[2]["text"], "R");
        assert!(content[2].get("cache_control").is_none());
        assert!(b.get("thinking").is_none());
        assert!(b.get("temperature").is_none());
    }

    #[test]
    fn body_without_conversation_yet() {
        let b = claude_body("m", &prompt(&[]), "low", 10);
        let content = b["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn reads_stream_events() {
        assert_eq!(
            claude_delta(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Bon"}}"#).unwrap(),
            Some("Bon".into())
        );
        assert_eq!(
            claude_delta(r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}"#).unwrap(),
            None
        );
        assert_eq!(claude_delta(r#"{"type":"ping"}"#).unwrap(), None);
        assert!(claude_delta(r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#)
            .unwrap_err()
            .to_string()
            .contains("Overloaded"));
        assert!(claude_delta(r#"{"type":"message_delta","delta":{"stop_reason":"refusal"}}"#).is_err());
        assert_eq!(
            claude_delta(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#).unwrap(),
            None
        );
    }
}
