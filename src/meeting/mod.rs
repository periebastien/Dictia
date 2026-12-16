//! Mode Réunion : la conversation (mon micro + le son du PC) est transcrite
//! en direct dans une fenêtre, et une IA propose idées, questions et points
//! importants, ou une aide immédiate à la demande.
//!
//! Ce module contient la logique testable sous Linux : protocole de la page,
//! transcription, découpage de la parole, consignes et lecture des réponses
//! de l'IA. La capture audio et la fenêtre sont propres à Windows.

pub mod ai;
#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod host;
pub mod live;
pub mod remote;
pub mod session;
pub mod vault;
#[cfg(windows)]
pub mod window;

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Page de la fenêtre Réunion, embarquée dans l'exécutable.
pub const HTML: &str = include_str!("reunion.html");
/// Taille de la fenêtre à l'ouverture (px logiques).
pub const WIDTH: u32 = 1180;
pub const HEIGHT: u32 = 760;
/// Dossier des comptes rendus, dans `%APPDATA%\Dictia\`, quand le coffre
/// n'est pas sur ce PC.
pub const FOLDER: &str = "reunions";

/// Qui parle : mon micro, ou le son du PC (mes interlocuteurs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Who {
    Moi,
    Autres,
}

impl Who {
    pub fn label(self) -> &'static str {
        match self {
            Self::Moi => "Moi",
            Self::Autres => "Autres",
        }
    }
}

/// Heure actuelle en millisecondes depuis 1970.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Message envoyé à la page.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PageMsg {
    State {
        running: bool,
        /// Compte rendu en cours de rédaction après l'arrêt.
        finishing: bool,
        started_ms: u64,
        me: bool,
        them: bool,
        need_key: bool,
        accent: String,
    },
    Partial {
        who: Who,
        text: String,
    },
    Line {
        /// Numéro de la phrase, pour la corriger ensuite (voir `Edit`).
        id: usize,
        who: Who,
        text: String,
        at_ms: u64,
    },
    /// Phrase corrigée après coup (écho retiré) ; texte vide : supprimée.
    Edit {
        id: usize,
        text: String,
    },
    Card {
        id: String,
        kind: String,
        at_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        delta: Option<String>,
        busy: bool,
    },
    Busy {
        text: String,
    },
    Toast {
        text: String,
    },
    Error {
        text: String,
    },
    Clear,
    /// Clients et projets du coffre, et état des connexions.
    Catalog {
        data: serde_json::Value,
    },
    /// Pièces que l'IA lira pour le choix en cours.
    Preview {
        data: serde_json::Value,
    },
    /// Clients et projets de la réunion (en-tête de la fenêtre).
    Context {
        label: String,
    },
    /// Compte rendu à relire avant l'envoi au coffre (`dest` : où il ira).
    Review {
        text: String,
        dest: String,
    },
}

impl PageMsg {
    /// Script qui remet le message à la page (JSON échappé : pas d'injection).
    pub fn to_script(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_else(|_| "{}".into());
        format!("window.reunion&&window.reunion.receive({json})")
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self::Error { text: text.into() }
    }

    pub fn toast(text: impl Into<String>) -> Self {
        Self::Toast { text: text.into() }
    }
}

/// Ordre envoyé par la page.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum PageCmd {
    Ready,
    /// Démarre la réunion avec les clients et projets choisis (pièces
    /// décochées dans `skip`).
    Start {
        #[serde(default)]
        clients: Vec<String>,
        #[serde(default)]
        projets: Vec<String>,
        #[serde(default)]
        skip: Vec<String>,
    },
    /// Change le dossier de la réunion en cours.
    SetContext {
        #[serde(default)]
        clients: Vec<String>,
        #[serde(default)]
        projets: Vec<String>,
        #[serde(default)]
        skip: Vec<String>,
    },
    /// Ouverture du panneau « Préparer la réunion ».
    Prepare,
    /// Aperçu des pièces pour un choix.
    Preview {
        #[serde(default)]
        clients: Vec<String>,
        #[serde(default)]
        projets: Vec<String>,
    },
    /// Réglage du coffre ou de Google (voir `settings::REUNION_FIELDS`).
    SetReunion {
        field: String,
        value: String,
    },
    GoogleLogin,
    /// Ouvre une page d'aide connue (`github_token`, `google_console`…).
    Link {
        name: String,
    },
    Stop,
    Help,
    Ask {
        text: String,
    },
    /// Bouton rapide : `questions`, `rattraper`, `resume`, `actions`.
    Quick {
        kind: String,
    },
    OpenFolder,
    /// Compte rendu relu (et modifié) : à enregistrer.
    SaveReport {
        text: String,
    },
    /// Compte rendu à ne pas envoyer.
    DiscardReport,
    SetKey {
        key: String,
    },
}

impl PageCmd {
    pub fn parse(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }
}

/// Phrase de la conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub who: Who,
    pub text: String,
    pub at_ms: u64,
}

/// Conversation complète. Elle est découpée en tranches figées à chaque
/// appel de l'IA : les tranches déjà envoyées restent identiques d'un appel
/// à l'autre, ce qui permet au fournisseur de les garder en cache.
#[derive(Debug, Default)]
pub struct Transcript {
    pub start_ms: u64,
    pub lines: Vec<Line>,
    /// Indices de fin des tranches figées.
    cuts: Vec<usize>,
}

impl Transcript {
    pub fn new(start_ms: u64) -> Self {
        Self {
            start_ms,
            ..Self::default()
        }
    }

    /// Ajoute une phrase ; renvoie son numéro.
    pub fn push(&mut self, line: Line) -> usize {
        self.lines.push(line);
        self.lines.len() - 1
    }

    /// Phrases de `who` dites depuis `since_ms` : (numéro, texte).
    pub fn recent(&self, who: Who, since_ms: u64) -> Vec<(usize, String)> {
        self.lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.who == who && l.at_ms >= since_ms && !l.text.is_empty())
            .map(|(i, l)| (i, l.text.clone()))
            .collect()
    }

    /// Remplace le texte d'une phrase (vide : phrase retirée).
    pub fn set_text(&mut self, id: usize, text: String) {
        if let Some(l) = self.lines.get_mut(id) {
            l.text = text;
        }
    }

    /// `[mm:ss] Moi : texte` (temps écoulé depuis le début ; rien pour une
    /// phrase retirée).
    fn render_line(&self, line: &Line) -> String {
        if line.text.is_empty() {
            return String::new();
        }
        let s = line.at_ms.saturating_sub(self.start_ms) / 1000;
        let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
        let time = if h > 0 {
            format!("{h}:{m:02}:{s:02}")
        } else {
            format!("{m:02}:{s:02}")
        };
        format!("[{time}] {} : {}\n", line.who.label(), line.text)
    }

    /// Fige les phrases nouvelles en une tranche, puis renvoie toutes les
    /// tranches (vide si la réunion n'a encore rien donné).
    pub fn freeze(&mut self) -> Vec<String> {
        let last = self.cuts.last().copied().unwrap_or(0);
        if self.lines.len() > last {
            self.cuts.push(self.lines.len());
        }
        let mut start = 0;
        self.cuts
            .iter()
            .map(|&end| {
                let chunk: String = self.lines[start..end]
                    .iter()
                    .map(|l| self.render_line(l))
                    .collect();
                start = end;
                chunk
            })
            .collect()
    }

    /// Transcription complète, pour le compte rendu enregistré.
    pub fn markdown(&self) -> String {
        self.lines
            .iter()
            .filter(|l| !l.text.is_empty())
            .map(|l| format!("- {}", self.render_line(l)))
            .collect()
    }

    /// Nombre total de caractères transcrits.
    pub fn chars(&self) -> usize {
        self.lines.iter().map(|l| l.text.chars().count()).sum()
    }
}

/// Faux pour les transcriptions vides ou les « hallucinations » classiques
/// des modèles sur un bruit bref.
pub fn worth_keeping(text: &str) -> bool {
    let t = text.trim().trim_end_matches(['.', '!', '…']).to_lowercase();
    !t.is_empty()
        && !matches!(
            t.as_str(),
            "merci" | "merci beaucoup" | "sous-titrage st' 501" | "..." | "euh" | "hum"
        )
}

// ---------------------------------------------------------------------------
// Écho : sans casque, mon micro réentend le son du PC

/// Fenêtre où une phrase des autres peut revenir en écho dans mon micro.
pub const ECHO_WINDOW_MS: u64 = 20_000;

fn word_key(token: &str) -> String {
    token
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Retire de `line` (mon micro) les passages qui répètent `heard` (ce que
/// les autres viennent de dire, entendu par mon micro dans les
/// haut-parleurs) : suites d'au moins 3 mots identiques, ou toute la phrase
/// si elle est plus courte. Renvoie le texte restant, `None` s'il ne reste
/// presque rien.
pub fn strip_echo(line: &str, heard: &[String]) -> Option<String> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let keys: Vec<String> = tokens.iter().map(|t| word_key(t)).collect();
    let reference: Vec<String> = heard
        .iter()
        .flat_map(|h| h.split_whitespace().map(word_key))
        .filter(|k| !k.is_empty())
        .collect();
    let words = keys.iter().filter(|k| !k.is_empty()).count();
    if words == 0 || reference.is_empty() {
        return Some(line.to_owned());
    }
    let min_run = 3.min(words);
    let mut removed = vec![false; tokens.len()];
    let mut i = 0;
    while i < tokens.len() {
        if keys[i].is_empty() {
            i += 1;
            continue;
        }
        // Plus longue suite de mots (ponctuation ignorée) présente telle quelle
        // dans ce qui a été entendu.
        let mut best = 0;
        for start in 0..reference.len() {
            let (mut a, mut b, mut n) = (i, start, 0);
            while a < tokens.len() && b < reference.len() {
                if keys[a].is_empty() {
                    a += 1;
                    continue;
                }
                if keys[a] != reference[b] {
                    break;
                }
                a += 1;
                b += 1;
                n += 1;
            }
            if n > best {
                best = n;
            }
        }
        if best >= min_run {
            let mut n = 0;
            while i < tokens.len() && (n < best || keys[i].is_empty()) {
                if !keys[i].is_empty() {
                    n += 1;
                }
                removed[i] = true;
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    if !removed.iter().any(|&r| r) {
        return Some(line.to_owned());
    }
    let rest: Vec<&str> = tokens
        .iter()
        .zip(&removed)
        .filter(|(_, &r)| !r)
        .map(|(t, _)| *t)
        .collect();
    let left = rest.iter().filter(|t| !word_key(t).is_empty()).count();
    // Il ne reste qu'un fragment : toute la phrase était un écho.
    if left < 3 || left * 4 < words {
        return None;
    }
    let text = rest.join(" ");
    let text = text.trim_start_matches([',', '.', '?', '!', ';', ':', '…', ' ']);
    Some(text.to_owned())
}

// ---------------------------------------------------------------------------
// Découpage de la parole

/// Sortie du découpage : audio à envoyer, ou fin d'une phrase.
#[derive(Debug, Clone, PartialEq)]
pub enum GateOut {
    Audio(Vec<f32>),
    End,
}

/// Ne laisse passer que les passages de parole (avec 300 ms avant le début)
/// et marque la fin d'une phrase après un silence, ou après 15 s de parole
/// continue. Le silence n'est ni envoyé ni facturé.
pub struct Gate {
    threshold: f32,
    frame: usize,
    pending: Vec<f32>,
    preroll: VecDeque<f32>,
    preroll_max: usize,
    in_speech: bool,
    silence: usize,
    hang: usize,
    length: usize,
    max: usize,
}

impl Gate {
    /// `rate` : fréquence de l'audio reçu ; `threshold_db` : niveau au-dessus
    /// duquel un bloc de 20 ms compte comme parole.
    pub fn new(rate: u32, threshold_db: f32) -> Self {
        let rate = rate as usize;
        Self {
            threshold: 10f32.powf(threshold_db / 20.0),
            frame: rate / 50,
            pending: Vec::new(),
            preroll: VecDeque::new(),
            preroll_max: rate * 3 / 10,
            in_speech: false,
            silence: 0,
            hang: rate * 7 / 10,
            length: 0,
            max: rate * 15,
        }
    }

    pub fn push(&mut self, samples: &[f32], out: &mut Vec<GateOut>) {
        self.pending.extend_from_slice(samples);
        let mut used = 0;
        while self.pending.len() - used >= self.frame {
            let frame = self.pending[used..used + self.frame].to_vec();
            used += self.frame;
            self.frame_in(frame, out);
        }
        self.pending.drain(..used);
    }

    fn frame_in(&mut self, frame: Vec<f32>, out: &mut Vec<GateOut>) {
        let loud = crate::audio::vad::rms(&frame) >= self.threshold;
        if !self.in_speech {
            if loud {
                self.in_speech = true;
                self.silence = 0;
                let mut audio: Vec<f32> = self.preroll.drain(..).collect();
                self.length = audio.len() + frame.len();
                audio.extend(frame);
                out.push(GateOut::Audio(audio));
            } else {
                self.preroll.extend(frame);
                let extra = self.preroll.len().saturating_sub(self.preroll_max);
                self.preroll.drain(..extra);
            }
            return;
        }
        self.length += frame.len();
        self.silence = if loud { 0 } else { self.silence + frame.len() };
        out.push(GateOut::Audio(frame));
        if self.silence >= self.hang {
            self.in_speech = false;
            out.push(GateOut::End);
        } else if self.length >= self.max {
            // Parole continue : la phrase est coupée, la suite en commence une autre.
            self.length = 0;
            out.push(GateOut::End);
        }
    }

    /// Fin de l'audio : clôt la phrase en cours.
    pub fn finish(&mut self, out: &mut Vec<GateOut>) {
        if self.in_speech {
            self.in_speech = false;
            out.push(GateOut::End);
        }
    }
}

// ---------------------------------------------------------------------------
// Consignes de l'IA

pub const SYSTEM: &str = "Tu es l'assistant discret de l'utilisateur pendant une réunion \
(appel WhatsApp, Google Meet…), qui se déroule en français. Tu reçois la transcription \
automatique en direct : « Moi » est l'utilisateur, « Autres » regroupe ses interlocuteurs \
(le son de son PC). La transcription peut contenir des mots mal reconnus : interprète le sens. \
Tes réponses s'affichent en gros sur son écran pendant qu'il parle : il ne peut pas lire \
et discuter en même temps. Écris très court : quelques mots par ligne, style \
télégraphique, jamais de pavé. Sois concret et précis ; pas de politesse ni de \
préambule ; texte brut, sans Markdown (ni astérisques, ni #).";

pub const ANALYSIS: &str = "N'interviens que si c'est vraiment important : dans le doute, \
réponds RIEN. Au plus UNE carte, NOUVELLE (ni une carte déjà proposée, ni son idée : liste \
ci-dessous). Format strict, sur une ligne : « TYPE | titre | détail ». TYPE est l'un de : \
VALIDER (point à faire valider maintenant par mon interlocuteur : prix, date, choix…), \
IDEE (idée supplémentaire forte, qui donne à réfléchir), OUBLI (point oublié avant la fin, \
ou contradiction avec le dossier du coffre). Titre : 2 ou 3 mots, lisible d'un coup d'œil. \
Détail : une phrase courte, ou 2 à 3 puces de quelques mots séparées par « ; », ou rien. \
Si rien ne mérite d'interrompre, réponds exactement : RIEN";

pub const HELP: &str = "Aide-moi maintenant. Repère dans les dernières minutes la \
question, le problème ou le besoin en cours (surtout ceux de mes interlocuteurs) et \
donne-moi directement une solution concrète que je peux dire ou faire. Première ligne : le \
sujet en 3 à 6 mots. Puis au plus 5 lignes de quelques mots : étapes numérotées, chemins de \
menus exacts, chiffres, phrase prête à dire.";

pub const SUMMARY: &str = "La réunion est terminée. Rédige son compte rendu en Markdown, \
factuel et concis, avec ces sections : ## Résumé (5 lignes au plus), ## Décisions, \
## Actions (qui, quoi, quand), ## Questions en suspens. Écris « Aucune » pour une section \
vide.";

/// Sections ajoutées au compte rendu quand la réunion a un dossier (fiches
/// du coffre, tableaux) : de quoi mettre à jour les tableaux et le coffre.
pub const SUMMARY_WITH_FILES: &str = "Ajoute ensuite ces sections, en t'appuyant sur le \
dossier de la réunion :\n\
## Nouvelles demandes : pour chaque tableau Google Sheets concerné, un sous-titre « ### » \
avec le titre exact du tableau, puis un tableau Markdown qui reprend exactement ses colonnes, \
dans le même ordre. Une ligne par demande nouvelle, ou par changement d'une demande existante \
(cite alors son N° dans la colonne qui décrit le constat). Laisse vides le N° et les colonnes \
que la réunion ne permet pas de remplir ; statut : « À faire ». Les demandes qui ne relèvent \
d'aucun tableau vont sous « ### Hors tableau » (colonnes : Projet | Demande | Détail).\n\
## À noter dans le journal : pour chaque client, « ### » et son identifiant (slug), puis \
une entrée au format de son journal : « ## {date} · Réunion — sujet » suivie de 1 à 3 \
puces condensées (la décision plutôt que le verbatim).\n\
## Fiches projet à mettre à jour : pour chaque projet, ce qui change dans « État au », \
« Ce qui reste à faire » et « Décisions prises ».\n\
## Informations utiles : ce qui a été appris (contexte, contraintes, chiffres) sans être \
une demande.\n\
Écris « Aucune » pour une section vide. Ne recopie pas le dossier : seulement ce que la \
réunion apporte.";

/// Demande de compte rendu ; `date` au format AAAA-MM-JJ.
pub fn summary_request(with_files: bool, date: &str) -> String {
    if with_files {
        format!("{SUMMARY}\n{}", SUMMARY_WITH_FILES.replace("{date}", date))
    } else {
        SUMMARY.to_owned()
    }
}

/// Consigne fixe, suivie du dossier de la réunion s'il y en a un.
pub fn system_prompt(files: &str) -> String {
    if files.trim().is_empty() {
        SYSTEM.to_owned()
    } else {
        format!(
            "{SYSTEM}\n\nDossier de la réunion (fiches du coffre de l'utilisateur et tableaux \
             de suivi, en lecture seule). Sers-t'en pour relier ce qui se dit aux demandes, \
             décisions et échanges passés, et signale les écarts.\n{files}"
        )
    }
}

/// Clients et projets de la réunion.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Brief {
    pub clients: Vec<String>,
    pub projets: Vec<String>,
    /// Noms lisibles, pour l'en-tête de la fenêtre et du compte rendu.
    pub label: String,
}

/// Lignes des tableaux de « ## Nouvelles demandes », séparées par des
/// tabulations : un copier-coller les répartit dans les colonnes de Google
/// Sheets.
pub fn paste_blocks(summary: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    let mut title = String::new();
    let mut rows: Vec<String> = Vec::new();
    let flush = |title: &str, rows: &mut Vec<String>, out: &mut String| {
        // La première ligne est l'en-tête du tableau.
        if rows.len() > 1 {
            out.push_str(&format!(
                "### {}\n\n```text\n{}\n```\n\n",
                if title.is_empty() { "Tableau" } else { title },
                rows[1..].join("\n")
            ));
        }
        rows.clear();
    };
    for line in summary.lines() {
        let t = line.trim();
        if let Some(h) = t.strip_prefix("## ") {
            flush(&title, &mut rows, &mut out);
            inside = h.trim().to_lowercase().starts_with("nouvelles demandes");
            title.clear();
        } else if let Some(h) = t.strip_prefix("### ") {
            flush(&title, &mut rows, &mut out);
            title = h.trim().to_owned();
        } else if inside && t.starts_with('|') {
            let inner = t.strip_prefix('|').unwrap_or(t);
            let inner = inner.strip_suffix('|').unwrap_or(inner);
            let cells: Vec<&str> = inner.split('|').map(str::trim).collect();
            let separator = cells
                .iter()
                .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':')));
            if !separator {
                rows.push(cells.join("\t"));
            }
        }
    }
    flush(&title, &mut rows, &mut out);
    out
}

/// Bouton rapide : type de carte et demande ; `None` si inconnu.
pub fn quick_request(kind: &str) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        "questions" => (
            "questions",
            "Propose 3 questions de relance que je peux poser maintenant à mes \
             interlocuteurs, pour faire avancer la discussion. Une par ligne, numérotées, \
             quelques mots chacune, prêtes à dire.",
        ),
        "rattraper" => (
            "rattraper",
            "Je n'ai pas suivi la dernière minute environ (regarde les heures). Résume-la en \
             3 lignes de quelques mots : qui a dit quoi, et ce qu'on attend de moi.",
        ),
        "resume" => (
            "synthese",
            "Résume la réunion jusqu'ici en 5 lignes au plus, quelques mots chacune : \
             décisions prises, puis points en suspens.",
        ),
        "actions" => (
            "actions",
            "Liste les actions convenues jusqu'ici, une par ligne, en quelques mots : qui, \
             quoi, quand. Ajoute à la fin les actions probables mais non dites, marquées \
             « (à confirmer) ». S'il n'y en a aucune, dis-le en une ligne.",
        ),
        _ => return None,
    })
}

/// Consigne complète : tranches de la conversation, puis la demande.
#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    pub system: String,
    pub chunks: Vec<String>,
    pub request: String,
}

/// Demande d'analyse automatique, avec les cartes déjà montrées.
pub fn analysis_request(previous: &[(String, String)]) -> String {
    let mut out = String::from(ANALYSIS);
    if !previous.is_empty() {
        out.push_str("\n\nCartes déjà proposées :\n");
        for (kind, text) in previous.iter().rev().take(30).rev() {
            out.push_str(&format!("- {kind} | {text}\n"));
        }
    }
    out
}

/// Question libre de l'utilisateur.
pub fn ask_request(question: &str) -> String {
    format!(
        "Ma question (réponds en t'appuyant sur la réunion si c'est utile, en quelques mots, \
         au plus 5 lignes courtes) : {}",
        question.trim()
    )
}

/// Carte lue dans une ligne « TYPE | titre | détail » ; `None` pour `RIEN`
/// ou une ligne illisible. Texte rendu : le titre, puis le détail à la ligne.
pub fn parse_card(line: &str) -> Option<(&'static str, String)> {
    let line = line.trim().trim_start_matches(['-', '*', '•']).trim();
    let (kind, text) = line.split_once('|').or_else(|| line.split_once(':'))?;
    let kind = match kind
        .trim()
        .trim_matches('*')
        .to_uppercase()
        .replace(['É', 'È'], "E")
        .as_str()
    {
        "VALIDER" | "DECISION" | "DEMANDER" => "valider",
        "IDEE" => "idee",
        "OUBLI" => "oubli",
        _ => return None,
    };
    let (title, detail) = text.split_once('|').unwrap_or((text, ""));
    let (title, detail) = (title.trim(), detail.trim());
    if title.is_empty() {
        return None;
    }
    Some((
        kind,
        if detail.is_empty() {
            title.to_owned()
        } else {
            format!("{title}\n{detail}")
        },
    ))
}

/// Découpe le flux de l'IA en lignes complètes.
#[derive(Debug, Default)]
pub struct LineSplitter {
    buffer: String,
}

impl LineSplitter {
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        self.buffer.push_str(delta);
        let mut lines = Vec::new();
        while let Some(i) = self.buffer.find('\n') {
            lines.push(self.buffer[..i].to_owned());
            self.buffer.drain(..=i);
        }
        lines
    }

    pub fn finish(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.buffer);
        (!rest.trim().is_empty()).then_some(rest)
    }
}

/// Fichier Markdown d'une réunion terminée. `title` : « AAAA-MM-JJ HHhMM ».
pub fn report(title: &str, brief: &Brief, summary: &str, transcript: &Transcript) -> String {
    let list = |v: &[String]| format!("[{}]", v.join(", "));
    let date = title.get(..10).unwrap_or(title);
    let heading = if brief.label.is_empty() {
        format!("Réunion du {title}")
    } else {
        format!("Réunion du {title} : {}", brief.label)
    };
    let paste = paste_blocks(summary);
    let paste = if paste.is_empty() {
        String::new()
    } else {
        format!(
            "\n\n## À coller dans Google Sheets\n\nCopiez les lignes d'un bloc, puis collez-les \
             sous la dernière ligne du tableau : chaque valeur va dans sa colonne.\n\n{}",
            paste.trim_end()
        )
    };
    format!(
        "---\ntype: reunion\ndate: {date}\nclients: {}\nprojets: {}\n---\n\n# {heading}\n\n{}{paste}\n\n## Transcription\n\n{}",
        list(&brief.clients),
        list(&brief.projets),
        summary.trim(),
        transcript.markdown()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_echo_of_the_others() {
        let heard = vec![
            "Est-ce que tu as une oreillette, toi,".to_owned(),
            "il est au téléphone ? Non, non, non, non, Cyril, parce que quand tu vas être"
                .to_owned(),
        ];
        // Écho complet, sur deux phrases des autres.
        assert_eq!(
            strip_echo(
                "Est-ce que tu as une oreillette, toi, ? Tu parles à moi ou... Il est au \
                 téléphone. Non, non, non, non. Cyril, parce que quand tu vas être",
                &heard
            ),
            None
        );
        // Écho suivi de mes propres mots : seuls mes mots restent.
        assert_eq!(
            strip_echo(
                "Il est au téléphone. Alors attends, moi je vais enregistrer maintenant.",
                &heard
            ),
            Some("Alors attends, moi je vais enregistrer maintenant.".into())
        );
        // Courte phrase répétée telle quelle.
        assert_eq!(strip_echo("Oui, ça va.", &["Oui, ça va.".into()]), None);
        // Rien de commun (ou trop peu) : phrase gardée.
        assert_eq!(
            strip_echo("Comment ça va ? Ouais, ça va.", &["Oui, ça va.".into()]),
            Some("Comment ça va ? Ouais, ça va.".into())
        );
        assert_eq!(strip_echo("Bonjour", &[]), Some("Bonjour".into()));
    }

    #[test]
    fn page_messages_are_json_scripts() {
        let s = PageMsg::Line {
            id: 0,
            who: Who::Autres,
            text: "</script>\"x".into(),
            at_ms: 5,
        }
        .to_script();
        assert!(s.starts_with("window.reunion&&window.reunion.receive({\"type\":\"line\""));
        assert!(s.contains(r#""who":"autres""#));
        assert!(s.contains(r#"<\/script>\"x"#) || s.contains(r#"</script>\"x"#));
        let card = PageMsg::Card {
            id: "c1".into(),
            kind: "aide".into(),
            at_ms: 1,
            text: None,
            delta: Some("a".into()),
            busy: true,
        }
        .to_script();
        assert!(!card.contains("\"text\""), "{card}");
    }

    #[test]
    fn parses_page_commands() {
        assert_eq!(
            PageCmd::parse(r#"{"cmd":"start"}"#),
            Some(PageCmd::Start {
                clients: vec![],
                projets: vec![],
                skip: vec![]
            })
        );
        assert_eq!(
            PageCmd::parse(r#"{"cmd":"start","clients":["a"],"projets":["p"],"skip":["x"]}"#),
            Some(PageCmd::Start {
                clients: vec!["a".into()],
                projets: vec!["p".into()],
                skip: vec!["x".into()]
            })
        );
        assert_eq!(
            PageCmd::parse(r#"{"cmd":"set_reunion","field":"coffre","value":"a/b"}"#),
            Some(PageCmd::SetReunion {
                field: "coffre".into(),
                value: "a/b".into()
            })
        );
        assert_eq!(
            PageCmd::parse(r#"{"cmd":"ask","text":"prix ?"}"#),
            Some(PageCmd::Ask {
                text: "prix ?".into()
            })
        );
        assert_eq!(
            PageCmd::parse(r#"{"cmd":"set_key","key":"k"}"#),
            Some(PageCmd::SetKey { key: "k".into() })
        );
        assert_eq!(PageCmd::parse(r#"{"cmd":"x"}"#), None);
    }

    #[test]
    fn page_handles_every_message_and_command() {
        for needle in [
            "case 'state'",
            "case 'partial'",
            "case 'line'",
            "case 'card'",
            "case 'busy'",
            "case 'toast'",
            "case 'error'",
            "case 'clear'",
            "case 'edit'",
            "cmd:'help'",
            "cmd:'ask'",
            "cmd:'open_folder'",
            "cmd:'set_key'",
            "cmd:'ready'",
            "cmd:'quick'",
            "data-q=\"questions\"",
            "data-q=\"rattraper\"",
            "data-q=\"resume\"",
            "data-q=\"actions\"",
            "case 'catalog'",
            "case 'preview'",
            "case 'context'",
            "cmd:'prepare'",
            "cmd:'preview'",
            "'set_context' : 'start'",
            "cmd:'set_reunion'",
            "cmd:'google_login'",
            "cmd:'link'",
            "cmd:'stop'",
        ] {
            assert!(HTML.contains(needle), "{needle}");
        }
    }

    #[test]
    fn report_has_paste_blocks_and_header() {
        let summary = "## Résumé\nOK\n## Nouvelles demandes\n### Boutique : corrections\n\
                       | N° | Demande | Statut |\n|---|---|---|\n|  | Logo plus grand | À faire |\n\
                       ### Hors tableau\nAucune\n## À noter dans le journal\n| x | y |\n";
        let paste = paste_blocks(summary);
        assert_eq!(
            paste,
            "### Boutique : corrections\n\n```text\n\tLogo plus grand\tÀ faire\n```\n\n"
        );
        let brief = Brief {
            clients: vec!["boulangerie".into()],
            projets: vec!["boutique".into()],
            label: "Boulangerie Martin · Boutique".into(),
        };
        let r = report("2026-12-11 09h30", &brief, summary, &Transcript::new(0));
        assert!(r.starts_with("---\ntype: reunion\ndate: 2026-12-11\nclients: [boulangerie]"));
        assert!(r.contains("# Réunion du 2026-12-11 09h30 : Boulangerie Martin · Boutique"));
        assert!(r.contains("## À coller dans Google Sheets"));
        assert!(summary_request(true, "2026-12-11").contains("## 2026-12-11 · Réunion"));
        assert_eq!(summary_request(false, "x"), SUMMARY);
        assert_eq!(system_prompt(" "), SYSTEM);
        assert!(system_prompt("<piece>").ends_with("<piece>"));
    }

    #[test]
    fn transcript_chunks_stay_stable() {
        let mut t = Transcript::new(0);
        t.push(Line {
            who: Who::Moi,
            text: "Bonjour".into(),
            at_ms: 61_000,
        });
        let first = t.freeze();
        assert_eq!(first, vec!["[01:01] Moi : Bonjour\n".to_owned()]);
        assert_eq!(t.freeze(), first, "rien de neuf : mêmes tranches");
        t.push(Line {
            who: Who::Autres,
            text: "Salut".into(),
            at_ms: 3_725_000,
        });
        let second = t.freeze();
        assert_eq!(second[0], first[0]);
        assert_eq!(second[1], "[1:02:05] Autres : Salut\n");
        assert_eq!(t.chars(), 12);
        assert!(t.markdown().starts_with("- [01:01] Moi : Bonjour"));
    }

    #[test]
    fn drops_empty_and_hallucinated_lines() {
        assert!(!worth_keeping("  "));
        assert!(!worth_keeping("Merci."));
        assert!(worth_keeping("Merci pour le devis."));
    }

    #[test]
    fn gate_sends_only_speech() {
        let rate = 1000;
        let mut gate = Gate::new(rate, -40.0);
        let mut out = Vec::new();
        gate.push(&vec![0.0; 1000], &mut out);
        assert!(out.is_empty(), "le silence n'est pas envoyé");
        gate.push(&vec![0.5; 200], &mut out);
        let GateOut::Audio(first) = &out[0] else {
            panic!("{out:?}")
        };
        assert_eq!(first.len(), 300 + 20, "300 ms gardées avant la parole");
        out.clear();
        gate.push(&vec![0.0; 1000], &mut out);
        assert_eq!(out.last(), Some(&GateOut::End));
        let sent: usize = out
            .iter()
            .map(|o| match o {
                GateOut::Audio(a) => a.len(),
                GateOut::End => 0,
            })
            .sum();
        assert_eq!(sent, 700, "0,7 s de silence puis fin de phrase");
        out.clear();
        gate.finish(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn gate_cuts_long_speech() {
        let mut gate = Gate::new(1000, -40.0);
        let mut out = Vec::new();
        gate.push(&vec![0.5; 16_000], &mut out);
        assert_eq!(out.iter().filter(|o| **o == GateOut::End).count(), 1);
        out.clear();
        gate.finish(&mut out);
        assert_eq!(out, vec![GateOut::End]);
    }

    #[test]
    fn quick_buttons_have_requests() {
        for kind in ["questions", "rattraper", "resume", "actions"] {
            let (card, request) = quick_request(kind).unwrap();
            assert!(HTML.contains(&format!("{card}:'")), "{card}");
            assert!(!request.is_empty());
        }
        assert_eq!(quick_request("resume").unwrap().0, "synthese");
        assert!(quick_request("x").is_none());
        assert_eq!(
            PageCmd::parse(r#"{"cmd":"quick","kind":"actions"}"#),
            Some(PageCmd::Quick {
                kind: "actions".into()
            })
        );
    }

    #[test]
    fn parses_cards() {
        assert_eq!(
            parse_card("VALIDER | Prix 2027 | Découverte : 70 ou 80 € ?"),
            Some(("valider", "Prix 2027\nDécouverte : 70 ou 80 € ?".into()))
        );
        assert_eq!(
            parse_card("- **IDÉE** | Proposer un devis"),
            Some(("idee", "Proposer un devis".into()))
        );
        assert_eq!(
            parse_card("OUBLI | Acompte | "),
            Some(("oubli", "Acompte".into()))
        );
        assert_eq!(parse_card("RIEN"), None);
        assert_eq!(parse_card("POINT | x"), None);
        assert_eq!(parse_card("IDEE |  "), None);
    }

    #[test]
    fn splits_streamed_lines() {
        let mut s = LineSplitter::default();
        assert!(s.push("POINT | a").is_empty());
        assert_eq!(s.push("b\nIDEE | c\nDE"), vec!["POINT | ab", "IDEE | c"]);
        assert_eq!(s.finish(), Some("DE".into()));
        assert_eq!(s.finish(), None);
    }

    #[test]
    fn analysis_request_lists_previous_cards() {
        assert_eq!(analysis_request(&[]), ANALYSIS);
        let r = analysis_request(&[("idee".into(), "Lenteur".into())]);
        assert!(r.ends_with("Cartes déjà proposées :\n- idee | Lenteur\n"));
    }
}
