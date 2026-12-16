//! Déroulement d'une réunion : sources transcrites, conversation, analyse
//! automatique, Aide-moi, questions, et compte rendu à l'arrêt.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::ai::{Assistant, Effort};
use super::live::{self, LiveEvent};
use super::remote;
use super::{
    analysis_request, ask_request, now_ms, parse_card, report, summary_request, system_prompt,
    worth_keeping, Brief, Line, LineSplitter, PageMsg, Prompt, Transcript, Who, HELP,
};
use crate::transcription::realtime::RealtimeConfig;

pub type Emit = Arc<dyn Fn(PageMsg) + Send + Sync>;

/// Source à transcrire.
pub struct SourceSpec {
    pub who: Who,
    pub config: RealtimeConfig,
    pub audio: mpsc::UnboundedReceiver<Vec<f32>>,
    pub threshold_db: f32,
}

/// Quand lancer l'analyse automatique : l'IA intervient rarement (choix de
/// Bastien, 15/12), au plus une carte toutes les 5 minutes.
const FIRST_AFTER_CHARS: usize = 1_200;
const MIN_NEW_CHARS: usize = 400;
const PERIOD: Duration = Duration::from_secs(90);
const CARD_GAP: Duration = Duration::from_secs(300);

struct Inner {
    emit: Emit,
    transcript: Mutex<Transcript>,
    /// Cartes déjà montrées (type, texte).
    cards: Mutex<Vec<(String, String)>>,
    assistant: Option<Arc<Assistant>>,
    analyzing: AtomicBool,
    next_id: AtomicU64,
    stopped: AtomicBool,
    started_ms: u64,
    /// Une question d'un interlocuteur attend une analyse.
    question_at: Mutex<Option<Instant>>,
    /// Dernière carte proposée par l'analyse automatique.
    last_card: Mutex<Option<Instant>>,
    /// Dossier de la réunion (fiches et tableaux), dans la partie fixe de la
    /// consigne.
    context: Context,
    brief: Mutex<Brief>,
    rt: Handle,
}

/// Dossier de la réunion, partagé avec la lecture des tableaux en arrière-plan.
pub type Context = Arc<Mutex<String>>;

/// Réunion en cours.
pub struct Meeting {
    inner: Arc<Inner>,
    sources: Vec<JoinHandle<()>>,
    analysis: JoinHandle<()>,
}

/// État des sources, pour la page.
pub type Connected = Arc<Mutex<[bool; 2]>>;

impl Meeting {
    pub fn start(
        rt: &Handle,
        sources: Vec<SourceSpec>,
        assistant: Option<Arc<Assistant>>,
        emit: Emit,
        connected: Connected,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let started_ms = now_ms();
        let inner = Arc::new(Inner {
            emit,
            transcript: Mutex::new(Transcript::new(started_ms)),
            cards: Mutex::default(),
            assistant,
            analyzing: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            stopped: AtomicBool::new(false),
            started_ms,
            question_at: Mutex::new(None),
            last_card: Mutex::new(None),
            context: Arc::default(),
            brief: Mutex::default(),
            rt: rt.clone(),
        });
        let sources = sources
            .into_iter()
            .map(|spec| {
                let inner = Arc::clone(&inner);
                let connected = Arc::clone(&connected);
                let on_change = Arc::clone(&on_change);
                let who = spec.who;
                rt.spawn(live::run_source(
                    spec.config,
                    spec.audio,
                    spec.threshold_db,
                    move |event| match event {
                        LiveEvent::Partial(text) => (inner.emit)(PageMsg::Partial { who, text }),
                        LiveEvent::Final(text) => inner.add_line(who, text),
                        LiveEvent::Connected(on) => {
                            if let Ok(mut c) = connected.lock() {
                                c[who as usize] = on;
                            }
                            on_change();
                        }
                        LiveEvent::Problem(text) => (inner.emit)(PageMsg::error(text)),
                    },
                ))
            })
            .collect();
        let analysis = {
            let inner = Arc::clone(&inner);
            rt.spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(2));
                let mut last = Instant::now();
                let mut analyzed_chars = 0usize;
                while !inner.stopped.load(Ordering::SeqCst) {
                    tick.tick().await;
                    let chars = inner.transcript.lock().map_or(0, |t| t.chars());
                    let new = chars.saturating_sub(analyzed_chars);
                    let quiet = inner
                        .last_card
                        .lock()
                        .ok()
                        .and_then(|c| *c)
                        .is_none_or(|at| at.elapsed() >= CARD_GAP);
                    let due = quiet
                        && if analyzed_chars == 0 {
                            chars >= FIRST_AFTER_CHARS
                        } else {
                            new >= MIN_NEW_CHARS && last.elapsed() >= PERIOD
                        };
                    if due && !inner.analyzing.load(Ordering::SeqCst) {
                        if let Ok(mut q) = inner.question_at.lock() {
                            *q = None;
                        }
                        last = Instant::now();
                        analyzed_chars = chars;
                        inner.analyze().await;
                    }
                }
            })
        };
        Self {
            inner,
            sources,
            analysis,
        }
    }

    pub fn started_ms(&self) -> u64 {
        self.inner.started_ms
    }

    /// Dossier de la réunion, modifiable à tout moment (le prochain appel de
    /// l'IA le prend en compte).
    pub fn context(&self) -> Context {
        Arc::clone(&self.inner.context)
    }

    pub fn set_brief(&self, brief: Brief) {
        if let Ok(mut b) = self.inner.brief.lock() {
            *b = brief;
        }
    }

    /// Bouton Aide-moi.
    pub fn help(&self) {
        let inner = Arc::clone(&self.inner);
        self.inner.rt.spawn(async move {
            inner.answer("aide", HELP.to_owned(), Effort::Fast).await;
        });
    }

    /// Bouton rapide (questions, rattraper, résumé, actions).
    pub fn quick(&self, kind: &str) {
        let Some((card, request)) = super::quick_request(kind) else {
            return;
        };
        let inner = Arc::clone(&self.inner);
        self.inner.rt.spawn(async move {
            inner.answer(card, request.to_owned(), Effort::Fast).await;
        });
    }

    /// Question tapée dans « Demander ».
    pub fn ask(&self, question: String) {
        let inner = Arc::clone(&self.inner);
        self.inner.rt.spawn(async move {
            inner
                .answer("reponse", ask_request(&question), Effort::Fast)
                .await;
        });
    }

    /// Arrête la réunion. Les sources se terminent quand leur audio se ferme
    /// (captures fermées par l'appelant) ; le compte rendu est rédigé puis
    /// enregistré dans `folder`, sous `title` (date et heure). `done` est
    /// appelé à la fin avec le compte rendu à valider (brouillon gardé dans
    /// `drafts`). Voir [`Save`] pour l'endroit.
    pub fn stop(
        self,
        save: Save,
        drafts: PathBuf,
        title: String,
        done: impl FnOnce(Option<Pending>) + Send + 'static,
    ) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        self.analysis.abort();
        let inner = Arc::clone(&self.inner);
        let sources = self.sources;
        self.inner.rt.spawn(async move {
            for source in sources {
                let _ = tokio::time::timeout(Duration::from_secs(5), source).await;
            }
            let pending = inner.finish(save, drafts, title).await;
            done(pending);
        });
    }
}

impl Inner {
    fn add_line(&self, who: Who, text: String) {
        let mut text = text.trim().to_owned();
        if !worth_keeping(&text) {
            return;
        }
        let at_ms = now_ms();
        let since = at_ms.saturating_sub(super::ECHO_WINDOW_MS);
        let Ok(mut t) = self.transcript.lock() else {
            return;
        };
        let mut edits = Vec::new();
        match who {
            // Mon micro a pu réentendre ce que les autres viennent de dire.
            Who::Moi => {
                let heard: Vec<String> = t
                    .recent(Who::Autres, since)
                    .into_iter()
                    .map(|(_, x)| x)
                    .collect();
                match super::strip_echo(&text, &heard) {
                    Some(clean) => text = clean,
                    None => {
                        log::debug!("réunion : écho retiré : {text}");
                        return;
                    }
                }
            }
            // La phrase des autres arrive après son écho : on corrige mes
            // phrases récentes.
            Who::Autres => {
                let heard = vec![text.clone()];
                for (id, mine) in t.recent(Who::Moi, since) {
                    let clean = super::strip_echo(&mine, &heard).unwrap_or_default();
                    if clean != mine {
                        t.set_text(id, clean.clone());
                        edits.push(PageMsg::Edit { id, text: clean });
                    }
                }
            }
        }
        if who == Who::Autres && text.ends_with('?') {
            if let Ok(mut q) = self.question_at.lock() {
                *q = Some(Instant::now());
            }
        }
        let id = t.push(Line {
            who,
            text: text.clone(),
            at_ms,
        });
        drop(t);
        for edit in edits {
            (self.emit)(edit);
        }
        (self.emit)(PageMsg::Line {
            id,
            who,
            text,
            at_ms,
        });
    }

    fn id(&self) -> String {
        format!("c{}", self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    fn prompt(&self, request: String) -> Prompt {
        let chunks = self
            .transcript
            .lock()
            .map(|mut t| t.freeze())
            .unwrap_or_default();
        let files = self.context.lock().map(|c| c.clone()).unwrap_or_default();
        Prompt {
            system: system_prompt(&files),
            chunks,
            request,
        }
    }

    fn busy(&self, text: &str) {
        (self.emit)(PageMsg::Busy { text: text.into() });
    }

    fn no_assistant(&self) -> bool {
        if self.assistant.is_none() {
            (self.emit)(PageMsg::error(
                "Assistant indisponible : ajoutez une clé API Claude (ou une clé pour l'IA de \
                 transformation dans les Réglages).",
            ));
            return true;
        }
        false
    }

    /// Analyse automatique : nouvelles cartes, affichées ligne par ligne.
    async fn analyze(&self) {
        let Some(assistant) = self.assistant.clone() else {
            return;
        };
        self.analyzing.store(true, Ordering::SeqCst);
        self.busy("Analyse…");
        let previous = self.cards.lock().map(|c| c.clone()).unwrap_or_default();
        let prompt = self.prompt(analysis_request(&previous));
        let start = Instant::now();
        let mut splitter = LineSplitter::default();
        let mut count = 0;
        let mut show = |line: &str| {
            if let Some((kind, text)) = parse_card(line) {
                if count < 1 {
                    count += 1;
                    if let Ok(mut l) = self.last_card.lock() {
                        *l = Some(Instant::now());
                    }
                    if let Ok(mut c) = self.cards.lock() {
                        c.push((kind.to_owned(), text.clone()));
                    }
                    (self.emit)(PageMsg::Card {
                        id: self.id(),
                        kind: kind.to_owned(),
                        at_ms: now_ms(),
                        text: Some(text),
                        delta: None,
                        busy: false,
                    });
                }
            }
        };
        let result = assistant
            .run(&prompt, Effort::Fast, |delta| {
                for line in splitter.push(delta) {
                    show(&line);
                }
            })
            .await;
        if let Some(rest) = splitter.finish() {
            show(&rest);
        }
        match result {
            Ok(_) => log::info!(
                "réunion : analyse en {} ms ({} carte(s))",
                start.elapsed().as_millis(),
                count
            ),
            Err(e) => {
                log::warn!("réunion : analyse : {e:#}");
                (self.emit)(PageMsg::error(format!("Analyse impossible : {e:#}")));
            }
        }
        self.busy("");
        self.analyzing.store(false, Ordering::SeqCst);
    }

    /// Réponse affichée au fil de l'eau dans une carte (`aide`, `reponse`).
    async fn answer(&self, kind: &str, request: String, effort: Effort) -> Option<String> {
        if self.no_assistant() {
            return None;
        }
        let assistant = self.assistant.clone()?;
        let id = self.id();
        let at_ms = now_ms();
        let card = |text: Option<String>, delta: Option<String>, busy: bool| PageMsg::Card {
            id: id.clone(),
            kind: kind.to_owned(),
            at_ms,
            text,
            delta,
            busy,
        };
        (self.emit)(card(Some(String::new()), None, true));
        let prompt = self.prompt(request);
        let start = Instant::now();
        let result = assistant
            .run(&prompt, effort, |delta| {
                (self.emit)(card(None, Some(delta.to_owned()), true));
            })
            .await;
        match result {
            Ok(text) => {
                log::info!(
                    "réunion : réponse « {kind} » en {} ms",
                    start.elapsed().as_millis()
                );
                (self.emit)(card(Some(text.clone()), None, false));
                Some(text)
            }
            Err(e) => {
                log::warn!("réunion : {kind} : {e:#}");
                (self.emit)(card(
                    Some(format!("Réponse impossible : {e:#}")),
                    None,
                    false,
                ));
                None
            }
        }
    }

    /// Compte rendu et transcription enregistrés en Markdown.
    async fn finish(&self, save: Save, drafts: PathBuf, title: String) -> Option<Pending> {
        let empty = self.transcript.lock().map_or(true, |t| t.lines.is_empty());
        if empty {
            (self.emit)(PageMsg::toast("Réunion terminée : rien n'a été transcrit."));
            return None;
        }
        let with_files = self.context.lock().is_ok_and(|c| !c.trim().is_empty());
        let date = title.get(..10).unwrap_or(&title).to_owned();
        let summary = if self.assistant.is_some() {
            self.answer(
                "resume",
                summary_request(with_files, &date),
                Effort::Careful,
            )
            .await
            .unwrap_or_else(|| "(Compte rendu indisponible.)".into())
        } else {
            "(Compte rendu indisponible : pas d'IA configurée.)".into()
        };
        let text = self
            .transcript
            .lock()
            .map(|t| {
                let brief = self.brief.lock().map(|b| b.clone()).unwrap_or_default();
                report(&title, &brief, &summary, &t)
            })
            .unwrap_or_default();
        let slugs = self
            .brief
            .lock()
            .map(|b| {
                let mut v: Vec<String> = b.projets.clone();
                v.extend(b.clients.iter().cloned());
                v.truncate(3);
                v.join("+")
            })
            .unwrap_or_default();
        let base = if slugs.is_empty() {
            title.clone()
        } else {
            format!("{title} {slugs}")
        };
        let name: String = base
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '+' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        // Brouillon gardé sur ce PC tant que le compte rendu n'est pas validé.
        let draft = drafts.join(format!("{name}.md"));
        if let Err(e) =
            std::fs::create_dir_all(&drafts).and_then(|()| std::fs::write(&draft, &text))
        {
            log::warn!("brouillon de réunion : {e}");
        }
        let (head, tail) = split_report(&text);
        (self.emit)(PageMsg::Review {
            text: head.to_owned(),
            dest: save.describe(),
        });
        Some(Pending {
            name,
            tail: tail.to_owned(),
            save,
            draft,
        })
    }
}

/// Partie modifiable du compte rendu (avant la transcription) et le reste.
pub fn split_report(text: &str) -> (&str, &str) {
    match text.find("\n\n## Transcription\n") {
        Some(i) => (&text[..i], &text[i..]),
        None => (text, ""),
    }
}

/// Compte rendu rédigé, en attente de validation.
pub struct Pending {
    name: String,
    /// Transcription, ajoutée après la partie validée.
    tail: String,
    save: Save,
    draft: PathBuf,
}

impl Pending {
    /// Enregistre le compte rendu validé (`head` : partie relue et modifiée).
    pub async fn save(self, head: String, emit: Emit) {
        let text = format!("{}{}", head.trim_end(), self.tail);
        let name = self.name;
        let done = match self.save {
            Save::Local { folder, links } => {
                let path = folder.join(format!("{name}.md"));
                let saved =
                    std::fs::create_dir_all(&folder).and_then(|()| std::fs::write(&path, &text));
                match saved {
                    Ok(()) => {
                        log::info!("réunion enregistrée : {}", path.display());
                        let linked = links
                            .iter()
                            .filter(|fiche| match link_fiche(fiche, &name) {
                                Ok(()) => true,
                                Err(e) => {
                                    log::warn!(
                                        "réunion dans le journal {} : {e}",
                                        fiche.0.display()
                                    );
                                    false
                                }
                            })
                            .count();
                        emit(PageMsg::toast(format!(
                            "Compte rendu enregistré : {}{}",
                            path.display(),
                            linked_text(linked)
                        )));
                        path != self.draft
                    }
                    Err(e) => {
                        emit(PageMsg::error(format!(
                            "Enregistrement impossible ({}) : {e}",
                            path.display()
                        )));
                        false
                    }
                }
            }
            Save::GitHub {
                repo,
                token,
                folder,
                links,
                ..
            } => {
                let result = match remote::http() {
                    Ok(client) => {
                        remote::save_meeting(&client, &repo, &token, &folder, &name, &text, &links)
                            .await
                    }
                    Err(e) => Err(e),
                };
                match result {
                    Ok(linked) => {
                        log::info!("réunion déposée dans le coffre GitHub : {folder}/{name}.md");
                        emit(PageMsg::toast(format!(
                            "Compte rendu ajouté au coffre : {folder}/{name}.md{}",
                            linked_text(linked)
                        )));
                        true
                    }
                    Err(e) => {
                        log::warn!("coffre GitHub : {e:#}");
                        let _ = std::fs::write(&self.draft, &text);
                        emit(PageMsg::error(format!(
                            "Coffre GitHub non mis à jour ({e:#}). Compte rendu gardé sur ce PC : {}",
                            self.draft.display()
                        )));
                        false
                    }
                }
            }
        };
        if done {
            let _ = std::fs::remove_file(&self.draft);
        }
    }

    /// Compte rendu non envoyé : le brouillon reste sur ce PC.
    pub fn discard(self, emit: &Emit) {
        emit(PageMsg::toast(format!(
            "Compte rendu non envoyé. Brouillon gardé sur ce PC : {}",
            self.draft.display()
        )));
    }
}

/// Note le compte rendu `note` en haut du journal d'un projet.
fn link_fiche(journal: &(PathBuf, String), note: &str) -> std::io::Result<()> {
    let (path, slug) = journal;
    let text = std::fs::read_to_string(path).ok();
    let date = note.get(..10).unwrap_or(note);
    match super::vault::add_journal_entry(text.as_deref(), note, date, slug) {
        Some(new) => std::fs::write(path, new),
        None => Ok(()),
    }
}

fn linked_text(linked: usize) -> String {
    match linked {
        0 => String::new(),
        1 => " (noté dans le journal du projet)".into(),
        n => format!(" (noté dans le journal de {n} projets)"),
    }
}

impl Save {
    /// Destination, en clair pour la page.
    pub fn describe(&self) -> String {
        match self {
            Self::Local { folder, links } => {
                format!("Dossier : {}{}", folder.display(), links_text(links.len()))
            }
            Self::GitHub {
                repo,
                folder,
                links,
                ..
            } => format!(
                "Coffre GitHub ({repo}) : {folder}{}",
                links_text(links.len())
            ),
        }
    }
}

fn links_text(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => ", et noté en haut du journal du projet".into(),
        n => format!(", et noté en haut du journal de {n} projets"),
    }
}

/// Où enregistrer le compte rendu.
pub enum Save {
    /// Dossier de ce PC ; compte rendu noté dans les journaux de projet
    /// `links` (chemin du journal, slug du projet).
    Local {
        folder: PathBuf,
        links: Vec<(PathBuf, String)>,
    },
    /// Coffre GitHub : `folder` et `links` relatifs au dépôt. En cas
    /// d'échec, le compte rendu reste dans le brouillon.
    GitHub {
        repo: String,
        token: String,
        folder: String,
        links: Vec<(String, String)>,
    },
}

#[cfg(test)]
mod tests {
    use super::split_report;

    #[test]
    fn splits_before_transcript() {
        let (head, tail) = split_report("# R\n\nRésumé\n\n## Transcription\n\nMoi : bonjour");
        assert_eq!(head, "# R\n\nRésumé");
        assert_eq!(tail, "\n\n## Transcription\n\nMoi : bonjour");
        assert_eq!(split_report("sans"), ("sans", ""));
    }
}
