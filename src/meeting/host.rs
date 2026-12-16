//! Côté Windows du mode Réunion : fenêtre, captures audio et réunion en
//! cours, pilotés par la boucle principale de Dictia.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::mpsc::unbounded_channel;

use super::ai::{Assistant, Claude};
use super::capture::{Capture, Input};
use super::remote::{self, GoogleApp};
use super::session::{Connected, Emit, Meeting, Pending, Save, SourceSpec};
use super::vault::{self, Source, Vault};
use super::window::MeetingWindow;
use super::{Brief, PageCmd, PageMsg, Who, FOLDER};
use crate::config::{self, Provider, ReunionConfig};
use crate::controller::SharedRef;
use crate::platform;
use crate::transcription::realtime::{self, RealtimeConfig};

/// Ce que la boucle principale doit faire pour la réunion.
pub enum Request {
    /// Enregistrer la clé Claude dans `config.toml`.
    SaveClaudeKey(String),
    /// Enregistrer un réglage de `[reunion]` (coffre, GitHub, Google).
    SaveReunion {
        field: String,
        value: String,
    },
    OpenFolder(PathBuf),
}

/// Copie locale du coffre téléchargée depuis GitHub, dans `%APPDATA%\Dictia\`.
const VAULT_CACHE: &str = "coffre";
/// Le coffre est remis à jour à l'ouverture du panneau après ce délai.
const VAULT_REFRESH: Duration = Duration::from_secs(600);

/// Réglages modifiables depuis la fenêtre Réunion.
const PAGE_FIELDS: &[&str] = &[
    "coffre",
    "coffre_dossier",
    "github_token",
    "google_client_id",
    "google_client_secret",
];

/// Pages d'aide ouvertes depuis la fenêtre.
fn help_url(name: &str) -> Option<&'static str> {
    Some(match name {
        "github_token" => "https://github.com/settings/personal-access-tokens/new",
        "google_console" => "https://console.cloud.google.com/apis/credentials",
        "google_sheets_api" => {
            "https://console.cloud.google.com/apis/library/sheets.googleapis.com"
        }
        "google_consent" => "https://console.cloud.google.com/auth/audience",
        _ => return None,
    })
}

/// Ouvre une adresse dans le navigateur par défaut.
fn open_url(url: &str) {
    if let Err(e) = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn()
    {
        log::warn!("ouverture du navigateur impossible : {e}");
    }
}

/// État du coffre, partagé avec sa mise à jour en arrière-plan.
#[derive(Default)]
struct VaultState {
    vault: Option<Arc<Vault>>,
    status: String,
    syncing: bool,
    last: Option<Instant>,
    /// Dépôt et clé quand le coffre lu vient de GitHub : les comptes rendus
    /// y sont déposés.
    github: Option<(String, String)>,
}

struct Active {
    meeting: Meeting,
    captures: Vec<Capture>,
}

pub struct MeetingHost {
    dir: PathBuf,
    main_thread: u32,
    rt: Handle,
    window: Option<MeetingWindow>,
    cmd_tx: Sender<PageCmd>,
    cmd_rx: Receiver<PageCmd>,
    msg_rx: Receiver<PageMsg>,
    emit: Emit,
    active: Option<Active>,
    finishing: Arc<AtomicBool>,
    connected: Connected,
    /// L'état affiché doit être renvoyé à la page.
    dirty: Arc<AtomicBool>,
    vault: Arc<Mutex<VaultState>>,
    /// La liste des clients et projets doit être renvoyée à la page.
    catalog_dirty: Arc<AtomicBool>,
    /// Demandes venues des tâches en arrière-plan (connexion Google).
    pending: Arc<Mutex<Vec<Request>>>,
    /// Numéro du dossier de réunion en cours (un changement annule la
    /// lecture des tableaux du précédent).
    context_gen: Arc<AtomicU64>,
    /// Client de la réunion en cours, d'après le dossier choisi.
    context_client: Option<String>,
    /// Projets de la réunion en cours.
    context_projets: Vec<String>,
    /// Compte rendu en attente de validation.
    report: Arc<Mutex<Option<Pending>>>,
}

impl MeetingHost {
    pub fn new(dir: PathBuf, main_thread: u32, rt: Handle) -> Self {
        let (cmd_tx, cmd_rx) = channel();
        let (msg_tx, msg_rx) = channel::<PageMsg>();
        let msg_tx = Mutex::new(msg_tx);
        let emit: Emit = Arc::new(move |m| {
            if let Ok(tx) = msg_tx.lock() {
                let _ = tx.send(m);
            }
            platform::post_wake(main_thread);
        });
        Self {
            dir,
            main_thread,
            rt,
            window: None,
            cmd_tx,
            cmd_rx,
            msg_rx,
            emit,
            active: None,
            finishing: Arc::default(),
            connected: Arc::default(),
            dirty: Arc::default(),
            vault: Arc::default(),
            catalog_dirty: Arc::default(),
            pending: Arc::default(),
            context_gen: Arc::default(),
            context_client: None,
            context_projets: Vec::new(),
            report: Arc::default(),
        }
    }

    /// Ouvre (ou montre) la fenêtre Réunion.
    pub fn open(&mut self) {
        if let Some(w) = &self.window {
            w.show();
            return;
        }
        match MeetingWindow::open(
            self.dir.join("webview"),
            self.cmd_tx.clone(),
            self.main_thread,
        ) {
            Ok(w) => self.window = Some(w),
            Err(e) => {
                log::error!("{e:#}");
                platform::show_error(&format!("{e:#}"));
            }
        }
    }

    fn send(&self, message: &PageMsg) {
        if let Some(w) = &self.window {
            w.send(message);
        }
    }

    fn state(&self, shared: &SharedRef) -> PageMsg {
        let shared = shared.read().expect("réglages");
        let c = self.connected.lock().map(|c| *c).unwrap_or_default();
        PageMsg::State {
            running: self.active.is_some(),
            finishing: self.finishing.load(Ordering::SeqCst),
            started_ms: self.active.as_ref().map_or(0, |a| a.meeting.started_ms()),
            me: self.active.is_some() && c[Who::Moi as usize],
            them: self.active.is_some() && c[Who::Autres as usize],
            need_key: shared
                .config
                .reunion
                .claude_key(config::process_env)
                .is_none(),
            accent: shared.config.ui.accent.clone(),
        }
    }

    /// Appelé à chaque tour de la boucle principale.
    pub fn tick(&mut self, shared: &SharedRef) -> Vec<Request> {
        let mut requests: Vec<Request> = self
            .pending
            .lock()
            .map(|mut p| std::mem::take(&mut *p))
            .unwrap_or_default();
        if platform::take_meeting_close() {
            if self.active.is_some() {
                self.stop();
            }
            self.window = None;
        }
        while let Ok(message) = self.msg_rx.try_recv() {
            self.send(&message);
        }
        if self.dirty.swap(false, Ordering::SeqCst) {
            self.send(&self.state(shared));
        }
        if self.catalog_dirty.swap(false, Ordering::SeqCst) {
            self.send(&self.catalog(shared));
        }
        while let Ok(command) = self.cmd_rx.try_recv() {
            match command {
                PageCmd::Ready => {
                    self.send(&self.state(shared));
                    self.sync_vault(shared, false);
                    self.send(&self.catalog(shared));
                }
                PageCmd::Start {
                    clients,
                    projets,
                    skip,
                } => {
                    if self.active.is_none() && !self.finishing.load(Ordering::SeqCst) {
                        self.start(shared);
                        if self.active.is_some() {
                            self.context_client = self.first_client(&clients, &projets);
                            self.context_projets = projets.clone();
                            self.apply_context(shared, &clients, &projets, &skip);
                        }
                    }
                }
                PageCmd::SetContext {
                    clients,
                    projets,
                    skip,
                } => {
                    if self.active.is_some() {
                        self.context_client = self.first_client(&clients, &projets);
                        self.context_projets = projets.clone();
                        self.apply_context(shared, &clients, &projets, &skip);
                    }
                }
                PageCmd::Prepare => {
                    self.sync_vault(shared, false);
                    self.send(&self.catalog(shared));
                }
                PageCmd::Preview { clients, projets } => self.preview(&clients, &projets),
                PageCmd::SetReunion { field, value } => {
                    if PAGE_FIELDS.contains(&field.as_str()) {
                        requests.push(Request::SaveReunion { field, value });
                    }
                }
                PageCmd::GoogleLogin => self.google_login(shared),
                PageCmd::Link { name } => {
                    if let Some(url) = help_url(&name) {
                        open_url(url);
                    }
                }
                PageCmd::Stop => self.stop(),
                PageCmd::Help => self.with_meeting(|m| m.help()),
                PageCmd::Ask { text } => self.with_meeting(|m| m.ask(text)),
                PageCmd::Quick { kind } => self.with_meeting(|m| m.quick(&kind)),
                PageCmd::OpenFolder => match self.save_target() {
                    Save::GitHub { repo, folder, .. } => {
                        open_url(&format!("https://github.com/{repo}/tree/HEAD/{folder}"));
                    }
                    Save::Local { folder, .. } => {
                        let _ = std::fs::create_dir_all(&folder);
                        requests.push(Request::OpenFolder(folder));
                    }
                },
                PageCmd::SaveReport { text } => {
                    if let Some(p) = self.report.lock().ok().and_then(|mut p| p.take()) {
                        let emit = Arc::clone(&self.emit);
                        self.send(&PageMsg::Busy {
                            text: "Envoi au coffre…".into(),
                        });
                        self.rt.spawn(async move {
                            p.save(text, Arc::clone(&emit)).await;
                            emit(PageMsg::Busy {
                                text: String::new(),
                            });
                        });
                    }
                }
                PageCmd::DiscardReport => {
                    if let Some(p) = self.report.lock().ok().and_then(|mut p| p.take()) {
                        p.discard(&self.emit);
                    }
                }
                PageCmd::SetKey { key } => requests.push(Request::SaveClaudeKey(key)),
            }
        }
        requests
    }

    /// Après l'enregistrement de la clé Claude.
    pub fn key_saved(&self, shared: &SharedRef, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.send(&PageMsg::toast(
                    "Clé Claude enregistrée : elle servira dès la prochaine réunion.",
                ));
                self.send(&self.state(shared));
            }
            Err(e) => self.send(&PageMsg::error(format!("Clé non enregistrée : {e}"))),
        }
    }

    /// Après l'enregistrement d'un réglage du coffre ou de Google.
    pub fn reunion_saved(&self, shared: &SharedRef, field: &str, result: Result<(), String>) {
        if let Err(e) = result {
            self.send(&PageMsg::error(format!("Réglage non enregistré : {e}")));
            return;
        }
        let text = match field {
            "google_refresh_token" => "Dictia est connecté à Google : les tableaux seront lus.",
            "google_client_id" | "google_client_secret" => "Identifiants Google enregistrés.",
            _ => "Réglage du coffre enregistré.",
        };
        self.send(&PageMsg::toast(text));
        if matches!(field, "coffre" | "coffre_dossier" | "github_token") {
            self.sync_vault(shared, true);
        }
        self.send(&self.catalog(shared));
    }

    /// Liste des clients et projets, et état des connexions, pour la page.
    fn catalog(&self, shared: &SharedRef) -> PageMsg {
        let reunion = shared.read().expect("réglages").config.reunion.clone();
        let state = self.vault.lock();
        let (vault, status, syncing) = state
            .as_ref()
            .map(|s| (s.vault.clone(), s.status.clone(), s.syncing))
            .unwrap_or_default();
        let mut data = vault.as_ref().map_or_else(
            || serde_json::json!({ "clients": [], "projets": [] }),
            |v| v.catalog(),
        );
        let google = if !reunion.google_ready() {
            "setup"
        } else if reunion.google_refresh_token.trim().is_empty() {
            "login"
        } else {
            "ok"
        };
        data["status"] = status.into();
        data["syncing"] = syncing.into();
        data["ready"] = vault.is_some().into();
        data["repo"] = reunion.coffre.trim().into();
        data["folder"] = reunion.coffre_dossier.trim().into();
        data["has_token"] = reunion.github_token(config::process_env).is_some().into();
        data["google"] = google.into();
        data["running"] = self.active.is_some().into();
        PageMsg::Catalog { data }
    }

    /// Met à jour la copie du coffre (GitHub) et relit ses fiches, en
    /// arrière-plan. Sans `force`, seulement si la dernière lecture date.
    fn sync_vault(&self, shared: &SharedRef, force: bool) {
        let reunion: ReunionConfig = shared.read().expect("réglages").config.reunion.clone();
        {
            let Ok(mut state) = self.vault.lock() else {
                return;
            };
            if state.syncing
                || (!force
                    && state.vault.is_some()
                    && state.last.is_some_and(|t| t.elapsed() < VAULT_REFRESH))
            {
                return;
            }
            state.syncing = true;
            state.status = "Lecture du coffre…".into();
        }
        let folder = reunion.coffre_dossier.trim().to_owned();
        let repo = reunion.coffre.trim().to_owned();
        let token = reunion.github_token(config::process_env);
        let excluded = reunion.excluded();
        let cache = self.dir.join(VAULT_CACHE);
        let state = Arc::clone(&self.vault);
        let catalog_dirty = Arc::clone(&self.catalog_dirty);
        let main_thread = self.main_thread;
        self.rt.spawn(async move {
            // Le dépôt GitHub est la source du coffre ; le dossier local ne
            // sert que sans dépôt réglé.
            let github = (!repo.is_empty())
                .then(|| token.clone().map(|t| (repo.clone(), t)))
                .flatten();
            let (root, mut status) = if github.is_none() && !folder.is_empty() {
                (Some(PathBuf::from(&folder)), String::new())
            } else if github.is_none() {
                (None, "Coffre non configuré.".to_owned())
            } else {
                let result = match remote::http() {
                    Ok(client) => {
                        remote::sync_github(
                            &client,
                            &repo,
                            token.as_deref().unwrap_or_default(),
                            &cache,
                            &excluded,
                        )
                        .await
                    }
                    Err(e) => Err(e),
                };
                match result {
                    Ok(remote::Sync::Updated(n)) => {
                        log::info!("coffre mis à jour depuis GitHub ({n} fiches)");
                        (Some(cache.clone()), String::new())
                    }
                    Ok(remote::Sync::Unchanged) => (Some(cache.clone()), String::new()),
                    Err(e) => {
                        log::warn!("coffre : {e:#}");
                        let old = cache.join("clients").is_dir().then(|| cache.clone());
                        let status = if old.is_some() {
                            format!("Mise à jour impossible ({e:#}) : copie précédente utilisée.")
                        } else {
                            format!("Coffre indisponible : {e:#}")
                        };
                        (old, status)
                    }
                }
            };
            let vault = root.and_then(|root| {
                match tokio::task::block_in_place(|| Vault::load(&root, &excluded)) {
                    Ok(v) => Some(Arc::new(v)),
                    Err(e) => {
                        status = format!("Coffre illisible : {e:#}");
                        None
                    }
                }
            });
            if let Ok(mut s) = state.lock() {
                if let Some(v) = &vault {
                    log::info!(
                        "coffre : {} clients, {} projets",
                        v.clients.len(),
                        v.projects.len()
                    );
                }
                if vault.is_some() || s.vault.is_none() {
                    s.github = vault.as_ref().and(github);
                    s.vault = vault;
                }
                s.status = status;
                s.syncing = false;
                s.last = Some(Instant::now());
            }
            catalog_dirty.store(true, Ordering::SeqCst);
            platform::post_wake(main_thread);
        });
    }

    /// Premier client du dossier choisi (ou client du premier projet).
    fn first_client(&self, clients: &[String], projets: &[String]) -> Option<String> {
        let vault = self.current_vault()?;
        clients
            .iter()
            .find(|c| vault.client(c).is_some())
            .cloned()
            .or_else(|| {
                projets
                    .iter()
                    .filter_map(|p| vault.project(p))
                    .flat_map(|p| p.clients.iter())
                    .find(|c| vault.client(c).is_some())
                    .cloned()
            })
    }

    /// Où ranger le compte rendu : dossier du client dans le coffre GitHub
    /// (ou local), avec les fiches projet à relier ; sans coffre,
    /// `%APPDATA%\Dictia\reunions`.
    fn save_target(&self) -> Save {
        let fallback = self.dir.join(FOLDER);
        let (vault, github) = self
            .vault
            .lock()
            .map(|s| (s.vault.clone(), s.github.clone()))
            .unwrap_or_default();
        let Some(vault) = vault else {
            return Save::Local {
                folder: fallback,
                links: Vec::new(),
            };
        };
        let folder = vault.meeting_folder(self.context_client.as_deref());
        let links = vault.project_journals(&self.context_projets);
        match github {
            Some((repo, token)) => Save::GitHub {
                repo,
                token,
                folder: vault.rel(&folder),
                links: links
                    .iter()
                    .map(|(l, slug)| (vault.rel(l), slug.clone()))
                    .collect(),
            },
            None => Save::Local { folder, links },
        }
    }

    fn current_vault(&self) -> Option<Arc<Vault>> {
        self.vault.lock().ok().and_then(|s| s.vault.clone())
    }

    /// Aperçu des pièces que l'IA lira.
    fn preview(&self, clients: &[String], projets: &[String]) {
        let Some(vault) = self.current_vault() else {
            return;
        };
        let mut total = 0;
        let groups: Vec<serde_json::Value> = vault
            .plan(clients, projets)
            .iter()
            .map(|g| {
                let items: Vec<serde_json::Value> = g
                    .items
                    .iter()
                    .map(|item| {
                        let sheet = matches!(item.source, Source::Sheet(_));
                        let words = if sheet {
                            0
                        } else {
                            vault::words(&vault::read_item(&vault.root, item))
                        };
                        total += words;
                        serde_json::json!({
                            "id": item.id,
                            "label": item.label,
                            "info": item.info,
                            "words": words,
                            "sheet": sheet,
                        })
                    })
                    .collect();
                serde_json::json!({ "title": g.title, "items": items })
            })
            .collect();
        self.send(&PageMsg::Preview {
            data: serde_json::json!({ "groups": groups, "words": total }),
        });
    }

    /// Prépare le dossier de la réunion : fiches tout de suite, tableaux
    /// Google lus en arrière-plan puis ajoutés.
    fn apply_context(
        &self,
        shared: &SharedRef,
        clients: &[String],
        projets: &[String],
        skip: &[String],
    ) {
        let Some(active) = &self.active else {
            return;
        };
        let generation = self.context_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let vault = self.current_vault();
        let mut names = Vec::new();
        let mut parts = Vec::new();
        let mut sheets = Vec::new();
        if let Some(vault) = &vault {
            names.extend(
                clients
                    .iter()
                    .filter_map(|c| vault.client(c))
                    .map(|c| c.nom.clone()),
            );
            names.extend(
                projets
                    .iter()
                    .filter_map(|p| vault.project(p))
                    .map(|p| p.nom.clone()),
            );
            for group in vault.plan(clients, projets) {
                for item in group.items.iter().filter(|i| !skip.contains(&i.id)) {
                    match &item.source {
                        Source::Sheet(url) => sheets.push((group.title.clone(), url.clone())),
                        _ => parts.push((
                            format!("{} : {} ({})", group.title, item.label, item.info),
                            vault::read_item(&vault.root, item),
                        )),
                    }
                }
            }
        } else if !clients.is_empty() || !projets.is_empty() {
            self.send(&PageMsg::error(
                "Le coffre n'est pas encore lu : la réunion démarre sans dossier.",
            ));
        }
        let files = vault::render(&parts);
        log::info!(
            "réunion : dossier de {} pièce(s), {} caractères, {} tableau(x)",
            parts.len(),
            files.chars().count(),
            sheets.len()
        );
        let label = names.join(" · ");
        active.meeting.set_brief(Brief {
            clients: clients.to_vec(),
            projets: projets.to_vec(),
            label: label.clone(),
        });
        let context = active.meeting.context();
        if let Ok(mut c) = context.lock() {
            c.clone_from(&files);
        }
        self.send(&PageMsg::Context { label });
        if sheets.is_empty() {
            return;
        }
        let reunion = shared.read().expect("réglages").config.reunion.clone();
        let refresh = reunion.google_refresh_token.trim().to_owned();
        if !reunion.google_ready() || refresh.is_empty() {
            self.send(&PageMsg::toast(
                "Tableaux Google non lus : connectez Google dans « Préparer la réunion ».",
            ));
            return;
        }
        let app = GoogleApp {
            client_id: reunion.google_client_id.trim().to_owned(),
            client_secret: reunion.google_client_secret.trim().to_owned(),
        };
        let emit = Arc::clone(&self.emit);
        let current = Arc::clone(&self.context_gen);
        self.rt.spawn(async move {
            emit(PageMsg::Busy {
                text: "Lecture des tableaux…".into(),
            });
            let result = async {
                let client = remote::http()?;
                let token = remote::access_token(&client, &app, &refresh).await?;
                let mut texts = Vec::new();
                for (group, url) in &sheets {
                    let Some(id) = remote::sheet_id(url) else {
                        continue;
                    };
                    match remote::read_sheet(&client, &token, &id).await {
                        Ok(sheet) => texts.push((
                            format!("{group} : tableau « {} »", sheet.title),
                            remote::summarize(&sheet),
                        )),
                        Err(e) => {
                            log::warn!("tableau {id} : {e:#}");
                            emit(PageMsg::error(format!("Tableau de {group} : {e:#}")));
                        }
                    }
                }
                anyhow::Ok(texts)
            }
            .await;
            emit(PageMsg::Busy {
                text: String::new(),
            });
            match result {
                Ok(texts) if !texts.is_empty() => {
                    if current.load(Ordering::SeqCst) == generation {
                        if let Ok(mut c) = context.lock() {
                            c.push_str(&vault::render(&texts));
                        }
                        emit(PageMsg::toast(format!(
                            "{} tableau(x) Google lu(s) : l'assistant en tient compte.",
                            texts.len()
                        )));
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    log::warn!("tableaux : {e:#}");
                    emit(PageMsg::error(format!("Tableaux non lus : {e:#}")));
                }
            }
        });
    }

    /// Connexion à Google dans le navigateur ; le jeton est enregistré au
    /// retour.
    fn google_login(&self, shared: &SharedRef) {
        let reunion = shared.read().expect("réglages").config.reunion.clone();
        if !reunion.google_ready() {
            self.send(&PageMsg::error(
                "Renseignez d'abord l'identifiant et le code secret de votre application Google.",
            ));
            return;
        }
        let app = GoogleApp {
            client_id: reunion.google_client_id.trim().to_owned(),
            client_secret: reunion.google_client_secret.trim().to_owned(),
        };
        let emit = Arc::clone(&self.emit);
        let pending = Arc::clone(&self.pending);
        let main_thread = self.main_thread;
        self.send(&PageMsg::toast(
            "Connexion à Google dans votre navigateur… (lecture seule des tableaux)",
        ));
        self.rt.spawn(async move {
            let result = match remote::http() {
                Ok(client) => remote::authorize(&client, &app, open_url).await,
                Err(e) => Err(e),
            };
            match result {
                Ok(token) => {
                    if let Ok(mut p) = pending.lock() {
                        p.push(Request::SaveReunion {
                            field: "google_refresh_token".into(),
                            value: token,
                        });
                    }
                    platform::post_wake(main_thread);
                }
                Err(e) => {
                    log::warn!("connexion Google : {e:#}");
                    emit(PageMsg::error(format!("Connexion Google : {e:#}")));
                }
            }
        });
    }

    fn with_meeting(&self, f: impl FnOnce(&Meeting)) {
        match &self.active {
            Some(a) => f(&a.meeting),
            None => self.send(&PageMsg::error(
                "Démarrez d'abord la réunion : l'assistant s'appuie sur la conversation.",
            )),
        }
    }

    fn start(&mut self, shared: &SharedRef) {
        let (rt_config, assistant, mic) = {
            let shared = shared.read().expect("réglages");
            let config = &shared.config;
            let provider = config.provider();
            let endpoint = config.endpoint(provider, config::process_env);
            let Some(api_key) = endpoint.api_key.filter(|_| provider != Provider::Local) else {
                self.send(&PageMsg::error(
                    "La transcription en direct demande une clé OpenAI ou Mistral : choisissez \
                     l'un de ces fournisseurs dans les Réglages de Dictia.",
                ));
                return;
            };
            let dialect = provider.dialect();
            let model = config.realtime_model(provider);
            let rt_config = RealtimeConfig {
                dialect,
                url: realtime::endpoint(dialect, &endpoint.base_url, &model),
                api_key,
                model,
                language: config.api.language_code().to_owned(),
                prompt: shared.vocab.prompt().to_owned(),
                keywords: shared.vocab.terms().to_vec(),
                timeout: Duration::from_secs(config.api.timeout_secs.max(1)),
            };
            let assistant = match config.reunion.claude_key(config::process_env) {
                Some(key) => match Claude::new(key, config.reunion.model()) {
                    Ok(c) => Some(Assistant::Claude(c)),
                    Err(e) => {
                        log::warn!("réunion : Claude indisponible : {e:#}");
                        None
                    }
                },
                None => shared.transformer.clone().map(Assistant::Transformer),
            }
            .map(Arc::new);
            (rt_config, assistant, config.audio.device.clone())
        };
        let rate = realtime::rate(rt_config.dialect);
        let inputs = [
            (Who::Moi, Input::Mic(mic), -45.0),
            (Who::Autres, Input::System, -50.0),
        ];
        let mut captures = Vec::new();
        let mut sources = Vec::new();
        let mut connected = [false; 2];
        for (who, input, threshold_db) in inputs {
            let (tx, rx) = unbounded_channel();
            let emit = Arc::clone(&self.emit);
            let name = match who {
                Who::Moi => "Micro",
                Who::Autres => "Son du PC",
            };
            match Capture::open(input, rate, tx, move |e| {
                emit(PageMsg::error(format!("{name} : {e}")));
            }) {
                Ok(capture) => {
                    captures.push(capture);
                    connected[who as usize] = true;
                    sources.push(SourceSpec {
                        who,
                        config: rt_config.clone(),
                        audio: rx,
                        threshold_db,
                    });
                }
                Err(e) => {
                    log::warn!("réunion : {name} : {e:#}");
                    self.send(&PageMsg::error(format!("{name} indisponible : {e:#}")));
                }
            }
        }
        if sources.is_empty() {
            return;
        }
        if let Ok(mut c) = self.connected.lock() {
            *c = connected;
        }
        match &assistant {
            Some(a) => log::info!("réunion démarrée ; assistant : {}", a.name()),
            None => log::warn!("réunion démarrée sans assistant (aucune clé)"),
        }
        self.send(&PageMsg::Clear);
        let dirty = Arc::clone(&self.dirty);
        let main_thread = self.main_thread;
        let meeting = Meeting::start(
            &self.rt,
            sources,
            assistant,
            Arc::clone(&self.emit),
            Arc::clone(&self.connected),
            Arc::new(move || {
                dirty.store(true, Ordering::SeqCst);
                platform::post_wake(main_thread);
            }),
        );
        self.active = Some(Active { meeting, captures });
        self.dirty.store(true, Ordering::SeqCst);
    }

    fn stop(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        // Fermer les captures ferme l'audio : chaque source termine sa phrase.
        drop(active.captures);
        self.finishing.store(true, Ordering::SeqCst);
        self.dirty.store(true, Ordering::SeqCst);
        self.send(&PageMsg::Busy {
            text: "Compte rendu en cours…".into(),
        });
        let finishing = Arc::clone(&self.finishing);
        let dirty = Arc::clone(&self.dirty);
        let emit = Arc::clone(&self.emit);
        let main_thread = self.main_thread;
        let report = Arc::clone(&self.report);
        active.meeting.stop(
            self.save_target(),
            self.dir.join(FOLDER),
            platform::local_stamp(),
            move |p| {
                if let Ok(mut slot) = report.lock() {
                    *slot = p;
                }
                finishing.store(false, Ordering::SeqCst);
                dirty.store(true, Ordering::SeqCst);
                emit(PageMsg::Busy {
                    text: String::new(),
                });
                platform::post_wake(main_thread);
            },
        );
        platform::post_wake(self.main_thread);
    }
}
