//! Sources distantes du mode Réunion : copie du coffre depuis GitHub (et
//! dépôt des comptes rendus dans le coffre), tableaux Google Sheets
//! (connexion Google, lecture seule).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;

use super::vault::{add_journal_entry, extract_archive, truncate};

/// Fichier qui garde la version du coffre copiée.
const COMMIT_FILE: &str = ".commit";
const MAX_SHEET: usize = 40_000;
const MAX_TABS: usize = 5;
/// Temps laissé pour se connecter à Google dans le navigateur.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

pub fn http() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("Dictia/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(90))
        .build()
        .context("initialisation du client HTTP")
}

// ---------------------------------------------------------------------------
// GitHub

/// `proprietaire/depot`, sans caractère inattendu.
pub fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let ok = |p: Option<&str>| {
        p.is_some_and(|p| {
            !p.is_empty()
                && !p.starts_with('.')
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
    };
    ok(parts.next()) && ok(parts.next()) && parts.next().is_none()
}

/// Résultat d'une mise à jour du coffre.
#[derive(Debug, PartialEq, Eq)]
pub enum Sync {
    Unchanged,
    Updated(usize),
}

fn github_error(status: u16) -> String {
    match status {
        401 => "clé GitHub refusée (expirée ou mal copiée)".into(),
        403 => "accès GitHub refusé : la clé doit pouvoir lire le contenu de ce dépôt".into(),
        404 => "dépôt introuvable : vérifiez son nom et que la clé y donne accès".into(),
        s => format!("GitHub a répondu {s}"),
    }
}

/// Met à jour la copie locale du coffre (`cache`) depuis GitHub, si le
/// dépôt a changé. Seules les fiches `.md` hors dossiers exclus sont gardées.
pub async fn sync_github(
    client: &reqwest::Client,
    repo: &str,
    token: &str,
    cache: &Path,
    excluded: &[String],
) -> Result<Sync> {
    if !valid_repo(repo) {
        bail!("nom de dépôt invalide : « {repo} » (attendu : proprietaire/depot)");
    }
    let get = |url: String, accept: &'static str| {
        client
            .get(url)
            .bearer_auth(token)
            .header("Accept", accept)
            .header("X-GitHub-Api-Version", "2022-11-28")
    };
    let response = get(
        format!("https://api.github.com/repos/{repo}/commits/HEAD"),
        "application/vnd.github.sha",
    )
    .send()
    .await
    .context("connexion à GitHub")?;
    if !response.status().is_success() {
        bail!(github_error(response.status().as_u16()));
    }
    let sha = response.text().await?.trim().to_owned();
    if sha.is_empty() || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("réponse de GitHub inattendue");
    }
    let current = std::fs::read_to_string(cache.join(COMMIT_FILE)).unwrap_or_default();
    if current.trim() == sha && cache.join("clients").is_dir() {
        return Ok(Sync::Unchanged);
    }
    let response = get(
        format!("https://api.github.com/repos/{repo}/tarball/{sha}"),
        "application/vnd.github+json",
    )
    .send()
    .await
    .context("téléchargement du coffre")?;
    if !response.status().is_success() {
        bail!(github_error(response.status().as_u16()));
    }
    let bytes = response.bytes().await.context("téléchargement du coffre")?;
    let fresh = cache.with_extension("nouveau");
    let _ = std::fs::remove_dir_all(&fresh);
    std::fs::create_dir_all(&fresh)?;
    let count = extract_archive(&bytes, &fresh, excluded)?;
    std::fs::write(fresh.join(COMMIT_FILE), &sha)?;
    let _ = std::fs::remove_dir_all(cache);
    std::fs::rename(&fresh, cache).context("remplacement de la copie du coffre")?;
    Ok(Sync::Updated(count))
}

fn github_write_error(status: u16) -> String {
    match status {
        403 | 404 => "la clé GitHub ne permet pas d'écrire dans le coffre : créez une clé \
                      avec « Contents : Read and write » sur ce dépôt"
            .into(),
        409 => "le coffre a changé pendant l'envoi".into(),
        s => github_error(s),
    }
}

/// Chemin d'un fichier du dépôt pour l'URL de l'API (chaque partie encodée).
fn api_path(path: &str) -> String {
    path.split('/').map(encode).collect::<Vec<_>>().join("/")
}

/// Contenu d'un fichier texte du dépôt et sa version (`sha`) ; `None` s'il
/// n'existe pas.
async fn get_file(
    client: &reqwest::Client,
    repo: &str,
    token: &str,
    path: &str,
) -> Result<Option<(String, String)>> {
    let response = client
        .get(format!(
            "https://api.github.com/repos/{repo}/contents/{}",
            api_path(path)
        ))
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .context("connexion à GitHub")?;
    if response.status().as_u16() == 404 {
        return Ok(None);
    }
    if !response.status().is_success() {
        bail!("{path} : {}", github_error(response.status().as_u16()));
    }
    let json: Value = response.json().await?;
    let sha = json["sha"].as_str().unwrap_or_default().to_owned();
    let raw: String = json["content"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let bytes = BASE64.decode(raw).context("contenu GitHub illisible")?;
    Ok(Some((String::from_utf8_lossy(&bytes).into_owned(), sha)))
}

/// Crée ou remplace (avec `sha`) un fichier du dépôt : un commit par appel.
async fn put_file(
    client: &reqwest::Client,
    repo: &str,
    token: &str,
    path: &str,
    text: &str,
    message: &str,
    sha: Option<&str>,
) -> Result<()> {
    let mut body = serde_json::json!({
        "message": message,
        "content": BASE64.encode(text.as_bytes()),
    });
    if let Some(sha) = sha {
        body["sha"] = sha.into();
    }
    let response = client
        .put(format!(
            "https://api.github.com/repos/{repo}/contents/{}",
            api_path(path)
        ))
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .json(&body)
        .send()
        .await
        .context("connexion à GitHub")?;
    if !response.status().is_success() {
        bail!(github_write_error(response.status().as_u16()));
    }
    Ok(())
}

/// Dépose le compte rendu `folder/name.md` dans le coffre GitHub et le note
/// en haut du journal de chaque projet (`journals` : chemin du journal et
/// slug du projet). Renvoie le nombre de journaux mis à jour ; un échec est
/// signalé dans le journal de Dictia.
pub async fn save_meeting(
    client: &reqwest::Client,
    repo: &str,
    token: &str,
    folder: &str,
    name: &str,
    text: &str,
    journals: &[(String, String)],
) -> Result<usize> {
    if !valid_repo(repo) {
        bail!("nom de dépôt invalide : « {repo} »");
    }
    let path = format!("{}/{name}.md", folder.trim_end_matches('/'));
    put_file(
        client,
        repo,
        token,
        &path,
        text,
        &format!("Réunion : compte rendu {name}"),
        None,
    )
    .await?;
    let mut linked = 0;
    let date = name.get(..10).unwrap_or(name);
    for (journal, slug) in journals {
        let result = async {
            let current = get_file(client, repo, token, journal).await?;
            let text = current.as_ref().map(|(t, _)| t.as_str());
            if let Some(new) = add_journal_entry(text, name, date, slug) {
                put_file(
                    client,
                    repo,
                    token,
                    journal,
                    &new,
                    &format!("Réunion : journal de {slug}"),
                    current.as_ref().map(|(_, sha)| sha.as_str()),
                )
                .await?;
            }
            anyhow::Ok(())
        }
        .await;
        match result {
            Ok(()) => linked += 1,
            Err(e) => log::warn!("réunion dans le journal {journal} : {e:#}"),
        }
    }
    Ok(linked)
}

// ---------------------------------------------------------------------------
// Google (connexion et tableaux)

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const SCOPE: &str = "https://www.googleapis.com/auth/spreadsheets.readonly";

/// Identifiants de l'application Google de l'utilisateur (type « Application
/// de bureau »).
#[derive(Debug, Clone)]
pub struct GoogleApp {
    pub client_id: String,
    pub client_secret: String,
}

/// Encodage des paramètres d'URL et de formulaire.
pub fn encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Jeton aléatoire (64 caractères hexadécimaux).
fn random_token() -> String {
    (0..4)
        .map(|i| {
            let mut h = RandomState::new().build_hasher();
            h.write_u64(i);
            h.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos()),
            );
            format!("{:016x}", h.finish())
        })
        .collect()
}

pub fn auth_url(client_id: &str, redirect: &str, state: &str, verifier: &str) -> String {
    format!(
        "{AUTH_URL}?{}",
        form(&[
            ("client_id", client_id),
            ("redirect_uri", redirect),
            ("response_type", "code"),
            ("scope", SCOPE),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("state", state),
            ("code_challenge", verifier),
            ("code_challenge_method", "plain"),
        ])
    )
}

/// Code d'autorisation lu dans la requête de retour de Google
/// (`GET /?state=…&code=… HTTP/1.1`).
pub fn read_redirect(request: &str, state: &str) -> Result<String> {
    let target = request
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .ok_or_else(|| anyhow!("réponse de Google illisible"))?;
    let query = target.split_once('?').map_or("", |(_, q)| q);
    let mut code = None;
    let mut got_state = None;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "code" => code = Some(decode(v)),
            "state" => got_state = Some(decode(v)),
            "error" => bail!("connexion refusée ({})", decode(v)),
            _ => {}
        }
    }
    if got_state.as_deref() != Some(state) {
        bail!("réponse de Google inattendue");
    }
    code.filter(|c| !c.is_empty())
        .ok_or_else(|| anyhow!("Google n'a pas donné d'autorisation"))
}

#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

async fn token_request(client: &reqwest::Client, body: String) -> Result<TokenResponse> {
    let response = client
        .post(TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .context("connexion à Google")?;
    let token: TokenResponse = response
        .json()
        .await
        .context("réponse de Google illisible")?;
    if let Some(e) = &token.error {
        bail!(
            "Google : {}",
            token.error_description.as_deref().unwrap_or(e)
        );
    }
    Ok(token)
}

/// Connexion à Google : ouvre le navigateur (`open`), attend le retour sur
/// un port local et renvoie le jeton de longue durée à enregistrer.
pub async fn authorize(
    client: &reqwest::Client,
    app: &GoogleApp,
    open: impl FnOnce(&str),
) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").context("port local indisponible")?;
    let redirect = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let state = random_token();
    let verifier = random_token();
    open(&auth_url(&app.client_id, &redirect, &state, &verifier));
    let wait_state = state.clone();
    let code = tokio::task::spawn_blocking(move || wait_for_code(&listener, &wait_state))
        .await
        .context("attente de Google")??;
    let token = token_request(
        client,
        form(&[
            ("code", &code),
            ("client_id", &app.client_id),
            ("client_secret", &app.client_secret),
            ("redirect_uri", &redirect),
            ("grant_type", "authorization_code"),
            ("code_verifier", &verifier),
        ]),
    )
    .await?;
    token
        .refresh_token
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow!("Google n'a pas donné de jeton durable ; réessayez"))
}

fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + LOGIN_TIMEOUT;
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                if !request.starts_with("GET /?") {
                    // Favicon ou autre : on continue d'attendre.
                    let _ =
                        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                    continue;
                }
                let result = read_redirect(&request, state);
                let page = match &result {
                    Ok(_) => {
                        "Dictia est connect&eacute; &agrave; Google. Vous pouvez fermer cet onglet."
                    }
                    Err(_) => {
                        "La connexion &agrave; Google n'a pas abouti. Revenez &agrave; Dictia."
                    }
                };
                let body = format!(
                    "<!doctype html><meta charset=utf-8><title>Dictia</title>\
                     <body style=\"font:16px Segoe UI,sans-serif;background:#1B1B21;color:#F2F2F5;\
                     padding:40px\">{page}</body>"
                );
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                return result;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() > deadline {
                    bail!("connexion à Google abandonnée (délai dépassé)");
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(e) => return Err(e).context("attente de Google"),
        }
    }
}

/// Jeton d'accès de courte durée.
pub async fn access_token(
    client: &reqwest::Client,
    app: &GoogleApp,
    refresh_token: &str,
) -> Result<String> {
    let token = token_request(
        client,
        form(&[
            ("client_id", &app.client_id),
            ("client_secret", &app.client_secret),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
        ]),
    )
    .await
    .context("connexion Google à refaire")?;
    Ok(token.access_token)
}

/// Identifiant d'un tableau dans son lien.
pub fn sheet_id(url: &str) -> Option<String> {
    let rest = url.split("/spreadsheets/d/").nth(1)?;
    let id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    (id.len() >= 10).then_some(id)
}

/// Onglet d'un tableau.
#[derive(Debug, Clone, PartialEq)]
pub struct Tab {
    pub name: String,
    pub rows: Vec<Vec<String>>,
}

/// Tableau lu.
#[derive(Debug, Clone, PartialEq)]
pub struct Sheet {
    pub title: String,
    pub tabs: Vec<Tab>,
}

/// Lit le titre et les premiers onglets d'un tableau.
pub async fn read_sheet(client: &reqwest::Client, token: &str, id: &str) -> Result<Sheet> {
    let base = format!("https://sheets.googleapis.com/v4/spreadsheets/{id}");
    let meta: Value = client
        .get(format!(
            "{base}?fields={}",
            encode("properties.title,sheets.properties.title")
        ))
        .bearer_auth(token)
        .send()
        .await
        .context("connexion à Google Sheets")?
        .error_for_status()
        .map_err(|e| {
            anyhow!(
                "tableau illisible ({})",
                e.status().map_or(0, |s| s.as_u16())
            )
        })?
        .json()
        .await?;
    let title = meta["properties"]["title"]
        .as_str()
        .unwrap_or(id)
        .to_owned();
    let names: Vec<String> = meta["sheets"]
        .as_array()
        .map(|s| {
            s.iter()
                .filter_map(|s| s["properties"]["title"].as_str().map(str::to_owned))
                .take(MAX_TABS)
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        return Ok(Sheet {
            title,
            tabs: Vec::new(),
        });
    }
    let ranges: String = names
        .iter()
        .map(|n| {
            format!(
                "&ranges={}",
                encode(&format!("'{}'", n.replace('\'', "''")))
            )
        })
        .collect();
    let values: Value = client
        .get(format!(
            "{base}/values:batchGet?majorDimension=ROWS{ranges}"
        ))
        .bearer_auth(token)
        .send()
        .await
        .context("connexion à Google Sheets")?
        .error_for_status()
        .map_err(|e| {
            anyhow!(
                "tableau illisible ({})",
                e.status().map_or(0, |s| s.as_u16())
            )
        })?
        .json()
        .await?;
    let tabs = names
        .into_iter()
        .zip(
            values["valueRanges"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        )
        .map(|(name, range)| Tab {
            name,
            rows: range["values"]
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .map(|r| {
                            r.as_array()
                                .map(|cells| {
                                    cells
                                        .iter()
                                        .map(|c| match c {
                                            Value::String(s) => s.clone(),
                                            Value::Null => String::new(),
                                            other => other.to_string(),
                                        })
                                        .collect()
                                })
                                .unwrap_or_default()
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect();
    Ok(Sheet { title, tabs })
}

fn is_done(status: &str) -> bool {
    let s = status.trim().to_lowercase();
    [
        "fait",
        "terminé",
        "termine",
        "livré",
        "livre",
        "clos",
        "résolu",
        "resolu",
        "abandonné",
        "abandonne",
        "refusé",
        "refuse",
        "annulé",
        "annule",
        "en ligne",
        "ok",
        "done",
    ]
    .iter()
    .any(|d| s == *d || s.starts_with(&format!("{d} ")) || s.starts_with(&format!("{d} (")))
}

/// Texte d'un tableau pour l'IA : colonnes, puis les lignes ouvertes en
/// entier (statut différent de « Fait »…) et les dernières lignes.
pub fn summarize(sheet: &Sheet) -> String {
    let mut out = format!("Tableau Google Sheets « {} »\n", sheet.title);
    for tab in &sheet.tabs {
        let Some((header, rows)) = tab.rows.split_first() else {
            continue;
        };
        let rows: Vec<&Vec<String>> = rows
            .iter()
            .filter(|r| r.iter().any(|c| !c.trim().is_empty()))
            .collect();
        let status = header.iter().position(|h| {
            let h = h.to_lowercase();
            h.contains("statut") || h.contains("état") || h.contains("etat")
        });
        let open: Vec<usize> = match status {
            Some(col) => (0..rows.len())
                .filter(|&i| !is_done(rows[i].get(col).map_or("", String::as_str)))
                .collect(),
            None => (rows.len().saturating_sub(40)..rows.len()).collect(),
        };
        out.push_str(&format!(
            "\nOnglet « {} » : {} ligne(s){}.\nColonnes : {}\n",
            tab.name,
            rows.len(),
            match status {
                Some(_) => format!(", dont {} non terminée(s)", open.len()),
                None => String::new(),
            },
            header.join(" | ")
        ));
        let line = |row: &Vec<String>| {
            let cells: Vec<String> = header
                .iter()
                .zip(row)
                .filter(|(_, v)| !v.trim().is_empty())
                .map(|(h, v)| format!("{}: {}", h.trim(), v.trim()))
                .collect();
            format!("- {}\n", cells.join(" ; "))
        };
        if status.is_some() {
            out.push_str("Lignes non terminées :\n");
        }
        for &i in &open {
            out.push_str(&line(rows[i]));
        }
        let recent: Vec<usize> = (rows.len().saturating_sub(5)..rows.len())
            .filter(|i| !open.contains(i))
            .collect();
        if !recent.is_empty() {
            out.push_str("Dernières lignes ajoutées :\n");
            for i in recent {
                out.push_str(&line(rows[i]));
            }
        }
    }
    truncate(&out, MAX_SHEET)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_api_paths() {
        assert_eq!(
            api_path("clients/café/reunions/2026-12-14 r.md"),
            "clients/caf%C3%A9/reunions/2026-12-14%20r.md"
        );
    }

    #[test]
    fn checks_repo_names() {
        assert!(valid_repo("periebastien/coffre"));
        assert!(!valid_repo("coffre"));
        assert!(!valid_repo("a/b/c"));
        assert!(!valid_repo("a/../b"));
        assert!(!valid_repo("a/b?x=1"));
    }

    #[test]
    fn finds_sheet_ids() {
        assert_eq!(
            sheet_id("https://docs.google.com/spreadsheets/d/1duK9AyJJXfJoFZ_-x/edit#gid=0"),
            Some("1duK9AyJJXfJoFZ_-x".into())
        );
        assert_eq!(
            sheet_id("https://docs.google.com/document/d/abc/edit"),
            None
        );
    }

    #[test]
    fn builds_and_reads_the_login() {
        let url = auth_url("id.apps", "http://127.0.0.1:5000", "st", "ver");
        assert!(url.starts_with(AUTH_URL));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A5000"));
        assert!(url.contains("spreadsheets.readonly"));
        assert_eq!(
            read_redirect("GET /?state=st&code=4%2F0Ab&scope=x HTTP/1.1\r\n", "st").unwrap(),
            "4/0Ab"
        );
        assert!(read_redirect("GET /?state=autre&code=x HTTP/1.1", "st").is_err());
        assert!(
            read_redirect("GET /?error=access_denied&state=st HTTP/1.1", "st")
                .unwrap_err()
                .to_string()
                .contains("access_denied")
        );
        assert_eq!(random_token().len(), 64);
        assert_ne!(random_token(), random_token());
    }

    #[test]
    fn summarizes_open_rows() {
        let row = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let sheet = Sheet {
            title: "Boutique : corrections".into(),
            tabs: vec![Tab {
                name: "Corrections".into(),
                rows: vec![
                    row(&["N°", "Demande", "Statut"]),
                    row(&["1", "Couleur du menu", "Fait"]),
                    row(&["2", "Logo plus grand", "À faire"]),
                    row(&["3", "Page contact", ""]),
                    row(&["", "", ""]),
                ],
            }],
        };
        let text = summarize(&sheet);
        assert!(text.contains("3 ligne(s), dont 2 non terminée(s)"));
        assert!(text.contains("Colonnes : N° | Demande | Statut"));
        assert!(text.contains("- N°: 2 ; Demande: Logo plus grand ; Statut: À faire"));
        assert!(text.contains("Dernières lignes ajoutées :\n- N°: 1"));
        assert!(is_done("Fait (21/11)") && !is_done("À faire"));
    }

    #[test]
    fn encodes_and_decodes() {
        assert_eq!(encode("a b/é"), "a%20b%2F%C3%A9");
        assert_eq!(decode("a%20b%2F%C3%A9+c"), "a b/é c");
        assert_eq!(decode("100%"), "100%");
    }
}
