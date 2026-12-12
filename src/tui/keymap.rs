//! Shortcuts for commands, editing and shared navigation.
use super::paste;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers as Mods};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Commands,
    CycleMode,
    Sidebar,
    Details,
    Find,
    Editor,
    CycleEffort,
    Command(&'static str),
    MoreOutput,
    Follow,
    Interrupt,
    QuitEmpty,
    Cancel,
    Submit,
    Complete,
    ReopenMention,
    Force,
    Newline,
    Clipboard,
    History,
    Undo,
    Redo,
    Kill,
    Yank,
    ClearDraft,
    DeleteWord,
    Backspace,
    Delete,
    WordLeft,
    WordRight,
    Left,
    Right,
    Home,
    End,
    Up,
    Down,
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
    SessionSort,
    SessionTree,
    SessionPreview,
    SessionRename,
    SessionFolders,
    SessionArchiveFilter,
    SessionArchiveToggle,
    SessionDelete,
    ModelFavorite,
    QuestionNext,
    QuestionPrevious,
    QuestionCheck,
    DiffPreviousHunk,
    DiffNextHunk,
    ReportClose,
    CardDetails,
    CardDenyNote,
    CardAllowProject,
    FileRange,
    ShellMode,
    AgentInterrupt,
    FocusConversation,
    FocusPrompt,
    FocusNext,
    FocusPrevious,
    FocusQuote,
    ReaderSearch,
    ReaderWrap,
    ReaderRaw,
}

use Action::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Shared,
    Session,
    Model,
    Question,
    Diff,
    Report,
    Card,
    FileMention,
    Composer,
    Agent,
    /// The focus is on the conversation, an item framed.
    Conversation,
    /// A message opened in the reader.
    Reader,
}

/// The groups the help lists the keys in, as Grok's shortcuts do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Essentials,
    Input,
    Conversation,
    Lists,
    Commands,
}

impl Category {
    pub const ALL: [Category; 5] = [
        Category::Essentials,
        Category::Input,
        Category::Conversation,
        Category::Lists,
        Category::Commands,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Category::Essentials => tr!("Essentials", "Essentiel"),
            Category::Input => tr!("Input", "Saisie"),
            Category::Conversation => tr!("Conversation", "Conversation"),
            Category::Lists => tr!("Lists, cards and viewers", "Listes, cartes et visionneuses"),
            Category::Commands => tr!("Commands", "Commandes"),
        }
    }
}

impl Action {
    /// The help's group of the action.
    pub fn category(self) -> Category {
        match self {
            Submit | Newline | Cancel | Commands | CycleMode | Interrupt | QuitEmpty | Details
            | Sidebar => Category::Essentials,
            MoreOutput | Find | Follow | ScrollUp | ScrollDown | PageUp | PageDown
            | FocusConversation | FocusPrompt | FocusNext | FocusPrevious | FocusQuote => {
                Category::Conversation
            }
            Command(_) => Category::Commands,
            _ => match self.scope() {
                Scope::Shared | Scope::Composer | Scope::FileMention => Category::Input,
                _ => Category::Lists,
            },
        }
    }

    fn scope(self) -> Scope {
        match self {
            SessionSort | SessionTree | SessionPreview | SessionRename | SessionFolders
            | SessionArchiveFilter | SessionArchiveToggle | SessionDelete => Scope::Session,
            ModelFavorite => Scope::Model,
            QuestionNext | QuestionPrevious | QuestionCheck => Scope::Question,
            DiffPreviousHunk | DiffNextHunk => Scope::Diff,
            ReportClose => Scope::Report,
            CardDetails | CardDenyNote | CardAllowProject => Scope::Card,
            FileRange => Scope::FileMention,
            ShellMode | FocusConversation => Scope::Composer,
            AgentInterrupt => Scope::Agent,
            FocusPrompt | FocusNext | FocusPrevious | FocusQuote => Scope::Conversation,
            ReaderSearch | ReaderWrap | ReaderRaw => Scope::Reader,
            _ => Scope::Shared,
        }
    }

    fn conflicts_with(self, other: Self) -> bool {
        let scopes = (self.scope(), other.scope());
        if scopes.0 == scopes.1 {
            return true;
        }
        let (shared, scoped) = match scopes {
            (Scope::Shared, _) => (self, other),
            (_, Scope::Shared) => (other, self),
            _ => return false,
        };
        // These shared actions have no effect in the corresponding picker or card.
        !matches!(
            (shared, scoped),
            (End, SessionPreview)
                | (History, SessionRename)
                | (CycleEffort, SessionArchiveFilter)
                | (Home, SessionArchiveToggle)
                | (Complete | CycleMode, SessionFolders)
                | (Complete, QuestionNext)
                | (CycleMode, QuestionPrevious)
                // The conversation takes the focus from an empty composer with no menu
                // open, where there is nothing to complete.
                | (Complete, FocusConversation)
        )
    }
}

type Binding = (
    &'static str,
    Action,
    &'static [&'static str],
    fn() -> &'static str,
);

macro_rules! bindings {
    ($($id:literal => $action:expr, [$($key:literal),*], $en:literal, $fr:literal;)*) => {
        const BINDINGS: &[Binding] = &[$(($id, $action, &[$($key),*], || tr!($en, $fr)),)*];
    };
}

bindings! {
    "submit" => Submit, ["enter"], "Send, or queue during a turn", "Envoyer, ou mettre en file";
    "force" => Force, ["ctrl+enter", "ctrl+shift+enter"], "Interrupt and send now", "Interrompre et envoyer";
    "newline" => Newline, ["shift+enter", "alt+enter", "ctrl+j"], "Insert a new line", "Insérer une nouvelle ligne";
    "cancel" => Cancel, ["esc"], "Interrupt or close", "Interrompre ou fermer";
    "commands" => Commands, ["ctrl+p"], "Open commands", "Ouvrir les commandes";
    "plan" => CycleMode, ["shift+tab"], "Cycle permission modes", "Défiler entre les modes de permissions";
    "sidebar" => Sidebar, ["ctrl+b"], "Show or hide the sidebar", "Afficher ou masquer le panneau";
    "details" => Details, ["ctrl+o"], "Expand or collapse tools", "Déplier ou replier les outils";
    "more_output" => MoreOutput, ["ctrl+shift+o"], "Show the full tool output", "Afficher toute la sortie de l’outil";
    "find" => Find, ["f3"], "Find in session", "Chercher dans la session";
    "editor" => Editor, ["ctrl+g"], "Open the draft in an editor", "Ouvrir le brouillon dans un éditeur";
    "cycle_effort" => CycleEffort, ["ctrl+t"], "Cycle reasoning effort", "Changer d’effort de raisonnement";
    "clipboard_image" => Clipboard, ["ctrl+v"], "Paste a clipboard image", "Coller une image du presse-papiers";
    "history" => History, ["ctrl+r"], "Search message history", "Chercher dans l’historique";
    "interrupt_or_quit" => Interrupt, ["ctrl+c"], "Interrupt, then twice to quit", "Interrompre, puis deux fois pour quitter";
    "quit_empty" => QuitEmpty, ["ctrl+d"], "Quit on an empty draft", "Quitter si la saisie est vide";
    "follow" => Follow, ["ctrl+end"], "Follow the conversation", "Suivre la conversation";
    "scroll_up" => ScrollUp, ["ctrl+up"], "Scroll up one row", "Monter d’une ligne";
    "scroll_down" => ScrollDown, ["ctrl+down"], "Scroll down one row", "Descendre d’une ligne";
    "page_up" => PageUp, ["pageup"], "Scroll up a page", "Monter d’une page";
    "page_down" => PageDown, ["pagedown"], "Scroll down a page", "Descendre d’une page";
    "up" => Up, ["up"], "Move up or recall an older draft", "Monter ou rappeler un ancien brouillon";
    "down" => Down, ["down"], "Move down or recall a newer draft", "Descendre ou rappeler un brouillon plus récent";
    "left" => Left, ["left"], "Move left", "Aller à gauche";
    "right" => Right, ["right"], "Move right", "Aller à droite";
    "word_left" => WordLeft, ["ctrl+left"], "Move left one word", "Aller au mot précédent";
    "word_right" => WordRight, ["ctrl+right"], "Move right one word", "Aller au mot suivant";
    "line_start" => Home, ["home", "ctrl+a"], "Move to the line start", "Aller au début de la ligne";
    "line_end" => End, ["end", "ctrl+e"], "Move to the line end", "Aller à la fin de la ligne";
    "undo" => Undo, ["ctrl+z"], "Undo draft edits", "Annuler la saisie";
    "redo" => Redo, ["ctrl+shift+z", "alt+z"], "Redo draft edits", "Rétablir la saisie";
    "cut_to_line_end" => Kill, ["ctrl+k"], "Cut to the line end", "Couper jusqu’à la fin de la ligne";
    "paste_cut" => Yank, ["ctrl+y"], "Paste cut text / copy the sign-in code", "Recoller le texte coupé / copier le code de connexion";
    "clear_draft" => ClearDraft, ["ctrl+u", "alt+delete"], "Clear the draft", "Effacer la saisie";
    "delete_word" => DeleteWord, ["ctrl+w", "ctrl+backspace", "alt+backspace"], "Delete the preceding word", "Effacer le mot précédent";
    "backspace" => Backspace, ["backspace"], "Delete the preceding character", "Effacer le caractère précédent";
    "delete" => Delete, ["delete"], "Delete the next character", "Effacer le caractère suivant";
    "complete" => Complete, ["tab"], "Complete a name / move to the next option", "Compléter un nom / passer à l’option suivante";
    "reopen_mention" => ReopenMention, ["ctrl+space"], "Reopen the list of an @ or $ word", "Rouvrir la liste d’un mot en @ ou $";
    "file_range" => FileRange, ["#", "shift+#"], "Append a line range to the selected file", "Ajouter des lignes au fichier sélectionné";
    "shell_mode" => ShellMode, ["!", "shift+!"], "Enter shell mode on an empty draft", "Passer en mode shell sur une saisie vide";
    "session_sort" => SessionSort, ["ctrl+s"], "Change session sort order", "Changer le tri des sessions";
    "session_tree" => SessionTree, ["ctrl+f"], "Toggle the fork tree", "Afficher ou masquer l’arbre des bifurcations";
    "session_preview" => SessionPreview, ["ctrl+e"], "Preview the selected session", "Afficher l’aperçu de la session sélectionnée";
    "session_rename" => SessionRename, ["ctrl+r"], "Rename the selected session", "Renommer la session sélectionnée";
    "session_folders" => SessionFolders, ["tab", "shift+tab"], "Toggle the resume picker’s folders", "Alterner entre les dossiers dans la reprise";
    "session_archive_filter" => SessionArchiveFilter, ["ctrl+t"], "Switch between active and archived sessions", "Alterner entre les sessions actives et archivées";
    "session_archive_toggle" => SessionArchiveToggle, ["ctrl+a"], "Archive or restore the selected session", "Archiver ou restaurer la session sélectionnée";
    "session_delete" => SessionDelete, ["ctrl+x"], "Delete the selected session", "Supprimer la session sélectionnée";
    "model_favorite" => ModelFavorite, ["ctrl+f"], "Toggle the selected model as a favorite", "Ajouter ou retirer le modèle des favoris";
    "card_details" => CardDetails, ["ctrl+f"], "Open full permission details", "Afficher les détails complets de l’autorisation";
    "card_deny_note" => CardDenyNote, ["ctrl+n"], "Deny with a note", "Refuser avec une note";
    "card_allow_project" => CardAllowProject, ["p"], "Allow for this project", "Autoriser pour ce projet";
    "question_next" => QuestionNext, ["tab"], "Next question", "Question suivante";
    "question_previous" => QuestionPrevious, ["shift+tab"], "Previous question / edit from review", "Question précédente / modifier depuis la relecture";
    "question_check" => QuestionCheck, ["space"], "Check a question’s option", "Cocher une option de la question";
    "diff_previous_hunk" => DiffPreviousHunk, ["["], "Previous diff hunk", "Bloc précédent du diff";
    "diff_next_hunk" => DiffNextHunk, ["]"], "Next diff hunk", "Bloc suivant du diff";
    "focus_conversation" => FocusConversation, ["tab"], "Move the focus to the conversation (empty draft)", "Passer le focus à la conversation (saisie vide)";
    "focus_prompt" => FocusPrompt, ["space"], "Give the focus back to the composer", "Rendre le focus à la saisie";
    "focus_next" => FocusNext, ["j"], "Focus the next item of the conversation", "Aller à l’élément suivant de la conversation";
    "focus_previous" => FocusPrevious, ["k"], "Focus the previous item of the conversation", "Aller à l’élément précédent de la conversation";
    "focus_quote" => FocusQuote, ["ctrl+l"], "Quote the focused item in the draft", "Citer l’élément sélectionné dans la saisie";
    "reader_search" => ReaderSearch, ["/"], "Search the message open in the reader", "Chercher dans le message ouvert";
    "reader_wrap" => ReaderWrap, ["w"], "Wrap long lines in the reader, or not", "Replier ou non les lignes longues du lecteur";
    "reader_raw" => ReaderRaw, ["r"], "Show the reader's Markdown as written", "Afficher le Markdown du lecteur tel qu’écrit";
    "new" => Command("new"), [], "New session", "Nouvelle session";
    "resume" => Command("resume"), [], "Resume a session", "Reprendre une session";
    "fork" => Command("fork"), [], "Fork the session", "Bifurquer la session";
    "turn_undo" => Command("undo"), [], "Undo the last turn", "Annuler le dernier tour";
    "turn_redo" => Command("redo"), [], "Restore an undone turn", "Rétablir un tour annulé";
    "compact" => Command("compact"), [], "Compact context", "Compacter le contexte";
    "rename" => Command("rename"), [], "Rename the current session", "Renommer la session en cours";
    "diff" => Command("diff"), [], "Show task changes", "Voir les changements de la tâche";
    "engine" => Command("engine"), [], "Choose an engine", "Choisir un moteur";
    "model" => Command("model"), [], "Choose a model", "Choisir un modèle";
    "effort" => Command("effort"), [], "Choose reasoning effort", "Choisir l’effort de raisonnement";
    "speed" => Command("speed"), [], "Choose model speed", "Choisir la vitesse du modèle";
    "mode" => Command("mode"), [], "Choose a permission mode", "Choisir un mode de permissions";
    "skills" => Command("skills"), [], "Skills and agents", "Compétences et agents";
    "agents" => Command("agents"), [], "List the session’s sub-agents", "Lister les sous-agents de la session";
    "workers" => Command("workers"), [], "View writing workers and plan controls", "Voir les travailleurs et les commandes de leur plan";
    "agent_interrupt" => AgentInterrupt, ["ctrl+x"], "Interrupt the selected sub-agent", "Interrompre le sous-agent sélectionné";
    "init" => Command("init"), [], "Write project instructions", "Écrire les consignes du projet";
    "review" => Command("review"), [], "Review changes", "Examiner les changements";
    "apply" => Command("apply"), [], "Apply the changes", "Appliquer les changements";
    "copy" => Command("copy"), [], "Copy the last answer", "Copier la dernière réponse";
    "export" => Command("export"), [], "Export the session", "Exporter la session";
    "login" => Command("login"), [], "Sign in to a provider", "Se connecter à un fournisseur";
    "logout" => Command("logout"), [], "Sign out of a provider", "Se déconnecter d’un fournisseur";
    "lang" => Command("lang"), [], "Choose a language", "Choisir la langue";
    "config" => Command("config"), [], "Display settings", "Réglages d’affichage";
    "theme" => Command("theme"), [], "Choose a theme", "Choisir le thème";
    "density" => Command("density"), [], "Choose how many steps show", "Choisir la densité des étapes";
    "doctor" => Command("doctor"), [], "Diagnosis", "Diagnostic";
    "status" => Command("status"), [], "Show session status", "Afficher l’état de la session";
    "mcp" => Command("mcp"), [], "Show MCP servers", "Afficher les serveurs MCP";
    "mcps" => Command("mcps"), [], "Manage MCP servers", "Gérer les serveurs MCP";
    "rules" => Command("rules"), [], "Show project approval rules", "Afficher les règles d’autorisation du projet";
    "ps" => Command("ps"), [], "Show background jobs", "Afficher les tâches en arrière-plan";
    "report_close" => ReportClose, ["q"], "Close the status or diagnosis report", "Fermer le rapport d’état ou de diagnostic";
    "help" => Command("help"), [], "Help and shortcuts", "Aide et raccourcis";
    "quit" => Command("quit"), [], "Quit", "Quitter";
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord(KeyCode, Mods);

impl Chord {
    fn of(key: KeyEvent) -> Self {
        match key.code {
            KeyCode::BackTab => Self(KeyCode::Tab, key.modifiers | Mods::SHIFT),
            KeyCode::Char(ch) => Self(KeyCode::Char(ch.to_ascii_lowercase()), key.modifiers),
            code => Self(code, key.modifiers),
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let text = text.to_lowercase();
        let (prefix, token) = text.rsplit_once('+').unwrap_or(("", &text));
        let mut mods = Mods::NONE;
        if !prefix.is_empty() {
            for name in prefix.split('+') {
                let modifier = match name {
                    "ctrl" => Mods::CONTROL,
                    "shift" | "maj" => Mods::SHIFT,
                    "alt" => Mods::ALT,
                    _ => return None,
                };
                if mods.contains(modifier) {
                    return None;
                }
                mods |= modifier;
            }
        } else if text.starts_with('+') {
            return None;
        }
        let code = match token {
            "enter" | "entrée" => KeyCode::Enter,
            "esc" | "échap" => KeyCode::Esc,
            "tab" => KeyCode::Tab,
            "backspace" | "retour arrière" => KeyCode::Backspace,
            "delete" | "suppr" => KeyCode::Delete,
            "insert" | "inser" => KeyCode::Insert,
            "home" | "début" => KeyCode::Home,
            "end" | "fin" => KeyCode::End,
            "pageup" | "pgup" | "pg préc" => KeyCode::PageUp,
            "pagedown" | "pgdn" | "pg suiv" => KeyCode::PageDown,
            "left" | "←" => KeyCode::Left,
            "right" | "→" => KeyCode::Right,
            "up" | "↑" => KeyCode::Up,
            "down" | "↓" => KeyCode::Down,
            "space" | "espace" => KeyCode::Char(' '),
            "plus" => KeyCode::Char('+'),
            token if token.len() == 1 && token.as_bytes()[0].is_ascii_graphic() => {
                KeyCode::Char(char::from(token.as_bytes()[0]))
            }
            token => {
                let number = token.strip_prefix('f')?.parse().ok()?;
                if !(1..=24).contains(&number) {
                    return None;
                }
                KeyCode::F(number)
            }
        };
        Some(Self(code, mods))
    }

    fn label(self) -> String {
        let Self(code, mods) = self;
        let mut text = String::new();
        for (modifier, label) in [
            (Mods::CONTROL, "ctrl+"),
            (Mods::ALT, "alt+"),
            (Mods::SHIFT, tr!("shift+", "maj+")),
        ] {
            if mods.contains(modifier) {
                text.push_str(label);
            }
        }
        match code {
            KeyCode::F(number) => text.push_str(&format!("F{number}")),
            KeyCode::Char(' ') => text.push_str(tr!("space", "espace")),
            KeyCode::Char(ch) => text.push(ch),
            other => text.push_str(match other {
                KeyCode::Enter => tr!("enter", "entrée"),
                KeyCode::Esc => tr!("esc", "échap"),
                KeyCode::Tab => "tab",
                KeyCode::Backspace => tr!("backspace", "retour arrière"),
                KeyCode::Delete => tr!("delete", "suppr"),
                KeyCode::Insert => tr!("insert", "inser"),
                KeyCode::Home => tr!("home", "début"),
                KeyCode::End => tr!("end", "fin"),
                KeyCode::PageUp => tr!("pgup", "pg préc"),
                KeyCode::PageDown => tr!("pgdn", "pg suiv"),
                KeyCode::Left => "←",
                KeyCode::Right => "→",
                KeyCode::Up => "↑",
                KeyCode::Down => "↓",
                _ => unreachable!("a configured key always has a label"),
            }),
        }
        text
    }

    fn event(self) -> KeyEvent {
        let Self(code, mods) = self;
        let code = if code == KeyCode::Tab && mods.contains(Mods::SHIFT) {
            KeyCode::BackTab
        } else {
            code
        };
        KeyEvent::new(code, mods)
    }

    /// What a legacy input stream can deliver for keys which share a control byte.
    fn legacy(self) -> Self {
        let Self(code, mods) = self;
        let ctrl = mods.contains(Mods::CONTROL);
        let alt = mods & Mods::ALT;
        match code {
            KeyCode::Enter => Self(KeyCode::Enter, alt),
            KeyCode::Tab => Self(KeyCode::Tab, mods - Mods::CONTROL),
            KeyCode::Esc => Self(KeyCode::Esc, alt),
            KeyCode::Backspace => Self(KeyCode::Backspace, alt),
            KeyCode::Char(ch) if ctrl => {
                let code = match ch {
                    'i' => KeyCode::Tab,
                    'm' => KeyCode::Enter,
                    '[' | '3' => KeyCode::Esc,
                    'h' | '8' | '?' => KeyCode::Backspace,
                    '@' | '2' => KeyCode::Char(' '),
                    '\\' => KeyCode::Char('4'),
                    ']' => KeyCode::Char('5'),
                    '^' => KeyCode::Char('6'),
                    '_' | '/' => KeyCode::Char('7'),
                    ch if ch.is_ascii_lowercase() || ch == ' ' => code,
                    _ => return Self(code, alt),
                };
                let control = if matches!(code, KeyCode::Char(_)) {
                    Mods::CONTROL
                } else {
                    Mods::NONE
                };
                Self(code, alt | control)
            }
            KeyCode::Char(ch) if !ch.is_ascii_alphabetic() => Self(code, alt),
            _ => self,
        }
    }
}

pub type Overrides = BTreeMap<String, Option<Chord>>;

pub fn override_key(action: &str, key: &str) -> Result<Option<Chord>, &'static str> {
    if !BINDINGS.iter().any(|binding| binding.0 == action) {
        return Err(tr!("unknown action", "action inconnue"));
    }
    if key.is_empty() {
        return Ok(None);
    }
    Chord::parse(key).map(Some).ok_or_else(|| {
        tr!(
            "unrecognized key or modifier",
            "touche ou modificateur inconnu"
        )
    })
}

struct Entry {
    binding: &'static Binding,
    defaults: Vec<Chord>,
    active: Vec<Chord>,
    custom: bool,
}

pub struct Keys {
    entries: Vec<Entry>,
    legacy: bool,
}

impl Keys {
    pub fn new(overrides: &Overrides) -> Self {
        Self {
            entries: BINDINGS
                .iter()
                .map(|binding| {
                    let defaults: Vec<_> = binding
                        .2
                        .iter()
                        .map(|key| Chord::parse(key).expect("default shortcut"))
                        .collect();
                    let custom = overrides.get(binding.0);
                    let active = match custom {
                        Some(key) => key.iter().copied().collect(),
                        None => defaults.clone(),
                    };
                    Entry {
                        binding,
                        defaults,
                        active,
                        custom: custom.is_some(),
                    }
                })
                .collect(),
            legacy: false,
        }
    }

    pub fn set_terminal(&mut self, legacy: bool) -> Result<(), String> {
        self.validate(legacy)?;
        self.legacy = legacy;
        Ok(())
    }

    /// The terminal sends keys that share a control byte alike (Ctrl+Enter as Enter or
    /// Ctrl+J): it did not take the keyboard enhancement orcli asked for.
    pub fn legacy(&self) -> bool {
        self.legacy
    }

    pub fn validate(&self, legacy: bool) -> Result<(), String> {
        for (at, entry) in self.entries.iter().enumerate() {
            for &key in &entry.active {
                for other in &self.entries[at + 1..] {
                    if !entry.binding.1.conflicts_with(other.binding.1) {
                        continue;
                    }
                    let same = |other_key: &Chord| {
                        *other_key == key
                            || (legacy
                                && ((entry.custom && key.legacy() != key)
                                    || (other.custom && other_key.legacy() != *other_key))
                                && other_key.legacy() == key.legacy())
                    };
                    if other.active.iter().any(same) {
                        let (first, second) = (entry.binding.0, other.binding.0);
                        let key = key.label();
                        let reason = if legacy {
                            tr!(
                                "this terminal cannot distinguish the bindings",
                                "ce terminal ne distingue pas ces raccourcis"
                            )
                        } else {
                            tr!(
                                "the same key is bound twice",
                                "la même touche est attribuée deux fois"
                            )
                        };
                        return Err(trf!(
                            "{first} and {second} ({key}): {reason}",
                            "{first} et {second} ({key}) : {reason}"
                        ));
                    }
                }
            }
        }
        for entry in self.entries.iter().filter(|entry| entry.custom) {
            for &key in &entry.active {
                let ambiguous = legacy && key.legacy() != key;
                // Windows reports AltGr as Ctrl+Alt. Those chords can be ordinary text.
                let altgr = cfg!(windows)
                    && matches!(key.0, KeyCode::Char(_))
                    && key.1.contains(Mods::CONTROL | Mods::ALT);
                if ambiguous || altgr {
                    let action = entry.binding.0;
                    let key = key.label();
                    let reason = if altgr {
                        tr!(
                            "Windows may report this key as AltGr text",
                            "Windows peut signaler cette touche comme du texte AltGr"
                        )
                    } else {
                        tr!(
                            "this terminal cannot report the key separately",
                            "ce terminal ne peut pas signaler cette touche séparément"
                        )
                    };
                    return Err(trf!(
                        "{action} ({key}): {reason}",
                        "{action} ({key}) : {reason}"
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn action(&self, raw: KeyEvent) -> Option<Action> {
        self.action_in(Scope::Shared, raw)
    }

    pub fn action_in(&self, scope: Scope, raw: KeyEvent) -> Option<Action> {
        let key = if paste::altgr(&raw) {
            // Windows can produce the literal range marker through AltGr.
            if scope == Scope::FileMention && raw.code == KeyCode::Char('#') {
                Chord(KeyCode::Char('#'), Mods::NONE)
            } else {
                return None;
            }
        } else {
            Chord::of(raw)
        };
        let find = |scope| {
            self.entries
                .iter()
                .find(|entry| entry.binding.1.scope() == scope && entry.active.contains(&key))
                .map(|entry| entry.binding.1)
        };
        find(scope).or_else(|| find(Scope::Shared))
    }

    pub fn removed_in(&self, scope: Scope, raw: KeyEvent) -> bool {
        let key = Chord::of(raw);
        // A replaced bare character is still available for text entry in the question.
        if matches!(key, Chord(KeyCode::Char(_), Mods::NONE)) {
            return false;
        }
        self.entries.iter().any(|entry| {
            let context = entry.binding.1.scope();
            (context == scope || context == Scope::Shared)
                && entry.custom
                && entry.defaults.contains(&key)
        })
    }

    /// Dialogs share navigation and editing bindings. Translate an override to the
    /// default meaning the dialog accepts, leaving ordinary text and its modifiers intact.
    pub fn dialog(&self, action: Option<Action>, raw: KeyEvent) -> KeyEvent {
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| Some(entry.binding.1) == action)
        else {
            return raw;
        };
        if !entry.custom {
            return raw;
        }
        entry.defaults.first().map_or_else(
            || KeyEvent::new(KeyCode::Null, Mods::NONE),
            |key| key.event(),
        )
    }

    /// The key event of `action`'s first key, as if it were pressed.
    pub fn event(&self, action: Action) -> Option<KeyEvent> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.binding.1 == action)?;
        entry.active.first().map(|key| key.event())
    }

    pub fn label(&self, action: Action) -> Option<String> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.binding.1 == action)?;
        self.first_label(entry)
    }

    pub fn command_hint(&self, id: &str, hint: &str) -> String {
        let Some(entry) = self.entries.iter().find(|entry| match entry.binding.1 {
            Command(command) => command == id,
            Undo | Redo | CycleMode => false,
            _ => entry.binding.0 == id,
        }) else {
            return hint.to_owned();
        };
        match self.first_label(entry) {
            Some(key) if hint.starts_with('/') => format!("{hint} · {key}"),
            Some(key) => key,
            None if !entry.defaults.is_empty() && !hint.starts_with('/') => format!("/{id}"),
            None => hint.to_owned(),
        }
    }

    fn first_label(&self, entry: &Entry) -> Option<String> {
        entry
            .active
            .iter()
            .find(|key| self.distinct(**key))
            .map(|key| key.label())
    }

    fn distinct(&self, key: Chord) -> bool {
        !self.legacy || key.legacy() == key
    }

    pub fn help<'a>(
        &'a self,
        available: impl Fn(Action) -> bool + 'a,
    ) -> impl Iterator<Item = (Category, String, String, &'static str)> + 'a {
        self.entries
            .iter()
            .filter(move |entry| {
                (!entry.active.is_empty() || entry.custom) && available(entry.binding.1)
            })
            .map(|entry| {
                let (id, _, _, description) = *entry.binding;
                let keys = entry
                    .active
                    .iter()
                    .copied()
                    .filter(|key| self.distinct(*key))
                    .map(|key| super::modal::hint_key(&key.label()))
                    .collect::<Vec<_>>();
                // The keys as Grok writes them (`Shift+Enter / Alt+Enter`), and what the
                // action does, without its id: the configuration's name for it.
                let label = match (entry.active.is_empty(), keys.is_empty()) {
                    (true, _) => tr!("unbound", "sans raccourci").to_owned(),
                    (_, true) => tr!("unavailable here", "indisponible ici").to_owned(),
                    _ => keys.join(" / "),
                };
                (
                    entry.binding.1.category(),
                    label,
                    description().to_owned(),
                    id,
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_and_question_bindings_override_their_own_keys_only() {
        let keys = Keys::new(&Overrides::from([
            (
                "session_preview".into(),
                override_key("session_preview", "f7").unwrap(),
            ),
            (
                "question_previous".into(),
                override_key("question_previous", "f7").unwrap(),
            ),
            (
                "question_check".into(),
                override_key("question_check", "").unwrap(),
            ),
        ]));
        keys.validate(false).unwrap();
        let f7 = KeyEvent::new(KeyCode::F(7), Mods::NONE);
        assert_eq!(keys.action(f7), None);
        assert_eq!(keys.action_in(Scope::Session, f7), Some(SessionPreview));
        assert_eq!(keys.action_in(Scope::Question, f7), Some(QuestionPrevious));
        let ctrl_e = KeyEvent::new(KeyCode::Char('e'), Mods::CONTROL);
        assert_eq!(keys.action(ctrl_e), Some(End));
        let back_tab = KeyEvent::new(KeyCode::BackTab, Mods::SHIFT);
        assert_eq!(keys.action(back_tab), Some(CycleMode));
        let space = KeyEvent::new(KeyCode::Char(' '), Mods::NONE);
        assert_eq!(keys.action_in(Scope::Question, space), None);
        assert!(!keys.removed_in(Scope::Question, space));
        assert!(keys
            .help(|_| true)
            .any(|(category, key, what, _)| category == Category::Lists
                && key == "F7"
                && what.contains("aperçu de la session")));
    }

    #[test]
    fn legacy_terminals_refuse_control_keys_that_alias_navigation() {
        let keys = Keys::new(&Overrides::from([(
            "commands".to_owned(),
            override_key("commands", "ctrl+i").unwrap(),
        )]));
        assert!(keys.validate(false).is_ok());
        let conflict = keys.validate(true).unwrap_err();
        assert!(
            conflict.contains("commands")
                && conflict.contains("complete")
                && conflict.contains("terminal")
        );
    }
}
