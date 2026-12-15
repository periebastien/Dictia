//! Coffre Obsidian (fiches Markdown) : liste des clients et des projets, et
//! dossier de lecture donné à l'IA au début d'une réunion.
//!
//! Le coffre est lu en lecture seule, depuis une copie locale : un dossier
//! choisi par l'utilisateur, ou une copie téléchargée depuis GitHub (voir
//! [`extract_archive`]). Les dossiers exclus (`commercial/`, `compta/` par
//! défaut) ne sont jamais lus.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Serialize;

/// Limites de taille (caractères) des pièces données à l'IA.
const MAX_FILE: usize = 30_000;
const MAX_JOURNAL: usize = 15_000;
const MAX_DOC: usize = 10_000;
const MAX_LINKED: usize = 6_000;
const MAX_MESSAGE: usize = 2_500;
const MESSAGES: usize = 10;
const MAX_LINKS: usize = 8;

/// Valeur d'un champ d'en-tête.
#[derive(Debug, Clone, PartialEq)]
pub enum Field {
    Text(String),
    List(Vec<String>),
}

impl Field {
    /// Valeurs du champ : liste, ou texte découpé aux virgules.
    pub fn values(&self) -> Vec<String> {
        let raw: Vec<String> = match self {
            Self::Text(t) => {
                let t = t.trim();
                let t = t
                    .strip_prefix('[')
                    .and_then(|t| t.strip_suffix(']'))
                    .filter(|_| !t.starts_with("[["))
                    .unwrap_or(t);
                t.split(',').map(str::to_owned).collect()
            }
            Self::List(l) => l.clone(),
        };
        raw.iter()
            .map(|v| clean(v))
            .filter(|v| !v.is_empty())
            .collect()
    }

    pub fn text(&self) -> String {
        match self {
            Self::Text(t) => clean(t),
            Self::List(l) => l.iter().map(|v| clean(v)).collect::<Vec<_>>().join(", "),
        }
    }
}

/// Retire guillemets et syntaxe de lien Obsidian : `"[[slug|Nom]]"` → `slug`.
fn clean(v: &str) -> String {
    let v = v.trim().trim_matches(['"', '\'']).trim();
    let v = v
        .strip_prefix("[[")
        .and_then(|v| v.strip_suffix("]]"))
        .map_or(v, |inner| inner.split('|').next().unwrap_or(inner));
    v.trim().to_owned()
}

/// En-tête YAML simple (`clé: valeur`, listes `- élément`) et corps.
pub fn frontmatter(text: &str) -> (BTreeMap<String, Field>, &str) {
    let mut fields = BTreeMap::new();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (fields, text);
    };
    let (head, body) = match rest.find("\n---") {
        Some(i) => {
            let after = &rest[i + 4..];
            let body = after.find('\n').map_or("", |j| &after[j + 1..]);
            (&rest[..i], body)
        }
        None => return (fields, text),
    };
    let mut current: Option<String> = None;
    for line in head.lines() {
        let line = line.trim_end_matches('\r');
        let trimmed = line.trim_start();
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(key) = &current {
                let entry = fields
                    .entry(key.clone())
                    .or_insert_with(|| Field::List(Vec::new()));
                match entry {
                    Field::List(l) => l.push(item.trim().to_owned()),
                    Field::Text(t) if t.trim().is_empty() => {
                        *entry = Field::List(vec![item.trim().to_owned()]);
                    }
                    Field::Text(_) => {}
                }
            }
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_owned();
            current = Some(key.clone());
            fields.insert(key, Field::Text(value.trim().to_owned()));
        }
    }
    (fields, body)
}

fn get(fields: &BTreeMap<String, Field>, key: &str) -> String {
    fields.get(key).map(Field::text).unwrap_or_default()
}

/// Fiche client.
#[derive(Debug, Clone, Serialize)]
pub struct Client {
    pub slug: String,
    pub nom: String,
    pub statut: String,
    #[serde(skip)]
    pub societe: String,
    /// Noms des contacts (tableau « Contacts » de la fiche), pour la recherche.
    pub contacts: Vec<String>,
    #[serde(skip)]
    pub dir: PathBuf,
}

/// Fiche projet.
#[derive(Debug, Clone, Serialize)]
pub struct Project {
    pub slug: String,
    pub nom: String,
    pub statut: String,
    pub clients: Vec<String>,
    /// Dossier sous `projets/` : `clients`, `idees`, `internes`,
    /// `maintenance`…
    pub dossier: String,
    #[serde(skip)]
    pub tableaux: Vec<String>,
    #[serde(skip)]
    pub path: PathBuf,
}

/// Coffre chargé : clients, projets et index des fiches pour les liens.
#[derive(Debug, Default)]
pub struct Vault {
    pub root: PathBuf,
    pub clients: Vec<Client>,
    pub projects: Vec<Project>,
    /// Nom de fichier (sans `.md`, en minuscules) → chemin.
    notes: HashMap<String, PathBuf>,
}

/// Tableau des contacts : première colonne des lignes sous « ## Contacts ».
fn contacts(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            inside = t
                .trim_start_matches('#')
                .trim()
                .to_lowercase()
                .starts_with("contact");
            continue;
        }
        if !inside || !t.starts_with('|') {
            continue;
        }
        let first = t.trim_matches('|').split('|').next().unwrap_or("").trim();
        let first = first.trim_matches('*').trim();
        if first.is_empty()
            || first.chars().all(|c| matches!(c, '-' | ':' | ' '))
            || first.eq_ignore_ascii_case("nom")
        {
            continue;
        }
        out.push(first.to_owned());
    }
    out
}

/// Vrai si `rel` (chemin relatif au coffre) est dans un dossier exclu ou caché.
pub fn is_excluded(rel: &Path, excluded: &[String]) -> bool {
    rel.components().any(|c| match c {
        Component::Normal(name) => {
            let name = name.to_string_lossy();
            name.starts_with('.')
                || excluded
                    .iter()
                    .any(|e| name.eq_ignore_ascii_case(e.trim_matches('/')))
        }
        _ => true,
    })
}

fn markdown_files(root: &Path, excluded: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap_or(&path);
            if is_excluded(rel, excluded) {
                continue;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(path),
                Ok(t) if t.is_file() && path.extension().is_some_and(|e| e == "md") => {
                    out.push(path);
                }
                _ => {}
            }
        }
    }
    out.sort();
    out
}

/// Sous-dossier des comptes rendus de réunion, dans le dossier du client
/// (ou à la racine du coffre si aucun client n'est choisi).
pub const MEETINGS: &str = "reunions";

/// Ajoute le compte rendu `[[note]]` au journal d'un projet
/// (`<slug>.journal.md`), en haut, sous le titre daté `## date` (créé s'il
/// n'est pas déjà le premier), et met `derniere_maj` à jour. Sans journal
/// (`text` vide), le fichier est créé. Rien n'est fait si le lien y est déjà.
pub fn add_journal_entry(text: Option<&str>, note: &str, date: &str, slug: &str) -> Option<String> {
    let link = format!("[[{note}]]");
    let item = format!("- Réunion : compte rendu {link}");
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
        return Some(format!(
            "---\ntype: journal\nprojet: {slug}\nderniere_maj: {date}\n---\n\n# Journal : \
             [[{slug}]]\n\n> Historique du projet. Les nouvelles entrées s'ajoutent EN HAUT.\n\n\
             ## {date}\n{item}\n"
        ));
    };
    if text.contains(&link) {
        return None;
    }
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    // Date de mise à jour dans l'en-tête.
    let mut out = String::with_capacity(text.len() + item.len() + 32);
    let mut in_front = false;
    let mut front_done = false;
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let t = line.trim_end();
        if i == 0 && t == "---" {
            in_front = true;
        } else if in_front && !front_done && t == "---" {
            front_done = true;
        } else if in_front && !front_done && t.starts_with("derniere_maj:") {
            out.push_str(&format!("derniere_maj: {date}{nl}"));
            continue;
        }
        out.push_str(line);
    }
    // Première entrée datée (titre « ## »), hors en-tête.
    let body_start = if front_done {
        let mut n = 0;
        let mut seen = 0;
        for line in out.split_inclusive('\n') {
            n += line.len();
            if line.trim_end() == "---" {
                seen += 1;
                if seen == 2 {
                    break;
                }
            }
        }
        n
    } else {
        0
    };
    let mut pos = body_start;
    let mut heading: Option<(usize, String)> = None;
    for line in out[body_start..].split_inclusive('\n') {
        if line.starts_with("## ") {
            heading = Some((pos, line.trim_end().to_owned()));
            break;
        }
        pos += line.len();
    }
    Some(match heading {
        Some((at, h)) if h.trim_start_matches("## ").starts_with(date) => {
            let end = at + out[at..].find('\n').map_or(out.len() - at, |i| i + 1);
            let mut s = out[..end].to_owned();
            if !s.ends_with('\n') {
                s.push_str(nl);
            }
            s.push_str(&item);
            s.push_str(nl);
            s.push_str(&out[end..]);
            s
        }
        Some((at, _)) => format!("{}## {date}{nl}{item}{nl}{nl}{}", &out[..at], &out[at..]),
        None => format!("{}{nl}{nl}## {date}{nl}{item}{nl}", out.trim_end()),
    })
}

/// Journal d'un projet : `<slug>.journal.md` à côté de sa fiche.
pub fn journal_path(fiche: &Path) -> PathBuf {
    let stem = fiche
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    fiche.with_file_name(format!("{stem}.journal.md"))
}

/// Tâches d'un projet : `<slug>.taches.md` à côté de sa fiche.
pub fn tasks_path(fiche: &Path) -> PathBuf {
    let stem = fiche
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    fiche.with_file_name(format!("{stem}.taches.md"))
}

impl Vault {
    /// Lit les en-têtes des fiches clients et projets.
    pub fn load(root: &Path, excluded: &[String]) -> Result<Self> {
        if !root.is_dir() {
            bail!("dossier du coffre introuvable : {}", root.display());
        }
        let mut vault = Self {
            root: root.to_path_buf(),
            ..Self::default()
        };
        for path in markdown_files(root, excluded) {
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            let top = rel
                .components()
                .next()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .unwrap_or_default();
            let is_client = top == "clients" && stem == "client";
            let is_project = top == "projets" && !stem.starts_with('_');
            if is_client || is_project {
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let (fields, body) = frontmatter(&text);
                if is_client {
                    let dir = path.parent().unwrap_or(root).to_path_buf();
                    let slug = Some(get(&fields, "slug"))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| {
                            dir.file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        });
                    vault.clients.push(Client {
                        nom: Some(get(&fields, "nom"))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| slug.clone()),
                        slug,
                        statut: get(&fields, "statut"),
                        societe: get(&fields, "societe"),
                        contacts: contacts(body),
                        dir,
                    });
                } else if get(&fields, "type") == "projet" {
                    let slug = Some(get(&fields, "slug"))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| stem.clone());
                    vault.projects.push(Project {
                        nom: Some(get(&fields, "nom"))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| slug.clone()),
                        slug,
                        statut: get(&fields, "statut"),
                        clients: fields.get("client").map(Field::values).unwrap_or_default(),
                        dossier: rel
                            .components()
                            .nth(1)
                            .filter(|_| rel.components().count() > 2)
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        tableaux: fields
                            .get("tableaux")
                            .map(Field::values)
                            .unwrap_or_default(),
                        path: path.clone(),
                    });
                }
            }
            vault.notes.entry(stem).or_insert(path);
        }
        // Copies en double (« fiche (1).md » d'une synchro) : on garde le
        // fichier qui porte le nom du projet.
        let stem_is_slug = |p: &Project| {
            p.path
                .file_stem()
                .is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(&p.slug))
        };
        let mut kept: Vec<Project> = Vec::new();
        for project in std::mem::take(&mut vault.projects) {
            match kept.iter_mut().find(|k| k.slug == project.slug) {
                Some(k) => {
                    if !stem_is_slug(k) && stem_is_slug(&project) {
                        *k = project;
                    }
                }
                None => kept.push(project),
            }
        }
        vault.projects = kept;
        vault.clients.sort_by_key(|c| c.nom.to_lowercase());
        vault.projects.sort_by_key(|p| p.nom.to_lowercase());
        Ok(vault)
    }

    /// Dossier où ranger le compte rendu : `clients/<client>/reunions`, ou
    /// `reunions` à la racine du coffre sans client connu.
    pub fn meeting_folder(&self, client: Option<&str>) -> PathBuf {
        match client.and_then(|s| self.client(s)) {
            Some(c) => c.dir.join(MEETINGS),
            None => self.root.join(MEETINGS),
        }
    }

    /// Journaux des projets choisis (créés au besoin), avec le slug du
    /// projet : le compte rendu y est noté.
    pub fn project_journals(&self, projects: &[String]) -> Vec<(PathBuf, String)> {
        projects
            .iter()
            .filter_map(|p| self.project(p))
            .map(|p| (journal_path(&p.path), p.slug.clone()))
            .collect()
    }

    pub fn client(&self, slug: &str) -> Option<&Client> {
        self.clients.iter().find(|c| c.slug == slug)
    }

    pub fn project(&self, slug: &str) -> Option<&Project> {
        self.projects.iter().find(|p| p.slug == slug)
    }

    /// Chemin relatif au coffre, avec des `/`.
    pub fn rel(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    /// Pièces que l'IA lira pour ce choix de clients et de projets. Le
    /// client d'un projet choisi est ajouté s'il manque.
    pub fn plan(&self, clients: &[String], projects: &[String]) -> Vec<Group> {
        let mut client_slugs: Vec<String> = clients.to_vec();
        for p in projects.iter().filter_map(|s| self.project(s)) {
            for c in &p.clients {
                if self.client(c).is_some() && !client_slugs.contains(c) {
                    client_slugs.push(c.clone());
                }
            }
        }
        let mut groups = Vec::new();
        let mut seen: Vec<PathBuf> = Vec::new();
        let mut societes: Vec<String> = Vec::new();
        for client in client_slugs.iter().filter_map(|s| self.client(s)) {
            let mut items = Vec::new();
            let file = |path: PathBuf,
                        label: String,
                        max: usize,
                        items: &mut Vec<Item>,
                        seen: &mut Vec<PathBuf>| {
                if seen.contains(&path) || !path.is_file() {
                    return;
                }
                seen.push(path.clone());
                let info = self.rel(&path);
                items.push(Item::file(path, label, info, max));
            };
            file(
                client.dir.join("client.md"),
                "Fiche client et contacts".into(),
                MAX_FILE,
                &mut items,
                &mut seen,
            );
            let journal = client.dir.join("journal.md");
            if journal.is_file() {
                seen.push(journal.clone());
                items.push(Item {
                    id: format!("journal:{}", client.slug),
                    label: "Journal des échanges (le plus récent)".into(),
                    info: "journal.md".into(),
                    source: Source::File {
                        path: journal,
                        max: MAX_JOURNAL,
                    },
                });
            }
            let messages = self.messages(&client.slug);
            if !messages.is_empty() {
                items.push(Item {
                    id: format!("messages:{}", client.slug),
                    label: "Derniers messages reçus (WhatsApp, e-mails)".into(),
                    info: format!("{} message(s), inbox", messages.len()),
                    source: Source::Messages(messages),
                });
            }
            let mut docs: Vec<PathBuf> = std::fs::read_dir(&client.dir)
                .map(|d| {
                    d.flatten()
                        .map(|e| e.path())
                        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "md"))
                        .collect()
                })
                .unwrap_or_default();
            docs.sort();
            for doc in docs {
                let name = doc
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if name == "client.md" || name == "journal.md" {
                    continue;
                }
                file(
                    doc,
                    format!("Document : {name}"),
                    MAX_DOC,
                    &mut items,
                    &mut seen,
                );
            }
            if !client.societe.is_empty() && !societes.contains(&client.societe) {
                societes.push(client.societe.clone());
            }
            groups.push(Group {
                title: client.nom.clone(),
                items,
            });
        }
        for project in projects.iter().filter_map(|s| self.project(s)) {
            let mut items = Vec::new();
            if !seen.contains(&project.path) {
                seen.push(project.path.clone());
                items.push(Item::file(
                    project.path.clone(),
                    "Fiche projet".into(),
                    self.rel(&project.path),
                    MAX_FILE,
                ));
            }
            // Tâches ouvertes du projet (le journal n'est pas lu).
            let tasks = tasks_path(&project.path);
            if tasks.is_file() && !seen.contains(&tasks) {
                seen.push(tasks.clone());
                let info = self.rel(&tasks);
                items.push(Item::file(tasks, "Tâches du projet".into(), info, MAX_DOC));
            }
            for (i, url) in project.tableaux.iter().enumerate() {
                items.push(Item {
                    id: format!("tableau:{}:{i}", project.slug),
                    label: "Tableau Google Sheets".into(),
                    info: "lu au démarrage".into(),
                    source: Source::Sheet(url.clone()),
                });
            }
            let text = std::fs::read_to_string(&project.path).unwrap_or_default();
            for link in wiki_links(&text).into_iter().take(MAX_LINKS * 3) {
                if items.len() > MAX_LINKS + project.tableaux.len() {
                    break;
                }
                let Some(path) = self.notes.get(&link.to_lowercase()) else {
                    continue;
                };
                let rel = self.rel(path);
                // Fiches de clients et de projets : choisies à part.
                if rel.ends_with("/client.md")
                    || rel.ends_with("journal.md")
                    || rel.ends_with(".taches.md")
                    || self.projects.iter().any(|p| &p.path == path)
                    || seen.contains(path)
                {
                    continue;
                }
                seen.push(path.clone());
                items.push(Item::file(
                    path.clone(),
                    format!("Fiche liée : {link}"),
                    rel,
                    MAX_LINKED,
                ));
            }
            groups.push(Group {
                title: format!("Projet : {}", project.nom),
                items,
            });
        }
        let societe_items: Vec<Item> = societes
            .iter()
            .filter_map(|s| {
                let path = self.root.join("societes").join(format!("{s}.md"));
                path.is_file().then(|| {
                    Item::file(
                        path,
                        format!("Société : {s}"),
                        format!("societes/{s}.md"),
                        MAX_DOC,
                    )
                })
            })
            .collect();
        if !societe_items.is_empty() {
            groups.push(Group {
                title: "Société".into(),
                items: societe_items,
            });
        }
        groups
    }

    /// Derniers messages entrants d'un client (`inbox/n8n/AAAA-MM-JJ-<slug>-<id>.md`).
    fn messages(&self, slug: &str) -> Vec<PathBuf> {
        let dir = self.root.join("inbox").join("n8n");
        let prefix_len = "AAAA-MM-JJ-".len();
        let mut found: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        let name = p
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        name.len() > prefix_len
                            && name.ends_with(".md")
                            && name[prefix_len..].starts_with(&format!("{slug}-"))
                            && !name[prefix_len + slug.len() + 1..].contains('-')
                    })
                    .collect()
            })
            .unwrap_or_default();
        found.sort();
        found.reverse();
        found.truncate(MESSAGES);
        found
    }

    /// Données pour la page : clients et projets (sans les chemins).
    pub fn catalog(&self) -> serde_json::Value {
        serde_json::json!({ "clients": self.clients, "projets": self.projects })
    }
}

/// Liens `[[fiche]]` d'un texte, dans l'ordre, sans doublon.
pub fn wiki_links(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("[[") {
        rest = &rest[i + 2..];
        let Some(j) = rest.find("]]") else { break };
        let inner = &rest[..j];
        rest = &rest[j + 2..];
        let name = inner
            .split(['|', '#'])
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches(".md")
            .to_owned();
        if !name.is_empty() && !name.contains('\n') && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Groupe de pièces (un client, un projet…).
#[derive(Debug, Clone, Serialize)]
pub struct Group {
    pub title: String,
    pub items: Vec<Item>,
}

/// Pièce lue par l'IA.
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub id: String,
    pub label: String,
    pub info: String,
    #[serde(skip)]
    pub source: Source,
}

impl Item {
    fn file(path: PathBuf, label: String, info: String, max: usize) -> Self {
        Self {
            id: format!("f:{info}"),
            label,
            info,
            source: Source::File { path, max },
        }
    }
}

#[derive(Debug, Clone)]
pub enum Source {
    File {
        path: PathBuf,
        max: usize,
    },
    Messages(Vec<PathBuf>),
    /// Lien d'un tableau Google Sheets, lu à part (voir `google`).
    Sheet(String),
}

/// Coupe `text` à `max` caractères, en le signalant.
pub fn truncate(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}\n[… suite coupée]", &text[..i]),
        None => text.to_owned(),
    }
}

/// Texte d'une pièce (sauf tableau) ; vide si illisible.
pub fn read_item(vault_root: &Path, item: &Item) -> String {
    match &item.source {
        Source::File { path, max } => std::fs::read_to_string(path)
            .map(|t| truncate(t.trim(), *max))
            .unwrap_or_default(),
        Source::Messages(paths) => paths
            .iter()
            .filter_map(|p| {
                let text = std::fs::read_to_string(p).ok()?;
                let rel = p.strip_prefix(vault_root).unwrap_or(p);
                Some(format!(
                    "--- {}\n{}\n",
                    rel.to_string_lossy().replace('\\', "/"),
                    truncate(text.trim(), MAX_MESSAGE)
                ))
            })
            .collect(),
        Source::Sheet(_) => String::new(),
    }
}

/// Nombre approximatif de mots d'une pièce (pour l'aperçu).
pub fn words(text: &str) -> usize {
    text.split_whitespace().count()
}

/// Dossier de la réunion, placé dans la partie fixe de la consigne.
pub fn render(parts: &[(String, String)]) -> String {
    let mut out = String::new();
    for (title, text) in parts.iter().filter(|(_, t)| !t.trim().is_empty()) {
        out.push_str(&format!(
            "\n<piece titre=\"{title}\">\n{}\n</piece>\n",
            text.trim()
        ));
    }
    out
}

/// Extrait l'archive `.tar.gz` d'un dépôt GitHub dans `dest` : seulement
/// les fiches `.md`, hors dossiers exclus ; le premier dossier de l'archive
/// (`proprietaire-depot-sha/`) est retiré. Renvoie le nombre de fiches.
pub fn extract_archive(bytes: &[u8], dest: &Path, excluded: &[String]) -> Result<usize> {
    let decoder = flate2::read::GzDecoder::new(bytes);
    let mut archive = tar::Archive::new(decoder);
    let mut count = 0;
    for entry in archive.entries().context("archive du coffre illisible")? {
        let mut entry = entry.context("archive du coffre illisible")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path().context("chemin illisible")?.into_owned();
        let rel: PathBuf = path.components().skip(1).collect();
        if rel.as_os_str().is_empty()
            || rel.extension().is_none_or(|e| e != "md")
            || is_excluded(&rel, excluded)
            || rel.components().any(|c| !matches!(c, Component::Normal(_)))
        {
            continue;
        }
        let target = dest.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        std::fs::write(&target, data)?;
        count += 1;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_frontmatter() {
        let text = "---\ntype: projet\nnom: Site \"vitrine\"\nclient: plaine-altitude, aerotech\n\
                    tableaux:\n  - https://a\n  - https://b\nvide:\n---\n\n# Titre\n";
        let (f, body) = frontmatter(text);
        assert_eq!(f["type"].text(), "projet");
        assert_eq!(f["client"].values(), vec!["plaine-altitude", "aerotech"]);
        assert_eq!(f["tableaux"].values(), vec!["https://a", "https://b"]);
        assert!(f["vide"].values().is_empty());
        assert_eq!(body.trim(), "# Titre");
        let (f, _) = frontmatter("---\nclient: \"[[plaine-altitude]]\"\nx: [a, b]\n---\n");
        assert_eq!(f["client"].values(), vec!["plaine-altitude"]);
        assert_eq!(f["x"].values(), vec!["a", "b"]);
        assert!(frontmatter("# Pas d'en-tête").0.is_empty());
    }

    #[test]
    fn finds_links_and_contacts() {
        assert_eq!(
            wiki_links("voir [[a]], [[b|B]] et [[a]] puis [[c#titre]]"),
            vec!["a", "b", "c"]
        );
        let body = "# X\n## Contacts\n| Nom | Rôle |\n|---|---|\n| **Claire** | gérante |\n\
                    | Paul | dev |\n## Autre\n| Pas | ça |\n";
        assert_eq!(contacts(body), vec!["Claire", "Paul"]);
    }

    #[test]
    fn excludes_sensitive_folders() {
        let ex = vec!["commercial".to_owned(), "compta".to_owned()];
        assert!(is_excluded(Path::new("compta/2026.md"), &ex));
        assert!(is_excluded(Path::new("Commercial/devis.md"), &ex));
        assert!(is_excluded(Path::new(".git/x.md"), &ex));
        assert!(!is_excluded(Path::new("clients/a/client.md"), &ex));
        assert!(is_excluded(Path::new("../x.md"), &ex));
    }

    #[test]
    fn notes_meeting_in_project_journal() {
        let j = "---\ntype: journal\nprojet: p\nderniere_maj: 2026-12-01\n---\n\n# Journal\n\n> Note\n\n## 2026-12-01\n- Fait : x\n";
        let a = add_journal_entry(Some(j), "r1", "2026-12-15", "p").unwrap();
        assert_eq!(
            a,
            "---\ntype: journal\nprojet: p\nderniere_maj: 2026-12-15\n---\n\n# Journal\n\n> Note\n\n## 2026-12-15\n- Réunion : compte rendu [[r1]]\n\n## 2026-12-01\n- Fait : x\n"
        );
        let b = add_journal_entry(Some(&a), "r2", "2026-12-15", "p").unwrap();
        assert!(b.contains(
            "## 2026-12-15\n- Réunion : compte rendu [[r2]]\n- Réunion : compte rendu [[r1]]\n"
        ));
        assert_eq!(add_journal_entry(Some(&b), "r2", "2026-12-15", "p"), None);
        let new = add_journal_entry(None, "r", "2026-12-15", "p").unwrap();
        assert!(new.starts_with("---\ntype: journal\nprojet: p\nderniere_maj: 2026-12-15\n---"));
        assert!(new.ends_with("## 2026-12-15\n- Réunion : compte rendu [[r]]\n"));
        let flat = add_journal_entry(Some("Texte\n"), "r", "2026-12-15", "p").unwrap();
        assert_eq!(
            flat,
            "Texte\n\n## 2026-12-15\n- Réunion : compte rendu [[r]]\n"
        );
        assert_eq!(
            journal_path(Path::new("projets/clients/p.md")),
            Path::new("projets/clients/p.journal.md")
        );
    }

    #[test]
    fn meeting_folder_in_client() {
        let root = sample_vault();
        let vault = Vault::load(&root, &["compta".into()]).unwrap();
        assert_eq!(
            vault.meeting_folder(Some("boulangerie")),
            root.join("clients").join("boulangerie").join("reunions")
        );
        assert_eq!(vault.meeting_folder(Some("inconnu")), root.join("reunions"));
        assert_eq!(vault.meeting_folder(None), root.join("reunions"));
        assert_eq!(vault.project("boutique").unwrap().dossier, "clients");
        let _ = std::fs::remove_dir_all(root);
    }

    fn sample_vault() -> PathBuf {
        // Un dossier par appel : les tests tournent en parallèle.
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "dictia-coffre-{}-{}-{}",
            std::process::id(),
            super::super::now_ms(),
            N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let w = |rel: &str, text: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        w(
            "clients/boulangerie/client.md",
            "---\ntype: client\nslug: boulangerie\nnom: Boulangerie Martin\nsociete: acme\n---\n\
             ## Contacts\n| Nom |\n|---|\n| Claire Martin |\n",
        );
        w(
            "clients/boulangerie/journal.md",
            "## 2026-12-01 · Appel\nOK\n",
        );
        w("clients/boulangerie/devis.md", "Devis boutique");
        w(
            "projets/clients/boutique.md",
            "---\ntype: projet\nslug: boutique\nnom: Boutique en ligne\nclient: boulangerie\n\
             tableaux:\n  - https://docs.google.com/spreadsheets/d/ABC/edit\n---\nVoir [[cahier]] et [[boulangerie]].\n",
        );
        w(
            "projets/clients/boutique (1).md",
            "---\ntype: projet\nslug: boutique\nnom: Ancienne copie\n---\n",
        );
        w("projets/_index.md", "---\ntype: index\n---\n");
        w("transverse/cahier.md", "Cahier des charges");
        w("societes/acme.md", "Société Acme");
        w("compta/2026.md", "secret");
        w("inbox/n8n/2026-12-02-boulangerie-AB12.md", "Message 1");
        w(
            "inbox/n8n/2026-12-03-boulangerie-bis-CD34.md",
            "Autre client",
        );
        root
    }

    #[test]
    fn plans_the_reading() {
        let root = sample_vault();
        let ex = vec!["commercial".to_owned(), "compta".to_owned()];
        let vault = Vault::load(&root, &ex).unwrap();
        assert_eq!(vault.clients.len(), 1);
        assert_eq!(vault.clients[0].contacts, vec!["Claire Martin"]);
        assert_eq!(vault.projects.len(), 1);
        assert_eq!(vault.projects[0].tableaux.len(), 1);
        // Le projet seul suffit : son client est ajouté.
        let groups = vault.plan(&[], &["boutique".into()]);
        let titles: Vec<&str> = groups.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Boulangerie Martin",
                "Projet : Boutique en ligne",
                "Société"
            ]
        );
        let labels: Vec<&str> = groups
            .iter()
            .flat_map(|g| g.items.iter().map(|i| i.label.as_str()))
            .collect();
        assert!(labels.contains(&"Journal des échanges (le plus récent)"));
        assert!(labels.contains(&"Document : devis.md"));
        assert!(labels.contains(&"Tableau Google Sheets"));
        assert!(labels.contains(&"Fiche liée : cahier"));
        assert!(!labels.iter().any(|l| l.contains("boulangerie")));
        let messages = groups[0]
            .items
            .iter()
            .find(|i| i.id.starts_with("messages:"))
            .unwrap();
        let text = read_item(&root, messages);
        assert!(text.contains("Message 1") && !text.contains("Autre client"));
        let all: String = groups
            .iter()
            .flat_map(|g| g.items.iter().map(|i| read_item(&root, i)))
            .collect();
        assert!(!all.contains("secret"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn extracts_github_archive() {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data) in [
            ("owner-coffre-abc/clients/a/client.md", "fiche"),
            ("owner-coffre-abc/compta/x.md", "secret"),
            ("owner-coffre-abc/clients/a/photo.png", "png"),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, data.as_bytes())
                .unwrap();
        }
        let tar = builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &tar).unwrap();
        let bytes = gz.finish().unwrap();
        let dest = std::env::temp_dir().join(format!("dictia-extract-{}", std::process::id()));
        let n = extract_archive(&bytes, &dest, &["compta".into()]).unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            std::fs::read_to_string(dest.join("clients/a/client.md")).unwrap(),
            "fiche"
        );
        assert!(!dest.join("compta").exists());
        let _ = std::fs::remove_dir_all(dest);
    }

    #[test]
    fn truncates_long_texts() {
        assert_eq!(truncate("abc", 5), "abc");
        assert!(truncate("abcdef", 3).starts_with("abc\n[…"));
        assert!(
            render(&[("A".into(), "x".into()), ("B".into(), " ".into())])
                .contains("<piece titre=\"A\">")
        );
    }
}

#[cfg(test)]
mod real {
    /// Essai sur un vrai coffre : `DICTIA_COFFRE=… cargo test real -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn reads_a_real_vault() {
        let Ok(root) = std::env::var("DICTIA_COFFRE") else {
            return;
        };
        let ex = vec!["commercial".to_owned(), "compta".to_owned()];
        let v = super::Vault::load(std::path::Path::new(&root), &ex).unwrap();
        println!("{} clients, {} projets", v.clients.len(), v.projects.len());
        let c = std::env::var("DICTIA_CLIENT").unwrap_or_default();
        let p = std::env::var("DICTIA_PROJET").unwrap_or_default();
        let groups = v.plan(
            &[c].into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>(),
            &[p].into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>(),
        );
        let mut total = 0;
        for g in &groups {
            println!("## {}", g.title);
            for i in &g.items {
                let t = super::read_item(&v.root, i);
                total += t.chars().count();
                println!("- {} ({}) {} car.", i.label, i.info, t.chars().count());
            }
        }
        println!("total {total} caractères");
    }
}
