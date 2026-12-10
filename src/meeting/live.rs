//! Transcription en continu d'une source audio (mon micro, ou le son du PC)
//! sur l'API temps réel, avec reconnexion automatique.
//!
//! - OpenAI : seuls les passages de parole sont envoyés ; chaque fin de
//!   phrase valide le tampon (`input_audio_buffer.commit`) et le serveur
//!   renvoie la phrase complète.
//! - Mistral (Voxtral Realtime) : l'audio est envoyé en continu (le modèle
//!   attend la suite pour terminer un mot) ; une phrase est close quand plus
//!   aucun texte n'arrive pendant un instant.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::{Gate, GateOut};
use crate::config::Dialect;
use crate::transcription::realtime::{self, RealtimeConfig};

/// Ce que la source signale à la réunion.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    /// Phrase en cours (remplace la précédente ; vide pour l'effacer).
    Partial(String),
    /// Phrase terminée.
    Final(String),
    /// Connexion au service ouverte ou perdue.
    Connected(bool),
    /// Problème à montrer.
    Problem(String),
}

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
type Sink = SplitSink<Ws, WsMessage>;
type Source = SplitStream<Ws>;

/// Silence de texte après lequel une phrase Mistral est close.
const MISTRAL_SETTLE: Duration = Duration::from_millis(1300);
/// Audio gardé pendant une reconnexion (au-delà, le plus ancien est perdu).
const MAX_BACKLOG: usize = 2000;

async fn connect(config: &RealtimeConfig) -> Result<(Sink, Source)> {
    let mut request = config
        .url
        .as_str()
        .into_client_request()
        .context("URL Realtime invalide")?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", config.api_key)).context("clé API invalide")?,
    );
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(request),
    )
    .await
    .context("connexion trop lente")?
    .context("connexion impossible")?;
    let (mut sink, mut stream) = ws.split();
    if config.dialect == Dialect::Mistral {
        let created = async {
            while let Some(msg) = stream.next().await {
                if let WsMessage::Text(text) = msg? {
                    let v: Value = serde_json::from_str(&text).unwrap_or_default();
                    match v["type"].as_str() {
                        Some("session.created") => return Ok(()),
                        Some("error") => bail!("{}", error_text(&v)),
                        _ => {}
                    }
                }
            }
            bail!("connexion fermée à l'ouverture")
        };
        tokio::time::timeout(Duration::from_secs(10), created)
            .await
            .context("ouverture de la session trop lente")??;
    }
    let update = match config.dialect {
        Dialect::OpenAi => realtime::session_update(
            &config.model,
            &config.language,
            &config.prompt,
            &config.keywords,
        ),
        Dialect::Mistral => realtime::mistral_session_update(&config.language, &config.keywords),
    };
    sink.send(WsMessage::text(update.to_string())).await?;
    Ok((sink, stream))
}

fn error_text(v: &Value) -> String {
    let m = &v["error"]["message"];
    m.as_str()
        .or_else(|| m["detail"].as_str())
        .map_or_else(|| v["error"].to_string(), str::to_owned)
}

async fn next_message(stream: &mut Option<Source>) -> Option<Result<WsMessage>> {
    match stream {
        Some(s) => s.next().await.map(|m| m.map_err(anyhow::Error::from)),
        None => std::future::pending().await,
    }
}

/// Texte en cours de la source, et phrases terminées.
#[derive(Debug, Default)]
struct Assembly {
    /// OpenAI : phrases envoyées en attente de leur texte final.
    items: Vec<(String, String)>,
    /// Mistral : texte reçu depuis la dernière phrase close.
    text: String,
    last_delta: Option<Instant>,
}

impl Assembly {
    fn partial(&self) -> String {
        let mut out: Vec<&str> = self.items.iter().map(|(_, t)| t.trim()).collect();
        out.push(self.text.trim());
        out.retain(|t| !t.is_empty());
        out.join(" ")
    }

    /// Traite un événement ; renvoie la phrase terminée, s'il y en a une.
    fn handle(&mut self, dialect: Dialect, v: &Value) -> Result<Option<String>> {
        let kind = v["type"].as_str().unwrap_or_default();
        let item = v["item_id"].as_str().unwrap_or_default().to_owned();
        match (dialect, kind) {
            (_, "error") => {
                let message = error_text(v);
                // Validation d'un tampon vide : sans conséquence.
                if message.contains("buffer too small") || message.contains("empty") {
                    log::debug!("réunion : {message}");
                    return Ok(None);
                }
                bail!("{message}")
            }
            (Dialect::OpenAi, "conversation.item.input_audio_transcription.delta") => {
                let delta = v["delta"].as_str().unwrap_or_default();
                match self.items.iter_mut().find(|(id, _)| *id == item) {
                    Some((_, text)) => text.push_str(delta),
                    None => self.items.push((item, delta.to_owned())),
                }
            }
            (Dialect::OpenAi, "input_audio_buffer.committed") => {
                if !self.items.iter().any(|(id, _)| *id == item) {
                    self.items.push((item, String::new()));
                }
            }
            (Dialect::OpenAi, "conversation.item.input_audio_transcription.completed") => {
                self.items.retain(|(id, _)| *id != item);
                return Ok(Some(
                    v["transcript"].as_str().unwrap_or_default().to_owned(),
                ));
            }
            (Dialect::OpenAi, "conversation.item.input_audio_transcription.failed") => {
                self.items.retain(|(id, _)| *id != item);
                log::warn!("réunion : phrase non transcrite : {}", error_text(v));
            }
            (Dialect::Mistral, "transcription.text.delta") => {
                self.text.push_str(v["text"].as_str().unwrap_or_default());
                self.last_delta = Some(Instant::now());
            }
            (Dialect::Mistral, "transcription.done") => return Ok(self.settle(true)),
            _ => {}
        }
        Ok(None)
    }

    /// Mistral : clôt la phrase si plus rien n'arrive (ou si `force`).
    fn settle(&mut self, force: bool) -> Option<String> {
        let quiet = self
            .last_delta
            .is_some_and(|t| t.elapsed() >= MISTRAL_SETTLE);
        let long =
            self.text.chars().count() > 400 && self.text.trim_end().ends_with(['.', '?', '!']);
        if self.text.trim().is_empty() || !(force || quiet || long) {
            return None;
        }
        self.last_delta = None;
        Some(std::mem::take(&mut self.text))
    }
}

/// Transcrit `audio` (échantillons mono à la fréquence du protocole) jusqu'à
/// la fermeture du canal. `threshold_db` : seuil de parole (OpenAI).
pub async fn run_source(
    config: RealtimeConfig,
    mut audio: mpsc::UnboundedReceiver<Vec<f32>>,
    threshold_db: f32,
    emit: impl Fn(LiveEvent) + Send,
) {
    let dialect = config.dialect;
    let rate = realtime::rate(dialect);
    let mut gate = Gate::new(rate, threshold_db);
    let mut sink: Option<Sink> = None;
    let mut stream: Option<Source> = None;
    let mut backlog: Vec<String> = Vec::new();
    let mut assembly = Assembly::default();
    let mut retry_at = Instant::now();
    let mut failures = 0u32;
    let mut audio_open = true;
    let mut closing_since: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut shown_partial = String::new();

    loop {
        // Fin : plus d'audio, et plus rien à attendre du serveur (3 s max).
        if !audio_open {
            let since = *closing_since.get_or_insert_with(Instant::now);
            let waiting = !assembly.items.is_empty() || !assembly.text.trim().is_empty();
            if !waiting || since.elapsed() > Duration::from_secs(3) || sink.is_none() {
                if let Some(text) = assembly.settle(true) {
                    emit(LiveEvent::Final(text));
                }
                emit(LiveEvent::Partial(String::new()));
                if let Some(mut s) = sink.take() {
                    let _ = s.close().await;
                }
                return;
            }
        }
        // Connexion (ou reconnexion après une coupure).
        if sink.is_none() && audio_open && Instant::now() >= retry_at && !backlog.is_empty() {
            match connect(&config).await {
                Ok((mut s, r)) => {
                    let mut ok = true;
                    for event in backlog.drain(..) {
                        if s.send(WsMessage::text(event)).await.is_err() {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        failures = 0;
                        emit(LiveEvent::Connected(true));
                        sink = Some(s);
                        stream = Some(r);
                    }
                }
                Err(e) => {
                    failures += 1;
                    log::warn!("réunion : connexion au service vocal : {e:#}");
                    if failures == 1 || failures.is_multiple_of(10) {
                        emit(LiveEvent::Problem(format!(
                            "Transcription en direct indisponible ({e:#}) : nouvel essai…"
                        )));
                    }
                    retry_at = Instant::now() + Duration::from_secs(u64::from(failures.min(5)) * 2);
                }
            }
        }

        let mut outgoing: Vec<String> = Vec::new();
        tokio::select! {
            chunk = audio.recv(), if audio_open => match chunk {
                Some(samples) => {
                    if dialect == Dialect::Mistral {
                        // Envoi continu : le modèle a besoin de la suite pour finir un mot.
                        outgoing.push(realtime::append_event(dialect, &realtime::to_pcm16(&samples)));
                    } else {
                        let mut out = Vec::new();
                        gate.push(&samples, &mut out);
                        for o in out {
                            outgoing.push(match o {
                                GateOut::Audio(a) => realtime::append_event(dialect, &realtime::to_pcm16(&a)),
                                GateOut::End => realtime::COMMIT_EVENT.to_owned(),
                            });
                        }
                    }
                }
                None => {
                    audio_open = false;
                    let mut out = Vec::new();
                    gate.finish(&mut out);
                    if out.contains(&GateOut::End) {
                        outgoing.push(realtime::COMMIT_EVENT.to_owned());
                    }
                    if dialect == Dialect::Mistral {
                        outgoing.extend(realtime::MISTRAL_END_EVENTS.iter().map(|e| (*e).to_owned()));
                    }
                }
            },
            msg = next_message(&mut stream) => {
                let result = match msg {
                    Some(Ok(WsMessage::Text(text))) => {
                        let v: Value = serde_json::from_str(&text).unwrap_or_default();
                        assembly.handle(dialect, &v)
                    }
                    Some(Ok(WsMessage::Close(frame))) => Err(anyhow!(
                        "connexion fermée{}",
                        frame.map(|f| format!(" : {}", f.reason)).unwrap_or_default()
                    )),
                    Some(Ok(_)) => Ok(None),
                    Some(Err(e)) => Err(e),
                    None => Err(anyhow!("connexion interrompue")),
                };
                match result {
                    Ok(Some(text)) => emit(LiveEvent::Final(text)),
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!("réunion : session vocale : {e:#}");
                        // Les phrases en attente sont perdues ; la suite repart
                        // sur une nouvelle connexion.
                        assembly.items.clear();
                        if let Some(text) = assembly.settle(true) {
                            emit(LiveEvent::Final(text));
                        }
                        sink = None;
                        stream = None;
                        emit(LiveEvent::Connected(false));
                        retry_at = Instant::now() + Duration::from_secs(1);
                    }
                }
            },
            _ = tick.tick() => {
                if dialect == Dialect::Mistral {
                    if let Some(text) = assembly.settle(false) {
                        emit(LiveEvent::Final(text));
                    }
                }
            },
        }

        // Envoi (ou mise de côté pendant une coupure).
        if !outgoing.is_empty() {
            if let Some(s) = sink.as_mut() {
                for event in outgoing.drain(..) {
                    if let Err(e) = s.send(WsMessage::text(event.clone())).await {
                        log::warn!("réunion : envoi audio : {e}");
                        backlog.push(event);
                        sink = None;
                        stream = None;
                        emit(LiveEvent::Connected(false));
                        break;
                    }
                }
            }
            backlog.append(&mut outgoing);
            if backlog.len() > MAX_BACKLOG {
                let extra = backlog.len() - MAX_BACKLOG;
                backlog.drain(..extra);
            }
        }

        let partial = assembly.partial();
        if partial != shown_partial {
            shown_partial = partial.clone();
            emit(LiveEvent::Partial(partial));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn openai_items_become_lines() {
        let mut a = Assembly::default();
        let d = Dialect::OpenAi;
        a.handle(
            d,
            &json!({"type":"input_audio_buffer.committed","item_id":"1"}),
        )
        .unwrap();
        a.handle(d, &json!({"type":"conversation.item.input_audio_transcription.delta","item_id":"1","delta":"Bon"}))
            .unwrap();
        a.handle(d, &json!({"type":"conversation.item.input_audio_transcription.delta","item_id":"2","delta":"Oui"}))
            .unwrap();
        assert_eq!(a.partial(), "Bon Oui");
        let done = a
            .handle(d, &json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"1","transcript":"Bonjour."}))
            .unwrap();
        assert_eq!(done, Some("Bonjour.".into()));
        assert_eq!(a.partial(), "Oui");
        assert!(a
            .handle(d, &json!({"type":"error","error":{"message":"Invalid"}}))
            .is_err());
        assert_eq!(
            a.handle(
                d,
                &json!({"type":"error","error":{"message":"buffer too small"}})
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn mistral_text_settles_after_a_pause() {
        let mut a = Assembly::default();
        let d = Dialect::Mistral;
        a.handle(
            d,
            &json!({"type":"transcription.text.delta","text":"Bonjour à "}),
        )
        .unwrap();
        a.handle(d, &json!({"type":"transcription.text.delta","text":"tous"}))
            .unwrap();
        assert_eq!(a.partial(), "Bonjour à tous");
        assert_eq!(a.settle(false), None, "le texte arrive encore");
        a.last_delta = Some(Instant::now() - MISTRAL_SETTLE);
        assert_eq!(a.settle(false), Some("Bonjour à tous".into()));
        assert_eq!(a.partial(), "");
        a.handle(d, &json!({"type":"transcription.text.delta","text":"Fin"}))
            .unwrap();
        assert_eq!(
            a.handle(d, &json!({"type":"transcription.done","text":"Fin"}))
                .unwrap(),
            Some("Fin".into())
        );
    }
}
