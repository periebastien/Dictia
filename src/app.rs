//! Assemblage de l'application Windows.
//!
//! - Thread principal : boucle de messages Win32 (raccourcis, icône,
//!   indicateur, fenêtre) et application des réglages modifiés.
//! - Runtime tokio : [`Controller`] qui enchaîne capture → transcription →
//!   frappe.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use simplelog::{
    CombinedLogger, ConfigBuilder, LevelFilter, SharedLogger, SimpleLogger, WriteLogger,
};
use tokio::sync::{mpsc, Mutex};
use tray_icon::menu::MenuEvent;
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

use crate::audio;
use crate::config::{self, Config, CONFIG_FILE};
use crate::controller::{Controller, Event, Shared, SharedRef, Status};
use crate::history::{self, Entry, Problem, HISTORY_FILE, MAX_ENTRIES};
use crate::hotkey::{self, Action, Registration};
use crate::inject;
use crate::meeting::host::{MeetingHost, Request as MeetingRequest};
use crate::metrics::{self, METRICS_FILE};
use crate::overlay::{self, Animation};
use crate::platform::{self, HostWindow, OverlayWindow, UiRequest};
use crate::settings::{self, Change, VocabEdit};
use crate::stats::{self, ModelStats};
use crate::transcription::standard::StandardBackend;
use crate::transcription::Backend;
use crate::transform;
use crate::transform::Transformer;
use crate::tray::{
    Tray, TrayState, MENU_MEETING, MENU_MODE_PREFIX, MENU_OPEN_CONFIG, MENU_OPEN_UI, MENU_QUIT,
};
use crate::ui::window::UiWindow;
use crate::ui::{self, Command, Message, SettingsView, Tab};
use crate::vocab::{self, Vocab, VOCAB_FILE};

const LOG_FILE: &str = "dictia.log";
const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

pub fn run() -> Result<()> {
    platform::enable_dpi_awareness();
    let dir = config::config_dir()?;
    fs::create_dir_all(&dir).with_context(|| format!("création de {}", dir.display()))?;
    init_logging(&dir);
    log::info!("Dictia {} démarre", env!("CARGO_PKG_VERSION"));

    let Some(_instance) = platform::acquire_single_instance() else {
        // Déjà lancé : on affiche plutôt la fenêtre de l'instance existante.
        if !platform::signal_running_instance() {
            platform::show_warning(
                "Dictia est déjà lancé : son icône se trouve dans la zone de notification.",
            );
        }
        return Ok(());
    };
    let _host = HostWindow::new()?;

    let config = Config::load_or_create(&dir)?;
    let vocab_file = vocab::load_file_or_create(&dir)?;
    let vocab = Vocab::from_file(&vocab_file)?;
    log::info!(
        "configuration : {:?} ; fournisseur {} ; prompt de {} caractères, {} remplacement(s)",
        config.api,
        config.provider().name(),
        vocab.prompt().chars().count(),
        vocab.rule_count()
    );
    let (backend, api_key) = make_backend(&config)?;
    let needs_key = backend.is_none();

    let status = Arc::new(Status::new(platform::current_thread_id()));
    let shared: SharedRef = Arc::new(RwLock::new(Shared {
        config: config.clone(),
        vocab_file,
        vocab: Arc::new(vocab),
        api_key,
        backend,
        transformer: make_transformer(&config),
    }));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("dictia-worker")
        .enable_all()
        .build()
        .context("démarrage du runtime")?;
    let (actions_tx, actions_rx) = mpsc::unbounded_channel();
    let (events_tx, events_rx) = std_mpsc::channel();
    let (commands_tx, commands_rx) = std_mpsc::channel();

    let tray = Tray::new(&hotkey::describe(&config.hotkey))?;
    let meeting_requested = Arc::new(AtomicBool::new(false));
    {
        let meeting_flag = Arc::clone(&meeting_requested);
        let dir = dir.clone();
        let main_thread = status.main_thread;
        let menu_commands = commands_tx.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if let Some(mode) = event.id.0.strip_prefix(MENU_MODE_PREFIX) {
                // Appliqué par la boucle principale, comme depuis la fenêtre.
                let _ = menu_commands.send(Command::Change {
                    change: Change::TransformMode {
                        value: mode.to_owned(),
                    },
                });
                platform::post_wake(main_thread);
            } else if event.id == MENU_MEETING {
                meeting_flag.store(true, Ordering::SeqCst);
                platform::post_wake(main_thread);
            } else if event.id == MENU_QUIT {
                platform::post_quit(main_thread);
            } else if event.id == MENU_OPEN_UI {
                platform::request_ui(UiRequest::Show);
                platform::post_wake(main_thread);
            } else if event.id == MENU_OPEN_CONFIG {
                open_folder(&dir);
            }
        }));
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                platform::request_ui(UiRequest::Show);
                platform::post_wake(main_thread);
            }
        }));
    }

    let page_actions = actions_tx.clone();
    let mut hotkeys = Registration::new(&[], move |action| {
        let _ = actions_tx.send(action);
    })?;
    let mut startup_tab = needs_key.then_some(Tab::Reglages);
    let all = hotkey::bindings(
        &config.hotkey,
        &config.transform.shortcut,
        &config.transform.direct_bindings(),
    )
    .and_then(|b| hotkeys.replace(&b));
    // Un raccourci « mode direct » déjà pris par un autre programme ne doit
    // pas empêcher la dictée : on réessaie sans eux.
    let registered = all.or_else(|e| {
        let without = hotkey::bindings(&config.hotkey, &config.transform.shortcut, &[])
            .and_then(|b| hotkeys.replace(&b));
        if without.is_ok() {
            log::warn!("raccourcis « mode direct » non activés : {e:#}");
        }
        without
    });
    match registered {
        Ok(()) => log::info!("prêt : {} pour dicter", hotkey::describe(&config.hotkey)),
        Err(e) => {
            log::error!("{e:#}");
            platform::show_error(&format!(
                "{e:#}\n\nChoisissez un autre raccourci dans l'onglet Raccourcis de Dictia."
            ));
            startup_tab = Some(Tab::Raccourcis);
        }
    }

    let app_events = events_tx.clone();
    let controller = Controller {
        shared: Arc::clone(&shared),
        status: Arc::clone(&status),
        events: events_tx,
        inject_lock: Arc::new(Mutex::new(())),
        metrics_path: dir.join(METRICS_FILE),
        history_path: dir.join(HISTORY_FILE),
        kept_mic: Arc::default(),
    };
    controller.sync_microphone();
    let mic_control = controller.clone();
    runtime.spawn(controller.run(actions_rx));

    let dir_for_meeting = dir.clone();
    let status_thread = status.main_thread;
    let mut app = MainLoop {
        indicator: Indicator::new(config.indicator.enabled),
        history: history::load(&dir.join(HISTORY_FILE)),
        dir,
        shared,
        status,
        tray,
        hotkeys,
        ui: None,
        commands_tx,
        commands_rx,
        events_rx,
        shown_status: None,
        pending_tab: None,
        mic_control,
        microphones: Vec::new(),
        problem: None,
        actions: page_actions,
        runtime: runtime.handle().clone(),
        events_tx: app_events,
        transform_models: HashMap::new(),
        compact: false,
        meeting: MeetingHost::new(dir_for_meeting, status_thread, runtime.handle().clone()),
        meeting_requested,
    };
    app.sync_tray_modes();
    platform::watch_foreground();
    if let Some(tab) = startup_tab {
        app.open_ui(Some(tab));
    }
    platform::run_message_loop(|| app.tick());

    log::info!("arrêt de Dictia");
    drop(app);
    runtime.shutdown_timeout(Duration::from_millis(500));
    Ok(())
}

type BackendAndKey = (Option<Arc<dyn Backend>>, Option<String>);

/// Moteur du fournisseur actif, et sa clé. Aucun moteur si la clé manque
/// (sauf serveur local, pour qui elle est facultative).
fn make_backend(config: &Config) -> Result<BackendAndKey> {
    let provider = config.provider();
    let endpoint = config.endpoint(provider, config::process_env);
    if provider.requires_key() && endpoint.api_key.is_none() {
        return Ok((None, None));
    }
    let backend: Arc<dyn Backend> = Arc::new(StandardBackend::new(
        &endpoint,
        config.api.language_code(),
        config.api.timeout_secs,
    )?);
    Ok((Some(backend), endpoint.api_key))
}

/// IA de transformation, si sa clé est connue.
fn make_transformer(config: &Config) -> Option<Arc<Transformer>> {
    match Transformer::from_config(config, config::process_env) {
        Ok(t) => t.map(Arc::new),
        Err(e) => {
            log::warn!("IA de transformation indisponible : {e:#}");
            None
        }
    }
}

/// État du thread principal.
struct MainLoop {
    dir: PathBuf,
    shared: SharedRef,
    status: Arc<Status>,
    tray: Tray,
    indicator: Indicator,
    hotkeys: Registration,
    ui: Option<UiWindow>,
    commands_tx: std_mpsc::Sender<Command>,
    commands_rx: std_mpsc::Receiver<Command>,
    events_rx: std_mpsc::Receiver<Event>,
    history: Vec<Entry>,
    shown_status: Option<(TrayState, bool)>,
    /// Onglet à afficher quand la page sera prête.
    pending_tab: Option<Tab>,
    /// Ouvre ou ferme le micro gardé ouvert quand les réglages changent.
    mic_control: Controller,
    /// Micros branchés (relus à chaque ouverture de la fenêtre).
    microphones: Vec<String>,
    /// Dernier problème, montré en haut de l'historique.
    problem: Option<Problem>,
    /// Ordres de dictée venus de la barre réduite.
    actions: mpsc::UnboundedSender<Action>,
    runtime: tokio::runtime::Handle,
    events_tx: std_mpsc::Sender<Event>,
    /// Modèles de l'IA de transformation lus chez chaque fournisseur.
    transform_models: HashMap<&'static str, Vec<String>>,
    /// Fenêtre réduite en barre.
    compact: bool,
    /// Mode Réunion (fenêtre, captures, réunion en cours).
    meeting: MeetingHost,
    /// « Mode Réunion… » choisi dans le menu de l'icône.
    meeting_requested: Arc<AtomicBool>,
}

impl MainLoop {
    /// Appelé après chaque message Win32.
    fn tick(&mut self) {
        let state = self.status.get();
        self.tray.set_state(state);
        self.indicator
            .update(Animation::for_state(state), self.status.mic_rms());
        if let Some(problem) = self.status.take_problem() {
            self.problem = Some(problem.clone());
            self.send(&Message::Problem {
                problem: Some(problem),
            });
        }
        let shown = (state, self.status.is_transforming());
        if self.shown_status != Some(shown) {
            self.shown_status = Some(shown);
            self.send(&Message::Status {
                status: ui::status_name(shown.0, shown.1),
            });
        }

        match platform::take_ui_request() {
            Some(UiRequest::Show) => self.open_ui(None),
            Some(UiRequest::Close) => {
                self.ui = None;
                self.compact = false;
            }
            None => {}
        }

        while let Ok(event) = self.events_rx.try_recv() {
            match event {
                Event::History(entry) => {
                    self.history.insert(0, entry.clone());
                    self.history.truncate(MAX_ENTRIES);
                    self.send(&Message::HistoryAdd { entry });
                    if self.ui.is_some() {
                        self.send(&Message::Stats {
                            stats: self.stats(),
                        });
                    }
                }
                Event::NeedApiKey => {
                    self.open_ui(Some(Tab::Reglages));
                    self.send(&Message::error("Ajoutez votre clé API pour dicter"));
                }
                Event::TransformModels { provider, models } => match models {
                    Ok(models) => {
                        self.transform_models.insert(provider, models);
                        self.send(&Message::Settings {
                            settings: self.settings_view(),
                        });
                    }
                    Err(e) => self.send(&Message::error(format!(
                        "Liste des modèles indisponible : {e}"
                    ))),
                },
            }
        }

        while let Ok(command) = self.commands_rx.try_recv() {
            self.handle(command);
        }

        if self.meeting_requested.swap(false, Ordering::SeqCst) {
            self.meeting.open();
        }
        for request in self.meeting.tick(&self.shared) {
            match request {
                MeetingRequest::SaveClaudeKey(key) => {
                    let result = self
                        .apply_change(&Change::ClaudeKey { value: key })
                        .map_err(|e| format!("{e:#}"));
                    self.meeting.key_saved(&self.shared, result);
                }
                MeetingRequest::SaveReunion { field, value } => {
                    let result = self
                        .apply_change(&Change::Reunion {
                            field: field.clone(),
                            value,
                        })
                        .map_err(|e| format!("{e:#}"));
                    self.meeting.reunion_saved(&self.shared, &field, result);
                }
                MeetingRequest::OpenFolder(folder) => open_folder(&folder),
            }
        }
    }

    fn send(&self, message: &Message) {
        if let Some(ui) = &self.ui {
            ui.send(message);
        }
    }

    fn open_ui(&mut self, tab: Option<Tab>) {
        if let Some(ui) = &self.ui {
            ui.show();
            if let Some(tab) = tab {
                ui.send(&Message::Tab { tab });
            }
            return;
        }
        self.pending_tab = tab;
        match UiWindow::open(
            self.dir.join("webview"),
            self.commands_tx.clone(),
            self.status.main_thread,
        ) {
            Ok(ui) => self.ui = Some(ui),
            Err(e) => {
                log::error!("{e:#}");
                platform::show_error(&format!("{e:#}"));
            }
        }
    }

    fn settings_view(&self) -> SettingsView {
        let shared = self.shared.read().expect("réglages");
        let mut view = SettingsView::new(
            &shared.config,
            config::process_env,
            platform::run_at_startup(),
            &self.microphones,
        );
        if let Some(models) = self.transform_models.get(view.transform.provider) {
            view.transform.set_models(models);
        }
        view
    }

    /// Statistiques de latence à partir de `latences.csv`.
    fn stats(&self) -> Vec<ModelStats> {
        fs::read_to_string(self.dir.join(METRICS_FILE))
            .map(|csv| stats::compute(&csv))
            .unwrap_or_default()
    }

    fn vocab_view(&self) -> VocabEdit {
        settings::vocab_view(&self.shared.read().expect("réglages").vocab_file)
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Ready => {
                self.microphones = audio::capture::input_devices();
                let message = Message::Snapshot {
                    status: ui::status_name(self.status.get(), self.status.is_transforming()),
                    settings: self.settings_view(),
                    vocab: self.vocab_view(),
                    history: self.history.clone(),
                    stats: self.stats(),
                    tab: self.pending_tab.take(),
                    problem: self.problem.clone(),
                };
                self.send(&message);
            }
            Command::Drag => {
                if let Some(ui) = &self.ui {
                    ui.begin_drag();
                }
            }
            Command::Minimize => {
                if let Some(ui) = &self.ui {
                    ui.minimize();
                }
            }
            Command::Close => {
                self.ui = None;
                self.compact = false;
            }
            Command::Change { change } => match self.apply_change(&change) {
                Ok(()) => {
                    self.send(&Message::Settings {
                        settings: self.settings_view(),
                    });
                    self.send(&Message::toast("Enregistré"));
                }
                Err(e) => {
                    log::warn!("réglage refusé : {e:#}");
                    self.send(&Message::Settings {
                        settings: self.settings_view(),
                    });
                    self.send(&Message::error(format!("{e:#}")));
                }
            },
            Command::Vocab { vocab } => {
                if let Err(e) = self.apply_vocab(&vocab) {
                    log::warn!("vocabulaire refusé : {e:#}");
                    self.send(&Message::error(format!("{e:#}")));
                    self.send(&Message::Vocab {
                        vocab: self.vocab_view(),
                    });
                }
            }
            Command::Startup { value } => {
                match platform::set_run_at_startup(value) {
                    Ok(()) => self.send(&Message::toast(if value {
                        "Dictia démarrera avec Windows"
                    } else {
                        "Démarrage automatique désactivé"
                    })),
                    Err(e) => self.send(&Message::error(format!("{e:#}"))),
                }
                self.send(&Message::Settings {
                    settings: self.settings_view(),
                });
            }
            Command::Copy { text } => match platform::set_clipboard_text(&text) {
                Ok(()) => self.send(&Message::toast("Copié dans le presse-papier")),
                Err(e) => self.send(&Message::error(format!("Copie impossible : {e}"))),
            },
            Command::Reinsert { text } => {
                // La fenêtre se retire : Windows rend la main à l'application
                // précédente, où le texte est tapé.
                if let Some(ui) = &self.ui {
                    ui.hide();
                }
                let trailing = self
                    .shared
                    .read()
                    .map(|s| s.config.inject.trailing_space)
                    .unwrap_or(true);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    let text = inject::prepare_text(&text, trailing);
                    if let Err(e) = inject::type_into(platform::foreground_window(), &text) {
                        log::error!("réinsertion : {e:#}");
                        platform::beep_error();
                    }
                });
            }
            Command::Capture { active } => self.hotkeys.suspend(active),
            Command::OpenFolder => open_folder(&self.dir),
            Command::DismissProblem => self.problem = None,
            Command::OpenMeeting => self.meeting.open(),
            Command::Compact { on } => {
                if let Some(ui) = &self.ui {
                    ui.set_compact(on, None);
                    self.compact = on;
                    self.send(&Message::Compact { on });
                }
            }
            // Ignoré hors de la barre : la fenêtre normale garde sa taille.
            Command::CompactMenu { open, height } if self.compact => {
                if let Some(ui) = &self.ui {
                    ui.set_compact(true, open.then_some(height));
                }
            }
            Command::CompactMenu { .. } => {}
            Command::Dictate => {
                let _ = self.actions.send(Action::Toggle);
            }
            Command::CancelDictation => {
                let _ = self.actions.send(Action::Cancel);
            }
            Command::FetchModels => {
                let transformer = self.shared.read().expect("réglages").transformer.clone();
                let Some(transformer) = transformer else {
                    self.send(&Message::error(
                        "Ajoutez d'abord la clé API de ce fournisseur",
                    ));
                    return;
                };
                let events = self.events_tx.clone();
                let status = Arc::clone(&self.status);
                self.runtime.spawn(async move {
                    let models = transformer
                        .list_models()
                        .await
                        .map_err(|e| format!("{e:#}"));
                    let _ = events.send(Event::TransformModels {
                        provider: transformer.provider.id(),
                        models,
                    });
                    status.notify();
                });
            }
            Command::ResetStats => {
                match metrics::archive_csv(&self.dir.join(METRICS_FILE)) {
                    Ok(()) => self.send(&Message::toast("Statistiques réinitialisées")),
                    Err(e) => self.send(&Message::error(format!(
                        "Réinitialisation impossible : {e}"
                    ))),
                }
                self.send(&Message::Stats {
                    stats: self.stats(),
                });
            }
        }
    }

    /// Sous-menu « Mode » et infobulle de l'icône d'après le mode actif.
    fn sync_tray_modes(&mut self) {
        let shared = self.shared.read().expect("réglages");
        let t = &shared.config.transform;
        let label = transform::Mode::active(t).label();
        let entries = transform::menu_entries(t);
        drop(shared);
        self.tray.set_modes(&entries, &label);
    }

    /// Écrit le réglage dans `config.toml` puis l'applique immédiatement.
    fn apply_change(&mut self, change: &Change) -> Result<()> {
        let path = self.dir.join(CONFIG_FILE);
        let old_text = fs::read_to_string(&path).unwrap_or_default();
        let current = self.shared.read().expect("réglages").config.clone();
        let new_text = settings::apply_config_change(&old_text, &current, change)?;
        let config = Config::parse(&new_text)?;
        fs::write(&path, &new_text).with_context(|| format!("écriture de {}", path.display()))?;

        if matches!(
            change,
            Change::Shortcut { .. }
                | Change::PushToTalk { .. }
                | Change::TransformShortcut { .. }
                | Change::DirectShortcut { .. }
                | Change::DirectMode { .. }
        ) {
            if let Err(e) = hotkey::bindings(
                &config.hotkey,
                &config.transform.shortcut,
                &config.transform.direct_bindings(),
            )
            .and_then(|b| self.hotkeys.replace(&b))
            {
                let _ = fs::write(&path, &old_text);
                return Err(e);
            }
            self.tray.set_shortcuts(&hotkey::describe(&config.hotkey));
        }
        if let Change::Indicator { value } = change {
            self.indicator.set_enabled(*value);
        }
        let mic_changed = matches!(
            change,
            Change::KeepMicOpen { .. } | Change::Microphone { .. }
        );
        let mut shared = self.shared.write().expect("réglages");
        if matches!(
            change,
            Change::Provider { .. }
                | Change::ProviderKey { .. }
                | Change::ProviderModel { .. }
                | Change::ProviderUrl { .. }
                | Change::Language { .. }
        ) {
            let (backend, api_key) = make_backend(&config)?;
            shared.backend = backend;
            shared.api_key = api_key;
        }
        if matches!(
            change,
            Change::ProviderKey { .. }
                | Change::ProviderUrl { .. }
                | Change::TransformProvider { .. }
                | Change::TransformModel { .. }
        ) {
            shared.transformer = make_transformer(&config);
        }
        shared.config = config;
        drop(shared);
        if mic_changed {
            self.mic_control.sync_microphone();
        }
        if matches!(
            change,
            Change::TransformMode { .. }
                | Change::TransformLanguages { .. }
                | Change::TransformPrompts { .. }
        ) {
            self.sync_tray_modes();
        }
        Ok(())
    }

    /// Écrit le vocabulaire dans `vocab.toml` puis l'applique immédiatement.
    fn apply_vocab(&mut self, edit: &VocabEdit) -> Result<()> {
        let path = self.dir.join(VOCAB_FILE);
        let old_text = fs::read_to_string(&path).unwrap_or_default();
        let current = self.shared.read().expect("réglages").vocab_file.clone();
        let new_text = settings::apply_vocab_edit(&old_text, &current, edit)?;
        let file: vocab::VocabFile = toml::from_str(&new_text)?;
        let vocab = Vocab::from_file(&file)?;
        fs::write(&path, &new_text).with_context(|| format!("écriture de {}", path.display()))?;
        let mut shared = self.shared.write().expect("réglages");
        shared.vocab_file = file;
        shared.vocab = Arc::new(vocab);
        Ok(())
    }
}

/// Animation affichée à côté du curseur (thread principal uniquement).
struct Indicator {
    enabled: bool,
    window: Option<OverlayWindow>,
    /// Dernière tentative de création de la fenêtre.
    created: Option<Instant>,
    scale: f32,
    shown: Option<Animation>,
    since: Instant,
    level: f32,
}

impl Indicator {
    fn new(enabled: bool) -> Self {
        let mut indicator = Self {
            enabled: false,
            window: None,
            created: None,
            scale: platform::system_scale(),
            shown: None,
            since: Instant::now(),
            level: 0.0,
        };
        indicator.set_enabled(enabled);
        indicator
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.window = None;
            self.shown = None;
            return;
        }
        self.ensure_window();
    }

    /// Crée la fenêtre si besoin ; après un échec, nouvel essai au plus une
    /// fois par seconde.
    fn ensure_window(&mut self) {
        if !self.enabled
            || self.window.is_some()
            || self
                .created
                .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.created = Some(Instant::now());
        let (w, h) = overlay::size(self.scale);
        self.window = OverlayWindow::new(w, h)
            .map_err(|e| log::warn!("indicateur indisponible : {e}"))
            .ok();
    }

    fn update(&mut self, animation: Option<Animation>, mic_rms: f32) {
        if animation.is_some() {
            self.ensure_window();
        }
        let Some(window) = &mut self.window else {
            return;
        };
        let Some(animation) = animation else {
            if self.shown.take().is_some() {
                window.set_animating(false, overlay::FRAME_MS);
                window.hide();
            }
            return;
        };
        if self.shown != Some(animation) {
            self.shown = Some(animation);
            self.since = Instant::now();
            self.level = 0.0;
            window.set_animating(true, overlay::FRAME_MS);
        }
        // Montée immédiate, descente douce : les barres restent lisibles.
        let target = overlay::level_from_rms(mic_rms);
        self.level = if target > self.level {
            target
        } else {
            self.level * 0.85 + target * 0.15
        };
        let image = overlay::render(
            animation,
            self.since.elapsed().as_secs_f32(),
            self.level,
            self.scale,
        );
        let anchor = platform::text_cursor_or_pointer();
        let offset = |v: i32| (v as f32 * self.scale).round() as i32;
        let offset = (offset(overlay::OFFSET.0), offset(overlay::OFFSET.1));
        let (x, y) = match platform::work_area_at(anchor.0, anchor.1) {
            Some(area) => overlay::place(anchor, window.size(), offset, area),
            None => (anchor.0 + offset.0, anchor.1 + offset.1),
        };
        if !window.show(x, y, &image) {
            // Fenêtre devenue inutilisable (veille, changement d'écran…) :
            // recréée à la prochaine image.
            self.window = None;
            self.shown = None;
        }
    }
}

fn open_folder(dir: &Path) {
    if let Err(e) = std::process::Command::new("explorer").arg(dir).spawn() {
        log::warn!("ouverture de {} impossible : {e}", dir.display());
    }
}

/// Journal dans `%APPDATA%\Dictia\dictia.log` (plus la console en debug).
/// `DICTIA_LOG=debug` active les détails.
fn init_logging(dir: &Path) {
    let level = match std::env::var("DICTIA_LOG").as_deref() {
        Ok("debug") => LevelFilter::Debug,
        Ok("trace") => LevelFilter::Trace,
        _ => LevelFilter::Info,
    };
    let config = ConfigBuilder::new().add_filter_allow_str("dictia").build();

    let path = dir.join(LOG_FILE);
    if fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX_BYTES) {
        let _ = fs::rename(&path, dir.join(format!("{LOG_FILE}.old")));
    }
    let mut loggers: Vec<Box<dyn SharedLogger>> = Vec::new();
    if let Ok(file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        loggers.push(WriteLogger::new(level, config.clone(), file));
    }
    if cfg!(debug_assertions) {
        loggers.push(SimpleLogger::new(level, config));
    }
    let _ = CombinedLogger::init(loggers);

    // En release, panic = "abort" : on consigne la cause avant de quitter.
    std::panic::set_hook(Box::new(|info| {
        log::error!("panique : {info}");
    }));
}
