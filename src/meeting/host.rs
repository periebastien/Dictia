//! Côté Windows du mode Réunion : fenêtre, captures audio et réunion en
//! cours, pilotés par la boucle principale de Dictia.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::mpsc::unbounded_channel;

use super::ai::{Assistant, Claude};
use super::capture::{Capture, Input};
use super::session::{Connected, Emit, Meeting, SourceSpec};
use super::window::MeetingWindow;
use super::{PageCmd, PageMsg, Who, FOLDER};
use crate::config::{self, Provider};
use crate::controller::SharedRef;
use crate::platform;
use crate::transcription::realtime::{self, RealtimeConfig};

/// Ce que la boucle principale doit faire pour la réunion.
pub enum Request {
    /// Enregistrer la clé Claude dans `config.toml`.
    SaveClaudeKey(String),
    OpenFolder(PathBuf),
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
        let mut requests = Vec::new();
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
        while let Ok(command) = self.cmd_rx.try_recv() {
            match command {
                PageCmd::Ready => self.send(&self.state(shared)),
                PageCmd::Start => {
                    if self.active.is_none() && !self.finishing.load(Ordering::SeqCst) {
                        self.start(shared);
                    }
                }
                PageCmd::Stop => self.stop(),
                PageCmd::Help => self.with_meeting(|m| m.help()),
                PageCmd::Ask { text } => self.with_meeting(|m| m.ask(text)),
                PageCmd::Quick { kind } => self.with_meeting(|m| m.quick(&kind)),
                PageCmd::OpenFolder => {
                    let folder = self.dir.join(FOLDER);
                    let _ = std::fs::create_dir_all(&folder);
                    requests.push(Request::OpenFolder(folder));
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
        active
            .meeting
            .stop(self.dir.join(FOLDER), platform::local_stamp(), move || {
                finishing.store(false, Ordering::SeqCst);
                dirty.store(true, Ordering::SeqCst);
                emit(PageMsg::Busy {
                    text: String::new(),
                });
                platform::post_wake(main_thread);
            });
        platform::post_wake(self.main_thread);
    }
}
