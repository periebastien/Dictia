# Dictia — cahier des charges

> Document de référence pour le développement de Dictia. Reconstitué à partir des
> spécifications du MVP ; à compléter au fil des étapes.

## Vision

Dictia est une application Windows de dictée vocale écrite en Rust. L'utilisateur
appuie sur un raccourci global, parle, appuie de nouveau : le texte transcrit est
tapé au curseur, dans la fenêtre où il travaillait, comme s'il l'avait saisi au
clavier.

## Priorité absolue : latence minimale

Chaque choix technique est arbitré en faveur du délai le plus court entre la fin
de la parole et l'apparition du texte. En cas de conflit entre deux exigences,
on retient la solution la plus simple qui respecte cette priorité, et on
documente le choix.

Leviers de latence :
- pré-ouverture de la connexion TLS dès le début de l'enregistrement ;
- suppression des silences de début et de fin avant l'envoi ;
- audio mono 16 kHz encodé en FLAC (compression sans perte, upload réduit) ;
- réponse de l'API en streaming ;
- frappe directe via `SendInput` (pas de presse-papier) ;
- mesure systématique de chaque étape.

## Plateforme et contraintes techniques

- Cible : Windows 10/11 x64. Binaire unique `dictia.exe`, sans installeur.
- Langage : Rust stable, édition 2021.
- Code spécifique à Win32 (`SendInput`, `SetForegroundWindow`,
  `GetForegroundWindow`, boucle de messages…) isolé dans `src/platform/windows.rs`
  derrière `#[cfg(windows)]`. La logique métier reste testable sous Linux
  (`cargo test`).
- Profil release optimisé : `lto = true`, `codegen-units = 1`, `opt-level = 3`,
  `strip = true`, `panic = "abort"`.
- Aucun secret dans le code : la clé API est lue dans `config.toml` ou dans la
  variable d'environnement `OPENAI_API_KEY`.

## Architecture (modules)

| Module          | Rôle |
|-----------------|------|
| `config`        | Fichiers TOML dans `%APPDATA%\Dictia\` (création au premier lancement, valeurs par défaut commentées). |
| `hotkey`        | Raccourci global (défaut `Ctrl+Alt+Espace`, mode bascule). |
| `audio`         | Capture micro (cpal), conversion mono 16 kHz, VAD (suppression des silences), encodage FLAC en mémoire. |
| `transcription` | Trait `Backend` ; implémentation **Standard** (`/v1/audio/transcriptions`), puis **Realtime** (WebSocket) plus tard. |
| `vocab`         | Construction du prompt et remplacements post-transcription depuis `vocab.toml`. |
| `inject`        | Frappe du texte au curseur dans la fenêtre mémorisée. |
| `metrics`       | Journalisation des latences de chaque étape. |
| `tray`          | Icône de la zone de notification et menu. |
| `platform`      | Appels Win32 isolés. |

## Fichiers de configuration

`%APPDATA%\Dictia\config.toml` : clé API, modèle, langue, raccourci, réglages
audio (seuil de silence, marge), réglages d'injection.

`%APPDATA%\Dictia\vocab.toml` : termes et contexte injectés dans le prompt du
modèle ; liste de remplacements `de → vers` appliqués au texte transcrit.

## Ordre de développement suggéré

1. **MVP utilisable** : raccourci global → capture micro → API OpenAI (backend
   Standard, `gpt-4o-transcribe`, `language=fr`, `stream=true`) → frappe du texte
   au curseur. Icône de notification avec menu Quitter. Journalisation des
   latences. CI GitHub Actions produisant `dictia.exe`.
2. **Backend Realtime** : streaming audio pendant l'enregistrement (WebSocket
   Realtime API) pour que la transcription soit quasi terminée au relâchement.
3. **Confort** : mode « maintenir pour parler », sons/indicateur visuel
   d'enregistrement, choix du micro, rechargement à chaud de la configuration.
4. **Robustesse** : reprise sur erreur réseau, file d'attente hors ligne,
   gestion fine des fenêtres élevées (UAC), démarrage automatique avec Windows.
5. **Distribution** : signature du binaire, publication de releases, mises à
   jour.

## Règles de travail

- Versions de crates stables et récentes.
- Commits atomiques, messages clairs ; une branche par étape, pull request vers
  `main`.
- `cargo check` et `cargo clippy -- -D warnings` propres pour la cible
  `x86_64-pc-windows-gnu` ; `cargo test` vert sous Linux.

## Idées pour plus tard

Pistes notées, non planifiées.

- **Apprendre des corrections** : après une dictée, relire le champ où le
  texte a été tapé (UI Automation sous Windows, service d'accessibilité sous
  Android), le comparer mot à mot au texte tapé et, pour une petite
  correction (un ou deux mots), proposer de l'ajouter au vocabulaire ou aux
  remplacements — toujours avec validation, jamais automatiquement. Limites :
  toutes les applications n'exposent pas leur texte ; une reformulation n'est
  pas une erreur de dictée ; ne relire que le champ visé, juste après la
  dictée. Variante plus simple et fiable : corriger la dictée dans l'onglet
  Historique et en déduire le terme.
- **Extension Chrome pour Gmail (PC)** : un bouton Dictia dans la fenêtre
  « Répondre » de Gmail. L'extension lit l'e-mail ouvert (expéditeur, objet,
  fil), enregistre la voix dans le navigateur, puis l'IA de transformation
  rédige la réponse à partir de l'e-mail et de la consigne dictée (ex. « dis-lui
  oui pour mardi, rappelle le devis »). Le brouillon est écrit directement dans
  Gmail. Installation pour usage personnel, hors Chrome Web Store au début.
- **Android** : pas de module Google Workspace. Dans l'application Gmail, on
  garde la bulle Dictia actuelle pour dicter les réponses.
- **Contexte client depuis le coffre Obsidian** : le coffre est fait de
  fichiers Markdown hébergés sur GitHub. Accès en lecture seule à ce dépôt.
  Convention : chaque fiche client indique l'adresse e-mail du client dans son
  en-tête, pour retrouver la fiche de l'expéditeur. Le serveur personnel garde
  une copie à jour du coffre pour répondre vite. Seule la fiche du client
  concerné est ajoutée à la consigne envoyée à l'IA.
- **Compte et synchronisation sur le serveur personnel** : connexion avec le
  compte Google (OAuth). Le serveur synchronise le vocabulaire, les
  remplacements, les consignes personnalisées, les langues et les réglages
  entre PC, Android et l'extension Chrome.
- **Clés API et appels IA** : les clés API restent sur chaque appareil. Les
  appels à l'IA partent directement de l'appareil vers OpenAI ou Mistral,
  jamais via le serveur, pour ne pas ajouter de délai (priorité latence).
- **Vigilance** : le contenu des e-mails et les fiches clients sont envoyés au
  fournisseur d'IA choisi. L'accès au serveur doit être protégé (HTTPS, jetons
  d'accès).
- **Ordre suggéré** : 1) compte et synchronisation ; 2) extension Chrome
  Gmail ; 3) lien avec le coffre clients.
- **Dicter avec un bouton de souris (PC)** : pour les souris non
  programmables. Surveillance des boutons par un hook souris bas niveau
  (`WH_MOUSE_LL`, dans `src/platform/windows.rs`), rappel minimal pour ne pas
  dépasser le délai de Windows. Choix dans l'onglet Raccourcis : Aucun,
  bouton latéral arrière, bouton latéral avant (recommandés : présents sur
  presque toutes les souris, l'appui est « avalé » pour que le navigateur ne
  revienne pas en arrière), ou molette en appui long. Pour la molette : le
  micro démarre dès l'appui (aucun délai ajouté) ; si le bouton est relâché
  vite, l'enregistrement est annulé et le clic du milieu est renvoyé
  normalement (le défilement automatique n'est plus possible). Au choix :
  maintenir pour parler ou bascule ; détection du bouton par « appuyez sur le
  bouton à utiliser ». Suit le mode choisi (Brut, Traduire, Réécrire…) comme
  le raccourci principal. Limites : pas dans les fenêtres administrateur si
  Dictia ne l'est pas ; certains jeux bloquent ce hook.
- **Mode Réunion (PC, idée en développement)** : Dictia enregistre une
  réunion WhatsApp ou Google Meet tenue sur le PC, affiche un tableau en
  direct (qui dit quoi) et l'analyse au fil de l'eau. Google Meet résume
  déjà, mais les participants l'ont rarement ; WhatsApp est le cas principal.
  - *But* : m'assister pendant la réunion, pas traduire. Réunions
    essentiellement en français. Je vois la conversation s'afficher en
    direct (par exemple sur un fond façon tableau noir) et, à côté, l'IA
    propose en continu idées et points importants à partir de ce que disent
    les intervenants et moi.
  - *Deux sources audio* : le micro (= « Moi ») et le son du PC (capture
    WASAPI en boucle, `src/platform/windows.rs`) = « les autres ». Marche
    quelle que soit l'application d'appel.
  - *Direct* : moteur Realtime existant (OpenAI ou Mistral, au choix dans les
    réglages), une session par source. Le texte va dans le tableau, jamais au
    curseur. Sessions longues : reconnexion automatique sans perte.
  - *Qui parle parmi les autres* : les API temps réel ne séparent pas les
    voix. Toutes les 1 à 2 minutes, le dernier extrait est renvoyé à un
    modèle avec séparation des voix (`gpt-4o-transcribe-diarize` chez OpenAI,
    Voxtral Mini Transcribe 2 chez Mistral) qui remplace « Autre » par
    « Personne A, B… » ; noms modifiables d'un clic.
  - *Intégré à Dictia* (pas de programme séparé) : mêmes clés, même moteur
    temps réel, même IA de transformation, même fenêtre WebView2. Rien ne
    tourne tant que la réunion n'est pas lancée : la dictée reste aussi
    légère. Ouverture par le menu de l'icône (« Mode Réunion… »).
  - *Tableau* (fenêtre redimensionnable `src/meeting/reunion.html`, pensée
    pour le PC, couleurs et police de Dictia, texte en grand) : à gauche la
    conversation (« Moi » en orange, « Autres » en bleu, heure de chaque
    phrase, phrase en cours en gris) ; à droite l'assistant : bouton
    « Aide-moi » (aussi Ctrl+Alt+A dans la fenêtre), 4 boutons rapides
    inspirés de Fireflies Live Assist (Questions à poser, Rattraper la
    dernière minute, Résumé jusqu'ici, Actions à faire), champ
    « Demander… » (équivalent d'AskFred), puis les cartes de l'IA, la plus
    récente en haut.
  - *Contexte de l'IA* : jamais une phrase isolée. Chaque analyse reçoit toute
    la conversation (qui parle, heure). Réunion longue : résumé du début
    (mis à jour toutes les 10 min environ) + les 10 dernières minutes mot à
    mot. Plus, plus tard, les fiches du coffre. Partie fixe en tête de la
    consigne pour profiter du cache du fournisseur.
  - *Analyse automatique* (revue le 15/12 après une vraie réunion : trop de
    texte, trop petit, impossible à lire en parlant) : l'IA intervient
    rarement, au plus une carte toutes les 5 minutes (analyse au plus toutes
    les 90 s de parole), et seulement si c'est important ; sinon rien.
    Trois types : à faire valider, idée, oubli ou contradiction avec le
    coffre. Carte sans clic : titre de 2-3 mots en gros, puis une phrase ou
    2-3 puces. Seules les 3 dernières cartes restent en grand. Les boutons
    et « Demander » répondent aussi en quelques mots.
  - *Aide-moi* : l'IA repère dans les dernières minutes la question ou le
    problème en cours et propose une solution concrète, pas à pas (ex. le
    client ne trouve pas un réglage de WordPress → le chemin exact).
    Réponse en streaming, en haut de la colonne. Plus tard : recherche web
    en option (plus précis, plus lent) et capture de l'écran partagé.
  - *Demander* : question libre tapée, réponse avec le contexte de la
    réunion (et du coffre plus tard).
  - *Audio* : seuls les passages de parole sont envoyés (détection locale du
    volume, 300 ms avant le début gardées) : moins cher, et l'API reçoit
    des phrases entières. Fin de phrase après ~0,7 s de silence (ou 15 s de
    parole continue). Sans casque, le micro reprend la voix des autres.
    Le micro est donc ouvert « comme un logiciel d'appel » (catégorie
    Communications de WASAPI, `src/platform/comm_mic.rs`) : Windows retire
    l'écho des haut-parleurs avant l'envoi (pas de transcription payée en
    double) ; sinon, repli sur l'ouverture normale. En dernier recours, les passages de « Moi » qui répètent ce que les autres viennent de dire
    (suites d'au moins 3 mots, dans les 20 s) sont retirés du texte. Un
    casque reste conseillé (moins d'audio envoyé, rien de perdu).
  - *IA d'analyse* : Claude (`claude-opus-5-5`, API Messages d'Anthropic,
    réflexion `low` pour le direct, `medium` pour le compte rendu, repli
    serveur automatique si Claude décline). Clé dans `[reunion]` de
    `config.toml` (saisie possible dans la fenêtre Réunion) ou variable
    `ANTHROPIC_API_KEY`. Sans clé Claude : l'IA de transformation de Dictia.
  - *Lien avec le coffre* (dépôt GitHub privé `periebastien/coffre`) :
    Dictia en télécharge une copie (archive GitHub, clé en lecture seule,
    seulement les fiches `.md`) dans `%APPDATA%\Dictia\coffre\`, remise à
    jour si le dépôt a changé ; ou lit un dossier local (`coffre_dossier`).
    Organisation : `clients/<slug>/client.md` (en-tête `nom`, `statut`,
    tableau des contacts), `clients/<slug>/journal.md` (le plus récent en
    haut), `projets/{clients,internes,idees,maintenance}/` (en-tête
    `client:`, `tableaux:`), `inbox/n8n/` (messages reçus), `societes/`,
    liens `[[fiche]]`.
    - Choix dans la barre du haut de la fenêtre Réunion (demande de
      Bastien, 14/12) : liste « Client », puis un ou plusieurs projets de ce
      client (boutons ; projet unique en cours coché d'office). « Démarrer »
      lance directement ; un changement pendant la réunion met à jour le
      contexte. Le panneau « Réglages » ne garde que les connexions.
    - Pièces données à l'IA (partie fixe de la consigne, mise en cache) :
      fiche client, début du journal, 10 derniers messages reçus, autres
      fiches du dossier client, fiche projet et fiches liées, société, et les
      tableaux Google Sheets du projet (lignes non terminées en entier,
      dernières lignes ajoutées).
    - Tableaux : liens dans l'en-tête de la fiche projet (`tableaux:`), lus
      avec une connexion Google en lecture seule (application Google de
      l'utilisateur, type « Application de bureau » ; jeton dans
      `config.toml`). Lus en arrière-plan : la réunion démarre sans attendre.
    - Exclus toujours : `commercial/` et `compta/`.
    - Plus tard : recherche par mots-clés dans tout le coffre pendant la
      réunion ; suggestion du client si un nom de contact est entendu ;
      e-mails Gmail complets et Google Docs.
  - *Fin de réunion* : le compte rendu (sans la transcription) s'affiche dans
    une fenêtre « Compte rendu à valider », modifiable ; rien n'est envoyé au
    coffre avant « Valider et envoyer » (demande de Bastien, 14/12). Un
    brouillon est gardé dans `%APPDATA%\Dictia\reunions\` jusqu'à l'envoi
    (et si l'on choisit « Ne pas envoyer »). Après validation : compte rendu
    déposé dans le coffre GitHub (la source
    du coffre, pas la copie du PC), `clients/<client>/reunions/`, par l'API
    GitHub (clé avec « Contents : Read and write ») ; Obsidian Git le
    récupère ensuite sur le PC. Sans dépôt réglé : dossier `coffre_dossier`.
    En cas d'échec ou sans coffre : `%APPDATA%\Dictia\reunions\`. Un seul compte rendu par
    réunion, noté en haut du journal de chaque projet choisi
    (`<slug>.journal.md`, entrée datée `## AAAA-MM-JJ`, `derniere_maj`) :
    règle du coffre « trois fichiers par projet » du 15/12, la fiche reste
    courte. L'assistant lit la fiche et `<slug>.taches.md`, jamais le
    journal. En-tête `type: reunion`, `date`,
    `clients`, `projets`) : résumé, décisions, actions, questions en suspens,
    puis, avec un dossier : nouvelles demandes par tableau (mêmes colonnes,
    et lignes prêtes à coller dans Google Sheets), entrées à ajouter au
    journal de chaque client, mises à jour des fiches projet, informations
    utiles ; enfin la transcription. À expérimenter ; plus tard, sur
    validation : ajout direct au tableau et dépôt dans `inbox/` du coffre.
  - *Coût indicatif* : environ 0,35 € par heure pour le direct, plus la
    séparation des voix et l'analyse (quelques centimes).
  - *Vigilance* : prévenir les participants de l'enregistrement ; le contenu
    part chez le fournisseur d'IA choisi.
  - *Étapes* : 1) tableau + deux sources + direct, analyse automatique,
    Aide-moi, Demander, transcription et compte rendu enregistrés (première
    version, à essayer en vraie réunion) ; 2) lien avec le coffre et les
    tableaux, compte rendu exploitable (fait, à essayer) ; 3) séparation des
    voix ; 4) recherche web et capture d'écran.
- **Réunion sur place (idée, mise de côté)** : pour une réunion en présentiel,
  un seul micro capte tout le monde. Transcription par blocs (10 à 30 s de
  retard) avec un modèle qui sépare les voix (`gpt-4o-transcribe-diarize`,
  Voxtral Mini Transcribe 2) ; un extrait de 10 s de ma voix permet de me
  reconnaître comme « Moi », les autres deviennent « Personne A, B… »,
  renommables. Choix au démarrage : « Appel sur le PC » ou « Réunion sur
  place ».
