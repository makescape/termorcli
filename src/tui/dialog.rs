//! What opens over the session: a list to pick from (commands, engines, models, modes,
//! languages, skills and agents), a sign-in to a provider, the diagnosis and the help. A
//! permission card is not one of them: it takes the place of the input.
use super::files;
use super::reports::CommandReport;
use super::status::StatusReport;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PickerKind {
    Command,
    Engine,
    Model,
    /// The reasoning effort of the model, after it or with `/effort`.
    Effort,
    Speed,
    Mode,
    Place,
    /// A past session to resume (`orcli resume`).
    Session,
    Fork,
    Agents,
    Workers,
    Rules,
    /// The language of the interface.
    Lang,
    Config,
    Theme,
    /// How many of a turn's steps the conversation shows (`/density`).
    Density,
    /// A skill or an agent to name in the message (`$`).
    Skill,
    /// A file or a folder of the session's folder to name in the message (`@`).
    File,
    /// What to copy from the last answer (`/copy`).
    Copy,
    /// The provider to sign in to (`/connect`).
    Login,
    CodexLogin {
        select_engine: bool,
    },
    GrokLogin,
    Logout,
    OpenRouterModels,
    Endpoints,
    EndpointModels,
    Review,
    ReviewBase,
    ReviewCommit,
    ReviewCustom,
}

/// The request's drafts and the current question (or the review after the last one).
#[derive(Debug, Default)]
pub struct Asking {
    pub at: usize,
    drafts: Vec<AnswerDraft>,
    pub confirm_blanks: bool,
    pub review_scroll: usize,
}

impl Asking {
    pub fn draft(&self, at: usize) -> Option<&AnswerDraft> {
        self.drafts.get(at)
    }

    pub fn draft_mut(&mut self) -> &mut AnswerDraft {
        if self.at >= self.drafts.len() {
            self.drafts.resize_with(self.at + 1, AnswerDraft::default);
        }
        &mut self.drafts[self.at]
    }
}

#[derive(Debug, Default)]
pub struct AnswerDraft {
    /// The first option is highlighted initially, but it takes an action to choose it.
    pub selected: Option<usize>,
    pub checked: Vec<usize>,
    pub other: String,
}

pub fn question_list(request: &Value) -> &[Value] {
    request["questions"].as_array().map_or(&[], Vec::as_slice)
}

impl AnswerDraft {
    pub fn answer<'a>(&'a self, question: &'a Value) -> Vec<&'a str> {
        let options = question["options"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let selected = self.selected.unwrap_or_default().min(options.len());
        let multi = question["multiSelect"] == true;
        let mut answer: Vec<_> = options
            .iter()
            .enumerate()
            .filter(|(at, _)| {
                if multi {
                    self.checked.contains(at)
                } else {
                    self.selected.is_some() && *at == selected
                }
            })
            .filter_map(|(_, option)| option["label"].as_str())
            .collect();
        let other = self.other.trim();
        if (multi || selected == options.len()) && !other.is_empty() {
            answer.push(other);
        }
        answer
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub hint: String,
    pub favorite: bool,
    pub tree_depth: usize,
}

impl Choice {
    pub fn new(id: &str, label: &str, hint: &str) -> Self {
        Self {
            id: id.to_owned(),
            label: label.to_owned(),
            hint: hint.to_owned(),
            favorite: false,
            tree_depth: 0,
        }
    }
}

pub struct Picker {
    pub kind: PickerKind,
    pub title: &'static str,
    pub filter: String,
    /// Path already completed by Tab in a file menu, including its trailing slash.
    pub file_folder: String,
    pub choices: Vec<Choice>,
    pub selected: usize,
    /// What the list says when it has no choice at all; `None`: "no result".
    pub empty: Option<&'static str>,
    pub openrouter: Option<OpenRouterConnect>,
    /// A catalog read for one custom endpoint before changing the current destination.
    pub endpoint_models: Option<EndpointModels>,
    pub logout: super::logout::Accounts,
    /// OpenRouter engine model IDs in the provider's ranking order.
    pub frontier: Vec<String>,
    /// Command to return to when this picker was opened from the palette.
    pub back: Option<String>,
    /// Opened by a character typed in the message (`/`, `$`, `@`): a menu above the input,
    /// where that character and what follows it stay as they filter the list.
    pub inline: bool,
    /// An explicit /model value selects only the model, without the follow-up effort.
    pub model_argument: bool,
    pub session_tree: bool,
}

impl Picker {
    pub fn new(kind: PickerKind, title: &'static str, choices: Vec<Choice>) -> Self {
        Self {
            kind,
            title,
            filter: String::new(),
            file_folder: String::new(),
            choices,
            selected: 0,
            empty: None,
            openrouter: None,
            endpoint_models: None,
            logout: Default::default(),
            frontier: Vec::new(),
            back: None,
            inline: false,
            model_argument: false,
            session_tree: false,
        }
    }

    /// The choices the filter keeps: those whose label, id or hint contains it, whatever
    /// the case. A command's hint is its slash name: `/new` typed whole finds it, and
    /// a name typed exactly comes first (`mode` before `model`). A command is also found
    /// by its French name typed whole (`nouveau`), which the menu does not show.
    pub fn visible(&self) -> Vec<&Choice> {
        if self.kind == PickerKind::File {
            let mut kept = self
                .choices
                .iter()
                .filter_map(|choice| {
                    let matched = files::matches_path(&choice.id, &self.filter, &self.file_folder)?;
                    Some((choice, matched.rank))
                })
                .collect::<Vec<_>>();
            if self.filter != self.file_folder {
                kept.sort_by_key(|(_, rank)| *rank);
            }
            return kept.into_iter().map(|(choice, _)| choice).collect();
        }
        let wanted = self.filter.to_lowercase();
        let named = match self.kind {
            PickerKind::Command if !wanted.is_empty() => command_of(&wanted),
            _ => None,
        };
        let mut kept: Vec<&Choice> = self
            .choices
            .iter()
            .filter(|choice| {
                named == Some(choice.id.as_str())
                    || [&choice.label, &choice.id, &choice.hint]
                        .iter()
                        .any(|text| text.to_lowercase().contains(&wanted))
            })
            .collect();
        if !wanted.is_empty() && !self.session_tree {
            // A name typed whole first, then the names that start with what is typed, then
            // the rest (a word of a description).
            let name = |text: &str| text.trim_start_matches('/').to_lowercase();
            let rank = |choice: &&Choice| {
                let names = [name(&choice.id), name(&choice.label), name(&choice.hint)];
                if named == Some(choice.id.as_str()) || names.contains(&wanted) {
                    0
                } else if names[..2].iter().any(|name| name.starts_with(&wanted)) {
                    1
                } else {
                    2
                }
            };
            kept.sort_by_key(|choice| {
                (
                    self.kind == PickerKind::Model && !choice.favorite,
                    rank(choice),
                )
            });
        }
        kept
    }

    pub fn type_char(&mut self, ch: char) {
        self.filter.push(ch);
        self.selected = 0;
    }

    pub fn erase(&mut self) {
        self.filter.pop();
        if !self.filter.starts_with(&self.file_folder) {
            let parent = self.filter.rfind('/').map_or(0, |at| at + 1);
            self.file_folder.truncate(parent);
        }
        self.selected = 0;
    }

    pub fn step(&mut self, down: bool) {
        let count = self.visible().len();
        if count > 0 {
            self.selected = match down {
                true => (self.selected + 1) % count,
                false => (self.selected + count - 1) % count,
            };
        }
    }

    /// One row further, stopping at the ends instead of going round.
    pub fn step_within(&mut self, down: bool) {
        let count = self.visible().len();
        self.selected = match down {
            true => (self.selected + 1).min(count.saturating_sub(1)),
            false => self.selected.saturating_sub(1),
        };
    }

    pub fn chosen(&self) -> Option<Choice> {
        self.visible()
            .get(self.selected)
            .map(|choice| (*choice).clone())
    }
}

/// What the OpenRouter picker is waiting for, or the catalog it can choose from.
pub enum OpenRouterConnect {
    Catalog(u32),
    Choose,
    Listing(OpenRouterSelection),
    Checking {
        model: Choice,
        instance: String,
        request: u32,
    },
    Retry {
        selection: Option<OpenRouterSelection>,
        reason: String,
    },
}

#[derive(Clone)]
pub struct OpenRouterSelection {
    pub model: Choice,
    /// Set once this flow has saved a key or picked an existing instance.
    pub instance: Option<String>,
}

pub struct EndpointModels {
    pub instance: String,
    pub models: Vec<Value>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ArgumentRequest {
    Prompt(u32),
    Export(u32),
    Goal,
}

/// Arguments are edited here, independently of the conversation draft.
pub struct Arguments {
    pub command: String,
    pub input: super::editor::Editor,
    pub hint: String,
    pub error: Option<String>,
    pub waiting: Option<ArgumentRequest>,
}

pub enum Dialog {
    Picker(Picker),
    Arguments(Arguments),
    Notice {
        title: &'static str,
        message: String,
    },
    Find,
    LoadingSessions,
    /// Only this open dialog may continue an account check into a sign-in.
    CheckingLogin {
        engine: String,
        name: String,
        select_engine: bool,
    },
    /// The MCP servers panel (`/mcp`, `/mcps`): its state is `App::mcps`.
    Mcp,
    SignIn(SignIn),
    Report(Report),
    Diff(super::diff::Viewer),
    ConfirmUndo,
    Agent {
        id: String,
        picker: Picker,
        offset: Option<usize>,
    },
    Rename {
        task: String,
        input: super::editor::Editor,
        picker: Option<Picker>,
        error: Option<String>,
        saving: bool,
    },
    DenialNote {
        card: String,
        input: super::editor::Editor,
        error: Option<String>,
    },
    PlanNote {
        input: super::editor::Editor,
        error: Option<String>,
    },
    Confirm {
        title: &'static str,
        message: String,
        picker: Option<Picker>,
        action: Confirmation,
    },
    Help(super::help::Help),
    /// A message of the conversation opened whole.
    Reader(super::reader::Reader),
}

pub enum Confirmation {
    Command(&'static str),
    Logout(super::logout::Target),
    RevokeRule {
        project: String,
        rule: String,
    },
    InterruptAgent {
        task: String,
        turn: u64,
        agent: String,
    },
    /// A past session deleted from the resume screen (`harness_delete`).
    DeleteSession {
        task: String,
    },
    UseProjectFolder(std::path::PathBuf),
}

/// A report opened by `/doctor` or `/status`, with its current scroll position.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Report {
    /// The raw answers (`doctor::collect`); `None` while the harness is asked.
    pub answers: Option<Value>,
    pub status: Option<StatusReport>,
    pub command: Option<CommandReport>,
    pub card: Option<String>,
    pub side_question: Option<SideQuestion>,
    /// Lines scrolled off the top; the view stops it at the end of the text.
    pub scroll: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SideQuestion {
    pub id: u64,
    pub answer: Option<Result<String, &'static str>>,
}

impl Report {
    /// The report is /status itself, not a command's answer nor a card's details.
    pub fn shows_status(&self) -> bool {
        self.status.is_some()
            && self.command.is_none()
            && self.card.is_none()
            && self.side_question.is_none()
    }
}

/// How a provider signs in from the app.
#[derive(Debug, Clone, PartialEq)]
pub enum SignInKind {
    /// Its own page in the browser (Claude, ChatGPT), opened by the harness on this
    /// machine; Claude may then give a code to paste here.
    Browser {
        provider: String,
    },
    /// An API key, kept by the harness in its vault (OpenRouter).
    ApiKey {
        endpoint: String,
        endpoint_name: String,
        model: Option<Choice>,
    },
    Endpoint(EndpointForm),
    /// The OAuth sign-in of the MCP server named `SignIn::engine` (`harness_mcp_login`):
    /// its page opened here, the address the browser landed on pasted when it cannot come
    /// back to the harness's machine.
    Mcp,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EndpointStep {
    Label,
    Url,
    Model,
    Key,
    Catalog(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct EndpointForm {
    pub step: EndpointStep,
    pub base_url: String,
    pub model: String,
}

/// A sign-in in progress: what it waits for, what is typed, what went wrong.
#[derive(Clone, PartialEq)]
pub struct SignIn {
    pub engine: String,
    pub name: String,
    /// A sign-in requested by an engine change must succeed before the switch.
    pub select_engine: bool,
    pub kind: SignInKind,
    /// The page of the sign-in, once the harness has it: to open by hand when no
    /// browser opened.
    pub url: Option<String>,
    /// The code (browser) or the key (API key) typed or pasted; a key is never shown.
    pub input: String,
    /// Why the last step failed, as the harness said it.
    pub error: Option<String>,
    /// A key is being saved: Enter waits for the answer.
    pub saving: bool,
    /// A sign-in by device code: the page to open on any device and
    /// the code to type there, while the harness gives them (`harness_login_device_code`).
    pub device: Option<DeviceCode>,
    /// The provider has accepted the device code and is finishing sign-in.
    pub device_done: bool,
    /// Which sign-in this box is (`App::sign_ins`): a device code asked for another one
    /// is not this one's.
    pub attempt: u32,
    /// The sign-in ended (`harness_login` answered): nothing more is asked for it.
    pub ended: bool,
    /// ChatGPT signs in by device code here as far as is known: until its code
    /// comes, the box says it waits, not that a page opens in the browser.
    pub device_expected: bool,
}

/// The page and the code of a sign-in by device code.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceCode {
    pub url: String,
    pub code: String,
}

impl SignIn {
    pub fn new(engine: &str, name: &str, kind: SignInKind) -> Self {
        Self {
            engine: engine.to_owned(),
            name: name.to_owned(),
            select_engine: false,
            kind,
            url: None,
            input: String::new(),
            error: None,
            saving: false,
            device: None,
            device_done: false,
            attempt: 0,
            ended: false,
            device_expected: false,
        }
    }

    /// The provider of a sign-in in the browser, as the harness names it.
    pub fn provider(&self) -> Option<&str> {
        match &self.kind {
            SignInKind::Browser { provider } => Some(provider),
            SignInKind::ApiKey { .. } | SignInKind::Endpoint(_) | SignInKind::Mcp => None,
        }
    }

    pub fn accepts_input(&self) -> bool {
        !self.saving
            && !self.ended
            && self.provider().is_none_or(|provider| provider == "claude")
            && !matches!(
                &self.kind,
                SignInKind::Endpoint(EndpointForm {
                    step: EndpointStep::Catalog(_),
                    ..
                })
            )
    }
}

/// The commands of the palette, as `(id, label, hint)`, in this order: the session, what
/// the next turn runs with, what the message may name, then the rest. The hint is the
/// slash name, the same in every language (a French name typed still runs its command), or
/// the key of a command that has one.
pub fn commands() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("new", tr!("New session", "Nouvelle session"), "/new"),
        (
            "resume",
            tr!("Resume a session", "Reprendre une session"),
            "/resume",
        ),
        ("fork", tr!("Fork session", "Bifurquer la session"), "/fork"),
        (
            "undo",
            tr!("Undo last turn", "Annuler le dernier tour"),
            "/undo",
        ),
        (
            "redo",
            tr!("Restore an undone turn", "Rétablir un tour annulé"),
            "/redo",
        ),
        (
            "compact",
            tr!("Compact context", "Compacter le contexte"),
            "/compact",
        ),
        (
            "rename",
            tr!("Rename session", "Renommer la session"),
            "/rename",
        ),
        (
            "goal",
            tr!("Session goal", "Objectif de la session"),
            "/goal",
        ),
        (
            "btw",
            tr!("Ask a side question", "Poser une question à part"),
            "/btw",
        ),
        (
            "delete",
            tr!("Delete session", "Supprimer la session"),
            "/delete",
        ),
        (
            "diff",
            tr!("Show task changes", "Voir les changements de la tâche"),
            "/diff",
        ),
        (
            "engine",
            tr!("Change engine", "Changer de moteur"),
            "/engine",
        ),
        ("model", tr!("Change model", "Changer de modèle"), "/model"),
        (
            "effort",
            tr!("Reasoning effort", "Effort de raisonnement"),
            "/effort",
        ),
        ("speed", tr!("Speed", "Vitesse"), "/speed"),
        ("plan", tr!("Plan / build", "Plan / construction"), "/plan"),
        (
            "place",
            tr!(
                "Choose where the session works",
                "Choisir où travaille la session"
            ),
            "/place",
        ),
        (
            "add-dir",
            tr!("Add a session directory", "Ajouter un dossier à la session"),
            "/add-dir",
        ),
        (
            "skills",
            tr!("Skills & agents", "Compétences et agents"),
            "$",
        ),
        (
            "agents",
            tr!("Session sub-agents", "Sous-agents de la session"),
            "/agents",
        ),
        (
            "workers",
            tr!("Session workers", "Travailleurs de la session"),
            "/workers",
        ),
        (
            "init",
            tr!(
                "Write project instructions",
                "Écrire les consignes du projet"
            ),
            "/init",
        ),
        (
            "review",
            tr!("Review changes", "Examiner les changements"),
            "/review",
        ),
        (
            "apply",
            tr!(
                "Apply the changes to the folder",
                "Appliquer les changements au dossier"
            ),
            "/apply",
        ),
        (
            "details",
            tr!("Expand or collapse tools", "Déplier ou replier les outils"),
            "ctrl+o",
        ),
        (
            "sidebar",
            tr!("Show or hide the sidebar", "Afficher ou masquer le panneau"),
            "/sidebar",
        ),
        (
            "find",
            tr!("Find in session", "Chercher dans la session"),
            "/find",
        ),
        (
            "copy",
            tr!("Copy the last answer", "Copier la dernière réponse"),
            "/copy",
        ),
        (
            "export",
            tr!("Export the session", "Exporter la session"),
            "/export",
        ),
        (
            "login",
            tr!(
                "Connect or reconnect an engine",
                "Connecter ou reconnecter un moteur"
            ),
            "/connect",
        ),
        (
            "logout",
            tr!("Sign out of a provider", "Se déconnecter d’un fournisseur"),
            "/logout",
        ),
        ("lang", "Language / Langue", "/lang"),
        (
            "config",
            tr!("Display settings", "Réglages d’affichage"),
            "/config",
        ),
        ("theme", tr!("Colour theme", "Thème de couleurs"), "/theme"),
        (
            "vim",
            tr!("Toggle Vim composer", "Basculer la saisie Vim"),
            "/vim",
        ),
        (
            "density",
            tr!("Tool density", "Densité des outils"),
            "/density",
        ),
        (
            "doctor",
            tr!(
                "Diagnose the engines and the harness",
                "Diagnostiquer les moteurs et le harness"
            ),
            "/doctor",
        ),
        (
            "status",
            tr!("Session status", "État de la session"),
            "/status",
        ),
        (
            "update",
            tr!(
                "Update the client and its harness",
                "Mettre à jour le client et son harness"
            ),
            "/update",
        ),
        ("mcp", tr!("MCP servers", "Serveurs MCP"), "/mcp"),
        (
            "mcps",
            tr!("Manage MCP servers", "Gérer les serveurs MCP"),
            "/mcps",
        ),
        (
            "rules",
            tr!("Project approval rules", "Règles d’autorisation du projet"),
            "/rules",
        ),
        (
            "ps",
            tr!("Background jobs", "Tâches en arrière-plan"),
            "/ps",
        ),
        (
            "editor",
            tr!("Open draft in editor", "Ouvrir le brouillon dans l’éditeur"),
            "/editor",
        ),
        (
            "help",
            tr!("Help and shortcuts", "Aide et raccourcis"),
            "/help",
        ),
        ("quit", tr!("Quit", "Quitter"), "/quit"),
    ]
}

/// The commands as the menu a typed `/` opens lists them: `(id, slash name, what it does)`.
/// A command the palette shows with its key is named by its id here.
pub fn slash_commands() -> Vec<(&'static str, String, &'static str)> {
    commands()
        .into_iter()
        .map(|(id, label, hint)| match hint.starts_with('/') {
            true => (id, hint.to_owned(), label),
            false => (id, format!("/{id}"), label),
        })
        .collect()
}

pub fn command_title(id: &str) -> &'static str {
    commands()
        .into_iter()
        .find(|(command, _, _)| *command == id)
        .map_or(tr!("Command", "Commande"), |(_, title, _)| title)
}

/// Every name a slash line may give a command, whatever the language of the interface:
/// its id (the English name) and its French name.
const SLASH_NAMES: &[(&str, &[&str])] = &[
    // `/clear` as Claude Code, Codex and OpenCode name a fresh conversation.
    ("new", &["new", "nouveau", "clear", "effacer"]),
    ("resume", &["resume", "reprendre", "sessions"]),
    ("fork", &["fork", "bifurquer"]),
    ("undo", &["undo", "annuler"]),
    ("redo", &["redo", "retablir", "rétablir"]),
    ("compact", &["compact", "compacter"]),
    ("rename", &["rename", "renommer"]),
    ("goal", &["goal", "objectif"]),
    ("btw", &["btw"]),
    ("vim", &["vim"]),
    ("delete", &["delete", "supprimer"]),
    ("place", &["place", "lieu"]),
    ("add-dir", &["add-dir", "ajouter-dossier"]),
    ("diff", &["diff"]),
    ("engine", &["engine", "moteur"]),
    ("login", &["connect", "login", "connexion", "signin"]),
    (
        "logout",
        &["logout", "deconnexion", "déconnexion", "signout"],
    ),
    ("model", &["model", "modele", "modèle", "models"]),
    ("effort", &["effort"]),
    ("speed", &["speed", "vitesse"]),
    ("plan", &["plan", "build", "construction"]),
    ("skills", &["skills", "competences", "compétences"]),
    ("agents", &["agents"]),
    ("workers", &["workers", "travailleurs"]),
    ("init", &["init"]),
    ("review", &["review", "revue"]),
    ("apply", &["apply", "appliquer"]),
    ("details", &["details", "détails"]),
    ("sidebar", &["sidebar", "panneau"]),
    ("find", &["find", "chercher"]),
    ("copy", &["copy", "copier"]),
    ("export", &["export", "exporter"]),
    ("lang", &["lang", "langue", "language"]),
    ("config", &["config", "réglages", "reglages"]),
    ("theme", &["theme", "thème"]),
    ("density", &["density", "densite", "densité"]),
    ("doctor", &["doctor", "diagnostic", "debug"]),
    ("status", &["status", "etat", "état"]),
    // `/update` as OpenCode names it, and `upgrade` as its command line.
    ("update", &["update", "upgrade", "maj"]),
    ("mcp", &["mcp"]),
    ("mcps", &["mcps"]),
    ("rules", &["rules", "regles", "règles"]),
    ("ps", &["ps", "taches", "tâches"]),
    ("editor", &["editor", "editeur", "éditeur"]),
    ("help", &["help", "aide"]),
    ("quit", &["quit", "quitter", "exit"]),
];

/// The permission modes, as `(id, name shown, what it does)`. The daemon's `full` is
/// shown as `yolo`, the name of the flag that asks for it.
pub fn modes(bash: bool) -> Vec<(&'static str, &'static str, &'static str)> {
    let (plan, auto, yolo) = if bash {
        (
            tr!("Project read-only", "Projet en lecture seule"),
            tr!("Asks before HTTPS access", "Demande avant un accès HTTPS"),
            tr!(
                "Bubblewrap · no approval cards",
                "Bubblewrap · sans carte d’autorisation"
            ),
        )
    } else {
        (
            tr!(
                "Read-only sandbox · code runs without asking",
                "Sandbox en lecture seule · code sans demande"
            ),
            tr!(
                "Sandboxed · asks for sensitive calls",
                "En sandbox · demande pour les appels sensibles"
            ),
            tr!(
                "Kernel outside sandbox · asks for secrets",
                "Noyau hors sandbox · demande pour les secrets"
            ),
        )
    };
    vec![
        ("plan", "plan", plan),
        ("auto", "auto", auto),
        ("full", "yolo", yolo),
    ]
}

/// What follows a plan, as `(id, label, hint)`: the mode that builds it, or `plan` to keep
/// planning.
pub fn plan_choices(
    bash: bool,
    identified: bool,
) -> Vec<(&'static str, &'static str, &'static str)> {
    if identified {
        return vec![
            (
                "auto",
                tr!("run the plan in auto mode", "exécuter le plan en mode auto"),
                tr!(
                    "Sandboxed · asks for sensitive calls",
                    "En sandbox · demande pour les appels sensibles"
                ),
            ),
            (
                "plan",
                tr!("keep planning", "continuer à planifier"),
                tr!(
                    "Continue in Plan with an optional note",
                    "Continue en mode plan avec une remarque facultative"
                ),
            ),
        ];
    }
    let mut choices: Vec<_> = modes(bash)
        .into_iter()
        .filter_map(|(id, _, hint)| {
            let label = match id {
                "auto" => tr!("build · auto", "construire · auto"),
                "full" => tr!("build · yolo", "construire · yolo"),
                _ => return None,
            };
            Some((id, label, hint))
        })
        .collect();
    choices.push((
        "plan",
        tr!("keep planning", "affiner le plan"),
        tr!(
            "Stay in plan mode and type what to change",
            "Reste en mode plan et écris ce qu’il faut changer"
        ),
    ));
    choices
}

/// The command a line typed with a slash names, by its id or one of its slash names, in
/// either language.
pub fn command_of(line: &str) -> Option<&'static str> {
    let name = line.trim().trim_start_matches('/').to_lowercase();
    SLASH_NAMES
        .iter()
        .find(|(_, names)| names.contains(&name.as_str()))
        .map(|(id, _)| *id)
}

pub fn slash_parts(line: &str) -> (&str, Option<&str>) {
    match line.split_once(char::is_whitespace) {
        Some((name, args)) => (name, Some(args.trim_start())),
        None => (line, None),
    }
}

/// What a slash command takes after its name, as the menu of `/` hints it.
pub fn slash_argument(id: &str) -> Option<&'static str> {
    Some(match id {
        "engine" | "login" => tr!("[engine]", "[moteur]"),
        "model" => tr!("[model]", "[modèle]"),
        "effort" => tr!("[effort]", "[effort]"),
        "lang" => tr!("[language]", "[langue]"),
        "rename" => tr!("[title]", "[titre]"),
        "btw" => tr!("<question>", "<question>"),
        "add-dir" => tr!("<folder>", "<dossier>"),
        "goal" => tr!(
            "[objective|pause|resume|clear]",
            "[objectif|pause|reprendre|effacer]"
        ),
        "export" => tr!(
            "[path] [--json|--html] [--force]",
            "[chemin] [--json|--html] [--force]"
        ),
        _ => return None,
    })
}

/// The section of the palette a command belongs to, its header shown before the first of
/// them while nothing is typed: the session, what the next turn runs with, what the message
/// may name, the rest, then the custom commands.
pub fn palette_section(id: &str) -> &'static str {
    match id {
        "new" | "resume" | "fork" | "undo" | "redo" | "compact" | "rename" | "goal" | "delete"
        | "diff" | "btw" => {
            tr!("Session", "Session")
        }
        "engine" | "model" | "effort" | "speed" | "plan" | "place" | "add-dir" => {
            tr!("Model & mode", "Modèle et mode")
        }
        "skills" | "agents" | "workers" | "init" | "review" => {
            tr!("Skills & agents", "Compétences et agents")
        }
        _ if id.starts_with("custom:") => tr!("Custom commands", "Commandes personnalisées"),
        _ => tr!("Tools", "Outils"),
    }
}

pub fn value_kind(id: &str) -> Option<PickerKind> {
    Some(match id {
        "engine" => PickerKind::Engine,
        "login" => PickerKind::Login,
        "model" => PickerKind::Model,
        "effort" => PickerKind::Effort,
        "lang" => PickerKind::Lang,
        _ => return None,
    })
}

/// The answers a card offers, as `(label, key, decision, scope)`: the turn and the task
/// only for a card that may be grouped.
pub fn card_answers(card: &Value) -> Vec<(&'static str, char, &'static str, &'static str)> {
    let mut answers = vec![(tr!("Allow", "Autoriser"), tr!('y', 'o'), "allow", "once")];
    if card["groupable"].as_bool().unwrap_or(false) {
        answers.push((tr!("Whole turn", "Tout le tour"), 't', "allow", "turn"));
        answers.push((tr!("Whole task", "Toute la tâche"), 'T', "allow", "task"));
    }
    answers.push((tr!("Deny", "Refuser"), 'n', "deny", "once"));
    answers
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn picker() -> Picker {
        Picker::new(
            PickerKind::Engine,
            "Moteur",
            vec![
                Choice::new("codex", "Codex", ""),
                Choice::new("claude", "Claude Code", ""),
                Choice::new("openrouter", "OpenRouter", ""),
            ],
        )
    }

    #[test]
    fn the_filter_narrows_the_list_and_the_selection_wraps_around() {
        let mut picker = picker();
        picker.step(false);
        assert_eq!(picker.chosen().unwrap().id, "openrouter");
        picker.type_char('C');
        picker.type_char('o');
        let visible: Vec<&str> = picker.visible().iter().map(|c| c.id.as_str()).collect();
        assert_eq!(visible, ["codex", "claude"]);
        picker.step(true);
        assert_eq!(picker.chosen().unwrap().id, "claude");
        picker.type_char('z');
        assert_eq!(picker.chosen(), None);
        picker.erase();
        assert_eq!(picker.chosen().unwrap().id, "codex");
    }

    #[test]
    fn a_card_reaches_the_turn_or_the_task_only_when_it_may_be_grouped() {
        let scopes = |card: Value| -> Vec<&str> {
            card_answers(&card).iter().map(|answer| answer.3).collect()
        };
        assert_eq!(
            scopes(json!({ "groupable": true })),
            ["once", "turn", "task", "once"]
        );
        assert_eq!(scopes(json!({})), ["once", "once"]);
    }

    #[test]
    fn a_slash_line_names_its_command() {
        assert_eq!(command_of("/appliquer"), Some("apply"));
        assert_eq!(command_of("/new"), Some("new"));
        assert_eq!(command_of("/details"), Some("details"));
        assert_eq!(command_of("/tmp/fichier"), None);
        assert_eq!(command_of("/langue"), Some("lang"));
        assert_eq!(command_of("/connexion"), Some("login"));
        assert_eq!(command_of("/login"), Some("login"));
        assert_eq!(command_of("/logout"), Some("logout"));
        assert_eq!(command_of("/deconnexion"), Some("logout"));
        assert_eq!(command_of("/déconnexion"), Some("logout"));
    }

    #[test]
    fn every_command_answers_to_its_names_in_both_languages() {
        use crate::i18n::{with, Lang};
        for lang in [Lang::En, Lang::Fr] {
            with(lang, || {
                for (id, _, hint) in commands() {
                    if hint.starts_with('/') {
                        assert_eq!(command_of(hint), Some(id), "{hint}");
                    }
                    assert_eq!(command_of(id), Some(id));
                }
                for (alias, id) in [
                    ("/new", "new"),
                    ("/nouveau", "new"),
                    ("/clear", "new"),
                    ("/effacer", "new"),
                    ("/resume", "resume"),
                    ("/reprendre", "resume"),
                    ("/sessions", "resume"),
                    ("/fork", "fork"),
                    ("/bifurquer", "fork"),
                    ("/rename", "rename"),
                    ("/renommer", "rename"),
                    ("/diff", "diff"),
                    ("/apply", "apply"),
                    ("/appliquer", "apply"),
                    ("/model", "model"),
                    ("/modele", "model"),
                    ("/models", "model"),
                    ("/engine", "engine"),
                    ("/moteur", "engine"),
                    ("/connect", "login"),
                    ("/signin", "login"),
                    ("/help", "help"),
                    ("/aide", "help"),
                    ("/quit", "quit"),
                    ("/quitter", "quit"),
                    ("/exit", "quit"),
                    ("/speed", "speed"),
                    ("/vitesse", "speed"),
                    ("/details", "details"),
                    ("/lang", "lang"),
                    ("/doctor", "doctor"),
                    ("/diagnostic", "doctor"),
                    ("/status", "status"),
                    ("/etat", "status"),
                    ("/update", "update"),
                    ("/upgrade", "update"),
                    ("/maj", "update"),
                    ("/état", "status"),
                    ("/langue", "lang"),
                    ("/plan", "plan"),
                    ("/skills", "skills"),
                    ("/agents", "agents"),
                    ("/competences", "skills"),
                    ("/compétences", "skills"),
                    ("/init", "init"),
                    ("/review", "review"),
                    ("/revue", "review"),
                    ("/export", "export"),
                    ("/exporter", "export"),
                    ("/mcp", "mcp"),
                    ("/mcps", "mcps"),
                    ("/ps", "ps"),
                    ("/taches", "ps"),
                    ("/tâches", "ps"),
                    ("/sidebar", "sidebar"),
                    ("/panneau", "sidebar"),
                    ("/theme", "theme"),
                    ("/config", "config"),
                    ("/réglages", "config"),
                    ("/reglages", "config"),
                    ("/thème", "theme"),
                    ("/density", "density"),
                    ("/densité", "density"),
                    ("/densite", "density"),
                ] {
                    assert_eq!(command_of(alias), Some(id), "{alias}");
                }
                assert_eq!(command_of("/mode"), None);
            });
        }
        let hints = |lang| with(lang, || commands().iter().map(|c| c.2).collect::<Vec<_>>());
        // The menu names a command the same in every language: only its description changes.
        let slash = |lang| -> Vec<&str> {
            let hints: Vec<&str> = hints(lang);
            hints
                .into_iter()
                .filter(|hint| hint.starts_with('/'))
                .collect()
        };
        assert_eq!(slash(Lang::En), slash(Lang::Fr));
        assert!(hints(Lang::Fr).contains(&"/status") && !hints(Lang::Fr).contains(&"/etat"));
    }

    #[test]
    fn the_palette_goes_from_the_session_to_the_turn_then_the_rest() {
        let ids: Vec<&str> = commands().iter().map(|command| command.0).collect();
        assert_eq!(
            ids,
            [
                "new", "resume", "fork", "undo", "redo", "compact", "rename", "goal", "btw",
                "delete", "diff", "engine", "model", "effort", "speed", "plan", "place", "add-dir",
                "skills", "agents", "workers", "init", "review", "apply", "details", "sidebar",
                "find", "copy", "export", "login", "logout", "lang", "config", "theme", "vim",
                "density", "doctor", "status", "update", "mcp", "mcps", "rules", "ps", "editor",
                "help", "quit"
            ]
        );
        let hint = |lang, id| {
            crate::i18n::with(lang, || {
                commands()
                    .into_iter()
                    .find(|command| command.0 == id)
                    .map(|command| command.2)
            })
        };
        assert_eq!(hint(crate::i18n::Lang::En, "plan"), Some("/plan"));
        assert_eq!(hint(crate::i18n::Lang::Fr, "skills"), Some("$"));
    }
}
