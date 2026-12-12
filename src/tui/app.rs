//! The state of the interface and what changes it: a key, something the daemon pushed,
//! the answer to a call. Calls to the daemon run on their own thread and answer with a
//! message, so the screen never waits for the harness.
mod slash;

use super::activity::{self, Activity};
use super::attachment;
use super::catalog::{self, Catalog};
use super::chrome::{self, Alert};
use super::dialog::{
    self, ArgumentRequest, Choice, Confirmation, DeviceCode, Dialog, EndpointForm, EndpointModels,
    EndpointStep, OpenRouterConnect, OpenRouterSelection, Picker, PickerKind, Report, SignIn,
    SignInKind,
};
use super::editor::Editor;
use super::files;
use super::keymap::{self, Action as KeyAction};
use super::markdown;
use super::mcp_panel::{self, McpKey, McpStart, Mcps, Server, MCP_PROBES};
use super::paste::{self, Image};
use super::prompts;
use super::reader::{self, Reader};
use super::sessions::{self, Past, Resume};
use super::status::{self, StatusRead, StatusReport};
use super::theme::{self, Family};
use super::transcript::{self, Action, Anchor, Head, Item, Outcome, Rows, Target, Transcript};
use crate::config::{self, ProjectSystem};
use crate::daemon::{Daemon, Incoming};
use crate::i18n::{self, Lang};
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

const OPENROUTER: &str = "openrouter";
const OPENAI_COMPATIBLE: &str = "openai-compatible";

/// OpenRouter's public Intelligence Index ranking. It is optional enrichment of
/// the harness catalog and does not receive a key or any session information.
fn openrouter_frontier() -> Vec<String> {
    let response = std::process::Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--fail",
            "--proto",
            "=https",
            "--max-time",
            "2",
            "--max-filesize",
            "1048576",
            "https://openrouter.ai/api/v1/models?sort=intelligence-high-to-low&supported_parameters=tools&limit=32",
        ])
        .output();
    response
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice::<Value>(&output.stdout).ok())
        .and_then(|value| {
            Some(
                value["data"]
                    .as_array()?
                    .iter()
                    .take(32)
                    .filter_map(|row| row["id"].as_str().map(str::to_owned))
                    .collect(),
            )
        })
        .unwrap_or_default()
}

pub struct Settings {
    pub chrome: chrome::Settings,
    pub folder: PathBuf,
    pub engine: Option<String>,
    pub model: Option<String>,
    /// The reasoning effort; `None`: the model's own default.
    pub effort: Option<String>,
    pub mode: String,
    /// `worktree` or `folder`. `None` until the harness says what the folder gets, unless
    /// the user chose.
    pub placement: Option<String>,
    pub workers: bool,
    /// A past session to open instead of a new one (`orcli resume`).
    pub resume: Option<Resume>,
    /// Where the messages sent are kept across sessions; `None`: this session only.
    pub history: Option<PathBuf>,
    /// Where the engine last used is kept: the next orcli opens on it, and prepares its
    /// session at once. `None`: every session opens on the first engine announced.
    pub last: Option<PathBuf>,
    /// The folder of what the user edits by hand: its `commands/` hold the custom commands.
    pub user: Option<PathBuf>,
}

/// The permission mode with explicit full access within the harness's limits (`--yolo`).
pub const BYPASS: &str = "full";
/// The permission mode that reads and plans, and changes nothing.
pub const PLAN: &str = "plan";

const INIT_PROMPT: &str = "\
Inspect this repository and write or update AGENTS.md at its root. Read any existing
AGENTS.md first and preserve its guidance. Read the README, build and test configuration,
and representative source files to understand how the project actually works.

Write concise, repository-specific guidance for a coding agent: the project layout and
important boundaries, verified setup, lint and test commands (including running a single
test where supported), and conventions that are hard to infer from the code. Fold in
applicable rules from existing project guidance and avoid generic advice. Edit only AGENTS.md.";

/// What a turn that has shown nothing yet is waiting for, read from the task's journal:
/// a first turn spends seconds before the model is even asked.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Phase {
    /// The task is being set up: its worktree, its sandbox.
    Preparing,
    /// The turn is the engine's, which has not said anything yet: its program starts.
    Starting,
    /// The engine is up and the model was asked.
    Model,
}

/// Ticks between two readings of the journal while a turn waits (half a second).
const PHASE_TICKS: usize = 2;

/// The phase of a turn sent at `since_ms`, from the newest events of its task
/// (`harness_journal`): those journaled before it was sent are of an earlier turn.
pub fn phase_of(events: &Value, since_ms: u64) -> Phase {
    let fresh: Vec<&Value> = events
        .as_array()
        .into_iter()
        .flatten()
        .filter(|event| event["tsMs"].as_u64().is_some_and(|at| at >= since_ms))
        .collect();
    let started = fresh
        .iter()
        .filter(|event| event["kind"] == "turn.started")
        .filter_map(|event| event["seq"].as_u64())
        .max();
    let Some(started) = started else {
        return Phase::Preparing;
    };
    let engine_spoke = fresh.iter().any(|event| {
        event["seq"].as_u64().is_some_and(|seq| seq > started)
            && event["kind"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("engine."))
    });
    match engine_spoke {
        true => Phase::Model,
        false => Phase::Starting,
    }
}

/// Where the next first message of an engine goes, derived from the reads of its sign-in
/// (`App::destination`): resolved only once every read it depends on answered.
#[derive(Debug, Clone, PartialEq)]
pub enum Destination {
    /// A read it depends on has not answered: nothing starts, prepares or signs in yet.
    Reading,
    /// Its own account, signed in or not (the harness then says why it refuses).
    Own,
    /// The instance of its CLI's login (`claude-cli`), its own account being signed out.
    Cli(String),
    /// A read it depends on failed, as said.
    Failed(String),
}

/// The own account of an engine as one read found it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Own {
    pub connected: bool,
    /// It runs on its CLI's login itself (Codex's default account).
    pub borrowed: bool,
}

/// The reads of an engine's sign-in for one generation: a refresh (`/login`, a sign-in,
/// `/new`) starts the next, and an answer to an earlier one is dropped.
#[derive(Debug, Default, Clone)]
pub struct Login {
    pub generation: u32,
    /// Its own account; `None` while it is read.
    pub own: Option<Result<Own, String>>,
    /// Its CLI's accounts asked in this generation, by instance id: the listing
    /// generation each was asked under, and its read (`None` while out).
    pub cli: HashMap<String, (u32, Option<Result<bool, String>>)>,
}

/// A task the harness set up before the first message (`harness_prepare`): its worktree,
/// its sandbox and its engine's own program are ready when the message comes, as Claude
/// Code's CLI is by the time one has typed. `harness_start` under the same id uses it.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    pub task: String,
    /// What it was prepared for: another engine, instance or placement needs another.
    engine: String,
    instance: Option<String>,
    placement: String,
}

impl Prepared {
    fn is_for(&self, engine: &str, instance: &Option<String>, placement: &Option<String>) -> bool {
        self.engine == engine
            && self.instance == *instance
            && Some(&self.placement) == placement.as_ref()
    }
}

/// A session without a project, as orcharness makes one: a task working in its own
/// folder (`sessions/<task>` in the harness's data, `harness_session_folder`), used when the
/// harness refuses the folder orcli was launched in.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnFolder {
    /// The task the folder is made for: the harness grants it to that task only.
    pub task: String,
    /// Where it is, once the harness made it.
    pub path: Option<String>,
    /// Why the launch folder was refused, as the harness said it.
    pub reason: String,
    /// `harness_session_folder` was asked: the folder may exist in the harness's data.
    asked: bool,
    /// A start was sent there: the folder is a session's, never removed by orcli.
    used: bool,
}

/// The active engine's composer selection while a different one waits for admission.
struct PreviousEngine {
    id: String,
    instance: Option<Option<String>>,
    model: Option<String>,
    effort: Option<String>,
    fast: Option<bool>,
}

/// A call whose answer the interface reads.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    /// The files and folders of this folder, listed outside the interface's thread (`@`).
    Files(PathBuf, String),
    Version,
    Subscribe,
    Status,
    Workers(String),
    WorkerPlan(String),
    Folder,
    Engines,
    /// Whether the account of the engine at this index of `engines` is signed in, for the
    /// generation of its `Login`.
    Account(usize, u32),
    /// Whether the account of an instance that borrows its CLI's login is signed in: its
    /// engine, its id, the listing generation it was asked under, then the generation of
    /// its engine's `Login`.
    CliAccount(String, String, u32, u32),
    /// A task set up ahead of its first message (`harness_prepare`), or one removed.
    Prepare(String),
    DeletePrepared,
    ReadRange(u64),
    /// The last events of the task's journal, while a turn has shown nothing yet.
    Phase(String, u64),
    /// The diagnosis of `/doctor`: every answer it reads, as one object.
    Doctor,
    StatusReport(u64, StatusRead),
    /// The account's quota windows, read once a rate limit notice arrives, for the sidebar.
    Quotas(u64),
    CommandReport(u64, super::reports::Read),
    SideQuestion(u64, String),
    /// The provider instances (`harness_provider_instances`): the API keys kept, the
    /// CLI logins; the `listing_generation` it was asked as.
    Instances(u32),
    /// A sign-in in the browser (`harness_login`) of the box of that attempt
    /// (`SignIn::attempt`): answers once it is over.
    Login(u32),
    /// The page of the sign-in in progress, once the harness has it, for the sign-in box
    /// of that attempt (`SignIn::attempt`).
    LoginUrl(u32),
    /// The page and code of a sign-in by device code, for the sign-in box of that
    /// attempt (`SignIn::attempt`).
    LoginDeviceCode(u32),
    /// The sign-in in progress stopped (Esc).
    LoginCancel,
    /// The code pasted for the sign-in in progress, from the box of that attempt.
    LoginCode(u32),
    /// The sign-in of an agent's providers, in a terminal (OpenCode).
    LoginTerminal,
    LogoutInstances(u32),
    LogoutAccount(u32, String, String),
    Logout,
    /// An API key kept as a new provider instance, from the box of that attempt.
    KeyAdd(u32),
    /// The models of the engine, as the `models_asked`-th request asked them: an older
    /// answer is for another engine or instance.
    Models(u32),
    /// Public preview and instance-scoped catalog for the OpenRouter modal.
    OpenRouterCatalog(u32),
    OpenRouterModels(u32),
    EndpointAdd(u32),
    EndpointModels(u32),
    Start,
    /// The first message's start in the folder of its own made for this task.
    StartOwn(String),
    /// The folder of its own made for this task (`harness_session_folder`).
    SessionFolder(String),
    /// A past session deleted from the resume screen.
    SessionDeleted(String),
    Send,
    SwitchEngine(String, Box<Value>),
    Steer(String),
    UserShell(String),
    Stop,
    Answer,
    PlanDecision(String, String, bool),
    CardPayload(String),
    CardAnswer(String),
    RulesProject(u64),
    Rules(u64, String),
    RuleRevoked(u64, String),
    AgentInterrupted(String),
    /// The files the task changed: an answer for another task than the one open drops.
    Changes(String, Option<i64>),
    Diff(String),
    ForkPoints(String),
    ForkPrompts(String),
    Forked(String, Box<Past>, Option<String>),
    TurnEdit(String, bool),
    EditedTranscript(String, i64, bool),
    EditedChanges(String, i64, bool, Value),
    Compact(String),
    Apply,
    PlaceOptions(PathBuf),
    Worktree(String),
    Goal(String, u32),
    Close,
    /// The `task.created` events of the journal, then its `turn.started` ones, for the
    /// `sessions_asked`-th reading: an older one answers for nobody.
    Created(u32),
    Turns(u32),
    SessionListing(u32, u64),
    SessionTitle(String),
    SessionArchive(bool),
    /// The conversation of a past task, for that task only.
    Transcript(String),
    Export(u32, super::export::Export),
    ReviewChoices(u64, PickerKind),
    Compactions(String),
    SessionPreview(String, u32),
    Resume,
    /// What the task spent and the tools it called, from its journal, for that task only.
    Activity(String),
    /// The servers of the MCP panel and their statuses: `harness_mcp_statuses` for the
    /// task, else the listing (`harness_mcp_servers`).
    McpStatuses(u32),
    /// The project of the session's folder (`harness_project_trust`), whose declarations
    /// the panel lists before the task.
    McpProject(u32, PathBuf),
    /// The listing read in a session for its servers' origins, for that opening.
    McpOrigins(u32),
    /// A connect or disconnect of that server, from the panel: its new status.
    McpSwitch(String),
    /// A probe of that server outside a task (`harness_mcp_probe`), for that opening of
    /// the panel.
    McpProbe(u32, McpKey),
    /// The journal of the task read for its servers' tools, for that opening.
    McpJournal(u32),
    /// That server turned on (`true`) or off in the harness's own file (`harness_mcp_enable`),
    /// asked in that opening of the panel for that engine and task (none).
    McpEnable {
        opening: u32,
        scope: (Option<String>, Option<String>),
        name: String,
        enabled: bool,
    },
    /// That server added to the harness's own file (`harness_mcp_add`).
    McpAdd(String),
    /// That server removed from the harness's own file (`harness_mcp_remove`).
    McpRemove(String, String),
    /// The OAuth sign-in of the MCP server of the box of that attempt (`harness_mcp_login`).
    McpLogin(u32),
    /// Where the OAuth sign-in waiting stands, after a poll or a pasted address.
    McpLoginState(u64),
    /// The OAuth sign-in waiting stopped (Esc).
    McpLoginCancel,
    /// The skills and agents of the folder (`harness_catalog`), and the request it answers
    /// (`catalog_asked`).
    Catalog(u32),
    /// The same from the journal of the task, on a harness without `harness_catalog`.
    CatalogJournal(u32),
    /// The MCP prompts of that task (`harness_mcp_prompts`), as `/server:prompt` commands,
    /// for the `prompts_asked`-th listing: an older one answers for nobody.
    McpPrompts(String, u32),
    /// The text of a prompt of that task (`harness_mcp_prompt`), for the `prompts_run`-th
    /// request: an answer that is not `prompt_pending`'s drops (the draft changed since).
    McpPrompt(String, u32),
}

/// Where the last frame drew the text of the input, for a click to find its character.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct InputArea {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// The editor's row drawn first, and the width its rows are laid out in.
    pub first: usize,
    pub columns: usize,
}

/// A rectangle of the screen, as the last frame drew it.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Area {
    pub fn contains(&self, column: u16, row: u16) -> bool {
        (self.x..self.x + self.width).contains(&column)
            && (self.y..self.y + self.height).contains(&row)
    }

    /// The cell of the area nearest to `(column, row)`.
    pub fn clamp(&self, column: u16, row: u16) -> (u16, u16) {
        (
            column.clamp(self.x, self.x + self.width.saturating_sub(1)),
            row.clamp(self.y, self.y + self.height.saturating_sub(1)),
        )
    }
}

/// Text of the conversation selected with the mouse, as a terminal selects: from one cell
/// to another in reading order, within the area the drag started in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenSelection {
    pub area: Area,
    pub from: (u16, u16),
    pub to: (u16, u16),
}

impl ScreenSelection {
    pub fn contains(&self, column: u16, row: u16) -> bool {
        let ((start_x, start_y), (end_x, end_y)) =
            match (self.from.1, self.from.0) <= (self.to.1, self.to.0) {
                true => (self.from, self.to),
                false => (self.to, self.from),
            };
        if !self.area.contains(column, row) || row < start_y || row > end_y {
            return false;
        }
        (row > start_y || column >= start_x) && (row < end_y || column <= end_x)
    }
}

/// What a drag of the left button started on.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Drag {
    /// The input's text, from this byte index; `moved` once it selects more than a click.
    Input {
        anchor: usize,
        moved: bool,
    },
    Screen {
        area: Area,
        from: (u16, u16),
    },
}

/// Cells of the screen that lead to a page: `to` excluded.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkArea {
    pub row: u16,
    pub from: u16,
    pub to: u16,
    pub url: String,
}

/// Changes what `path` (`last.json`) keeps. Read, changed and replaced under the file's lock,
/// by one rename: the sessions that share it keep each other's changes, and a write cut
/// short leaves the file as it was.
fn keep_in(path: &std::path::Path, change: impl FnOnce(&mut Value)) {
    let _ = super::history::with_lock(&path.with_extension("lock"), || {
        let mut kept = crate::choices::read(Some(path));
        change(&mut kept);
        let pending = path.with_extension(format!("pending-{}", super::new_task_id()));
        let written = std::fs::write(&pending, format!("{kept}\n"))
            .and_then(|()| std::fs::rename(&pending, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&pending);
        }
        written
    });
}

/// The page of `url` in the user's browser. Only a web address goes to the system, as one
/// argument and through no shell.
pub(crate) fn open_page(url: &str) -> std::io::Result<()> {
    use std::process::Stdio;
    let mut child = browser_command(std::env::consts::OS, url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Waited for apart, so that it leaves no process behind.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn browser_command(os: &str, url: &str) -> std::process::Command {
    let mut command = std::process::Command::new(match os {
        "windows" => "rundll32",
        "macos" => "open",
        _ => "xdg-open",
    });
    if os == "windows" {
        command.arg("url.dll,FileProtocolHandler");
    }
    command.arg(url);
    command
}

/// What a frame leaves for the next input and for after it: where the input's text and the
/// conversation are, what a click there does, and text to copy to the clipboard.
#[derive(Debug, Default)]
pub struct Drawn {
    pub columns: u16,
    pub input: Option<InputArea>,
    pub conversation: Option<Area>,
    pub viewport: Option<(Rows, usize)>,
    pub back_to_bottom: Option<Area>,
    pub changed_files: Vec<(Area, String)>,
    pub worktree_path: Option<(Area, String)>,
    /// First row, last possible first row, and rows per page in the agent dialog.
    pub agent_scroll: (usize, usize, usize),
    /// The parts of the composer's toolbar, each with the command a click on it runs.
    pub toolbar: Vec<(Area, &'static str)>,
    /// The rows of the conversation a click opens or closes, with their item.
    pub opens: Vec<(u16, Action)>,
    /// The buttons of the conversation's blocks (`[Copy]`), with what each copies.
    pub buttons: Vec<(Area, String)>,
    pub more_output: Option<usize>,
    /// What leads to a page on screen: the mouse over one underlines it, and a click with
    /// ctrl held opens it.
    pub links: Vec<LinkArea>,
    /// The mouse is over one of them: the footer shows where it leads.
    pub hovered: Option<String>,
    /// Read from the frame's own cells when a selection of the conversation ends.
    pub copy: Option<String>,
    /// The `[✗]` of the modal on screen: a click there closes it, as its cancel key does.
    pub close: Option<Area>,
    /// Bounds of the visible menu or modal, including its border.
    pub dialog: Option<Area>,
    /// The rows of the MCP panel a click selects.
    pub mcp_rows: Vec<(Area, mcp_panel::Sel)>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ReadingPosition {
    pub anchor: Option<Anchor>,
    pub new_activity: bool,
    pub revision: usize,
    /// A message was just sent (`"snap_prompt_to_top"`): the next frame puts this item,
    /// the prompt, at the top of the conversation.
    pub snap: Option<usize>,
    /// The anchor was set by a snap: the prompt stays at the top even while what follows
    /// it is shorter than the screen, blank rows under it.
    pub snapped: bool,
    /// The snap's prompt, the reader not moved since: once its answer reaches the bottom
    /// of the screen, the conversation follows its end (#192).
    pub sent: bool,
}

pub struct Find {
    pub editor: Editor,
    pub selected: usize,
    pub total: usize,
    pub movement: isize,
    pub seek: bool,
    pub size: (usize, usize),
    before: ReadingPosition,
}

/// Rows of the conversation one turn of the mouse wheel scrolls.
const WHEEL_ROWS: usize = 3;

pub enum Msg {
    Term(Event),
    Daemon(Incoming),
    Reply(Call, Result<Value, String>),
    SessionsPage(u32, Result<sessions::Page, String>),
    SessionById(u32, String, Result<Option<Box<Past>>, String>),
    Clipboard(u64, Option<paste::Clipboard>),
    /// Time passed: the spinner and the elapsed time move.
    Tick,
    /// What the update check or an update said (`crate::upgrade::watch`, `/update`).
    Update(crate::upgrade::Event),
    ExternalFailed(chrome::ExternalCommand),
}

/// The update the sidebar names.
#[derive(Clone, Debug, PartialEq)]
pub enum UpdateNotice {
    Available(String),
    /// What is installed, when a check found it; None for a `/update` without one.
    Installing(Option<String>),
    Installed(String),
}

/// A file the task changed, as the sidebar lists it.
#[derive(Debug, PartialEq)]
pub struct Change {
    pub status: String,
    pub path: String,
    pub add: u64,
    pub del: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnEditProgress {
    WaitingForPrompts { redo: bool },
    Requested,
    Notified,
    Answered,
}

/// Ticks a footer message stays on screen (a tick is about 250 ms).
const FLASH_TICKS: usize = 20;
const UNDO_STEPS: usize = 64;

#[derive(Default)]
struct HistorySearch {
    query: String,
    matched: Option<usize>,
    original: Editor,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct ModelOrder {
    favorites: Vec<String>,
    recent: Vec<String>,
}

/// How long quitting waits, in all, for the harness to delete what orcli leaves unused.
const LEAVE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

pub struct App {
    pub bash_harness: bool,
    daemon: Option<Arc<Daemon>>,
    tx: Sender<Msg>,
    pub settings: Settings,
    pub keys: keymap::Keys,
    /// The user chose the placement: what the harness says of the folder does not replace it.
    placement_given: bool,
    pub worktree: Option<sessions::Worktree>,
    worktree_reading: bool,
    task_creation_read: bool,
    pub(crate) extra_directories: Vec<String>,
    /// Why the harness would refuse a task in the folder, as it said it, when no folder of
    /// its own could take its place either.
    pub folder_error: Option<String>,
    /// Past sessions whose deletion the harness has not answered yet: out of the list.
    deleting: HashSet<String>,
    /// The folder of its own the session works in, the launch folder refused.
    pub own_folder: Option<OwnFolder>,
    /// The first message's start, waiting for the folder of its own to exist.
    own_start: Option<Value>,
    /// What the last `harness_start` in the launch folder asked: started again in a folder
    /// of its own when the harness refuses that folder as the task opens.
    started: Option<Value>,
    /// The engines the harness announced, as it described them.
    pub engines: Vec<Value>,
    /// What each engine that signs in read of its sign-in, by id (`destination`).
    pub logins: HashMap<String, Login>,
    /// Where each engine went last time it was connected (`last.json`'s `signIn`), read at
    /// launch: its destination until this launch's reads resolve it, then gone.
    remembered: HashMap<String, Destination>,
    /// The first message's start went on `remembered`, before a read confirmed it: its
    /// engine and the instance it went to.
    optimistic: Option<(String, Option<String>)>,
    /// That start was refused: the message goes once more by itself, only to another
    /// connected destination than the refused one.
    retry: Option<(String, Option<String>)>,
    /// The first message as it left the input: what a retry sends, never what was typed
    /// since.
    sent_input: Option<Outgoing>,
    /// The instance listing of `listing_generation`: `None` while it is read.
    listing: Option<Result<(), String>>,
    /// Listings asked so far: an answer to an older one, and a CLI read it numbered,
    /// are dropped.
    pub listing_generation: u32,
    /// A key was saved: the engines billed to the API wait for the listing asked since;
    /// the others keep the one before (`refresh_keys`).
    keys_reading: bool,
    /// The engine list answered (`harness_engines`), or why it did not.
    engines_listed: bool,
    engines_error: Option<String>,
    /// Enter was pressed while where the message goes was read: the input as it was then,
    /// sent by itself once known if the input and the session are still those (`login_checked`).
    pending_send: Option<PendingSend>,
    /// Readings of the past sessions asked so far (`list_sessions`).
    pub sessions_asked: Cell<u32>,
    sessions_before: Option<i64>,
    pub sessions_loading: bool,
    pub sessions_error: Option<String>,
    pub sessions_archived: bool,
    session_metadata: HashMap<String, sessions::Metadata>,
    metadata_epoch: u64,
    pub(crate) starting: bool,
    pub session_preview: Option<(String, sessions::Preview)>,
    /// The first sentence of each session's last answer, once a preview read it: the
    /// picker says it under the session's row.
    pub session_outcomes: HashMap<String, String>,
    preview_generation: u32,
    titles_path: Option<PathBuf>,
    /// The engine and instance of the model list asked last (`sync_models`).
    models_key: Option<(String, Option<String>)>,
    /// A sign-in may have changed that list: it is asked again once where the next
    /// message goes is known, even for the same engine and instance.
    models_stale: bool,
    /// The list asked last answered (models or an error): a speed kept for the engine is
    /// known to have its tier or not.
    models_answered: bool,
    /// The provider instances of the machine, as the harness listed them.
    pub instances: Vec<Value>,
    /// The most recently chosen key per driver, for new tasks in this process.
    preferred_keys: HashMap<String, String>,
    /// Chosen explicitly so another endpoint of the same driver never gets the prompt.
    custom_instance: Option<String>,
    pub models: Vec<Value>,
    model_order: HashMap<String, ModelOrder>,
    /// The name of the model last shown for this engine, kept from the session before:
    /// shown until the harness lists the models.
    model_kept: Option<String>,
    /// The effort last shown for this engine, kept the same way.
    effort_kept: Option<String>,
    /// The speed chosen for this engine, with `None` before an explicit choice.
    speed_fast: Option<bool>,
    /// Why the harness gave no model for the engine, as it said it.
    pub models_error: Option<String>,
    pub harness_version: Option<String>,
    /// `harness_status` as received (`sandbox`, `sandboxReason`): said in the language
    /// of the moment, when drawn.
    pub status: Value,
    /// The harness prepares sessions ahead (`prepareProtocol` in `harness_status`).
    can_prepare: bool,
    /// Read once per fresh conversation so prepare and start select the same revision.
    project_system: Option<Result<Option<ProjectSystem>, String>>,
    /// The instance the task of this session runs on, fixed when it starts or is opened
    /// (`None` inside: none named); `None` without a task.
    task_instance: Option<Option<String>>,
    /// Every call made, in order: what the tests check of the parameters sent.
    #[cfg(test)]
    pub sent: RefCell<Vec<(&'static str, Value)>>,
    /// Requests of models sent so far: only the answer to the last one is kept.
    pub models_asked: u32,
    status_reports: u64,
    pub(super) status_minute: Option<i64>,
    /// Reads of the account's quotas sent so far: only the answer to the last one is kept.
    quota_reads: u64,
    /// The account as its last quota read said it (`harness_account`), for the sidebar.
    pub quotas: Value,
    /// The rate limit notice the last quota read was asked for.
    quotas_for: Option<(Option<String>, Value, Option<i64>)>,
    review_reads: u64,
    /// The task prepared for the next first message, if any.
    pub prepared: Option<Prepared>,
    range_reads: u64,
    range_send: Option<RangeSend>,
    pub transcript: Transcript,
    pub editor: Editor,
    plugins: Vec<crate::plugin::Package>,
    pub(super) vim_normal: bool,
    vim_operator: Option<char>,
    /// The position just after the space inserted by a file selection.
    picked_file: Option<(u64, usize)>,
    /// Images pasted since the last message: `[Image #N]` is the N-th.
    clipboard_read: Option<u64>,
    clipboard_serial: u64,
    undo: VecDeque<Editor>,
    redo: Vec<Editor>,
    typing_run: bool,
    killed: Option<Editor>,
    pub external_editor: Option<std::ffi::OsString>,
    pub external_login: Option<String>,
    bash_engine_to_check: Option<String>,
    /// The message sent last, with its images, until the model shows output or the turn
    /// ends well: a refusal (of an image, a budget) puts it back in the input.
    in_flight: Option<Outgoing>,
    /// Where the last frame drew the input.
    pub drawn: RefCell<Drawn>,
    /// Text of the conversation selected with the mouse, highlighted until the next click or key.
    pub screen_selection: Option<ScreenSelection>,
    /// The link the mouse is over, as the last frame drew it.
    pub hover: Option<LinkArea>,
    /// The last page a click opened.
    pub opened: Option<String>,
    /// The harness does not know `harness_login_device_code` (an older one): not asked
    /// again, its answer read as no code.
    device_code_unknown: bool,
    /// Sign-in boxes opened so far: each one's number (`SignIn::attempt`).
    sign_ins: u32,
    signing_out: bool,
    /// A device code request is out, whichever box sent it: no other goes before it
    /// answers.
    device_asked: bool,
    /// The MCP servers panel, what it knows of the harness, and its OAuth sign-in.
    pub mcps: Mcps,
    /// The next frame reads the selected text of the conversation, to copy it.
    pub copy_screen: bool,
    pub follow_after_copy: bool,
    pub selection_frame: Option<ratatui::buffer::Buffer>,
    /// Text to copy to the clipboard after the next frame.
    pub copy: RefCell<Option<String>>,
    drag: Option<Drag>,
    history: super::history::History,
    history_at: Option<usize>,
    /// What was being typed when the arrows went up the history, with its images: down
    /// past the newest message brings it back. A message recalled has no image of its own.
    draft: Option<Editor>,
    history_search: Option<HistorySearch>,
    /// The task of this session, from the moment its first turn is sent.
    pub task: Option<String>,
    /// The first line of the first message.
    pub title: Option<String>,
    goal: Value,
    goal_asked: u32,
    goal_show: bool,
    goal_mutating: bool,
    undo_confirmed: HashSet<String>,
    turn_edit: Option<TurnEditProgress>,
    edit_revision: Option<i64>,
    edit_reloading: bool,
    change_files: Option<Vec<Value>>,
    compact_requested: bool,
    pub compacting_since: Option<Instant>,
    pub focus: Option<bool>,
    pub alerts: Vec<(String, Alert)>,
    hook_session: Option<String>,
    external_failed: HashSet<chrome::ExternalCommand>,
    pub sidebar_hidden: bool,
    pub sidebar_overlay: bool,
    pub detected_background: Option<theme::Palette>,
    pub reduced_motion: bool,
    /// A turn was sent and has not ended.
    pub busy: bool,
    /// The harness said the turn runs: its next `idle` is the end of this turn.
    ran: bool,
    stop_asked: bool,
    pub turn_started: Option<Instant>,
    /// When the turn was sent, by the clock the journal dates its events with.
    turn_sent_ms: u64,
    /// The turn has shown nothing yet: its phase is worth reading.
    waiting: bool,
    /// What the turn waits for, once the journal said it.
    pub phase: Option<Phase>,
    /// The tick of the last reading of the journal, `None` while one is on its way.
    phase_asked: Option<usize>,
    /// What the task had cost when the turn started: the turn's own cost is the rest.
    turn_usd: Option<f64>,
    /// The last activity event known when the turn started: what the engine reports
    /// after it belongs to the turn.
    turn_seq: u64,
    /// The footer of the last turn still takes the activity read after it.
    footer_open: bool,
    pub turns: u32,
    pub cards: VecDeque<Value>,
    pub card_selected: usize,
    card_payload: Option<(String, Option<Result<Value, String>>)>,
    answering_card: Option<String>,
    /// The card in front and when it came: its answers wait `card_grace` after it.
    card_shown: Option<(String, Instant)>,
    /// When the last key and the one before it were pressed: a card does not take an
    /// answer from keys typed in a burst, meant for the composer (#156).
    last_key: Option<Instant>,
    previous_key: Option<Instant>,
    /// How long a card's answers wait after it came and after the key before: 600 ms, none
    /// in tests but the one that checks it.
    pub card_grace: Duration,
    rules_read: u64,
    rules_project: Option<String>,
    /// What the model asks during a turn (`question` events), oldest first, and how far
    /// the first one is answered.
    pub questions: VecDeque<Value>,
    pub asking: dialog::Asking,
    /// A plan turn just ended: the row selected among what to do with the plan.
    pub plan_offer: Option<usize>,
    /// Opaque identifier of the host proposal for the active task.
    plan_proposal: Option<String>,
    /// Newest proposal or invalidation seen for the active task.
    plan_seq: Option<u64>,
    /// The decision reply and its running status can arrive in either order.
    plan_deciding: Option<String>,
    plan_waiting_turn: bool,
    /// Rows of the help scrolled past, when it is taller than the screen.
    pub dialog: Option<Dialog>,
    fork_points: Vec<sessions::ForkPoint>,
    pub changes: Vec<Change>,
    /// With no anchor, the conversation follows its end.
    pub reading: ReadingPosition,
    pub find: Option<Find>,
    pub expanded: bool,
    pub tick: usize,
    flash: Option<(String, usize)>,
    /// The update the sidebar names: what is newer, being installed, or installed for the next
    /// start, as OpenCode's update notice.
    pub update: Option<UpdateNotice>,
    /// The footer's message is a confirmation (`copied`): drawn as a toast, `✓ copied`,
    /// right-aligned above the composer rather than in the footer.
    toast: bool,
    /// A first Ctrl+C asked to quit: until this tick, a second one does.
    quit_armed: Option<usize>,
    /// The focus is away from the composer (on the conversation): its border turns
    /// `BORDER_IDLE` and its text dims, as Grok's does.
    pub composer_idle: bool,
    /// What the keyboard focuses in the conversation, framed: `None` while the focus is
    /// on the composer.
    pub focused: Option<Target>,
    /// The focus moved: the next frame brings the focused item into view.
    pub focus_seek: bool,
    pub lost: bool,
    pub quit: bool,
    /// The past session this one continues; its task is in the journal.
    pub past: Option<Past>,
    /// The task is closed: the next message resumes it rather than sends to it.
    closed: bool,
    /// The engine changed in this session: its task is closing, and the harness has not said
    /// so yet (`status` `closed`). A resume sent meanwhile waits here, else it is refused as
    /// still open.
    engine_switch: Option<Option<Value>>,
    previous_engine: Option<PreviousEngine>,
    /// The `task.created` events read, waiting for the turns that title them.
    created: Option<Value>,
    /// The sessions the list shows, in its order: of this folder or of all, by last
    /// message or by creation.
    pub sessions: Vec<Past>,
    /// Every session the journal lists.
    all_sessions: Vec<Past>,
    /// The list shows every folder's sessions, not only this one's.
    pub sessions_all: bool,
    /// The interactive /resume overlays the current screen. CLI startup has its own screen.
    pub sessions_modal: bool,
    /// The list is in the order the sessions were created, not of their last message.
    pub sessions_by_created: bool,
    /// The state of each task this daemon has open, as it last said it: a past task that
    /// is still open takes messages, a closed one is resumed.
    states: HashMap<String, String>,
    /// What the task spent, as its journal and the live `activity` updates said.
    pub activity: Activity,
    /// The task's journal events the activity is counted from, live ones included.
    activity_events: Vec<Value>,
    /// A local model or engine choice can precede its first journal event.
    context_after: u64,
    /// A turn stopped on screen whose end the harness has not said yet: what it still
    /// sends is left out.
    pub(super) halting: bool,
    /// Messages sent while a turn runs or is still stopping, one per turn once it is over,
    /// each with its own images.
    pub queued: VecDeque<Outgoing>,
    steering: Option<Steering>,
    pub shell_mode: bool,
    shell_pending: Option<u64>,
    /// A shell command was sent: its step goes to the top once the harness projects it, as
    /// a message sent does (`"snap_prompt_to_top"`).
    shell_snap: bool,
    /// Ctrl+Enter is stopping the turn: the messages in line stay to go first.
    forcing: bool,
    /// The skills and agents `$` offers.
    pub catalog: Catalog,
    /// The harness has no `harness_catalog`: the list comes from the task's journal.
    catalog_from_journal: bool,
    /// The latest request for the catalog. Each call answers on a thread of its own, so
    /// an older one (another engine, another folder) may answer last: it is dropped.
    pub catalog_asked: u32,
    /// The MCP prompts of the task, as its last listing gave them: the menu shows them at
    /// once and asks the harness again as it opens.
    mcp_prompts: Option<(String, Vec<prompts::Prompt>)>,
    /// The harness has no `harness_mcp_prompts` (before 0.2.28): it is not asked again.
    mcp_prompts_unsupported: bool,
    /// The latest listing of the prompts, and which task awaits its answer, if any.
    prompts_asked: u32,
    prompts_listing: Option<String>,
    /// The count of `turns` the last listing was asked at: it holds until a turn ends or
    /// `/mcps` connects or disconnects a server (`None`: ask again).
    prompts_read_at: Option<u32>,
    /// The prompt asked for and not answered yet: its request, and the draft's revision
    /// then. Any edit drops it, even one an undo takes back (`update`).
    prompt_pending: Option<(u32, u64)>,
    prompts_run: u32,
    exports: u32,
    /// The last build mode, used by `/plan` and the offer to carry out a plan.
    build_mode: String,
    /// The turn that runs was sent in plan mode: its end asks what to do with the plan.
    plan_turn: bool,
    /// The folder whose files are being listed: another `@` on it does not start one more.
    files_listing: Option<(PathBuf, String)>,
}

/// What a command that waits for the turn to end says meanwhile.
fn question_id(question: &Value, at: usize) -> String {
    question["id"]
        .as_str()
        .map_or_else(|| at.to_string(), str::to_owned)
}

fn busy() -> &'static str {
    tr!(
        "a turn is running: esc to interrupt it",
        "un tour est en cours : échap pour l’interrompre"
    )
}

fn turn_edit_wait() -> &'static str {
    tr!(
        "updating the conversation…",
        "mise à jour de la conversation…"
    )
}

/// A message on its way, with the images its `[Image #N]` name: the N-th of `images`.
/// Its images stay bound to it in line, through a refusal and back into the input.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outgoing {
    pub text: String,
    images: Vec<paste::JoinedImage>,
    files: Vec<super::editor::JoinedFile>,
}

/// The input when Enter was pressed before where it goes was known, and the session it was
/// for: it goes by itself only while all of it is still the same.
#[derive(Debug, Clone, PartialEq)]
struct PendingSend {
    /// As typed, a pasted block by its placeholder.
    typed: String,
    /// Expanded, with its images.
    message: Outgoing,
    task: Option<String>,
}

struct RangeSend {
    task: String,
    message: Outgoing,
    /// An input stays in place during validation. A queued message has no draft revision.
    revision: Option<u64>,
    remaining: VecDeque<super::ranges::FileRange>,
    blocks: Vec<String>,
    reading: bool,
}

struct Steering {
    message: Outgoing,
    force_first: bool,
}

impl PartialEq<&str> for Outgoing {
    fn eq(&self, text: &&str) -> bool {
        self.text == *text
    }
}

/// `desk-…`, as the harness names the tasks of a client.
pub(crate) fn new_task_id() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    format!("desk-cli-{millis:x}-{:x}", std::process::id())
}

impl App {
    /// `daemon`: `None` in a test that only looks at the state and the screen.
    pub fn new(daemon: Option<Arc<Daemon>>, tx: Sender<Msg>, settings: Settings) -> Self {
        let history = super::history::History::open(settings.history.clone());
        let titles_path = settings
            .history
            .as_ref()
            .map(|path| path.with_file_name("session-titles.json"));
        let kept = crate::choices::read(settings.last.as_deref());
        let model_order = serde_json::from_value(kept["modelOrder"].clone()).unwrap_or_default();
        let sidebar_hidden = kept["sidebar"] == false;
        let plugins = settings
            .user
            .as_deref()
            .and_then(|user| crate::plugin::installed(user).ok())
            .unwrap_or_default();
        let reduced_motion = settings.chrome.motion_reduced();
        let keys = keymap::Keys::new(&settings.chrome.keys);
        let build_mode = match settings.mode.as_str() {
            PLAN => crate::DEFAULT_MODE.to_owned(),
            other => other.to_owned(),
        };
        Self {
            daemon,
            tx,
            placement_given: settings.placement.is_some(),
            worktree: None,
            worktree_reading: false,
            task_creation_read: false,
            extra_directories: Vec::new(),
            folder_error: None,
            project_system: None,
            deleting: HashSet::new(),
            own_folder: None,
            own_start: None,
            started: None,
            settings,
            bash_harness: false,
            keys,
            engines: Vec::new(),
            logins: HashMap::new(),
            remembered: HashMap::new(),
            optimistic: None,
            retry: None,
            sent_input: None,
            listing: None,
            listing_generation: 0,
            keys_reading: false,
            engines_listed: false,
            engines_error: None,
            pending_send: None,
            sessions_asked: Cell::new(0),
            sessions_before: None,
            sessions_loading: false,
            sessions_error: None,
            sessions_archived: false,
            session_metadata: HashMap::new(),
            metadata_epoch: 0,
            starting: false,
            session_preview: None,
            session_outcomes: HashMap::new(),
            preview_generation: 0,
            titles_path,
            models_key: None,
            models_stale: false,
            models_answered: false,
            models_error: None,
            instances: Vec::new(),
            preferred_keys: HashMap::new(),
            custom_instance: None,
            models: Vec::new(),
            model_order,
            model_kept: None,
            effort_kept: None,
            speed_fast: None,
            harness_version: None,
            task_instance: None,
            #[cfg(test)]
            sent: RefCell::default(),
            models_asked: 0,
            status_reports: 0,
            status_minute: None,
            quota_reads: 0,
            quotas: Value::Null,
            quotas_for: None,
            review_reads: 0,
            status: Value::Null,
            transcript: Transcript::default(),
            editor: Editor::default(),
            plugins,
            vim_normal: false,
            vim_operator: None,
            clipboard_read: None,
            clipboard_serial: 0,
            undo: VecDeque::new(),
            redo: Vec::new(),
            typing_run: false,
            killed: None,
            external_editor: None,
            external_login: None,
            bash_engine_to_check: None,
            in_flight: None,
            drawn: RefCell::default(),
            screen_selection: None,
            hover: None,
            opened: None,
            device_code_unknown: false,
            sign_ins: 0,
            signing_out: false,
            device_asked: false,
            mcps: Mcps::default(),
            copy_screen: false,
            follow_after_copy: false,
            selection_frame: None,
            copy: RefCell::new(None),
            drag: None,
            history,
            history_at: None,
            draft: None,
            history_search: None,
            task: None,
            title: None,
            goal: Value::Null,
            goal_asked: 0,
            goal_show: false,
            goal_mutating: false,
            undo_confirmed: HashSet::new(),
            turn_edit: None,
            edit_revision: None,
            edit_reloading: false,
            change_files: None,
            compact_requested: false,
            compacting_since: None,
            focus: None,
            alerts: Vec::new(),
            hook_session: None,
            external_failed: HashSet::new(),
            sidebar_hidden,
            sidebar_overlay: false,
            detected_background: None,
            reduced_motion,
            busy: false,
            ran: false,
            stop_asked: false,
            activity_events: Vec::new(),
            context_after: 0,
            halting: false,
            queued: VecDeque::new(),
            steering: None,
            shell_mode: false,
            shell_pending: None,
            shell_snap: false,
            engine_switch: None,
            previous_engine: None,
            forcing: false,
            turn_started: None,
            turn_sent_ms: 0,
            can_prepare: false,
            prepared: None,
            range_reads: 0,
            range_send: None,
            picked_file: None,
            waiting: false,
            phase: None,
            phase_asked: Some(0),
            turn_usd: None,
            turn_seq: 0,
            footer_open: false,
            turns: 0,
            cards: VecDeque::new(),
            card_selected: 0,
            card_payload: None,
            answering_card: None,
            card_shown: None,
            last_key: None,
            previous_key: None,
            card_grace: if cfg!(test) {
                Duration::ZERO
            } else {
                Duration::from_millis(600)
            },
            rules_read: 0,
            rules_project: None,
            questions: VecDeque::new(),
            asking: dialog::Asking::default(),
            plan_offer: None,
            plan_proposal: None,
            plan_seq: None,
            plan_deciding: None,
            plan_waiting_turn: false,
            dialog: None,
            fork_points: Vec::new(),
            changes: Vec::new(),
            reading: ReadingPosition::default(),
            find: None,
            expanded: false,
            tick: 0,
            flash: None,
            toast: false,
            update: None,
            quit_armed: None,
            composer_idle: false,
            focused: None,
            focus_seek: false,
            lost: false,
            quit: false,
            past: None,
            closed: false,
            created: None,
            sessions: Vec::new(),
            all_sessions: Vec::new(),
            sessions_all: false,
            sessions_modal: false,
            sessions_by_created: false,
            states: HashMap::new(),
            activity: Activity::default(),
            catalog: Catalog::default(),
            catalog_from_journal: false,
            catalog_asked: 0,
            mcp_prompts: None,
            mcp_prompts_unsupported: false,
            prompts_asked: 0,
            prompts_listing: None,
            prompts_read_at: None,
            prompt_pending: None,
            prompts_run: 0,
            exports: 0,
            build_mode,
            plan_turn: false,
            files_listing: None,
        }
    }

    /// What the interface asks the harness as it opens.
    pub fn boot(&mut self) {
        self.starting = true;
        self.call(Call::Version, "server_version", Value::Null);
        self.call(Call::Status, "harness_status", Value::Null);
        self.call(Call::Engines, "harness_engines", Value::Null);
        if self.ssh_host().is_none() {
            self.check_folder();
        }
    }

    pub fn ssh_host(&self) -> Option<&str> {
        self.daemon.as_deref().and_then(Daemon::ssh_host)
    }

    pub fn supports(&self, protocol: &str) -> bool {
        self.status[protocol]
            .as_u64()
            .is_some_and(|version| version > 0)
    }

    pub fn daemon_session_metadata(&self) -> bool {
        self.supports("sessionMetadataProtocol")
    }

    fn command_available(&self, id: &str) -> bool {
        match id {
            "undo" | "redo" => self.supports("turnEditProtocol"),
            "compact" => self.supports("compactionProtocol"),
            "rules" => self.supports("projectRuleProtocol"),
            "workers" => self.supports("workersProtocol"),
            "goal" => self.supports("goalProtocol"),
            "btw" => self.supports("sideQuestionProtocol"),
            "place" => !self.bash_harness && self.ssh_host().is_none() && self.task.is_none(),
            "add-dir" => self.extra_directories_supported() && self.task.is_none(),
            _ => true,
        }
    }

    fn subscribe(&self) {
        self.call(
            Call::Subscribe,
            "subscribe",
            if self.daemon_session_metadata() {
                json!({ "includeArchived": true })
            } else {
                Value::Null
            },
        );
    }

    fn subscribed(&mut self) {
        if std::mem::take(&mut self.starting) && self.settings.resume.is_some() {
            self.list_sessions();
        }
    }

    fn read_changes(&self) {
        if let Some(task) = &self.task {
            self.call(
                Call::Changes(task.clone(), self.edit_revision),
                "harness_changes",
                json!({ "taskId": task }),
            );
        }
    }

    /// Asks the journal what the task spent and the tools it called.
    fn read_activity(&self) {
        if let Some(task) = &self.task {
            self.call(
                Call::Activity(task.clone()),
                "harness_journal",
                activity::params(task, self.settings.engine.as_deref()),
            );
        }
    }

    fn read_compactions(&self) {
        if let Some(task) = &self.task {
            self.call(Call::Compactions(task.clone()), "harness_journal", json!({
                "taskId": task, "limit": 2000,
                "kinds": ["runtime.compacted", "engine.claude.compacted", "engine.codex.compacted"]
            }));
        }
    }

    /// Asks for the skills and agents of the folder: from the harness, or from the task's
    /// journal on a harness without `harness_catalog`.
    fn load_catalog(&mut self) {
        if self.settings.folder.as_os_str().is_empty() {
            return;
        }
        self.catalog_asked += 1;
        let asked = self.catalog_asked;
        match (&self.task, self.catalog_from_journal) {
            (_, false) => {
                self.catalog = Catalog::Loading;
                // With the engine, the agents are those a task on it could run.
                let mut params = json!({ "folder": self.settings.folder });
                if let Some(engine) = &self.settings.engine {
                    params["engine"] = json!(engine);
                }
                self.call(Call::Catalog(asked), "harness_catalog", params);
            }
            (Some(task), true) => {
                if !matches!(self.catalog, Catalog::Loaded(_)) {
                    self.catalog = Catalog::Loading;
                }
                let params = catalog::journal_params(task);
                self.call(Call::CatalogJournal(asked), "harness_journal", params);
            }
            (None, true) => self.catalog = Catalog::Unsupported,
        }
    }

    /// Reads the past sessions from the journal; what to do with them follows `resume`.
    fn list_sessions(&mut self) {
        if self.starting {
            return;
        }
        let asked = self.sessions_asked.get() + 1;
        self.sessions_asked.set(asked);
        if self.daemon_session_metadata() {
            self.read_session_metadata(asked);
        } else {
            self.list_sessions_from_journal(asked);
        }
    }

    fn read_session_metadata(&self, asked: u32) {
        self.call(
            Call::SessionListing(asked, self.metadata_epoch),
            "harness_sessions",
            json!({ "includeArchived": true }),
        );
    }

    fn list_sessions_from_journal(&mut self, asked: u32) {
        match self.settings.resume.clone() {
            Some(Resume::Pick { all }) => {
                self.sessions_all = all;
                self.sessions_by_created = false;
                self.sessions_archived = false;
                self.sessions_before = None;
                self.sessions_loading = false;
                self.session_preview = None;
                self.sessions.clear();
                self.all_sessions.clear();
                self.read_sessions_page();
            }
            Some(Resume::Id(id)) => {
                let Some(daemon) = self.daemon.clone() else {
                    return;
                };
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let result =
                        sessions::task(&id, |params| daemon.call("harness_journal", params))
                            .map(|past| past.map(Box::new));
                    let _ = tx.send(Msg::SessionById(asked, id, result));
                });
            }
            _ => {
                let params = json!({ "limit": sessions::JOURNAL_LIMIT, "kind": "task.created" });
                self.call(Call::Created(asked), "harness_journal", params);
            }
        }
    }

    fn read_sessions_page(&mut self) {
        if self.sessions_loading {
            return;
        }
        self.sessions_loading = true;
        self.sessions_error = None;
        let Some(daemon) = self.daemon.clone() else {
            return;
        };
        let tx = self.tx.clone();
        let asked = self.sessions_asked.get();
        let before = self.sessions_before;
        let known = self
            .all_sessions
            .iter()
            .map(|past| past.id.clone())
            .collect();
        std::thread::spawn(move || {
            let result = sessions::page(before, &known, |params| {
                daemon.call("harness_journal", params)
            });
            let _ = tx.send(Msg::SessionsPage(asked, result));
        });
    }

    fn read_older_if_needed(&mut self) {
        let Some(Dialog::Picker(picker)) = &self.dialog else {
            return;
        };
        if picker.kind == PickerKind::Session
            && (self.sessions_before.is_some() || self.sessions_error.is_some())
            && picker.selected + 1 >= picker.visible().len()
        {
            self.read_sessions_page();
        }
    }

    fn sessions_page(&mut self, result: Result<sessions::Page, String>) {
        self.sessions_loading = false;
        let opening = matches!(self.settings.resume, Some(Resume::Pick { .. }));
        let (filter, selected, before_count, tree) = match &self.dialog {
            Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Session => (
                picker.filter.clone(),
                picker.chosen().map(|choice| choice.id),
                picker.visible().len(),
                picker.session_tree,
            ),
            Some(Dialog::Rename {
                picker: Some(picker),
                ..
            }) => (
                picker.filter.clone(),
                picker.chosen().map(|choice| choice.id),
                picker.visible().len(),
                picker.session_tree,
            ),
            _ if opening => (String::new(), None, 0, false),
            _ => return,
        };
        match result {
            Ok(page) => {
                self.sessions_before = page.before;
                self.all_sessions.extend(page.sessions);
                self.all_sessions
                    .sort_by_key(|past| std::cmp::Reverse(past.at_ms));
            }
            Err(error) => {
                self.sessions_error = Some(error);
            }
        }
        self.settings.resume = None;
        self.pending_send = None;
        self.apply_session_titles();
        self.sort_sessions();
        let mut picker = self.session_picker_layout(filter, tree);
        if let Some(selected) = selected {
            picker.selected = picker
                .visible()
                .iter()
                .position(|choice| choice.id == selected)
                .unwrap_or(0);
        }
        let more = self.sessions_error.is_none()
            && (picker.visible().is_empty()
                || (before_count != 0 && picker.visible().len() == before_count));
        match &mut self.dialog {
            Some(Dialog::Rename {
                picker: original, ..
            }) => *original = Some(picker),
            _ => self.dialog = Some(Dialog::Picker(picker)),
        }
        if more {
            self.read_older_if_needed();
        }
    }

    fn apply_session_titles(&mut self) {
        if self.daemon_session_metadata() {
            for past in &mut self.all_sessions {
                if let Some(metadata) = self.session_metadata.get(&past.id) {
                    past.title = metadata.title.clone().unwrap_or_default();
                }
            }
        } else if let Some(titles) = self
            .titles_path
            .as_deref()
            .and_then(|path| sessions::titles(path).ok())
        {
            for past in &mut self.all_sessions {
                if let Some(title) = titles.get(&past.id) {
                    past.title.clone_from(title);
                }
            }
        }
    }

    /// The two newest-event reads used by `resume --last` answered.
    fn sessions_listed(&mut self, created: Value, turns: &Value) {
        let Some(Resume::Last { all }) = self.settings.resume.take() else {
            return;
        };
        self.all_sessions = sessions::read(&created, turns);
        self.apply_session_titles();
        let waited = self.pending_send.take();
        let before = self.task.clone();
        self.sessions_all = all;
        self.sessions_by_created = false;
        self.sessions_archived = false;
        self.sort_sessions();
        match self.sessions.first() {
            Some(past) => self.open_past(past.clone()),
            None => self.flash(match self.sessions_all {
                true => tr!("no session to resume", "aucune session à reprendre"),
                false => tr!(
                    "no session to resume in this folder (orcli resume --all for every folder)",
                    "aucune session à reprendre dans ce dossier (orcli resume --all pour toutes)"
                ),
            }),
        }
        // The message was for the session the resume opens: it waits for that one.
        self.pending_send = waited
            .filter(|_| self.task.is_some() && self.task != before)
            .map(|pending| PendingSend {
                task: self.task.clone(),
                ..pending
            });
    }

    /// The sessions the list shows, from every one the journal gave.
    fn sort_sessions(&mut self) {
        let folder = &self.settings.folder;
        let all = self.sessions_all;
        self.sessions = self
            .all_sessions
            .iter()
            .filter(|past| {
                self.session_metadata
                    .get(&past.id)
                    .is_some_and(|metadata| metadata.archived)
                    == self.sessions_archived
            })
            .filter(|past| {
                all || if self.ssh_host().is_some() {
                    past.repo == *folder
                } else {
                    sessions::same_folder(&past.repo, folder)
                }
            })
            .filter(|past| !self.deleting.contains(&past.id))
            .cloned()
            .collect();
        if self.sessions_by_created {
            self.sessions
                .sort_by_key(|past| std::cmp::Reverse(past.created_ms));
        }
    }

    /// The screen to pick a past session from, its filter kept.
    fn session_picker_layout(&self, filter: String, tree: bool) -> Picker {
        let rows: Vec<_> = if tree {
            sessions::tree(&self.sessions)
        } else {
            self.sessions.iter().map(|past| (past, 0)).collect()
        };
        let choices = rows
            .into_iter()
            .map(|(past, depth)| {
                let title = match past.title.is_empty() {
                    true => tr!("(no message)", "(sans message)"),
                    false => past.title.as_str(),
                };
                let mut choice = Choice::new(&past.id, title, &sessions::folder_name(&past.repo));
                choice.tree_depth = depth;
                choice
            })
            .collect();
        let mut picker = Picker::new(
            PickerKind::Session,
            tr!("Resume a session", "Reprendre une session"),
            choices,
        );
        picker.filter = filter;
        picker.session_tree = tree;
        picker
    }

    /// The sessions sorted again, and the resume list redrawn when it is open.
    fn refresh_session_list(&mut self) {
        self.sort_sessions();
        if let Some(Dialog::Picker(picker)) = &self.dialog {
            if picker.kind == PickerKind::Session {
                let filter = picker.filter.clone();
                let tree = picker.session_tree;
                self.dialog = Some(Dialog::Picker(self.session_picker_layout(filter, tree)));
            }
        }
    }

    /// The keys of the session screen that the other lists do not have.
    fn sessions_key(&mut self, action: Option<KeyAction>) -> bool {
        let (filter, tree) = match &self.dialog {
            Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Session => {
                (picker.filter.clone(), picker.session_tree)
            }
            _ => return false,
        };
        match action {
            Some(KeyAction::SessionFolders) => {
                if !self.settings.folder.as_os_str().is_empty() {
                    self.sessions_all = !self.sessions_all;
                }
            }
            Some(KeyAction::SessionSort) => self.sessions_by_created = !self.sessions_by_created,
            Some(KeyAction::SessionTree) => {
                if let Some(Dialog::Picker(picker)) = &mut self.dialog {
                    picker.session_tree = !tree;
                }
                self.refresh_session_picker();
                return true;
            }
            Some(KeyAction::SessionArchiveFilter | KeyAction::SessionArchiveToggle)
                if !self.daemon_session_metadata() =>
            {
                self.flash(tr!(
                    "the harness is too old to archive sessions",
                    "le harness est trop ancien pour archiver des sessions"
                ));
                return true;
            }
            Some(KeyAction::SessionArchiveFilter) => {
                self.sessions_archived = !self.sessions_archived
            }
            Some(KeyAction::SessionArchiveToggle) => {
                if let Some(Dialog::Picker(picker)) = &self.dialog {
                    if let Some(choice) = picker.chosen() {
                        let archived = !self.sessions_archived;
                        self.call(
                            Call::SessionArchive(archived),
                            "harness_session_archive_set",
                            json!({ "taskId": choice.id, "archived": archived }),
                        );
                    }
                }
                return true;
            }
            Some(KeyAction::SessionPreview) => {
                self.toggle_session_preview();
                return true;
            }
            Some(KeyAction::SessionDelete) => {
                self.confirm_delete_session();
                return true;
            }
            Some(KeyAction::SessionRename) => {
                let Some(Dialog::Picker(picker)) = &self.dialog else {
                    return true;
                };
                if let Some(choice) = picker.chosen() {
                    let previous = match self.dialog.take() {
                        Some(Dialog::Picker(picker)) => Some(picker),
                        _ => None,
                    };
                    let title = self
                        .sessions
                        .iter()
                        .find(|past| past.id == choice.id)
                        .map_or_else(String::new, |past| past.title.clone());
                    self.open_rename(choice.id, title, previous);
                }
                return true;
            }
            // An empty filter stays: the screen closes on `échap` only.
            Some(KeyAction::Backspace) if filter.is_empty() => return true,
            _ => return false,
        }
        self.sort_sessions();
        self.dialog = Some(Dialog::Picker(self.session_picker_layout(filter, tree)));
        self.read_older_if_needed();
        true
    }

    /// Asks before deleting the selected session from the resume screen.
    fn confirm_delete_session(&mut self) {
        let Some(Dialog::Picker(picker)) = &self.dialog else {
            return;
        };
        let Some(choice) = picker.chosen() else {
            return;
        };
        if self.task.as_deref() == Some(choice.id.as_str()) {
            self.flash(tr!(
                "this session is open: use /delete",
                "cette session est ouverte : utilise /supprimer"
            ));
            return;
        }
        let worktree = self
            .sessions
            .iter()
            .find(|past| past.id == choice.id)
            .is_some_and(|past| past.placement == "worktree");
        if let Some(Dialog::Picker(picker)) = self.dialog.take() {
            self.ask_delete(choice.id, &choice.label, worktree, Some(picker));
        }
    }

    fn deleting_active(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|task| self.deleting.contains(task))
    }

    fn delete_in_progress() -> &'static str {
        tr!("Deleting the session…", "Suppression de la session…")
    }

    fn current_delete(&mut self) {
        let Some(task) = self.task.clone() else {
            return self.flash(tr!("No session to delete.", "Aucune session à supprimer."));
        };
        if !self.can_delete_current() {
            return self.flash(tr!(
                "Wait for the current turn to finish before deleting the session.",
                "Attends la fin du tour pour supprimer la session."
            ));
        }
        let label = self.title.clone().unwrap_or_else(|| task.clone());
        self.ask_delete(
            task,
            &label,
            self.settings.placement.as_deref() == Some("worktree"),
            None,
        );
    }

    fn can_delete_current(&self) -> bool {
        !self.busy
            && !self.halting
            && !self.goal_mutating
            && self.goal["status"] != "active"
            && self.shell_pending.is_none()
            && self.steering.is_none()
            && self.range_send.is_none()
            && self.turn_edit.is_none()
            && !self.compact_requested
            && self.compacting_since.is_none()
    }

    fn ask_delete(&mut self, task: String, label: &str, worktree: bool, picker: Option<Picker>) {
        let message = if worktree {
            trf!(
                "{label}: its conversation, its worktree and its uncommitted changes are deleted for good.",
                "{label} : sa conversation, son worktree et ses changements non commités sont supprimés pour de bon."
            )
        } else {
            trf!(
                "{label}: its conversation is deleted for good. Its project folder is kept.",
                "{label} : sa conversation est supprimée pour de bon. Son dossier de projet est conservé."
            )
        };
        self.dialog = Some(Dialog::Confirm {
            title: tr!("Delete this session?", "Supprimer cette session ?"),
            message,
            picker,
            action: Confirmation::DeleteSession { task },
        });
    }

    /// Continues a past session: its conversation on screen, its folder, its engine; the
    /// next message resumes its task.
    fn open_past(&mut self, past: Past) {
        self.cancel_range_send();
        self.engine_switch = None;
        self.previous_engine = None;
        let current = self.task.as_deref();
        let current_parent = self
            .past
            .as_ref()
            .and_then(|past| past.coordinator.as_deref());
        let related = current.is_some()
            && (past.coordinator.as_deref() == current
                || current_parent == Some(past.id.as_str())
                || current_parent.is_some() && current_parent == past.coordinator.as_deref());
        if let Some(task) = self.task.take() {
            if !related {
                self.call(Call::Close, "harness_close", json!({ "taskId": task }));
            }
        }
        // As for `/new`: a turn stopped on the task left behind no longer holds messages.
        self.halting = false;
        self.compact_requested = false;
        self.compacting_since = None;
        self.transcript = Transcript::default();
        self.reset_turn_edits();
        self.cards.clear();
        self.forget_asked();
        // The input keeps its text and its images together: a draft goes to this session.
        self.activity = Activity::default();
        self.activity_events.clear();
        self.context_after = 0;
        self.turn_seq = 0;
        self.turn_sent_ms = 0;
        self.reading = ReadingPosition::default();
        self.find = None;
        self.task = Some(past.id.clone());
        self.goal = Value::Null;
        self.goal_mutating = false;
        self.goal_show = false;
        self.goal_read(false);
        self.task_instance = Some(past.instance.clone());
        self.title = if self.daemon_session_metadata() {
            self.session_metadata
                .get(&past.id)
                .map(|metadata| metadata.title.clone())
        } else {
            self.titles_path
                .as_deref()
                .and_then(|path| sessions::titles(path).ok())
                .and_then(|mut titles| titles.remove(&past.id))
                .map(Some)
        }
        .unwrap_or_else(|| Some(past.title.clone()).filter(|title| !title.is_empty()));
        self.turns = past.turns as u32;
        self.settings.folder = past.repo.clone();
        self.settings.engine = Some(self.engine_of(&past));
        if self.settings.engine.as_deref() == Some(OPENAI_COMPATIBLE) {
            self.custom_instance = past.instance.clone();
        }
        self.settings.model = None;
        self.settings.effort = None;
        self.speed_fast = None;
        self.settings.placement = Some(past.placement.clone());
        self.worktree = None;
        self.worktree_reading = false;
        self.task_creation_read = false;
        self.extra_directories.clear();
        self.placement_given = true;
        self.folder_error = None;
        // Another session than the one without a project works where it worked.
        if self
            .own_folder
            .as_ref()
            .is_some_and(|own| own.task != past.id)
        {
            self.abandon_own();
            self.own_folder = None;
        }
        self.own_start = None;
        let state = self.states.get(&past.id).map(String::as_str);
        self.closed = !matches!(state, Some("starting" | "running" | "idle"));
        if related || past.coordinator.is_some() || self.ssh_host().is_some() {
            self.busy = matches!(state, Some("starting" | "running"));
            self.ran = state == Some("running");
            self.in_flight = None;
            self.stop_asked = false;
            self.subscribe();
        }
        self.sync_models();
        self.call(
            Call::Transcript(past.id.clone()),
            "harness_transcript",
            json!({ "taskId": past.id }),
        );
        self.read_changes();
        self.read_task_placement();
        self.past = Some(past);
        self.read_activity();
        self.load_catalog();
        self.hook_session_start();
    }

    /// Asks the harness what a task would get in the folder, and whether it would start.
    fn check_folder(&self) {
        let params = json!({ "folder": self.settings.folder });
        self.call(Call::Folder, "harness_folder_kind", params);
    }

    fn read_task_placement(&mut self) {
        let Some(task) = self.task.clone() else {
            return;
        };
        if !self.task_creation_read
            && !self.worktree_reading
            && (self.settings.placement.as_deref() == Some("worktree")
                || self.extra_directories_protocol())
        {
            self.worktree_reading = true;
            self.call(
                Call::Worktree(task.clone()),
                "harness_journal",
                json!({ "taskId": task, "kind": "task.created", "limit": 1 }),
            );
        }
    }

    fn extra_directories_protocol(&self) -> bool {
        self.status["extraDirectoriesProtocol"]
            .as_u64()
            .is_some_and(|version| version >= 1)
    }

    fn extra_directories_supported(&self) -> bool {
        !self.bash_harness && self.ssh_host().is_none() && self.extra_directories_protocol()
    }

    fn extra_directories_unavailable() -> &'static str {
        tr!(
            "Extra directories require a local Kernel with this capability.",
            "Les dossiers supplémentaires nécessitent un Kernel local compatible."
        )
    }

    /// The startup directories or the draft of a new local session.
    pub fn set_extra_directories(&mut self, directories: Vec<String>) {
        self.extra_directories = directories;
        if !self.extra_directories.is_empty() {
            self.cancel_range_send();
            self.drop_prepared();
        }
    }

    fn add_directory(&mut self, args: &str) -> bool {
        if self.task.is_some() {
            self.flash(tr!(
                "Add directories before the first turn of a new session.",
                "Ajoute les dossiers avant le premier tour d’une nouvelle session."
            ));
            return false;
        }
        if !self.extra_directories_supported() {
            self.flash(Self::extra_directories_unavailable());
            return false;
        }
        match super::custom::words(args) {
            Ok(words) if words.len() == 1 && !words[0].is_empty() => {
                let mut directories = std::mem::take(&mut self.extra_directories);
                directories.extend(words);
                self.set_extra_directories(directories);
                self.toast(tr!(
                    "Directory added for the first turn.",
                    "Dossier ajouté pour le premier tour."
                ));
                true
            }
            Ok(_) => {
                self.flash(tr!(
                    "Usage: /add-dir <folder>",
                    "Utilisation : /ajouter-dossier <dossier>"
                ));
                false
            }
            Err(error) => {
                self.flash(error);
                false
            }
        }
    }

    fn open_place(&mut self) {
        if self.bash_harness || self.ssh_host().is_some() {
            return self.flash(tr!(
                "Choosing a worktree requires a local Kernel session.",
                "Le choix d’un worktree exige une session Kernel locale."
            ));
        }
        if self.task.is_some() || self.own_folder.is_some() {
            return self.flash(tr!(
                "Choose the location before starting a new project session.",
                "Choisis le lieu avant de démarrer une nouvelle session de projet."
            ));
        }
        let mut picker = Picker::new(
            PickerKind::Place,
            tr!("Session location", "Lieu de la session"),
            Vec::new(),
        );
        picker.empty = Some(tr!(
            "Reading folder options…",
            "Lecture des options du dossier…"
        ));
        self.dialog = Some(Dialog::Picker(picker));
        let folder = self.settings.folder.clone();
        self.call(
            Call::PlaceOptions(folder.clone()),
            "harness_folder_kind",
            json!({ "folder": folder }),
        );
    }

    fn set_place(&mut self, placement: &str) {
        if self.task.is_none() && self.own_folder.is_none() {
            if self.settings.placement.as_deref() != Some(placement) {
                self.drop_prepared();
            }
            self.placement_given = true;
            self.settings.placement = Some(placement.to_owned());
            self.toast(if placement == "worktree" {
                tr!(
                    "Session location: isolated worktree",
                    "Lieu de la session : worktree isolé"
                )
            } else {
                tr!(
                    "Session location: project folder",
                    "Lieu de la session : dossier du projet"
                )
            });
        }
    }

    /// The harness refused the launch folder (`reason`, as it said it): the session works
    /// without a project, in a folder the harness makes for the task that will start there.
    /// Each new task asks for its own: the harness grants the folder to that task only.
    fn work_alone(&mut self, reason: String) {
        self.abandon_own();
        self.own_folder = None;
        self.drop_prepared();
        self.own_folder = Some(OwnFolder {
            task: new_task_id(),
            path: None,
            reason,
            asked: false,
            used: false,
        });
        self.folder_error = None;
        // Where a task of this session works: a folder, in place.
        self.settings.placement = Some("folder".into());
    }

    /// Asks the harness for the folder of its own, once: only when a task is prepared or
    /// started there, so that a session that never starts leaves nothing in its data.
    fn ask_own_folder(&mut self) {
        let Some(own) = self.own_folder.as_mut().filter(|own| !own.asked) else {
            return;
        };
        own.asked = true;
        let task = own.task.clone();
        let params = json!({ "taskId": task });
        self.call(Call::SessionFolder(task), "harness_session_folder", params);
    }

    /// The folder of its own made but never started in: the harness removes it with its task
    /// (`harness_delete` takes the session folder away first, even for a task it never ran).
    fn abandon_own(&mut self) {
        let prepared = self
            .prepared
            .as_ref()
            .map(|prepared| prepared.task.as_str());
        if let Some(own) = &self.own_folder {
            if own.asked && !own.used && prepared != Some(own.task.as_str()) {
                let params = json!({ "taskId": own.task });
                self.call(Call::DeletePrepared, "harness_delete", params);
            }
        }
    }

    /// Whether `error` is the harness refusing the launch folder: it names that folder.
    /// Any other error (a timeout, a lost connection, an account) stays what it is.
    fn names_folder(&self, error: &str) -> bool {
        let folder = &self.settings.folder;
        let named = |path: &std::path::Path| error.contains(&path.display().to_string());
        named(folder) || std::fs::canonicalize(folder).is_ok_and(|real| named(&real))
    }

    /// Whether the harness refused the launch folder as the first task opened there, worked
    /// in place or in a worktree of a repository moved or removed since.
    fn refused_here(&self, error: &str) -> bool {
        self.own_folder.is_none()
            && self
                .started
                .as_ref()
                .is_some_and(|params| params["system"].is_null())
            && self.names_folder(error)
    }

    /// The first task was refused in the launch folder as it opened: the same start goes
    /// to a folder of its own, and the turn on screen goes on.
    fn start_alone(&mut self, reason: String) {
        if let Some(params) = self.started.take() {
            self.work_alone(reason);
            self.launch(params);
        }
    }

    /// Sends the first message's start: in the launch folder, or in the folder of its own,
    /// once it exists (the start waits for it until then).
    fn launch(&mut self, mut params: Value) {
        if !self.extra_directories.is_empty() {
            params["extraDirectories"] = json!(self.extra_directories);
        }
        let Some(own) = self.own_folder.clone() else {
            params["repo"] = json!(self.settings.folder);
            params["placement"] = json!(self.settings.placement);
            self.task = params["taskId"].as_str().map(str::to_owned);
            self.mcp_disabled_at_start(&mut params);
            self.started = Some(params.clone());
            self.call(Call::Start, "harness_start", params);
            return;
        };
        params["taskId"] = json!(own.task);
        self.task = Some(own.task.clone());
        match own.path {
            Some(path) => {
                params["repo"] = json!(path);
                params["placement"] = json!("folder");
                if let Some(own) = &mut self.own_folder {
                    own.used = true;
                }
                self.mcp_disabled_at_start(&mut params);
                self.call(Call::StartOwn(own.task), "harness_start", params);
            }
            None => {
                self.own_start = Some(params);
                self.ask_own_folder();
            }
        }
    }

    fn call(&self, call: Call, method: &'static str, params: Value) {
        #[cfg(test)]
        self.sent.borrow_mut().push((method, params.clone()));
        let Some(daemon) = self.daemon.clone() else {
            return;
        };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            // Both official sign-in helpers allow ten minutes, with account checks
            // before and after. Keep the same request alive until its final status.
            let mut result = if matches!(call, Call::Login(_)) {
                daemon.call_within(method, params, Duration::from_secs(12 * 60))
            } else if matches!(call, Call::SideQuestion(..)) {
                daemon.call_within(method, params, Duration::from_secs(90))
            } else {
                daemon.call(method, params)
            };
            if let (Call::OpenRouterCatalog(_), Ok(Value::Object(preview))) = (&call, &mut result) {
                if preview
                    .get("models")
                    .and_then(Value::as_array)
                    .is_some_and(|models| models.iter().any(|model| model["compatible"] == true))
                {
                    preview.insert("frontier".into(), json!(openrouter_frontier()));
                }
            }
            let _ = tx.send(Msg::Reply(call, result));
        });
    }

    /// What the update check or an update said: the sidebar's notice, and a word in the footer
    /// the first time, for a screen without the sidebar.
    fn on_update(&mut self, event: crate::upgrade::Event) {
        use crate::upgrade::Event;
        match event {
            Event::Available(what) => {
                self.flash(trf!(
                    "update available: {what} (/update)",
                    "mise à jour disponible : {what} (/update)"
                ));
                self.update = Some(UpdateNotice::Available(what));
            }
            Event::Installing(what) => self.update = Some(UpdateNotice::Installing(Some(what))),
            Event::Installed(Ok(upgraded)) => {
                // The toast says what the install did; the notice keeps what a restart picks
                // up, or goes when nothing changed (a source build's orcli is rebuilt by
                // hand, its next check says so again).
                self.toast(upgraded.lines.join(" · "));
                self.update = (!upgraded.installed.is_empty())
                    .then(|| UpdateNotice::Installed(upgraded.installed.join(" · ")));
            }
            Event::Installed(Err(why)) => {
                self.flash(trf!(
                    "update failed: {why}",
                    "échec de la mise à jour : {why}"
                ));
                self.update = None;
            }
        }
    }

    /// `/update`: installs what is newer in the background, as OpenCode's command; one at a time.
    fn start_update(&mut self) {
        if matches!(self.update, Some(UpdateNotice::Installing(_))) {
            return;
        }
        let what = match &self.update {
            Some(UpdateNotice::Available(what)) => Some(what.clone()),
            _ => None,
        };
        self.update = Some(UpdateNotice::Installing(what));
        let tx = self.tx.clone();
        let channel = self.settings.chrome.update_channel.unwrap_or_default();
        std::thread::spawn(move || {
            let result = crate::install::home()
                .and_then(|home| crate::upgrade::upgrade(&home, None, channel));
            let _ = tx.send(Msg::Update(crate::upgrade::Event::Installed(result)));
        });
    }

    pub fn flash(&mut self, text: impl Into<String>) {
        self.flash = Some((text.into(), self.tick + FLASH_TICKS));
        self.toast = false;
    }

    /// A confirmation, for as long as a footer message stays: `✓ text` above the composer.
    pub fn toast(&mut self, text: impl Into<String>) {
        self.flash(text);
        self.toast = true;
    }

    /// The footer's message when it is a confirmation, drawn as a toast.
    pub fn toast_text(&self) -> Option<&str> {
        self.flash
            .as_ref()
            .filter(|_| self.toast)
            .map(|(text, _)| text.as_str())
    }

    /// A first Ctrl+C asked to quit and a second one, now, would.
    pub fn quit_pending(&self) -> bool {
        self.quit_armed.is_some_and(|until| self.tick < until)
    }

    /// The tokens the model sent during the running turn, as its engine reported them
    /// (`⇣` on the status line); `None` until it reported any.
    pub fn turn_received(&self) -> Option<u64> {
        activity::received(&self.activity_events, self.turn_seq)
    }

    /// The footer's message; once it went, a message held by Enter still says what it waits
    /// for, until it goes.
    pub fn flash_text(&self) -> Option<&str> {
        self.flash
            .as_ref()
            .map(|(text, _)| text.as_str())
            .or_else(|| {
                self.pending_send
                    .as_ref()
                    .map(|_| match self.settings.resume {
                        Some(_) => tr!("loading the session…", "session en chargement…"),
                        None if self.waits_for_folder() => {
                            tr!("checking the folder…", "dossier en vérification…")
                        }
                        None => tr!("checking the sign-in…", "connexion en vérification…"),
                    })
            })
    }

    /// Something on screen moves with time: the spinner and the seconds of a turn, or a
    /// footer message that will go. Otherwise time alone redraws nothing.
    pub fn animated(&self) -> bool {
        self.busy || self.compacting_since.is_some() || self.flash.is_some() || self.revealing()
    }

    /// Text received is still being revealed: frames follow each other (about 60 a second)
    /// until it is all shown.
    pub fn revealing(&self) -> bool {
        self.transcript.pending()
    }

    /// One frame of the text being revealed; whether the screen changed.
    pub fn reveal(&mut self, now: Instant) -> bool {
        self.revealing() && self.transcript.advance(now)
    }

    pub fn palette(&self) -> theme::Palette {
        let detected = self.detected_background.unwrap_or_default();
        match self.settings.chrome.theme.as_ref() {
            Some(theme::Preference::Dark) => theme::Palette::Dark,
            Some(theme::Preference::Light) => theme::Palette::Light,
            Some(theme::Preference::Custom(theme)) => theme.base.unwrap_or(detected),
            _ => detected,
        }
    }

    pub fn custom_theme(&self) -> Option<std::sync::Arc<theme::Custom>> {
        match self.settings.chrome.theme.as_ref() {
            Some(theme::Preference::Custom(theme)) => Some(theme.clone()),
            _ => None,
        }
    }

    pub fn motion_tick(&self) -> usize {
        if self.reduced_motion {
            0
        } else {
            self.tick
        }
    }

    /// Bloub looks around on the opening screen, frame after frame, unless motion is reduced.
    pub fn bloub_moves(&self) -> bool {
        self.home() && !self.reduced_motion
    }

    /// No message yet, no task and nothing waiting for an answer: the opening screen. A card
    /// or a question takes every key, and only the session screen draws them, so one asked
    /// before the first message (a trust card while the session is prepared) makes the
    /// opening screen give way: no key goes to an answer the screen does not show.
    pub fn home(&self) -> bool {
        self.task.is_none()
            && self.transcript.is_empty()
            && self.cards.is_empty()
            && self.questions.is_empty()
    }

    /// The provider behind the engine in use, as the harness names it (`claude`, `chatgpt`).
    pub(super) fn engine_provider(&self) -> Option<&str> {
        let id = self.settings.engine.as_deref()?;
        self.engines
            .iter()
            .find(|engine| engine["id"] == id)
            .and_then(|engine| engine["provider"].as_str())
    }

    /// The engine in use as orcli names it outside its lists: its provider (`Claude`,
    /// `ChatGPT`), not the program behind it (`Claude Code`, `Codex`), else its name.
    pub fn engine_name(&self) -> String {
        let id = self.settings.engine.as_deref().unwrap_or_default();
        if id == OPENAI_COMPATIBLE {
            if let Some(instance) = self.instance() {
                if let Some(label) = self
                    .instances
                    .iter()
                    .find(|listed| listed["id"] == instance.as_str())
                    .and_then(|listed| listed["label"].as_str())
                {
                    return label.to_owned();
                }
            }
        }
        self.engines
            .iter()
            .find(|engine| engine["id"] == id)
            .and_then(|engine| {
                [&engine["providerName"], &engine["name"]]
                    .into_iter()
                    .find_map(|value| value.as_str().filter(|text| !text.is_empty()))
            })
            .unwrap_or(if id.is_empty() { "…" } else { id })
            .to_owned()
    }

    /// What the engine list says of an engine beside its name: its provider, then whether
    /// it is off or signed in, once the harness said it.
    fn engine_hint(&self, engine: &Value) -> String {
        let id = engine["id"].as_str().unwrap_or_default();
        let key = (engine["api"] == true).then(|| self.key_instance(id).is_some());
        let state = match (engine["enabled"] == false, self.signed_in(id)) {
            (true, _) if self.bash_harness => Some(tr!("CLI missing", "CLI manquant")),
            (true, _) => Some(tr!("off", "désactivé")),
            (false, _) if key == Some(true) => Some(tr!("key saved", "clé enregistrée")),
            (false, _) if key == Some(false) => Some(tr!("no API key", "pas de clé d’API")),
            (false, _) if self.via_cli(id) => Some(crate::doctor::via_cli(id)),
            (false, Some(true)) => Some(tr!("signed in", "connecté")),
            (false, Some(false)) => Some(tr!("not signed in", "non connecté")),
            (false, None)
                if self.bash_harness
                    && self
                        .logins
                        .get(id)
                        .is_some_and(|login| matches!(login.own, Some(Err(_)))) =>
            {
                Some(tr!("could not verify sign-in", "connexion non vérifiable"))
            }
            (false, None) => None,
        };
        let provider = engine["providerName"]
            .as_str()
            .filter(|name| !name.is_empty());
        [provider, state]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// The instance holding an API key for `engine`, ready to run: what its sessions and
    /// its models go through. Only an engine billed to the API (`api`) has one.
    fn key_instance(&self, engine: &str) -> Option<&str> {
        let preferred = self.preferred_keys.get(engine).map(String::as_str);
        self.instances
            .iter()
            .filter(|instance| Self::ready_key(instance, engine))
            .filter_map(|instance| instance["id"].as_str())
            .min_by_key(|id| Some(*id) != preferred)
    }

    fn ready_key(instance: &Value, engine: &str) -> bool {
        instance["driver"] == engine
            && instance["auth"] == "api-key"
            && instance["availability"]["state"] == "ready"
    }

    fn openrouter_key_ready(&self, id: &str) -> bool {
        self.instances
            .iter()
            .any(|instance| instance["id"] == id && Self::ready_key(instance, OPENROUTER))
    }

    /// The instance the engine in use runs on: the task's own once there is one, else
    /// what `instance_for` says of the engine picked.
    fn instance(&self) -> Option<String> {
        if let (Some(_), Some(fixed)) = (&self.task, &self.task_instance) {
            return fixed.clone();
        }
        self.instance_for(self.settings.engine.as_deref()?)
    }

    /// The instance a new task of `engine` runs on: its key when it is billed to the API,
    /// its CLI's when its destination is that login, else none.
    fn instance_for(&self, engine: &str) -> Option<String> {
        let described = self.engines.iter().find(|one| one["id"] == engine)?;
        if described["api"] == true {
            if engine == OPENAI_COMPATIBLE {
                return self.custom_instance.clone();
            }
            return self.key_instance(engine).map(str::to_owned);
        }
        match self.destination(engine) {
            Destination::Cli(instance) => Some(instance),
            _ => None,
        }
    }

    /// The engine a past session ran on: the one its journal names, else the driver of its
    /// instance as the harness lists it (`claude-cli` runs on `claude`). Until both lists
    /// are known, its instance's id, which is its engine's for a default instance.
    fn engine_of(&self, past: &Past) -> String {
        if self
            .engines
            .iter()
            .any(|engine| engine["id"] == past.engine.as_str())
        {
            return past.engine.clone();
        }
        past.instance
            .as_deref()
            .and_then(|id| self.driver_of(id))
            .map_or_else(|| past.engine.clone(), str::to_owned)
    }

    /// The driver of the instance `id` in the current listing: none while a listing is
    /// read, the previous one may no longer hold it.
    fn driver_of(&self, id: &str) -> Option<&str> {
        if self.listing != Some(Ok(())) {
            return None;
        }
        let listed = self.instances.iter().find(|listed| listed["id"] == id)?;
        listed["driver"].as_str()
    }

    /// An engine named by an instance's id (a past session's journal names only
    /// `claude-cli`, kept by `/new`) becomes that instance's driver once the harness lists
    /// it: nothing is sent to an engine named so.
    fn settle_engine(&mut self) {
        let Some(id) = self.settings.engine.clone() else {
            return;
        };
        if self
            .engines
            .iter()
            .any(|engine| engine["id"] == id.as_str())
        {
            return;
        }
        if let Some(driver) = self.driver_of(&id).map(str::to_owned) {
            if driver == OPENAI_COMPATIBLE {
                self.custom_instance = Some(id);
            }
            self.settings.engine = Some(driver);
            // A restored task can deliver the journal before the instance list.
            // Resolve its usage now and include the driver's own context events.
            if self.task.is_some() {
                self.activity_read();
                self.read_activity();
            }
        }
    }

    /// The past session's engine is one the harness announced: until then nothing is
    /// sent to it, since its journal may name only an instance (`claude-cli`).
    /// The instance a closed past session's journal names without its engine
    /// (`claude-cli`, or a default `claude`, whatever its name): that instance's driver in
    /// the latest listing decides.
    fn past_instance_only(&self) -> Option<&str> {
        let past = self
            .past
            .as_ref()
            .filter(|_| self.task.is_some() && self.closed)?;
        past.instance.as_deref().filter(|_| !past.engine_named)
    }

    fn past_engine_known(&self) -> bool {
        // Asked again (`reread`): the previous answer no longer counts.
        self.engines_listed
            && self
                .settings
                .engine
                .as_deref()
                .is_some_and(|id| self.engines.iter().any(|engine| engine["id"] == id))
    }

    /// Whether the own account of `engine` read signed in, once a read said it.
    fn signed_in(&self, engine: &str) -> Option<bool> {
        match self.logins.get(engine)?.own {
            Some(Ok(own)) => Some(own.connected),
            _ => None,
        }
    }

    /// The engine's sessions run on its CLI's login: its own account borrows it, or its
    /// destination is its CLI's instance.
    fn via_cli(&self, engine: &str) -> bool {
        let own = self.logins.get(engine).and_then(|login| login.own.as_ref());
        let borrowed = matches!(
            own,
            Some(Ok(Own {
                connected: true,
                borrowed: true
            }))
        );
        borrowed || matches!(self.destination(engine), Destination::Cli(_))
    }

    /// The instances borrowing the CLI's login of `engine` that the harness lists ready,
    /// with their index in `instances`: only those can run a session.
    fn ready_cli(&self, engine: &str) -> Vec<String> {
        self.instances
            .iter()
            .filter(|listed| {
                listed["driver"] == engine
                    && listed["auth"] == "subscription"
                    && listed["borrowed"] == true
                    && listed["availability"]["state"] == "ready"
            })
            .filter_map(|listed| Some(listed["id"].as_str()?.to_owned()))
            .collect()
    }

    /// Where a first message of `engine` goes: what this launch's reads say
    /// (`read_destination`), or while they are out, where it went last time it was
    /// connected (`remembered`), so that Enter sends at once as Codex CLI and OpenCode do.
    pub fn destination(&self, engine: &str) -> Destination {
        match self.read_destination(engine) {
            Destination::Reading if self.engines_listed => self
                .remembered
                .get(engine)
                .cloned()
                .unwrap_or(Destination::Reading),
            read => read,
        }
    }

    /// Where a first message of `engine` goes, from the reads of this generation alone:
    /// the engine list; for an engine that signs in, its own account; signed out, the
    /// instance listing, then its ready CLI instances in the listing's order. A listing,
    /// empty or refused, never decides before the own account read.
    fn read_destination(&self, engine: &str) -> Destination {
        // The engines asked again: what the previous list said no longer counts.
        if !self.engines_listed {
            return match &self.engines_error {
                Some(error) => Destination::Failed(error.clone()),
                None => Destination::Reading,
            };
        }
        let Some(described) = self.engines.iter().find(|one| one["id"] == engine) else {
            // Not announced: maybe an instance's id, whose driver the listing gives
            // (`settle_engine`); nothing goes to it before.
            return match (&self.engines_error, self.engines_listed, &self.listing) {
                (Some(error), ..) => Destination::Failed(error.clone()),
                (None, false, _) | (None, true, None) => Destination::Reading,
                // A listing asked since a key was saved: the one before no longer counts.
                _ if self.keys_reading => Destination::Reading,
                (None, true, Some(Err(error))) => Destination::Failed(error.clone()),
                (None, true, Some(Ok(()))) => Destination::Failed(trf!(
                    "the harness announces no engine and lists no instance named {engine}",
                    "le harness n’annonce aucun moteur ni ne liste d’instance nommés {engine}"
                )),
            };
        };
        // Billed to the API: its key is in the listing, the current one once a key is
        // saved, refused or not.
        if described["api"] == true {
            return match &self.listing {
                _ if self.keys_reading => Destination::Reading,
                None => Destination::Reading,
                Some(Err(error)) => Destination::Failed(error.clone()),
                Some(Ok(())) if engine == OPENAI_COMPATIBLE && self.custom_instance.is_none() => {
                    Destination::Failed(
                        tr!(
                            "Choose an endpoint with /engine openai-compatible",
                            "Choisis un endpoint avec /moteur openai-compatible"
                        )
                        .to_owned(),
                    )
                }
                Some(Ok(())) => Destination::Own,
            };
        }
        if described["accounts"] != true {
            return Destination::Own;
        }
        let Some(login) = self.logins.get(engine) else {
            return Destination::Reading;
        };
        match &login.own {
            None => return Destination::Reading,
            Some(Err(error)) => return Destination::Failed(error.clone()),
            Some(Ok(own)) if own.connected => return Destination::Own,
            Some(Ok(_)) => {}
        }
        if self.bash_harness {
            return Destination::Failed(tr!("Engine signed out. Use /connect or choose a connected engine with /engine.", "Moteur non connecté. Utilise /connect ou choisis un moteur connecté avec /moteur.").to_owned());
        }
        match &self.listing {
            None => return Destination::Reading,
            Some(Err(error)) => return Destination::Failed(error.clone()),
            Some(Ok(())) => {}
        }
        let mut failed = None;
        for id in self.ready_cli(engine) {
            match login.cli.get(&id).and_then(|(_, read)| read.as_ref()) {
                None => return Destination::Reading,
                Some(Ok(true)) => return Destination::Cli(id),
                Some(Ok(false)) => {}
                Some(Err(error)) => {
                    failed.get_or_insert_with(|| error.clone());
                }
            }
        }
        failed.map_or(Destination::Own, Destination::Failed)
    }

    /// Reads the own account of `engine` again, in a new generation: what was read
    /// before, and every answer still to come for it, no longer counts.
    fn refresh_login(&mut self, engine: &str) {
        let Some(at) = self.engines.iter().position(|one| one["id"] == engine) else {
            return;
        };
        let described = &self.engines[at];
        let Some(provider) = described["provider"].as_str().map(str::to_owned) else {
            return;
        };
        if described["accounts"] != true || described["api"] == true {
            return;
        }
        let login = self.logins.entry(engine.to_owned()).or_default();
        login.generation += 1;
        login.own = None;
        login.cli.clear();
        let call = Call::Account(at, login.generation);
        self.call(call, "harness_account", json!({ "provider": provider }));
    }

    /// Lists the instances again: the CLI reads numbered by the previous listing go.
    fn refresh_listing(&mut self) {
        self.listing = None;
        self.listing_generation += 1;
        for login in self.logins.values_mut() {
            login.cli.clear();
        }
        let call = Call::Instances(self.listing_generation);
        self.call(call, "harness_provider_instances", Value::Null);
    }

    /// Lists the instances again after a key was saved: only the engines billed to the
    /// API wait for it. The other engines' accounts, and the CLI reads already answered
    /// (by instance id), stand: a key changes none of them.
    fn refresh_keys(&mut self) {
        // The models of an engine billed to the API may follow its key; another engine's
        // stay, its instance unchanged.
        let api = |engine: &str| {
            self.engines
                .iter()
                .any(|one| one["id"] == engine && one["api"] == true)
        };
        self.models_stale |= self.settings.engine.as_deref().is_some_and(api);
        self.read_keys();
    }

    fn read_keys(&mut self) {
        self.keys_reading = true;
        self.listing_generation += 1;
        let call = Call::Instances(self.listing_generation);
        self.call(call, "harness_provider_instances", Value::Null);
    }

    /// Reads the accounts of `engine`'s ready CLI instances not asked yet in this
    /// generation, once its own account read signed out and the instances are listed:
    /// the only case they serve, each read once.
    fn read_cli_accounts(&mut self, engine: &str) {
        let signed_out = matches!(
            self.logins.get(engine).and_then(|login| login.own.as_ref()),
            Some(Ok(Own {
                connected: false,
                ..
            }))
        );
        if !signed_out || self.listing != Some(Ok(())) {
            return;
        }
        let provider = self
            .engines
            .iter()
            .find(|one| one["id"] == engine)
            .and_then(|one| one["provider"].as_str())
            .map(str::to_owned);
        let Some(provider) = provider else { return };
        for id in self.ready_cli(engine) {
            let Some(login) = self.logins.get_mut(engine) else {
                return;
            };
            // Asked once per generation: its answer goes to its id, whatever listing
            // came since.
            if login.cli.contains_key(&id) {
                continue;
            }
            login
                .cli
                .insert(id.clone(), (self.listing_generation, None));
            let (engine, asked) = (engine.to_owned(), self.listing_generation);
            let call = Call::CliAccount(engine, id.clone(), asked, login.generation);
            let params = json!({ "provider": provider, "instance": id });
            self.call(call, "harness_account", params);
        }
    }

    /// Reads what `engine`'s destination depends on again: its own account, and the
    /// lists that failed.
    fn reread(&mut self, engine: &str) {
        self.refresh_login(engine);
        let unknown = !self.engines.iter().any(|one| one["id"] == engine);
        if matches!(self.listing, Some(Err(_))) || (unknown && self.listing.is_some()) {
            self.refresh_listing();
        }
        // An engine the list does not announce may be announced now (a past session's
        // driver): the list is asked again, and read as pending until it answers.
        if self.engines_error.take().is_some() || unknown {
            self.engines_listed = false;
            self.call(Call::Engines, "harness_engines", Value::Null);
        }
    }

    /// Check the selected provider again. Its CLI may have signed in or out
    /// since the engine list was displayed.
    fn choose_login(&mut self, id: &str, select_engine: bool) {
        if self.signing_out {
            return self.flash(tr!("Signing out…", "Déconnexion en cours…"));
        }
        if self.bash_harness {
            self.external_login = Some(id.to_owned());
            return;
        }
        let Some(engine) = self.engines.iter().find(|engine| engine["id"] == id) else {
            return;
        };
        let name = engine["name"].as_str().unwrap_or(id).to_owned();
        if engine["accounts"] == true && engine["api"] != true && engine["provider"].is_string() {
            // A read in flight is waited for, not started again; the listing is read again
            // too, since its CLI may have become ready meanwhile.
            let in_flight = self.logins.get(id).is_some_and(|login| login.own.is_none());
            // Checked, never taken from what was kept last time.
            self.remembered.remove(id);
            if !in_flight {
                self.refresh_login(id);
            }
            if self.listing.is_some() {
                self.refresh_listing();
            }
            if self.engines_error.take().is_some() {
                self.call(Call::Engines, "harness_engines", Value::Null);
            }
            self.dialog = Some(Dialog::CheckingLogin {
                engine: id.to_owned(),
                name,
                select_engine,
            });
            return;
        }
        self.sign_in(id, None, select_engine);
    }

    pub fn finished_external_login(&mut self, engine: &str, result: Result<(), String>) {
        self.remembered.remove(engine);
        self.call(Call::Engines, "harness_engines", Value::Null);
        self.refresh_login(engine);
        self.flash(match result {
            Ok(()) => tr!("Sign-in verified", "Connexion vérifiée").to_owned(),
            Err(error) => error,
        });
    }

    /// A read of a sign-in or of a list answered: what waited for it goes on (`/login`),
    /// a message refused meanwhile is said ready to send, and the model list follows
    /// where the next message goes.
    fn login_checked(&mut self) {
        self.keep_sign_ins();
        // The user can open the list before the account replies arrive.
        if matches!(&self.dialog, Some(Dialog::Picker(picker))
            if !picker.inline && matches!(picker.kind, PickerKind::Login | PickerKind::Engine))
        {
            self.refresh_picker_choices(self.engine_choices());
        }
        if let Some(engine) = self.bash_engine_to_check.clone() {
            match self.read_destination(&engine) {
                Destination::Reading => {}
                Destination::Failed(error) => {
                    self.bash_engine_to_check = None;
                    self.pending_send = None;
                    self.flash(error);
                }
                Destination::Own | Destination::Cli(_) => {
                    self.bash_engine_to_check = None;
                    if self.task.is_none() || self.can_switch_engine() {
                        if self.settings.engine.as_deref() != Some(&engine) {
                            self.select_engine(engine);
                        }
                        if !self.busy {
                            let name = self.engine_name();
                            self.flash(trf!("{name} is selected", "{name} est sélectionné"));
                        }
                    } else {
                        self.pending_send = None;
                        self.flash(busy());
                    }
                }
            }
        }
        if let Some(Dialog::CheckingLogin {
            engine,
            select_engine,
            ..
        }) = &self.dialog
        {
            // Esc or another dialog discards this intent. Never act on a remembered login.
            if self.read_destination(engine) != Destination::Reading {
                let (id, select_engine) = (engine.clone(), *select_engine);
                self.dialog = None;
                if select_engine && !self.can_switch_engine() {
                    self.flash(busy());
                } else if select_engine && (self.signed_in(&id) == Some(true) || self.via_cli(&id))
                {
                    self.use_connected_engine(id);
                } else {
                    self.sign_in(&id, None, select_engine);
                }
            }
        }
        // The model list first: a speed kept for the engine waits for it.
        self.sync_models();
        self.release_pending();
    }

    /// A message Enter held goes once where it goes is known: after a read answered, or
    /// once another engine is chosen (its sign-in may be known already).
    fn release_pending(&mut self) {
        if self.pending_send.is_some() {
            match self.send_destination() {
                Destination::Reading => {}
                Destination::Failed(error) if self.retry.take().is_some() => {
                    // The refusal stays on screen; the read's reason under it.
                    self.pending_send = None;
                    self.flash(error);
                }
                Destination::Failed(error) => {
                    self.pending_send = None;
                    // The reason first: a narrow footer cuts the end.
                    self.flash(trf!(
                        "{error} · enter reads it again",
                        "{error} · entrée relit la connexion"
                    ));
                }
                // It goes by itself, once, as that Enter asked; an input changed since (or
                // a list, the shell, open over it) waits for the next Enter.
                // A speed kept names its tier from the engine's model list: the message
                // waits for that list (`Call::Models`) rather than go without its tier.
                Destination::Own | Destination::Cli(_)
                    if self.speed_fast.is_some() && !self.models_settled() => {}
                // A new task's placement read again (after a refused start): it waits for
                // the folder's answer, which releases it.
                Destination::Own | Destination::Cli(_) if self.waits_for_folder() => {}
                // Refused where it went: it goes again only to another connected place,
                // once; else it stays in the input under the refusal.
                Destination::Own | Destination::Cli(_) if !self.retry_elsewhere() => {
                    self.pending_send = None;
                    self.flash = None;
                }
                Destination::Own | Destination::Cli(_) => {
                    let pending = self.pending_send.take();
                    if pending == Some(self.pending_input())
                        && self.dialog.is_none()
                        && !self.shell_mode
                    {
                        self.flash = None;
                        self.submit();
                    } else {
                        self.flash(tr!("ready: press enter", "prêt : appuie sur entrée"));
                    }
                }
            }
        }
    }

    /// Where a new task's message goes is known, and only its placement is still read
    /// (again after a refused start): the folder's answer releases it.
    fn waits_for_folder(&self) -> bool {
        self.task.is_none()
            && self.settings.placement.is_none()
            && self.folder_error.is_none()
            && matches!(
                self.send_destination(),
                Destination::Own | Destination::Cli(_)
            )
    }

    /// No refused start waits, or the reads found another connected destination than
    /// the refused one for its engine. Asked once: a refused retry never retries.
    fn retry_elsewhere(&mut self) -> bool {
        let Some((engine, refused)) = self.retry.take() else {
            return true;
        };
        if self.settings.engine.as_deref() != Some(engine.as_str()) {
            return true;
        }
        let instance = self.instance_for(&engine);
        let connected = match &instance {
            Some(_) => true,
            None => self.signed_in(&engine) == Some(true),
        };
        connected && instance != refused
    }

    /// Where the message typed now goes: a session already open, or a past one whose
    /// engine the harness announced, needs nothing more (`Own`); a new task, or a past
    /// one whose journal named only an instance, its engine's `destination`.
    fn send_destination(&self) -> Destination {
        if self.bash_engine_to_check.is_some() {
            return Destination::Reading;
        }
        let Some(engine) = self.settings.engine.as_deref() else {
            return Destination::Reading;
        };
        // A past session asked for (`resume`) and its journal not read yet: the message
        // is for it, never for a new task nor for the session still open.
        if self.settings.resume.is_some() {
            return Destination::Reading;
        }
        if self.bash_harness {
            return self.read_destination(engine);
        }
        if self.task.is_some() && !self.closed {
            return Destination::Own;
        }
        // A journal naming only an instance resumes once the latest listing, asked last,
        // still maps it to the engine: never on what an earlier listing said.
        if let Some(instance) = self.past_instance_only() {
            if !self.past_engine_known() {
                return self.destination(engine);
            }
            return match &self.listing {
                // A listing asked since a key was saved: the one before no longer counts.
                _ if self.keys_reading => Destination::Reading,
                None => Destination::Reading,
                Some(Err(error)) => Destination::Failed(error.clone()),
                Some(Ok(())) if self.driver_of(instance) == Some(engine) => Destination::Own,
                Some(Ok(())) => Destination::Failed(trf!(
                    "the harness no longer lists instance {instance}",
                    "le harness ne liste plus l’instance {instance}"
                )),
            };
        }
        if self.task.is_some() && self.past_engine_known() {
            return Destination::Own;
        }
        self.destination(engine)
    }

    /// Whether each engine that signs in is, and the keys kept, read again from the
    /// start: at startup and after a sign-in. The model list is asked again once known.
    fn load_accounts(&mut self) {
        self.models_stale = true;
        // Only the launch's first reads go on what was kept: after a sign-in, or once
        // read, the sign-in may have changed here.
        let launch = self.logins.is_empty();
        self.remembered.clear();
        let ids: Vec<String> = self
            .engines
            .iter()
            .filter_map(|engine| engine["id"].as_str().map(str::to_owned))
            .collect();
        for id in ids {
            self.refresh_login(&id);
        }
        self.refresh_listing();
        if launch {
            self.recall_sign_ins();
        }
    }

    /// The engines kept connected last time (`last.json`'s `signIn`) go there until read;
    /// a CLI instance kept is read at once, beside the own account, rather than after it.
    fn recall_sign_ins(&mut self) {
        let kept = self.kept();
        let ids: Vec<String> = self.logins.keys().cloned().collect();
        for engine in ids {
            let sign_in = &kept["signIn"][&engine];
            if sign_in["connected"] != true {
                continue;
            }
            let Some(id) = sign_in["instance"].as_str().map(str::to_owned) else {
                self.remembered.insert(engine, Destination::Own);
                continue;
            };
            let provider = self
                .engines
                .iter()
                .find(|one| one["id"] == engine.as_str())
                .and_then(|one| one["provider"].as_str())
                .map(str::to_owned);
            let (Some(provider), Some(login)) = (provider, self.logins.get_mut(&engine)) else {
                continue;
            };
            // Asked under this listing: `read_cli_accounts` does not ask it again.
            login
                .cli
                .insert(id.clone(), (self.listing_generation, None));
            let call = Call::CliAccount(
                engine.clone(),
                id.clone(),
                self.listing_generation,
                login.generation,
            );
            let params = json!({ "provider": provider, "instance": id });
            self.call(call, "harness_account", params);
            self.remembered.insert(engine, Destination::Cli(id));
        }
    }

    /// Keeps where each engine's sign-in, once read, sends a first message (`signIn` in
    /// `last.json`), and drops what was kept for this launch once read.
    fn keep_sign_ins(&mut self) {
        // The read a kept destination stands on said otherwise: it no longer counts,
        // even while the others are out.
        let contradicted: Vec<String> = self
            .remembered
            .iter()
            .filter(|(engine, kept)| {
                let Some(login) = self.logins.get(*engine) else {
                    return false;
                };
                match kept {
                    Destination::Cli(id) => {
                        matches!(login.cli.get(id), Some((_, Some(Ok(false) | Err(_)))))
                    }
                    _ => matches!(
                        login.own,
                        Some(
                            Ok(Own {
                                connected: false,
                                ..
                            }) | Err(_)
                        )
                    ),
                }
            })
            .map(|(engine, _)| engine.clone())
            .collect();
        for engine in contradicted {
            self.remembered.remove(&engine);
        }
        let mut known = Vec::new();
        for engine in &self.engines {
            let Some(id) = engine["id"].as_str() else {
                continue;
            };
            if engine["accounts"] != true || engine["api"] == true {
                continue;
            }
            let (instance, connected) = match self.read_destination(id) {
                Destination::Reading => continue,
                Destination::Cli(instance) => (Some(instance), true),
                Destination::Own => (None, self.signed_in(id) == Some(true)),
                Destination::Failed(_) => (None, false),
            };
            known.push((
                id.to_owned(),
                json!({ "instance": instance, "connected": connected }),
            ));
        }
        if known.is_empty() {
            return;
        }
        for (id, _) in &known {
            self.remembered.remove(id);
        }
        let kept = self.kept();
        if known.iter().all(|(id, read)| kept["signIn"][id] == *read) {
            return;
        }
        self.keep(|kept| {
            if !kept["signIn"].is_object() {
                kept["signIn"] = json!({});
            }
            for (id, read) in known {
                kept["signIn"][id] = read;
            }
        });
    }

    /// A first message whose start waited (for a folder of its own) goes where the reads
    /// say now: they may have answered since it was sent on what was kept.
    fn resolve_again(&mut self, params: &mut Value) {
        let Some(engine) = params["engine"].as_str().map(str::to_owned) else {
            return;
        };
        if !matches!(
            self.destination(&engine),
            Destination::Own | Destination::Cli(_)
        ) {
            return;
        }
        let instance = self.instance_for(&engine);
        match &instance {
            Some(id) => params["instance"] = json!(id),
            None => {
                if let Some(params) = params.as_object_mut() {
                    params.remove("instance");
                }
            }
        }
        if self.read_destination(&engine) != Destination::Reading {
            self.optimistic = None;
        } else if let Some((_, used)) = &mut self.optimistic {
            used.clone_from(&instance);
        }
        self.task_instance = Some(instance);
    }

    /// The first turn, started on what was kept, was refused: what was kept no longer
    /// counts, here and at the next launch (kept signed out until a read says otherwise),
    /// and the message waits in the input to go once by itself to another connected
    /// destination, when the reads find one (`release_pending`).
    fn refused_start(&mut self) {
        let Some((engine, instance)) = self.optimistic.take() else {
            return;
        };
        self.remembered.remove(&engine);
        let read = json!({ "instance": instance, "connected": false });
        self.keep(|kept| {
            if !kept["signIn"].is_object() {
                kept["signIn"] = json!({});
            }
            kept["signIn"][&engine] = read;
        });
        // A command's prompt was not in the input: nothing of it waits.
        let Some(sent) = self.sent_input.take() else {
            return;
        };
        self.retry = Some((engine, instance));
        // Typed into since: it waits as it was sent, so the input no longer matches and
        // nothing goes by itself (`ready: press enter`).
        let typed = self.pending_input();
        self.pending_send = Some(match typed.message == sent {
            true => typed,
            false => PendingSend {
                typed: String::new(),
                message: sent,
                task: self.task.clone(),
            },
        });
        self.release_pending();
    }

    /// Opens the diagnosis and asks the session's own daemon for it: another orcli
    /// could not, one harness holding the data folder.
    fn open_doctor(&mut self) {
        self.dialog = Some(Dialog::Report(Report::default()));
        let Some(daemon) = self.daemon.clone() else {
            return;
        };
        let tx = self.tx.clone();
        let keyboard = !self.keys.legacy();
        std::thread::spawn(move || {
            let mut report = crate::doctor::collect(&|method, params| daemon.call(method, params));
            report["terminal"] = crate::doctor::terminal(Some(keyboard));
            let _ = tx.send(Msg::Reply(Call::Doctor, Ok(report)));
        });
    }

    /// What `harness_account` is asked for the engine in use: its provider, and the instance
    /// or the account the session runs on. `None` while the engine's destination is read.
    fn account_params(&self) -> Option<Value> {
        let engine = self.settings.engine.as_deref()?;
        let instance = self.instance();
        let provider = self
            .engines
            .iter()
            .find(|row| row["id"] == engine)
            .and_then(|row| row["provider"].as_str())
            .filter(|_| {
                self.task.is_some()
                    || instance.is_some()
                    || self.destination(engine) != Destination::Reading
            })?;
        let mut params = json!({ "provider": provider });
        if let Some(instance) = instance {
            params["instance"] = json!(instance);
        } else if let Some(account) = self.past.as_ref().and_then(|past| past.account.as_ref()) {
            params["account"] = json!(account);
        }
        Some(params)
    }

    fn open_status(&mut self) {
        self.status_reports += 1;
        let report = self.status_reports;
        let now = sessions::now_ms();
        let until = (now.div_euclid(status::SLOT_MS) + 1) * status::SLOT_MS;
        let mut reads = vec![(
            StatusRead::Usage,
            "harness_usage_summary",
            json!({ "sinceMs": until - status::HISTORY_DAYS * status::DAY_MS, "untilMs": until }),
        )];
        if let Some(engine) = self.settings.engine.as_deref() {
            if let Some(params) = self.account_params() {
                reads.push((StatusRead::Account, "harness_account", params));
            }
            if let Some(task) = &self.task {
                reads.push((StatusRead::Journal, "harness_journal", json!({
                    "taskId": task,
                    "kinds": ["task.model_selected", format!("engine.{engine}.model_not_restored")],
                    "limit": 1,
                })));
                // What fills the context, as the engine reported it after its last turn
                // (Claude Code's `/context`); nothing for an engine that does not say.
                reads.push((
                    StatusRead::Context,
                    "harness_journal",
                    json!({
                        "taskId": task,
                        "kind": format!("engine.{engine}.context"),
                        "limit": 1,
                    }),
                ));
            }
        }
        self.dialog = Some(Dialog::Report(Report {
            status: Some(StatusReport {
                id: report,
                pending: reads.len(),
                ..Default::default()
            }),
            ..Default::default()
        }));
        for (read, method, params) in reads {
            self.call(Call::StatusReport(report, read), method, params);
        }
    }

    fn side_question(&mut self, question: &str) {
        if !self.supports("sideQuestionProtocol") {
            return self.flash(tr!(
                "this harness does not support side questions",
                "ce harness ne prend pas en charge les questions à part"
            ));
        }
        let Some(task) = self.task.clone() else {
            return self.flash(tr!(
                "a side question needs an active session",
                "une question à part nécessite une session active"
            ));
        };
        if question.is_empty() {
            return self.flash(tr!(
                "Usage: /btw <question>",
                "Utilisation : /btw <question>"
            ));
        }
        self.status_reports += 1;
        let id = self.status_reports;
        self.dialog = Some(Dialog::Report(Report {
            side_question: Some(dialog::SideQuestion { id, answer: None }),
            ..Default::default()
        }));
        self.call(
            Call::SideQuestion(id, task.clone()),
            "harness_side_question",
            json!({ "taskId": task, "question": question }),
        );
    }

    fn open_command_report(&mut self, kind: super::reports::Kind) {
        use super::reports::{CommandReport, Read};
        self.status_reports += 1;
        let report = self.status_reports;
        let mut reads = Vec::new();
        if let Some(task) = &self.task {
            reads.push((
                Read::Journal,
                "harness_journal",
                json!({ "taskId": task, "kinds": kind.events(), "limit": 2000 }),
            ));
        }
        let command = CommandReport::new(report, kind, reads.len());
        self.dialog = Some(Dialog::Report(Report {
            command: Some(command),
            ..Default::default()
        }));
        for (read, method, params) in reads {
            self.call(Call::CommandReport(report, read), method, params);
        }
    }

    pub(super) fn status_selection(&self, journal: &Value) -> [Option<String>; 3] {
        let selected = if self.settings.model.is_none()
            && self.settings.effort.is_none()
            && self.speed_fast.is_none()
        {
            journal.as_array().and_then(|rows| rows.first()).map(|row| {
                if row["kind"] == "task.model_selected" {
                    &row["payload"]
                } else {
                    &row["payload"]["kept"]
                }
            })
        } else {
            None
        };
        let id = selected.and_then(|payload| payload["model"].as_str());
        let entry = if let Some(id) = id {
            self.models.iter().find(|model| model["id"] == id)
        } else {
            self.model_entry()
        };
        let model = if let Some(id) = id {
            Some(
                entry
                    .and_then(|entry| entry["name"].as_str())
                    .unwrap_or(id)
                    .to_owned(),
            )
        } else {
            Some(self.configured_model_name()).filter(|name| name != "…")
        };
        let effort = self
            .settings
            .effort
            .clone()
            .or_else(|| {
                selected
                    .and_then(|payload| payload["effort"].as_str())
                    .map(str::to_owned)
            })
            .or_else(|| {
                entry
                    .and_then(|entry| entry["defaultEffort"].as_str())
                    .map(str::to_owned)
            });
        let speed = if selected.is_some_and(|payload| payload["fast"].as_str().is_some()) {
            Some(tr!("Fast", "Rapide"))
        } else if selected.is_some() {
            entry
                .and_then(|entry| entry["fast"]["id"].as_str())
                .map(|_| tr!("Standard", "Standard"))
        } else {
            self.speed_name()
        };
        [model, effort, speed.map(str::to_owned)]
    }

    /// The keys of the diagnosis: the arrows and the page keys scroll it, Esc, Enter or
    /// `q` close it.
    fn report_key(&mut self, action: Option<KeyAction>) {
        use KeyAction::*;
        let Some(Dialog::Report(report)) = &mut self.dialog else {
            return;
        };
        match action {
            // Enter closes a report, and goes to the next period on the Stats tab of /status.
            Some(Submit)
                if report.shows_status()
                    && report.status.as_ref().is_some_and(StatusReport::on_stats) =>
            {
                if let Some(status) = &mut report.status {
                    status.next_period();
                }
            }
            Some(Cancel | Submit | ReportClose) => self.dialog = None,
            Some(Up) => report.scroll = report.scroll.saturating_sub(1),
            Some(Down) => report.scroll += 1,
            Some(PageUp) => report.scroll = report.scroll.saturating_sub(10),
            Some(PageDown) => report.scroll += 10,
            Some(Home) => report.scroll = 0,
            // The tabs of /status: tab and shift+tab as in Claude Code, and the arrows.
            Some(side @ (Left | Right | Complete | CycleMode)) => {
                if let Some(status) = &mut report.status {
                    status.turn(matches!(side, Right | Complete));
                    report.scroll = 0;
                }
            }
            _ => {}
        }
    }

    /// The providers to sign in to: every engine, with its state.
    fn open_login(&mut self) {
        if self.signing_out {
            return self.flash(tr!("Signing out…", "Déconnexion en cours…"));
        }
        let mut picker = Picker::new(
            PickerKind::Login,
            dialog::command_title("login"),
            self.engine_choices(),
        );
        picker.empty = Some(tr!(
            "the harness announced no engine",
            "le harness n’a annoncé aucun moteur"
        ));
        self.dialog = Some(Dialog::Picker(picker));
    }

    fn open_logout(&mut self) {
        if self.busy || self.halting || self.starting || self.signing_out {
            return self.flash(busy());
        }
        if self.bash_harness {
            return self.flash(tr!(
                "Sign out in the original CLI.",
                "Déconnecte-toi dans le CLI d’origine."
            ));
        }
        self.sign_ins += 1;
        let mut picker = Picker::new(
            PickerKind::Logout,
            tr!("Sign out", "Se déconnecter"),
            Vec::new(),
        );
        picker.empty = Some(tr!("Checking accounts…", "Vérification des comptes…"));
        picker.logout.pending = 1;
        self.dialog = Some(Dialog::Picker(picker));
        self.call(
            Call::LogoutInstances(self.sign_ins),
            "harness_provider_instances",
            Value::Null,
        );
    }

    fn logout_picker(&mut self, attempt: u32) -> Option<&mut Picker> {
        match &mut self.dialog {
            Some(
                Dialog::Picker(picker)
                | Dialog::Confirm {
                    picker: Some(picker),
                    ..
                },
            ) if picker.kind == PickerKind::Logout && attempt == self.sign_ins => Some(picker),
            _ => None,
        }
    }

    fn logout_instances(&mut self, attempt: u32, result: Result<Value, String>) {
        if self.logout_picker(attempt).is_none() {
            return;
        }
        let instances = match result {
            Ok(instances) => instances,
            Err(error) => {
                self.dialog = None;
                return self.logout_error(error);
            }
        };
        let mut reads = Vec::new();
        for descriptor in &self.engines {
            let (Some(engine), Some(provider)) =
                (descriptor["id"].as_str(), descriptor["provider"].as_str())
            else {
                continue;
            };
            if descriptor["api"] == true
                || (descriptor["accounts"] != true && descriptor["terminalLogin"] != true)
            {
                continue;
            }
            let default = json!({"provider":provider});
            reads.push((engine.to_owned(), provider.to_owned(), default));
            for item in instances.as_array().into_iter().flatten().filter(|item| {
                item["driver"] == engine
                    && item["auth"] == "subscription"
                    && item["default"] == false
                    && item["borrowed"] == false
                    && item["legacyAccount"]
                        .as_str()
                        .is_some_and(|id| id != "default" && id != "cli")
            }) {
                reads.push((
                    engine.to_owned(),
                    provider.to_owned(),
                    json!({"provider":provider,"account":item["legacyAccount"]}),
                ));
            }
        }
        if let Some(picker) = self.logout_picker(attempt) {
            picker.logout.borrowed = instances
                .as_array()
                .into_iter()
                .flatten()
                .any(|item| item["borrowed"] == true);
            picker.logout.pending += reads.len();
            picker.logout_keys(&instances);
            picker.logout_read();
        }
        for (engine, provider, params) in reads {
            self.call(
                Call::LogoutAccount(attempt, engine, provider),
                "harness_account",
                params,
            );
        }
    }

    fn confirm_logout(&mut self) {
        let Some(picker) = self.logout_picker(self.sign_ins) else {
            return;
        };
        let Some(choice) = picker.chosen() else {
            return;
        };
        let Some(target) = picker.logout.target(&choice.id) else {
            return;
        };
        if let Some(Dialog::Picker(picker)) = self.dialog.take() {
            self.dialog = Some(Dialog::Confirm {
                title: if target.method == "harness_provider_instance_remove" {
                    tr!(
                        "Remove this saved connection and its key?",
                        "Supprimer cette connexion et sa clé ?"
                    )
                } else {
                    tr!("Sign out of this account?", "Se déconnecter de ce compte ?")
                },
                message: format!("{} · {}", choice.label, choice.hint),
                picker: Some(picker),
                action: Confirmation::Logout(target),
            });
        }
    }

    fn logout_error(&mut self, error: String) {
        if catalog::unknown_method(&error) {
            self.flash(tr!(
                "This harness does not support sign-out. Update it first.",
                "Ce harness ne prend pas en charge la déconnexion. Mets-le à jour."
            ));
        } else {
            self.flash(error);
        }
    }

    fn open_openrouter(&mut self) {
        self.sign_ins += 1;
        let request = self.sign_ins;
        self.openrouter_picker(
            OpenRouterConnect::Catalog(request),
            tr!(
                "Loading OpenRouter models…",
                "Chargement des modèles OpenRouter…"
            ),
        );
        self.call(
            Call::OpenRouterCatalog(request),
            "harness_model_catalog",
            json!({ "engine": OPENROUTER, "provider": OPENROUTER }),
        );
    }

    fn openrouter_picker(&mut self, phase: OpenRouterConnect, message: &'static str) {
        let mut picker = Picker::new(
            PickerKind::OpenRouterModels,
            tr!("OpenRouter models", "Modèles OpenRouter"),
            Vec::new(),
        );
        picker.empty = Some(message);
        picker.openrouter = Some(phase);
        self.dialog = Some(Dialog::Picker(picker));
    }

    fn openrouter_preview(&mut self, request: u32, result: Result<Value, String>) {
        let Some(Dialog::Picker(picker)) = &mut self.dialog else {
            return;
        };
        if !matches!(picker.openrouter, Some(OpenRouterConnect::Catalog(asked)) if asked == request)
        {
            return;
        }
        let preview = match result {
            Ok(preview) => preview,
            Err(error) => return self.openrouter_retry(None, error),
        };
        let mut choices: Vec<_> = preview["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|model| model["compatible"] == true)
            .filter_map(|model| {
                let slug = model["id"].as_str().filter(|id| !id.ends_with(":batch"))?;
                let id = format!("{OPENROUTER}/{slug}");
                let mut choice = Choice::new(&id, model["name"].as_str().unwrap_or(slug), slug);
                choice.favorite = self
                    .model_order
                    .get(OPENROUTER)
                    .is_some_and(|order| order.favorites.contains(&id));
                Some(choice)
            })
            .collect();
        if choices.is_empty() {
            return self.openrouter_retry(
                None,
                tr!(
                    "The catalog has no compatible OpenRouter models.",
                    "Le catalogue ne contient aucun modèle OpenRouter compatible."
                )
                .to_owned(),
            );
        }
        // A provider gets the position of its highest-ranked model, followed
        // by its next distinct model. Routing variants don't get a second slot.
        let mut providers: Vec<(&str, Vec<(&str, String)>)> = Vec::new();
        for slug in preview["frontier"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let Some((provider, model)) = slug.split_once('/') else {
                continue;
            };
            let id = format!("{OPENROUTER}/{slug}");
            if !choices.iter().any(|choice| choice.id == id) {
                continue;
            }
            let model = model.split_once(':').map_or(model, |(model, _)| model);
            if let Some((_, models)) = providers.iter_mut().find(|(name, _)| *name == provider) {
                if models.len() < 2 && !models.iter().any(|(name, _)| *name == model) {
                    models.push((model, id));
                }
            } else if providers.len() < 4 {
                providers.push((provider, vec![(model, id)]));
            }
        }
        let frontier: Vec<_> = providers
            .into_iter()
            .flat_map(|(_, models)| models.into_iter().map(|(_, id)| id))
            .collect();
        choices.sort_by_key(|choice| {
            frontier
                .iter()
                .position(|id| id == &choice.id)
                .unwrap_or(usize::MAX)
        });
        picker.frontier = frontier;
        picker.choices = choices;
        picker.selected = 0;
        picker.empty = None;
        picker.openrouter = Some(OpenRouterConnect::Choose);
    }

    fn openrouter_check_key(&mut self, selection: OpenRouterSelection) {
        self.openrouter_picker(
            OpenRouterConnect::Listing(selection),
            tr!(
                "Checking saved API keys…",
                "Vérification des clés d’API enregistrées…"
            ),
        );
        self.refresh_keys();
    }

    fn openrouter_listed(&mut self) {
        let Some(Dialog::Picker(picker)) = &self.dialog else {
            return;
        };
        let Some(OpenRouterConnect::Listing(selection)) = &picker.openrouter else {
            return;
        };
        let Some(listing) = &self.listing else {
            return;
        };
        let selection = selection.clone();
        if let Err(error) = listing {
            return self.openrouter_retry(Some(selection), error.clone());
        }
        let instance = match &selection.instance {
            Some(id) if self.openrouter_key_ready(id) => id.clone(),
            Some(_) => {
                return self.openrouter_retry(
                    Some(selection),
                    tr!(
                        "The saved key is unavailable.",
                        "La clé enregistrée est indisponible."
                    )
                    .to_owned(),
                );
            }
            None => {
                let ready = if self.settings.engine.as_deref() == Some(OPENROUTER) {
                    self.instance()
                } else {
                    self.instance_for(OPENROUTER)
                }
                .filter(|id| self.openrouter_key_ready(id))
                .or_else(|| self.key_instance(OPENROUTER).map(str::to_owned));
                let Some(id) = ready else {
                    return self.sign_in(OPENROUTER, Some(selection.model), false);
                };
                id
            }
        };
        self.sign_ins += 1;
        let request = self.sign_ins;
        self.openrouter_picker(
            OpenRouterConnect::Checking {
                model: selection.model,
                instance: instance.clone(),
                request,
            },
            tr!(
                "Checking the selected model…",
                "Vérification du modèle sélectionné…"
            ),
        );
        self.call(
            Call::OpenRouterModels(request),
            "harness_models",
            json!({ "engine": OPENROUTER, "instance": instance }),
        );
    }

    fn openrouter_catalog(&mut self, request: u32, result: Result<Value, String>) {
        let Some(Dialog::Picker(picker)) = &self.dialog else {
            return;
        };
        let Some(OpenRouterConnect::Checking {
            model,
            instance,
            request: asked,
        }) = &picker.openrouter
        else {
            return;
        };
        if *asked != request {
            return;
        }
        let (model, instance) = (model.clone(), instance.clone());
        let models = match result {
            Ok(value) => value.as_array().cloned().unwrap_or_default(),
            Err(error) => {
                return self.openrouter_retry(
                    Some(OpenRouterSelection {
                        model,
                        instance: Some(instance),
                    }),
                    error,
                )
            }
        };
        if models.is_empty() {
            return self.openrouter_retry(
                Some(OpenRouterSelection {
                    model,
                    instance: Some(instance),
                }),
                tr!(
                    "The catalog has no OpenRouter models.",
                    "Le catalogue ne contient aucun modèle OpenRouter."
                )
                .to_owned(),
            );
        }
        if !models.iter().any(|entry| entry["id"] == model.id) {
            return self.openrouter_retry(
                None,
                trf!(
                    "{} is no longer available. Choose another OpenRouter model.",
                    "{} n’est plus disponible. Choisis un autre modèle OpenRouter.",
                    model.label
                ),
            );
        }
        let changed = self.settings.engine.as_deref() != Some(OPENROUTER)
            || self.instance().as_deref() != Some(instance.as_str());
        if changed && self.task.is_some() && !self.can_switch_engine() {
            return self.openrouter_retry(
                Some(OpenRouterSelection {
                    model,
                    instance: Some(instance),
                }),
                busy().to_owned(),
            );
        }
        if self.keys_reading
            || self.listing != Some(Ok(()))
            || !self.openrouter_key_ready(&instance)
        {
            return self.openrouter_retry(
                Some(OpenRouterSelection {
                    model,
                    instance: Some(instance),
                }),
                tr!(
                    "Check the saved key again.",
                    "Vérifie à nouveau la clé enregistrée."
                )
                .to_owned(),
            );
        }
        self.dialog = None;
        self.preferred_keys
            .insert(OPENROUTER.into(), instance.clone());
        if changed {
            self.set_engine(OPENROUTER.to_owned());
        }
        // Replies for the previous engine may still be in flight.
        self.models_asked += 1;
        self.models_key = Some((OPENROUTER.to_owned(), Some(instance)));
        self.models = models;
        self.models_answered = true;
        self.models_stale = false;
        self.models_error = None;
        self.set_model(model.id);
        if changed {
            self.load_catalog();
        }
    }

    fn openrouter_retry(&mut self, selection: Option<OpenRouterSelection>, reason: String) {
        if let Some(Dialog::Picker(picker)) = &mut self.dialog {
            picker.filter.clear();
            picker.selected = 0;
            picker.empty = None;
            picker.choices = vec![Choice::new("", tr!("Retry", "Réessayer"), "")];
            picker.openrouter = Some(OpenRouterConnect::Retry { selection, reason });
        }
    }

    fn pick_openrouter_model(&mut self, choice: Choice) {
        let Some(Dialog::Picker(picker)) = &self.dialog else {
            return;
        };
        match &picker.openrouter {
            Some(OpenRouterConnect::Retry {
                selection: Some(selection),
                ..
            }) => {
                self.openrouter_check_key(selection.clone());
            }
            Some(OpenRouterConnect::Retry {
                selection: None, ..
            }) => self.open_openrouter(),
            Some(OpenRouterConnect::Choose) => self.openrouter_check_key(OpenRouterSelection {
                model: choice,
                instance: None,
            }),
            _ => {}
        }
    }

    fn open_endpoints(&mut self) {
        let mut picker = Picker::new(
            PickerKind::Endpoints,
            tr!(
                "OpenAI-compatible endpoints",
                "Endpoints compatibles OpenAI"
            ),
            Vec::new(),
        );
        picker.empty = Some(tr!(
            "Reading saved endpoints…",
            "Lecture des endpoints enregistrés…"
        ));
        self.dialog = Some(Dialog::Picker(picker));
        self.read_keys();
    }

    fn endpoints_listed(&mut self) {
        let Some(Dialog::Picker(picker)) = &mut self.dialog else {
            return;
        };
        if picker.kind != PickerKind::Endpoints {
            return;
        }
        if let Some(Err(error)) = &self.listing {
            let error = error.clone();
            self.dialog = None;
            self.flash(error);
            return;
        }
        picker.choices = self
            .instances
            .iter()
            .filter_map(|instance| {
                let id = instance["id"].as_str()?;
                Self::ready_key(instance, OPENAI_COMPATIBLE)
                    .then(|| Choice::new(id, instance["label"].as_str().unwrap_or(id), id))
            })
            .collect();
        picker.empty = Some(tr!(
            "No endpoint is ready. Add one with /login.",
            "Aucun endpoint n’est prêt. Ajoutes-en un avec /connexion."
        ));
    }

    fn endpoint_catalog(&self, attempt: u32, instance: &str) {
        self.call(
            Call::EndpointModels(attempt),
            "harness_models",
            json!({ "engine": OPENAI_COMPATIBLE, "instance": instance }),
        );
    }

    fn endpoint_added(&mut self, attempt: u32, result: Result<Value, String>) {
        // The write may have finished even if its box is gone.
        if result.is_ok() {
            self.read_keys();
        }
        let Some(Dialog::SignIn(sign_in)) = &mut self.dialog else {
            return;
        };
        let SignInKind::Endpoint(form) = &mut sign_in.kind else {
            return;
        };
        if sign_in.attempt != attempt || form.step != EndpointStep::Key {
            return;
        }
        match result {
            Ok(saved) => {
                if let Some(id) = saved["id"].as_str().filter(|id| !id.is_empty()) {
                    form.step = EndpointStep::Catalog(id.to_owned());
                    self.endpoint_catalog(attempt, id);
                } else {
                    sign_in.saving = false;
                    sign_in.ended = true;
                    sign_in.error = Some(tr!(
                        "The harness returned no endpoint ID. Check saved endpoints with /engine openai-compatible.",
                        "Le harness n’a renvoyé aucun identifiant. Vérifie les endpoints enregistrés avec /moteur openai-compatible."
                    ).to_owned());
                }
            }
            Err(error) => {
                sign_in.saving = false;
                let guidance = if error.starts_with("invalid instance name") {
                    form.step = EndpointStep::Label;
                    tr!(
                        "Enter a shorter name on one line.",
                        "Saisis un nom plus court sur une seule ligne."
                    )
                } else if error.contains("baseUrl") {
                    form.step = EndpointStep::Url;
                    tr!("Enter the HTTPS API base URL without credentials, query or fragment.", "Saisis l’URL de base HTTPS de l’API sans identifiants, paramètres ni fragment.")
                } else if error.starts_with("declarative instance: invalid model identifier") {
                    form.step = EndpointStep::Model;
                    tr!("Check the model ID, or leave it blank for discovery.", "Vérifie l’identifiant du modèle ou laisse-le vide pour lancer la découverte.")
                } else if error.contains("API key") {
                    tr!("Paste the API key again.", "Colle de nouveau la clé d’API.")
                } else {
                    sign_in.ended = true;
                    tr!("Check saved endpoints with /engine openai-compatible before trying again.", "Vérifie les endpoints enregistrés avec /moteur openai-compatible avant de réessayer.")
                };
                sign_in.error = Some(format!("{error}\n{guidance}"));
            }
        }
    }

    fn endpoint_catalog_ready(&mut self, attempt: u32, result: Result<Value, String>) {
        let Some(Dialog::SignIn(sign_in)) = &mut self.dialog else {
            return;
        };
        let SignInKind::Endpoint(EndpointForm {
            step: EndpointStep::Catalog(instance),
            ..
        }) = &sign_in.kind
        else {
            return;
        };
        if sign_in.attempt != attempt {
            return;
        }
        let response = result.and_then(|models| {
            let models = models.as_array().cloned().unwrap_or_default();
            let choices = models
                .iter()
                .filter_map(|model| {
                    let id = model["id"].as_str().filter(|id| !id.is_empty())?;
                    Some(Choice::new(id, model["name"].as_str().unwrap_or(id), id))
                })
                .collect::<Vec<_>>();
            if choices.is_empty() {
                return Err(tr!(
                    "The endpoint returned no models.",
                    "L’endpoint n’a renvoyé aucun modèle."
                )
                .to_owned());
            }
            Ok((models, choices))
        });
        match response {
            Ok((models, choices)) => {
                let mut picker = Picker::new(
                    PickerKind::EndpointModels,
                    tr!("Endpoint models", "Modèles de l’endpoint"),
                    choices,
                );
                picker.endpoint_models = Some(EndpointModels {
                    instance: instance.clone(),
                    models,
                });
                self.dialog = Some(Dialog::Picker(picker));
            }
            Err(error) => {
                sign_in.saving = false;
                let guidance = if error.starts_with("key refused by ") {
                    tr!("Check the key and its permissions, then use /login to save a corrected connection.", "Vérifie la clé et ses droits, puis utilise /connexion pour enregistrer une connexion corrigée.")
                } else {
                    tr!("Check the endpoint’s /models route or use /login with a model ID.", "Vérifie la route /models de l’endpoint ou utilise /connexion avec un identifiant de modèle.")
                };
                sign_in.error = Some(format!("{error}\n{guidance}"));
            }
        }
    }

    fn select_endpoint_model(&mut self, catalog: EndpointModels, model: String) {
        if self.task.is_some() && !self.can_switch_engine() {
            return self.flash(busy());
        }
        let changed = self.settings.engine.as_deref() != Some(OPENAI_COMPATIBLE)
            || self.instance().as_deref() != Some(catalog.instance.as_str());
        self.custom_instance = Some(catalog.instance.clone());
        if changed {
            // A draft waiting for the former destination needs a new Enter here.
            self.pending_send = None;
            self.retry = None;
            self.set_engine(OPENAI_COMPATIBLE.to_owned());
            self.load_catalog();
        }
        self.models_asked += 1;
        self.models_key = Some((OPENAI_COMPATIBLE.to_owned(), Some(catalog.instance)));
        self.models = catalog.models;
        self.models_answered = true;
        self.models_stale = false;
        self.models_error = None;
        self.set_model(model);
    }

    /// Signs in to the provider of engine `id` the way it signs in: its page in the
    /// browser, an API key typed here, or its own terminal.
    fn sign_in(&mut self, id: &str, model: Option<Choice>, select_engine: bool) {
        let Some(engine) = self
            .engines
            .iter()
            .find(|engine| engine["id"] == id)
            .cloned()
        else {
            return;
        };
        let name = engine["name"].as_str().unwrap_or(id).to_owned();
        if id == OPENAI_COMPATIBLE && engine["enabled"] != false {
            self.sign_ins += 1;
            let mut sign_in = SignIn::new(
                id,
                &name,
                SignInKind::Endpoint(EndpointForm {
                    step: EndpointStep::Label,
                    base_url: String::new(),
                    model: String::new(),
                }),
            );
            sign_in.attempt = self.sign_ins;
            self.dialog = Some(Dialog::SignIn(sign_in));
        } else if engine["api"] == true {
            let endpoint = &engine["apiEndpoints"][0];
            let (Some(endpoint), Some(endpoint_name)) =
                (endpoint["id"].as_str(), endpoint["name"].as_str())
            else {
                return self.flash(trf!(
                    "{name} names no address for its key",
                    "{name} ne donne aucune adresse pour sa clé"
                ));
            };
            let kind = SignInKind::ApiKey {
                endpoint: endpoint.to_owned(),
                endpoint_name: endpoint_name.to_owned(),
                model,
            };
            let mut sign_in = SignIn::new(id, &name, kind);
            self.sign_ins += 1;
            sign_in.attempt = self.sign_ins;
            self.dialog = Some(Dialog::SignIn(sign_in));
        } else if id == "grok" && engine["accounts"] == true {
            let device = engine["loginMethods"]
                .as_array()
                .is_some_and(|methods| methods.iter().any(|method| method == "device"));
            if !device || engine["provider"] != "grok" || self.device_code_unknown {
                return self.flash(tr!(
                    "This harness does not support Grok device sign-in.",
                    "Ce harness ne prend pas en charge la connexion Grok par code."
                ));
            }
            if self.via_cli(id) {
                let choices = vec![
                    Choice::new(
                        "cli",
                        tr!("Keep using the Grok CLI", "Garder la connexion du CLI Grok"),
                        crate::doctor::via_cli(id),
                    ),
                    Choice::new(
                        "device",
                        tr!("Another device", "Un autre appareil"),
                        tr!(
                            "Show a one-time code and a link",
                            "Afficher un code à usage unique et un lien"
                        ),
                    ),
                ];
                self.dialog = Some(Dialog::Picker(Picker::new(
                    PickerKind::GrokLogin,
                    tr!("Sign in to Grok", "Connexion à Grok"),
                    choices,
                )));
                self.flash = None;
            } else {
                self.start_oauth(id, &name, "grok", Some("device"), select_engine);
            }
        } else if id == "codex"
            && engine["accounts"] == true
            && engine["loginMethods"].is_array()
            && (self.signed_in(id) != Some(true) || self.via_cli(id))
        {
            let mut choices = Vec::new();
            if self.via_cli(id) {
                choices.push(Choice::new(
                    "cli",
                    tr!(
                        "Keep using the Codex CLI",
                        "Garder la connexion du CLI Codex"
                    ),
                    crate::doctor::via_cli(id),
                ));
            }
            for method in engine["loginMethods"].as_array().into_iter().flatten() {
                match method.as_str() {
                    Some("browser") => choices.push(Choice::new(
                        "browser",
                        tr!("This computer", "Cet ordinateur"),
                        tr!(
                            "Open ChatGPT in the browser",
                            "Ouvrir ChatGPT dans le navigateur"
                        ),
                    )),
                    Some("device") => choices.push(Choice::new(
                        "device",
                        tr!("Another device", "Un autre appareil"),
                        tr!(
                            "Show a one-time code and a link",
                            "Afficher un code à usage unique et un lien"
                        ),
                    )),
                    _ => {}
                }
            }
            let mut picker = Picker::new(
                PickerKind::CodexLogin { select_engine },
                tr!("Sign in to Codex", "Connexion à Codex"),
                choices,
            );
            picker.empty = Some(tr!(
                "No supported sign-in method",
                "Aucune méthode de connexion compatible"
            ));
            self.dialog = Some(Dialog::Picker(picker));
            self.flash = None;
        } else if engine["accounts"] == true && self.via_cli(id) {
            // Its CLI's login runs its sessions: nothing to sign in to here.
            let via = crate::doctor::via_cli(id);
            self.flash(trf!(
                "{name}: {via}, nothing to sign in",
                "{name} : {via}, rien à connecter"
            ));
        } else if let (true, Some(provider)) =
            (engine["accounts"] == true, engine["provider"].as_str())
        {
            self.start_oauth(id, &name, provider, None, select_engine);
        } else if (engine["native"] == true || engine["terminalLogin"] == true)
            && engine["enabled"] != false
        {
            // A native agent, or an agent whose providers the harness signs in from its own
            // terminal (OpenCode): the harness opens that terminal.
            self.call(
                Call::LoginTerminal,
                "harness_engine_login_terminal",
                json!({ "engine": id }),
            );
        } else if engine["enabled"] == false {
            self.flash(trf!(
                "{name} is not installed or is off on this machine: nothing to sign in to",
                "{name} n’est pas installé ou est désactivé sur cette machine : rien à connecter"
            ));
        } else {
            self.flash(trf!(
                "{name} does not sign in from orcli",
                "{name} ne se connecte pas depuis orcli"
            ));
        }
    }

    fn start_oauth(
        &mut self,
        engine: &str,
        name: &str,
        provider: &str,
        method: Option<&str>,
        select_engine: bool,
    ) {
        self.flash = None;
        let kind = SignInKind::Browser {
            provider: provider.to_owned(),
        };
        let mut sign_in = SignIn::new(engine, name, kind);
        sign_in.select_engine = select_engine;
        self.sign_ins += 1;
        sign_in.attempt = self.sign_ins;
        sign_in.device_expected = method.map_or_else(
            || provider == "chatgpt" && cfg!(target_os = "linux") && !self.device_code_unknown,
            |method| method == "device",
        );
        let mut params = json!({ "provider": provider });
        if let Some(method) = method {
            params["loginMethod"] = json!(method);
        }
        self.dialog = Some(Dialog::SignIn(sign_in));
        self.call(Call::Login(self.sign_ins), "harness_login", params);
    }

    /// The keys of a sign-in: a code or a key typed, Enter to send it, ctrl+y to copy its
    /// page, Esc to leave (a sign-in in the browser stops with it).
    fn sign_in_key(&mut self, key: KeyEvent) {
        let Some(Dialog::SignIn(sign_in)) = &mut self.dialog else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL) && !paste::altgr(&key);
        match key.code {
            KeyCode::Esc => {
                let mcp = sign_in.kind == SignInKind::Mcp;
                if let Some(provider) = sign_in.provider().filter(|_| !sign_in.ended) {
                    let params = json!({ "provider": provider });
                    self.call(Call::LoginCancel, "harness_login_cancel", params);
                }
                // Back to the list it came from, its sign-in stopped.
                if mcp {
                    self.cancel_mcp_login();
                    return self.open_mcps();
                }
                self.dialog = None;
            }
            // The code of a sign-in by device code is what is typed elsewhere: it is what
            // ctrl+y copies then; otherwise the page.
            KeyCode::Char('y') if ctrl && !sign_in.ended => {
                let copy = match &sign_in.device {
                    Some(device) => Some(device.code.clone()),
                    // The page is not shown while a device code is awaited: nothing to copy.
                    None if sign_in.device_expected || sign_in.device_done => None,
                    None => sign_in.url.clone(),
                };
                if let Some(copy) = copy {
                    self.copied(copy);
                }
            }
            // A sign-in that ended takes nothing more: its error is its last word.
            KeyCode::Char(ch) if !ctrl && sign_in.accepts_input() => {
                sign_in.input.push(ch);
                sign_in.error = None;
            }
            KeyCode::Backspace if !sign_in.saving => {
                sign_in.input.pop();
            }
            // A sign-in that ended takes no code: a new attempt is a new box.
            KeyCode::Enter
                if !sign_in.saving
                    && !sign_in.ended
                    && (!sign_in.input.trim().is_empty()
                        || matches!(
                            &sign_in.kind,
                            SignInKind::Endpoint(EndpointForm {
                                step: EndpointStep::Model | EndpointStep::Catalog(_),
                                ..
                            })
                        )) =>
            {
                let typed = std::mem::take(&mut sign_in.input).trim().to_owned();
                sign_in.error = None;
                let code = Call::LoginCode(sign_in.attempt);
                match &mut sign_in.kind {
                    SignInKind::Browser { provider } => {
                        let params = json!({ "provider": provider, "code": typed });
                        self.call(code, "harness_login_code", params);
                    }
                    // The address the browser landed on, for a browser that could not come
                    // back to the harness's machine.
                    SignInKind::Mcp => {
                        if let Some((login, _)) = &self.mcps.login {
                            let params = json!({ "login": login, "url": typed });
                            let call = Call::McpLoginState(*login);
                            self.call(call, "harness_mcp_login_paste", params);
                        }
                    }
                    SignInKind::ApiKey { endpoint, .. } => {
                        sign_in.saving = true;
                        let params = json!({
                            "driver": sign_in.engine,
                            "label": sign_in.name,
                            "auth": "api-key",
                            "endpoint": endpoint,
                            "apiKey": typed,
                        });
                        let call = Call::KeyAdd(sign_in.attempt);
                        self.call(call, "harness_provider_instance_add", params);
                    }
                    SignInKind::Endpoint(form) => {
                        let attempt = sign_in.attempt;
                        match &form.step {
                            EndpointStep::Label => {
                                sign_in.name = typed;
                                form.step = EndpointStep::Url;
                            }
                            EndpointStep::Url => {
                                form.base_url = typed;
                                form.step = EndpointStep::Model;
                                sign_in.input.clone_from(&form.model);
                            }
                            EndpointStep::Model => {
                                form.model = typed;
                                form.step = EndpointStep::Key;
                            }
                            EndpointStep::Key => {
                                sign_in.saving = true;
                                let models =
                                    (!form.model.is_empty()).then(|| json!([{ "id": form.model }]));
                                let params = json!({
                                    "label": sign_in.name, "baseUrl": form.base_url,
                                    "models": models, "apiKey": typed,
                                });
                                self.call(
                                    Call::EndpointAdd(attempt),
                                    "harness_provider_endpoint_add",
                                    params,
                                );
                            }
                            EndpointStep::Catalog(instance) => {
                                sign_in.saving = true;
                                let instance = instance.clone();
                                self.endpoint_catalog(attempt, &instance);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// What a step of a sign-in answered.
    fn signed(&mut self, call: Call, result: Result<Value, String>) {
        if let Call::LoginDeviceCode(_) = call {
            self.device_asked = false;
            // An older harness that does not know the method: a fact about the harness,
            // whichever box asked. The box open now shows its page instead of awaiting a code.
            if matches!(&result, Err(error) if error.contains("unknown method") || error.contains("méthode inconnue"))
            {
                self.device_code_unknown = true;
                if let Some(Dialog::SignIn(open)) = &mut self.dialog {
                    if open.provider() == Some("grok") {
                        open.error = Some(
                            tr!(
                                "This harness cannot show the Grok device code.",
                                "Ce harness ne peut pas afficher le code de connexion Grok."
                            )
                            .to_owned(),
                        );
                    } else {
                        open.device_expected = false;
                    }
                }
            }
        }
        // An answer reaches the box that asked it only while it is open and its attempt
        // has not ended; otherwise the footer alone says it, or a poll is dropped.
        let attempt = match call {
            Call::Login(attempt)
            | Call::KeyAdd(attempt)
            | Call::LoginUrl(attempt)
            | Call::LoginCode(attempt)
            | Call::LoginDeviceCode(attempt) => Some(attempt),
            _ => None,
        };
        let sign_in = match &mut self.dialog {
            Some(Dialog::SignIn(sign_in)) if Some(sign_in.attempt) == attempt && !sign_in.ended => {
                Some(sign_in)
            }
            _ => None,
        };
        match (&call, result) {
            (Call::KeyAdd(_), Ok(saved))
                if sign_in.as_ref().is_some_and(|sign_in| {
                    matches!(sign_in.kind, SignInKind::ApiKey { model: Some(_), .. })
                }) =>
            {
                if let Some(SignInKind::ApiKey {
                    model: Some(model), ..
                }) = sign_in.map(|sign_in| sign_in.kind.clone())
                {
                    if let Some(instance) = saved["id"].as_str().filter(|id| !id.is_empty()) {
                        self.openrouter_check_key(OpenRouterSelection {
                            model,
                            instance: Some(instance.to_owned()),
                        });
                    } else {
                        self.dialog = None;
                        self.refresh_keys();
                        self.flash(tr!(
                            "Key saved. Use /engine openrouter to choose a model again.",
                            "Clé enregistrée. Utilise /engine openrouter pour choisir un modèle à nouveau."
                        ));
                    }
                }
            }
            (Call::LoginUrl(_), Ok(url)) => {
                if let (Some(sign_in), Some(url)) = (sign_in, url.as_str()) {
                    // An address that comes wrapped in a terminal link (OSC 8) holds it
                    // twice around control characters: the first whole address is the page.
                    let page = url
                        .split(|ch: char| ch.is_control())
                        .find(|part| part.starts_with("http"))
                        .unwrap_or(url);
                    sign_in.url = Some(page.to_owned());
                }
            }
            // A sign-in by device code: its page and code while the harness has them, none
            // once the provider accepted it (`null` after a code). An answer for another box (one
            // closed, or reopened since) is dropped. A failed read, or an answer that is no
            // page and code (a control character anywhere included), keeps what is shown. An
            // older harness that does not know the method gives none, and is not asked
            // again; no error is said for it.
            (Call::LoginDeviceCode(_), result) => {
                let Some(sign_in) = sign_in else {
                    return;
                };
                let answer = match result {
                    Ok(Value::Null) => Some(None),
                    Ok(device) => {
                        let clean = |key: &str| {
                            device[key]
                                .as_str()
                                .filter(|text| !text.chars().any(char::is_control))
                                .map(str::trim)
                                .filter(|text| !text.is_empty())
                                .map(str::to_owned)
                        };
                        clean("url")
                            .zip(clean("code"))
                            .map(|(url, code)| Some(DeviceCode { url, code }))
                    }
                    Err(_) => None,
                };
                if let Some(device) = answer {
                    sign_in.device_done |= sign_in.device.is_some() && device.is_none();
                    sign_in.device = device;
                }
            }
            // Left with Esc: nothing more to say.
            (Call::Login(_), Ok(end)) if end == "cancelled" => {
                if sign_in.is_some() {
                    self.dialog = None;
                }
            }
            // The end of a sign-in, or a key saved: its own box closes; for a box closed
            // since, or another one open now, the footer alone says it.
            (Call::Login(_) | Call::KeyAdd(_), Ok(saved)) => {
                if let (Call::KeyAdd(_), Some(open), Some(id)) = (
                    &call,
                    sign_in.as_ref(),
                    saved["id"].as_str().filter(|id| !id.is_empty()),
                ) {
                    self.preferred_keys
                        .insert(open.engine.clone(), id.to_owned());
                }
                let connected = sign_in
                    .as_ref()
                    .filter(|_| matches!(call, Call::Login(_)) && saved == "connected")
                    .map(|open| (open.engine.clone(), open.select_engine));
                let name = sign_in.map(|sign_in| sign_in.name.clone());
                if name.is_some() {
                    self.dialog = None;
                }
                self.flash(match (&call, name) {
                    (Call::KeyAdd(_), Some(name)) => {
                        trf!("{name}: key saved", "{name} : clé enregistrée")
                    }
                    (Call::KeyAdd(_), None) => tr!("key saved", "clé enregistrée").to_owned(),
                    (_, Some(name)) => trf!("signed in to {name}", "connecté à {name}"),
                    _ => tr!("signed in", "connecté").to_owned(),
                });
                // Use the check for this attempt before refreshing the accounts.
                if let Some((engine, _)) = &connected {
                    self.reconnect_signed_out_cli(engine);
                }
                // A key changes the listing alone; a sign-in, the accounts.
                match call {
                    Call::KeyAdd(_) => self.refresh_keys(),
                    _ => self.load_accounts(),
                }
                if let Some((engine, true)) = connected {
                    self.use_connected_engine(engine);
                }
            }
            (Call::Login(_) | Call::KeyAdd(_), Err(error)) => match sign_in {
                Some(sign_in) => {
                    sign_in.saving = false;
                    // The sign-in itself failed: nothing more is asked for it, and
                    // its code goes.
                    if matches!(call, Call::Login(_)) {
                        sign_in.ended = true;
                        sign_in.device = None;
                        sign_in.url = None;
                        sign_in.input.clear();
                    }
                    sign_in.error = Some(error);
                }
                None => self.flash(error),
            },
            (Call::LoginCode(_), Ok(_)) if sign_in.is_none() => {
                self.flash(tr!("code sent", "code transmis"));
            }
            (Call::LoginCode(_), Err(error)) => match sign_in {
                Some(sign_in) => sign_in.error = Some(error),
                None => self.flash(error),
            },
            (Call::LoginTerminal, Ok(login)) => {
                let shown = match (login["terminal"].as_str(), login["command"].as_str()) {
                    (Some(_), _) => tr!(
                        "a terminal opened to sign in to the agent’s providers",
                        "un terminal s’est ouvert pour connecter les fournisseurs de l’agent"
                    )
                    .to_owned(),
                    (None, Some(command)) => trf!(
                        "run in a terminal to sign in: {command}",
                        "lance dans un terminal pour te connecter : {command}"
                    ),
                    (None, None) => login["error"].as_str().unwrap_or_default().to_owned(),
                };
                self.flash(shown);
            }
            (Call::LoginTerminal, Err(error)) => self.flash(error),
            _ => {}
        }
    }

    /// The family of the engine in use: its colour, the word of its reasoning.
    pub fn family(&self) -> Family {
        let id = self.settings.engine.as_deref().unwrap_or_default();
        Family::of(id, &self.engine_name())
    }

    /// The header of a turn run now: the engine, the model as it will run, the effort.
    fn head(&self) -> Head {
        Head {
            family: self.family(),
            engine: self.engine_name(),
            model: self.configured_model_name(),
            effort: self.effort_name(),
        }
    }

    /// The live activity changed, or was read: the footer of the turn that just ended
    /// says what it cost.
    fn activity_read(&mut self) {
        self.activity = Activity::from_events(
            &self.activity_events,
            self.context_after,
            self.settings.engine.as_deref(),
            &self.models,
        );
        if let Some(model) = self.running_claude_model() {
            self.transcript.update_turn_model(claude_model_name(model));
        }
        if self.footer_open {
            let (tokens, usd) = self.turn_spent();
            self.transcript.update_footer(tokens, usd);
        }
    }

    fn latest_activity_seq(&self) -> u64 {
        self.activity_events
            .iter()
            .filter_map(|event| event["seq"].as_u64())
            .max()
            .unwrap_or(0)
    }

    /// The context of the last request, and what the turn cost so far.
    fn turn_spent(&self) -> (Option<u64>, Option<f64>) {
        let usd = self
            .activity
            .usd
            .zip(self.turn_usd)
            .map(|(now, before)| (now - before).max(0.0));
        (self.activity.tokens, usd)
    }

    /// The turn is over on screen: its footer says how it ended.
    fn close_turn(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Done => self.alert(Alert::Done),
            Outcome::Failed => self.alert(Alert::Failed),
            Outcome::Stopped => {}
        }
        let message = match outcome {
            Outcome::Done => Alert::Done.message(),
            Outcome::Failed => Alert::Failed.message(),
            Outcome::Stopped => tr!("Turn stopped", "Tour arrêté"),
        };
        self.external_command(chrome::ExternalCommand::TurnEnd, "turn_end", message);
        let took = self
            .turn_started
            .map_or(std::time::Duration::ZERO, |at| at.elapsed());
        let (tokens, usd) = self.turn_spent();
        self.transcript.end_turn(outcome, took, tokens, usd);
        self.footer_open = outcome == Outcome::Done;
    }

    fn alert(&mut self, alert: Alert) {
        self.external_command(
            chrome::ExternalCommand::Notify,
            alert.event(),
            alert.message(),
        );
        if self.settings.chrome.alerts == Some(chrome::Alerts::Off)
            || !chrome::unfocused(self.focus, self.turn_started.map(|at| at.elapsed()))
        {
            return;
        }
        let title = chrome::safe_text(self.title.as_deref().unwrap_or_default());
        self.alerts.push((title, alert));
    }

    fn hook_session_start(&mut self) {
        let Some(task) = self
            .task
            .as_ref()
            .filter(|task| self.hook_session.as_ref() != Some(task))
        else {
            return;
        };
        self.hook_session = Some(task.clone());
        self.external_command(
            chrome::ExternalCommand::SessionStart,
            "session_start",
            tr!("Session opened", "Session ouverte"),
        );
    }

    fn external_command(&self, kind: chrome::ExternalCommand, event: &str, message: &str) {
        use chrome::ExternalCommand::*;
        let settings = &self.settings.chrome;
        let argv = match kind {
            Notify => settings.notify.as_ref(),
            SessionStart => settings
                .hooks
                .as_ref()
                .and_then(|hooks| hooks.session_start.as_ref()),
            TurnEnd => settings
                .hooks
                .as_ref()
                .and_then(|hooks| hooks.turn_end.as_ref()),
        };
        let (Some(argv), Some(home)) = (argv.cloned(), self.settings.user.clone()) else {
            return;
        };
        let title = chrome::safe_text(self.title.as_deref().unwrap_or_default());
        let payload = json!({
            "event": event,
            "session": self.task,
            "folder": self.settings.folder,
            "title": if title.is_empty() { "orcli" } else { title.as_str() },
            "message": message,
        });
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if chrome::run_external(&argv, &home, &payload, Duration::from_secs(10)).is_err() {
                let _ = tx.send(Msg::ExternalFailed(kind));
            }
        });
    }

    /// What the harness says of the model in use. Without a model chosen, the engine's
    /// default is the first it lists.
    fn model_entry(&self) -> Option<&Value> {
        match &self.settings.model {
            Some(id) => self.models.iter().find(|model| model["id"] == id.as_str()),
            None => self.models.first(),
        }
    }

    /// The reasoning efforts the model takes, in the harness's order.
    pub fn efforts(&self) -> Vec<String> {
        let entry = self.model_entry();
        let listed = entry.and_then(|model| model["efforts"].as_array());
        listed
            .into_iter()
            .flatten()
            .filter_map(|effort| effort.as_str().map(str::to_owned))
            .collect()
    }

    /// The effort the next turn runs with, when it is known: the one chosen, else the
    /// model's default.
    pub fn effort_name(&self) -> Option<String> {
        self.settings
            .effort
            .clone()
            .or_else(|| self.default_effort())
            .or_else(|| {
                // Until the harness lists the models: the effort shown the session before.
                self.models.is_empty().then(|| self.effort_kept.clone())?
            })
    }

    fn fast_tier(&self) -> Option<&Value> {
        let tier = &self.model_entry()?["fast"];
        tier["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(|_| tier)
    }

    fn model_choices(&self, modal: bool) -> Vec<Choice> {
        let order = self
            .settings
            .engine
            .as_deref()
            .and_then(|id| self.model_order.get(id));
        let mut choices = Vec::new();
        if modal {
            let label = match self.models.first().and_then(Self::catalog_model_name) {
                Some(name) => trf!("Default ({name})", "Par défaut ({name})"),
                None => tr!("Default", "Par défaut").to_owned(),
            };
            choices.push(Choice::new("", &label, ""));
        }
        choices.extend(self.models.iter().filter_map(|model| {
            let id = model["id"].as_str().unwrap_or_default();
            if (modal
                && id == "default"
                && self.settings.engine.as_deref() != Some(OPENAI_COMPATIBLE))
                || (self.settings.engine.as_deref() == Some(OPENROUTER) && id.ends_with(":batch"))
            {
                return None;
            }
            let mut choice = Choice::new(id, model["name"].as_str().unwrap_or_default(), id);
            choice.favorite =
                order.is_some_and(|order| order.favorites.iter().any(|favorite| favorite == id));
            Some(choice)
        }));
        choices.sort_by_key(|choice| {
            let recent =
                order.and_then(|order| order.recent.iter().position(|id| id == &choice.id));
            (!choice.favorite, recent.unwrap_or(usize::MAX))
        });
        choices
    }

    fn refresh_model_picker(&mut self) {
        let Some(Dialog::Picker(picker)) = &self.dialog else {
            return;
        };
        if picker.kind != PickerKind::Model || picker.inline {
            return;
        }
        let choices =
            if self.models_error.is_none() && (self.models_answered || !self.models.is_empty()) {
                self.model_choices(!picker.model_argument)
            } else {
                Vec::new()
            };
        self.refresh_picker_choices(choices);
    }

    fn refresh_picker_choices(&mut self, choices: Vec<Choice>) {
        if let Some(Dialog::Picker(picker)) = &mut self.dialog {
            let selected = picker.chosen();
            picker.choices = choices;
            picker.selected = selected
                .and_then(|choice| picker.visible().iter().position(|row| row.id == choice.id))
                .unwrap_or_default();
        }
    }

    fn forget_context(&mut self) {
        self.context_after = self.latest_activity_seq();
        self.activity.tokens = None;
        self.activity.window = None;
        self.activity.catalog_window = false;
    }

    fn set_model(&mut self, model: String) {
        let model = Some(model).filter(|id| !id.is_empty());
        if self.settings.model != model {
            self.forget_context();
        }
        self.settings.model = model;
        let efforts = self.efforts();
        if self
            .settings
            .effort
            .as_ref()
            .is_some_and(|effort| !efforts.contains(effort))
        {
            self.settings.effort = None;
        }
        self.remember_choice();
    }

    fn toggle_favorite(&mut self, engine: &str, model: &str) -> bool {
        let order = self.model_order.entry(engine.to_owned()).or_default();
        let favorite = match order.favorites.iter().position(|id| id == model) {
            Some(at) => {
                order.favorites.remove(at);
                false
            }
            None => {
                order.favorites.push(model.to_owned());
                true
            }
        };
        self.remember_model_order(engine);
        favorite
    }

    fn remember_model_order(&self, engine: &str) {
        self.keep(|kept| {
            if !kept["modelOrder"].is_object() {
                kept["modelOrder"] = json!({});
            }
            kept["modelOrder"][engine] = json!(self.model_order[engine]);
        });
    }

    fn cycle_effort(&mut self) {
        let efforts = self.efforts();
        if efforts.is_empty() {
            return self.flash(tr!(
                "this model has no reasoning effort to choose",
                "ce modèle n’a pas d’effort de raisonnement à choisir"
            ));
        }
        let at = self
            .effort_name()
            .and_then(|effort| efforts.iter().position(|known| *known == effort))
            .map_or(0, |at| (at + 1) % efforts.len());
        let effort = &efforts[at];
        self.pick(PickerKind::Effort, Choice::new(effort, effort, ""));
        self.toast(trf!(
            "Reasoning effort: {effort}",
            "Effort de raisonnement : {effort}"
        ));
    }

    pub fn speed_name(&self) -> Option<&'static str> {
        self.fast_tier()?;
        Some(if self.speed_fast == Some(true) {
            tr!("Fast", "Rapide")
        } else {
            tr!("Standard", "Standard")
        })
    }

    /// The harness resolves aliases and reports the default for this catalog entry.
    fn default_effort(&self) -> Option<String> {
        self.model_entry()?["defaultEffort"]
            .as_str()
            .map(str::to_owned)
    }

    /// The list of the model's efforts; `None` when the model has none to choose.
    fn open_efforts(&mut self) -> bool {
        let efforts = self.efforts();
        if efforts.is_empty() {
            return false;
        }
        let default = self.default_effort();
        let first = match &default {
            Some(effort) => trf!("Model’s default ({effort})", "Défaut du modèle ({effort})"),
            None => tr!("Model’s default", "Défaut du modèle").to_owned(),
        };
        let mut choices = vec![Choice::new("", &first, "")];
        choices.extend(efforts.iter().map(|effort| {
            let hint = match default.as_deref() == Some(effort.as_str()) {
                true => tr!("default", "défaut"),
                false => "",
            };
            Choice::new(effort, effort, hint)
        }));
        let mut picker = Picker::new(
            PickerKind::Effort,
            tr!("Reasoning effort", "Effort de raisonnement"),
            choices,
        );
        // The current one is where the list opens.
        picker.selected = self
            .settings
            .effort
            .as_ref()
            .and_then(|effort| efforts.iter().position(|known| known == effort))
            .map_or(0, |at| at + 1);
        self.dialog = Some(Dialog::Picker(picker));
        true
    }

    fn catalog_model_name(entry: &Value) -> Option<&str> {
        let name = if entry["id"] == "default" {
            entry["description"].as_str()?.split_once(" · ")?.0
        } else {
            entry["name"].as_str().or_else(|| entry["id"].as_str())?
        };
        let name = name.trim();
        (!name.is_empty()).then_some(name)
    }

    pub(super) fn last_claude_response(&self) -> Option<&activity::ClaudeResponse> {
        if self.settings.engine.as_deref() != Some("claude") {
            return None;
        }
        self.activity.claude_response.as_ref()
    }

    pub(super) fn running_claude_model(&self) -> Option<&str> {
        if !self.busy || self.settings.engine.as_deref() != Some("claude") {
            return None;
        }
        let fresh = |model: &&activity::ClaudeModel| {
            model.seq > self.turn_seq.max(self.activity.turn_start_seq)
                && model.at_ms.is_none_or(|at| at >= self.turn_sent_ms)
        };
        self.last_claude_response()
            .map(|report| &report.model)
            .filter(fresh)
            .or_else(|| self.activity.claude_init.as_ref().filter(fresh))
            .map(|model| model.id.as_str())
    }

    /// An explicit next choice stays visible. On Claude's default choice the running
    /// model is shown during a turn, and the most recent response to a default request
    /// is shown at idle.
    pub fn model_name(&self) -> String {
        let default = matches!(self.settings.model.as_deref(), None | Some("default"));
        let reported = if self.busy {
            self.running_claude_model()
        } else {
            self.last_claude_response()
                .filter(|report| report.default_requested)
                .map(|report| report.model.id.as_str())
        };
        if let Some(model) = reported.filter(|_| default) {
            return claude_model_name(model);
        }
        self.configured_model_name()
    }

    fn configured_model_name(&self) -> String {
        let Some(entry) = self.model_entry() else {
            return self
                .model_kept
                .clone()
                .or_else(|| self.settings.model.clone())
                .unwrap_or_else(|| "…".to_owned());
        };
        Self::catalog_model_name(entry)
            .or_else(|| entry["name"].as_str())
            .or_else(|| entry["id"].as_str())
            .unwrap_or("…")
            .to_owned()
    }

    pub fn update(&mut self, msg: Msg) {
        if self.sidebar_overlay && matches!(msg, Msg::Term(Event::Mouse(_) | Event::Paste(_))) {
            return;
        }
        // A paste goes to the composer, which takes the focus back, as typed text does.
        if self.dialog.is_none() && matches!(msg, Msg::Term(Event::Paste(_))) {
            self.leave_focus();
        }
        if matches!(&msg, Msg::Term(Event::Key(key)) if key.kind != KeyEventKind::Release) {
            self.previous_key = self.last_key.replace(Instant::now());
        }
        let pending = self.clipboard_read.map(|id| (id, self.draft_position()));
        let revision = self.editor.revision;
        let running = self.busy || self.halting;
        let editing = self.draft_edit(&msg);
        let before = editing
            .filter(|&typing| !typing || !self.typing_run)
            .map(|_| self.snapshot());
        if matches!(&msg, Msg::Term(Event::Key(key)) if key.kind != KeyEventKind::Release)
            || editing == Some(false)
        {
            self.typing_run = editing == Some(true);
        }
        match msg {
            Msg::Update(event) => self.on_update(event),
            Msg::ExternalFailed(kind) if self.external_failed.insert(kind) => {
                use chrome::ExternalCommand::*;
                self.flash(match kind {
                    Notify => tr!(
                        "Notification command failed",
                        "La commande de notification a échoué"
                    ),
                    SessionStart => tr!(
                        "session_start hook failed",
                        "Le hook session_start a échoué"
                    ),
                    TurnEnd => tr!("turn_end hook failed", "Le hook turn_end a échoué"),
                });
            }
            Msg::ExternalFailed(_) => {}
            Msg::Tick => {
                self.tick += 1;
                // Ask for the browser page when the provider uses one. A device code is
                // checked every second until the provider accepts it or sign-in ends.
                if let Some(Dialog::SignIn(sign_in)) = &self.dialog {
                    let due = self.tick.is_multiple_of(4);
                    // Nothing more once the sign-in ended.
                    let live = due && !sign_in.ended;
                    let provider = sign_in.provider();
                    if let (Some(provider), None, true) = (
                        provider.filter(|provider| *provider != "grok"),
                        &sign_in.url,
                        live,
                    ) {
                        let params = json!({ "provider": provider });
                        let call = Call::LoginUrl(sign_in.attempt);
                        self.call(call, "harness_login_url", params);
                    }
                    // One request at a time, whichever box asked the one still out.
                    if let Some(provider) = provider.filter(|provider| {
                        matches!(*provider, "chatgpt" | "grok")
                            && live
                            && !self.device_code_unknown
                            && !self.device_asked
                    }) {
                        let call = Call::LoginDeviceCode(sign_in.attempt);
                        self.device_asked = true;
                        let params = json!({ "provider": provider });
                        self.call(call, "harness_login_device_code", params);
                    }
                }
                // The MCP panel and its sign-in, each second: the statuses while the panel
                // is open, where the sign-in stands while it waits.
                if self.tick.is_multiple_of(4) {
                    if self.mcp_open() {
                        self.read_mcps();
                    }
                    if let (Some((login, _)), false) = (&self.mcps.login, self.mcps.login_asked) {
                        let params = json!({ "login": login });
                        let call = Call::McpLoginState(*login);
                        self.mcps.login_asked = true;
                        self.call(call, "harness_mcp_login_status", params);
                    }
                }
                if self
                    .flash
                    .as_ref()
                    .is_some_and(|(_, until)| self.tick >= *until)
                {
                    self.flash = None;
                }
                self.ask_phase();
            }
            Msg::Term(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                let finding = self.find.is_some();
                self.key(key);
                if !finding && self.find.is_none() && self.history_search.is_none() {
                    self.absorb_images();
                    self.editor.number_images();
                }
            }
            Msg::Term(Event::Mouse(mouse)) => self.mouse(mouse),
            Msg::Term(Event::FocusGained) => {
                self.focus = Some(true);
                self.alerts.clear();
            }
            Msg::Term(Event::FocusLost) => self.focus = Some(false),
            // A code or a key pasted in a sign-in: one line, its spaces around dropped.
            Msg::Term(Event::Paste(text)) if matches!(self.dialog, Some(Dialog::SignIn(_))) => {
                if let Some(Dialog::SignIn(sign_in)) = &mut self.dialog {
                    if sign_in.accepts_input() {
                        sign_in.input.push_str(text.trim());
                        sign_in.error = None;
                    }
                }
            }
            Msg::Term(Event::Paste(text)) if matches!(self.dialog, Some(Dialog::Arguments(_))) => {
                if let Some(Dialog::Arguments(dialog::Arguments {
                    input,
                    error,
                    waiting: None,
                    ..
                })) = &mut self.dialog
                {
                    input.insert_str(&text.lines().collect::<Vec<_>>().join(" "));
                    *error = None;
                }
            }
            Msg::Term(Event::Paste(text)) if matches!(self.dialog, Some(Dialog::Rename { .. })) => {
                if let Some(Dialog::Rename {
                    input,
                    saving: false,
                    ..
                }) = &mut self.dialog
                {
                    input.insert_str(&text.split_whitespace().collect::<Vec<_>>().join(" "));
                }
            }
            Msg::Term(Event::Paste(text))
                if matches!(self.dialog, Some(Dialog::DenialNote { .. })) =>
            {
                if let Some(Dialog::DenialNote { card, input, error }) = &mut self.dialog {
                    if self.answering_card.as_ref() != Some(card) {
                        input.insert_str(&text.split_whitespace().collect::<Vec<_>>().join(" "));
                        *error = None;
                    }
                }
            }
            Msg::Term(Event::Paste(text))
                if matches!(self.dialog, Some(Dialog::PlanNote { .. })) =>
            {
                if let Some(Dialog::PlanNote { input, error }) = self
                    .dialog
                    .as_mut()
                    .filter(|_| self.plan_deciding.is_none())
                {
                    input.insert_str(&text.split_whitespace().collect::<Vec<_>>().join(" "));
                    *error = None;
                }
            }
            // Pasted over a question, the text is its free answer.
            Msg::Term(Event::Paste(text))
                if self.dialog.is_none() && self.cards.is_empty() && !self.questions.is_empty() =>
            {
                if self.asking.at < dialog::question_list(&self.questions[0]).len() {
                    let draft = self.asking.draft_mut();
                    draft.selected = Some(usize::MAX);
                    draft.other.push_str(text.trim());
                }
            }
            Msg::Term(Event::Paste(text)) if self.history_search.is_some() => {
                if let Some(search) = &mut self.history_search {
                    search
                        .query
                        .extend(text.chars().filter(|ch| !ch.is_control()));
                }
                self.preview_match(None);
            }
            Msg::Term(Event::Paste(text)) if matches!(&self.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::ReviewCustom) => {
                if let Some(Dialog::Picker(picker)) = &mut self.dialog {
                    picker
                        .filter
                        .push_str(&text.lines().collect::<Vec<_>>().join(" "));
                }
            }
            Msg::Term(Event::Paste(text)) if matches!(&self.dialog, Some(Dialog::Picker(picker)) if !picker.inline) => {
                if let Some(Dialog::Picker(picker)) = &mut self.dialog {
                    picker.filter.push_str(text.trim());
                    picker.selected = 0;
                }
            }
            // Pasted in the MCP panel: into its line of `a`, else its search line.
            Msg::Term(Event::Paste(text)) if self.mcp_open() => {
                let text = text.lines().collect::<Vec<_>>().join(" ");
                let panel = &mut self.mcps.panel;
                match &mut panel.adding {
                    Some((input, error)) => {
                        input.insert_str(&text);
                        *error = None;
                    }
                    None if panel.searching => panel.search.push_str(&text),
                    None => {}
                }
            }
            Msg::Term(Event::Paste(text))
                if self.find.is_some()
                    && matches!(self.dialog, None | Some(Dialog::Find))
                    && self.cards.is_empty() =>
            {
                if let Some(find) = self.find.as_mut() {
                    find.editor
                        .insert_str(&text.lines().collect::<Vec<_>>().join(" "));
                    find.selected = 0;
                    find.seek = true;
                }
            }
            Msg::Term(Event::Paste(text))
                if self.typing() && self.cards.is_empty() && self.questions.is_empty() =>
            {
                self.dialog = None;
                if text.is_empty() {
                    self.read_clipboard();
                } else {
                    self.paste_into_draft(&text);
                }
            }
            Msg::Clipboard(id, content) => self.clipboard_result(id, content),
            Msg::Term(_) => {}
            Msg::Daemon(Incoming::Event(event)) => self.event(&event),
            Msg::Daemon(Incoming::Closed) => {
                self.lost = true;
                self.turn_edit = None;
                self.edit_reloading = false;
                self.compact_requested = false;
                self.compacting_since = None;
                self.cancel_range_send();
                self.restore_queue();
                match std::mem::take(&mut self.busy) {
                    true => self.close_turn(Outcome::Failed),
                    false => self.transcript.settle(),
                }
                let error = self
                    .daemon
                    .as_deref()
                    .and_then(Daemon::ssh_lost)
                    .unwrap_or_else(|| {
                        tr!(
                            "the orcharness-kerneld daemon stopped; restart orcli",
                            "le daemon orcharness-kerneld s’est arrêté ; relance orcli"
                        )
                        .to_owned()
                    });
                self.transcript.push(Item::Error(error));
            }
            Msg::Reply(Call::Files(folder, prefix), result) => {
                self.listed_files(folder, prefix, result);
            }
            Msg::SessionsPage(asked, result) if asked == self.sessions_asked.get() => {
                self.sessions_page(result);
                self.prepare_ahead();
            }
            Msg::SessionById(asked, id, result) if asked == self.sessions_asked.get() => {
                self.settings.resume = None;
                let waited = self.pending_send.take();
                match result {
                    Ok(Some(past)) => {
                        self.open_past(*past);
                        // The message was for this session: it waits for it.
                        self.pending_send = waited.map(|pending| PendingSend {
                            task: self.task.clone(),
                            ..pending
                        });
                    }
                    Ok(None) => self.transcript.push(Item::Error(trf!(
                        "no session {id} in the journal",
                        "aucune session {id} dans le journal"
                    ))),
                    Err(error) => self.transcript.push(Item::Error(error)),
                }
                self.login_checked();
                self.prepare_ahead();
            }
            Msg::SessionsPage(..) | Msg::SessionById(..) => {}
            Msg::Reply(call, result) => {
                self.reply(call, result);
                self.prepare_ahead();
            }
        }
        self.read_card_payload();
        if self.editor.revision != revision {
            if self.range_send.as_ref().is_some_and(|pending| {
                pending
                    .revision
                    .is_some_and(|revision| self.editor.revision != revision)
            }) {
                self.range_send = None;
            }
            if let Some(before) = before {
                self.remember_edit(before);
            }
        }
        // Any edit since a prompt was asked for, even one an undo takes back, means its
        // answer is no longer for this draft.
        if self
            .prompt_pending
            .is_some_and(|(_, launched)| self.editor.revision != launched)
        {
            self.prompt_pending = None;
        }
        // The turn over: a slash menu left open gets the prompts it could not offer.
        let slash_open = matches!(&self.dialog, Some(Dialog::Picker(picker))
            if picker.kind == PickerKind::Command && picker.inline);
        if running && !self.busy && !self.halting && slash_open {
            self.ask_prompts();
            self.refresh_prompt_choices();
        }
        if let Some((id, position)) = pending {
            if self.clipboard_read == Some(id) && self.draft_position() != position {
                self.clipboard_read = None;
            }
        }
        self.read_quotas();
    }

    pub(super) fn status_has(&self, item: chrome::StatusItem) -> bool {
        self.settings
            .chrome
            .status_line
            .as_ref()
            .is_some_and(|items| items.contains(&item))
    }

    /// The sidebar asks once for each limit notice. An opted-in status line also refreshes
    /// the account periodically even before a notice.
    fn read_quotas(&mut self) {
        let periodic = self.status_has(chrome::StatusItem::Quota);
        if self.transcript.limit.is_none() && !periodic {
            self.quotas_for = None;
            self.quotas = Value::Null;
            return;
        }
        let Some(params) = self.account_params() else {
            return;
        };
        let bucket = periodic.then(|| sessions::now_ms().div_euclid(300_000));
        let key = (self.transcript.limit.clone(), params.clone(), bucket);
        if self.quotas_for.as_ref() == Some(&key) {
            return;
        }
        if self
            .quotas_for
            .as_ref()
            .is_some_and(|(_, account, _)| account != &params)
        {
            self.quotas = Value::Null;
        }
        self.quotas_for = Some(key);
        self.quota_reads += 1;
        self.call(Call::Quotas(self.quota_reads), "harness_account", params);
    }

    fn snapshot(&self) -> Editor {
        self.editor.clone()
    }

    fn restore_draft(&mut self, draft: Editor) {
        self.editor = draft;
    }

    /// What can edit the composer, with consecutive typed characters grouped together.
    fn draft_edit(&self, msg: &Msg) -> Option<bool> {
        if !self.typing() || !self.cards.is_empty() || !self.questions.is_empty() {
            return None;
        }
        match msg {
            Msg::Clipboard(id, Some(_)) if self.clipboard_read == Some(*id) => Some(false),
            Msg::Term(Event::Paste(text)) if !text.is_empty() => Some(false),
            Msg::Term(Event::Mouse(mouse))
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) =>
            {
                // A click can open a collapsed paste.
                Some(false)
            }
            Msg::Term(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                if self.vim_normal
                    && self.dialog.is_none()
                    && !self.shell_mode
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    if let KeyCode::Char(ch) = key.code {
                        return (ch != 'u').then_some(false);
                    }
                }
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL) && !paste::altgr(key);
                match self.keys.action(*key) {
                    None if matches!(key.code, KeyCode::Char(_)) && !ctrl => Some(true),
                    Some(KeyAction::Interrupt) if !self.busy && self.dialog.is_none() => {
                        Some(false)
                    }
                    Some(
                        KeyAction::Newline
                        | KeyAction::Kill
                        | KeyAction::ClearDraft
                        | KeyAction::DeleteWord
                        | KeyAction::Yank
                        | KeyAction::Backspace
                        | KeyAction::Delete
                        | KeyAction::Complete,
                    ) => Some(false),
                    Some(KeyAction::Submit) if self.dialog.is_some() => Some(false),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn remember_edit(&mut self, before: Editor) {
        if self.undo.len() == UNDO_STEPS {
            self.undo.pop_front();
        }
        self.undo.push_back(before);
        self.redo.clear();
    }

    fn undo_edit(&mut self, redo: bool) {
        let current = self.snapshot();
        if redo {
            if let Some(next) = self.redo.pop() {
                self.undo.push_back(current);
                self.restore_draft(next);
            }
        } else if let Some(previous) = self.undo.pop_back() {
            self.redo.push(current);
            self.restore_draft(previous);
        }
        self.history_at = None;
        self.draft = None;
    }

    fn draft_position(&self) -> (u64, usize, Option<std::ops::Range<usize>>) {
        (
            self.editor.revision,
            self.editor.cursor(),
            self.editor.selection(),
        )
    }

    fn read_clipboard(&mut self) {
        self.clipboard_serial += 1;
        let id = self.clipboard_serial;
        self.clipboard_read = Some(id);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Clipboard(id, paste::clipboard()));
        });
    }

    fn clipboard_result(&mut self, id: u64, content: Option<paste::Clipboard>) {
        if self.clipboard_read != Some(id) {
            return;
        }
        self.clipboard_read = None;
        if self.dialog.is_some() || !self.cards.is_empty() || !self.questions.is_empty() {
            return;
        }
        match content {
            Some(paste::Clipboard::Text(text)) => self.paste_into_draft(&text),
            Some(paste::Clipboard::Png(_)) if self.shell_mode => {}
            Some(paste::Clipboard::Png(bytes)) => {
                self.plan_offer = None;
                self.editor.delete_selection();
                self.editor.insert_image(Image::Png(bytes.into()));
                self.editor.insert(' ');
                self.editor.number_images();
            }
            None => self.flash(tr!(
                "could not read the clipboard: paste an image path on this machine",
                "presse-papiers illisible : colle le chemin d’une image sur cette machine"
            )),
        }
    }

    fn paste_into_draft(&mut self, text: &str) {
        // Pasted over the choice that follows a plan, the text refines the plan.
        self.plan_offer = None;
        self.editor.delete_selection();
        if self.shell_mode {
            self.editor.insert_str(text);
            return;
        }
        self.paste(text);
        self.absorb_images();
        self.editor.number_images();
    }

    /// A path of an image in the message becomes `[Image #N]`, however it came: typed, or
    /// pasted in pieces (Windows Terminal hands a paste over in chunks). Each side of the
    /// cursor is read apart, so a path being typed is taken once the cursor leaves its end.
    fn absorb_images(&mut self) {
        if self.shell_mode || !paste::may_name_image(self.editor.text()) {
            return;
        }
        let count = self.editor.image_ranges().count();
        let mut next = count;
        self.editor.resolve_images(|text| {
            let (rewritten, found) = paste::resolve_images(text, next);
            next += found.len();
            (rewritten, found)
        });
        if next > count
            && self
                .editor
                .image_ranges()
                .any(|range| range.end == self.editor.cursor())
            && !self.editor.split().1.starts_with(char::is_whitespace)
        {
            self.editor.insert(' ');
        }
    }

    /// A paste goes into the message, its images as `[Image #N]`.
    fn paste(&mut self, text: &str) {
        if text.chars().count() > 1000 {
            self.editor.collapse_paste(text);
            return;
        }
        if paste::names_absent_image(text) {
            self.flash(tr!(
                "this image is not on this machine (pasted through SSH?): copy it here, then paste its path",
                "cette image n’est pas sur cette machine (collée via SSH ?) : copie-la ici, puis colle son chemin"
            ));
        }
        let (mut text, images) = paste::resolve(text, self.editor.image_ranges().count());
        if images
            .last()
            .is_some_and(|image| image.range.end == text.len())
        {
            text.push(' ');
        }
        self.editor.insert_resolved(&text, images);
    }

    /// The images the message still names, as data URLs for the harness.
    fn images(message: &Outgoing) -> Result<Vec<Value>, String> {
        let mut images = Vec::new();
        for (at, attachment) in message.images.iter().enumerate() {
            let number = at + 1;
            let (bytes, path) = match &attachment.image {
                Image::Path(path) => (attachment::read(path, number)?, Some(path.as_path())),
                Image::Png(bytes) => (bytes.to_vec(), None),
            };
            images.push(attachment::encode(bytes, path, number)?);
        }
        attachment::count(images.len())?;
        Ok(images)
    }

    /// While a turn has shown nothing, reads the end of its task's journal twice a second:
    /// the status line then says what it waits for. One reading at a time.
    fn ask_phase(&mut self) {
        let due = self
            .phase_asked
            .is_some_and(|at| self.tick >= at + PHASE_TICKS);
        if !(self.busy && self.waiting && due) {
            return;
        }
        if let Some(task) = &self.task {
            self.phase_asked = None;
            let params = json!({ "taskId": task, "limit": 12 });
            self.call(
                Call::Phase(task.clone(), self.turn_sent_ms),
                "harness_journal",
                params,
            );
        }
    }

    fn project_system(&mut self) -> Result<Option<&ProjectSystem>, String> {
        if self.ssh_host().is_some() {
            return Ok(None);
        }
        let system = self
            .project_system
            .get_or_insert_with(|| config::project_system(&self.settings.folder))
            .as_ref()
            .map_err(Clone::clone)?;
        if system.is_some() {
            ProjectSystem::require_support(&self.status)?;
            if let Some(own) = &self.own_folder {
                return Err(own.reason.clone());
            }
        }
        Ok(system.as_ref())
    }

    /// Keeps one task prepared for the first message of this session, on the engine, the
    /// instance and the placement it would start with: asked as soon as they are known and
    /// again when one of them changes, the previous one removed. Nothing is prepared for
    /// a session that has its task, resumes a past one, or on a harness that cannot.
    pub fn prepare_ahead(&mut self) {
        // Worker opt-in is checked with the actual first turn and its placement.
        if self.settings.workers || self.ssh_host().is_some() || !self.extra_directories.is_empty()
        {
            self.drop_prepared();
            return;
        }
        // Where it would run is not known: what is prepared stays.
        if let (None, Some(engine)) = (&self.task, &self.settings.engine) {
            if !matches!(
                self.destination(engine),
                Destination::Own | Destination::Cli(_)
            ) {
                return;
            }
        }
        let wanted = (|| {
            // The list of past sessions is open: one of them may be what runs next.
            let resuming = self.settings.resume.is_some()
                || matches!(&self.dialog, Some(Dialog::Picker(picker) | Dialog::Confirm { picker: Some(picker), .. }) if picker.kind == PickerKind::Session);
            let fresh = self.task.is_none()
                && self.past.is_none()
                && !resuming
                && self.folder_error.is_none();
            if !(self.can_prepare && fresh) {
                return None;
            }
            let engine = self.settings.engine.clone()?;
            let described = self
                .engines
                .iter()
                .find(|one| one["id"] == engine.as_str())?;
            if described["enabled"] == false {
                return None;
            }
            Some((engine, self.instance()))
        })();
        let system = if wanted.is_some() {
            match self.project_system() {
                Ok(system) => system.cloned(),
                Err(_) => {
                    self.drop_prepared();
                    return;
                }
            }
        } else {
            None
        };
        // Without a project, preparing is what makes the folder: asked, then prepared there.
        let place = match &self.own_folder {
            Some(own) => own.path.as_ref().map(|_| "folder".to_owned()),
            None => self.settings.placement.clone(),
        };
        if wanted.is_some() && place.is_none() {
            self.ask_own_folder();
        }
        let wanted = wanted
            .zip(place)
            .map(|((engine, instance), place)| (engine, instance, place));
        let kept = match (&self.prepared, &wanted) {
            (Some(prepared), Some((engine, instance, placement))) => {
                prepared.is_for(engine, instance, &Some(placement.clone()))
            }
            (None, None) => true,
            _ => false,
        };
        if kept {
            return;
        }
        self.drop_prepared();
        let Some((engine, instance, placement)) = wanted else {
            return;
        };
        // A session without a project is prepared in its folder, under the task it was made for.
        let (task, repo) = match &self.own_folder {
            Some(OwnFolder {
                task,
                path: Some(path),
                ..
            }) => (task.clone(), json!(path)),
            _ => (new_task_id(), json!(self.settings.folder)),
        };
        let mut params = json!({
            "taskId": task,
            "repo": repo,
            "engine": engine,
            "placement": placement,
            "permissionMode": self.settings.mode,
        });
        if let Some(instance) = &instance {
            params["instance"] = json!(instance);
        }
        if let Some(model) = &self.settings.model {
            params["model"] = json!(model);
        }
        if let Some(effort) = &self.settings.effort {
            params["effort"] = json!(effort);
        }
        if let Some(system) = system {
            system.put(&mut params);
        }
        self.call(Call::Prepare(task.clone()), "harness_prepare", params);
        self.prepared = Some(Prepared {
            task,
            engine,
            instance,
            placement,
        });
    }

    /// What orcli kept of the sessions before (`last.json`): the engine last used, and
    /// for each engine the model and effort chosen and the model's name. `{}` when nothing
    /// is kept or the file cannot be read.
    fn kept(&self) -> Value {
        crate::choices::read(self.settings.last.as_deref())
    }

    /// Changes what is kept for the next session. A file that cannot be written only costs
    /// that: the next session opens on the engine's defaults.
    fn keep(&self, change: impl FnOnce(&mut Value)) {
        if let Some(path) = &self.settings.last {
            keep_in(path, change);
        }
    }

    /// Keeps `engine` as the one the next orcli opens on.
    fn remember_engine(&self, engine: &str) {
        // A custom engine needs its exact instance selected. The shared last-engine
        // preference only names a driver, and is also read by non-interactive orcli.
        if engine == OPENAI_COMPATIBLE {
            return;
        }
        self.keep(|kept| kept["engine"] = json!(engine));
    }

    /// Keeps the model and the effort chosen for the engine, and the model's name.
    fn remember_choice(&self) {
        let Some(engine) = self.settings.engine.clone() else {
            return;
        };
        if engine == OPENAI_COMPATIBLE {
            return;
        }
        let choice = json!({
            "model": self.settings.model,
            "effort": self.settings.effort,
            "speedFast": self.speed_fast,
            "name": Some(self.configured_model_name()).filter(|name| name != "…"),
            "effortName": self.effort_name(),
        });
        self.keep(|kept| {
            if !kept["engines"].is_object() {
                kept["engines"] = json!({});
            }
            kept["engines"][engine] = choice;
        });
    }

    /// Fill the missing model and effort from the engine's last choices. Use their
    /// names until the harness lists the models, if these are still the same choices.
    fn recall_choice(&mut self) {
        let Some(engine) = self.settings.engine.clone() else {
            return;
        };
        let kept = &self.kept()["engines"][engine];
        let text = |key: &str| kept[key].as_str().map(str::to_owned);
        if self.settings.model.is_none() {
            self.settings.model = text("model");
        }
        if self.settings.effort.is_none() {
            self.settings.effort = text("effort");
        }
        self.speed_fast = kept["speedFast"].as_bool();
        let same_model = self.settings.model.as_deref() == kept["model"].as_str();
        let same_effort = self.settings.effort.as_deref() == kept["effort"].as_str();
        self.model_kept = same_model.then(|| text("name")).flatten();
        self.effort_kept = (same_model && same_effort)
            .then(|| text("effortName"))
            .flatten();
    }

    /// orcli leaves: the task prepared and never used is removed before the daemon
    /// goes, rather than at the next harness that opens the data folder.
    pub fn leave(&mut self) {
        let mut gone: Vec<String> = self.prepared.take().map(|p| p.task).into_iter().collect();
        // A folder of its own made and never started in goes too.
        if let Some(own) = &self.own_folder {
            if own.asked && !own.used && !gone.contains(&own.task) {
                gone.push(own.task.clone());
            }
        }
        // Bounded, the writes included: a daemon that does not answer or no longer reads
        // never holds orcli's exit, and its drop then ends it. A task prepared ahead and
        // left so is swept by the harness as it opens next; a folder of its own never
        // prepared there is not, and stays in its data.
        let deadline = Instant::now() + LEAVE_WAIT;
        let mut answers = Vec::new();
        // A sign-in left waiting would keep its port open on the harness's machine. One
        // whose start is still out is cancelled by its thread once the harness answers it,
        // waited for within the same bound; one whose answer is still on its way to the
        // interface is cancelled here.
        let mut waiting: Vec<u64> = self
            .mcps
            .login
            .take()
            .map(|(login, _)| login)
            .into_iter()
            .collect();
        if let Some((_, start, done)) = self.mcps.start.take() {
            let mut phase = start.lock().unwrap_or_else(|e| e.into_inner());
            match *phase {
                McpStart::Answered(Some(login)) if !waiting.contains(&login) => waiting.push(login),
                McpStart::Answered(_) => {}
                McpStart::Asked | McpStart::Abandoned => {
                    *phase = McpStart::Abandoned;
                    drop(phase);
                    let _ = done.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                }
            }
        }
        for login in waiting {
            let params = json!({ "login": login });
            #[cfg(test)]
            self.sent
                .borrow_mut()
                .push(("harness_mcp_login_cancel", params.clone()));
            if let Some(daemon) = &self.daemon {
                answers.push(daemon.call_detached("harness_mcp_login_cancel", params, LEAVE_WAIT));
            }
        }
        for task in gone {
            let params = json!({ "taskId": task });
            #[cfg(test)]
            self.sent
                .borrow_mut()
                .push(("harness_delete", params.clone()));
            if let Some(daemon) = &self.daemon {
                answers.push(daemon.call_detached("harness_delete", params, LEAVE_WAIT));
            }
        }
        for answer in answers {
            let _ = answer.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
        // Ended here, not on drop: a call still in flight holds the daemon past the exit.
        if let Some(daemon) = &self.daemon {
            daemon.shutdown();
        }
    }

    /// Removes the task prepared ahead, if any: the harness keeps nothing of it.
    fn drop_prepared(&mut self) {
        if let Some(prepared) = self.prepared.take() {
            let params = json!({ "taskId": prepared.task });
            self.call(Call::DeletePrepared, "harness_delete", params);
            // Its folder of its own goes with it: the next task gets another.
            if let Some(own) = self.own_folder.take() {
                match own.task == prepared.task {
                    true => self.work_alone(own.reason),
                    false => self.own_folder = Some(own),
                }
            }
        }
    }

    fn mine(&self, event: &Value) -> bool {
        self.task.is_some() && self.task.as_deref() == event["taskId"].as_str()
    }

    fn goal_request(&mut self, method: &'static str, params: Value, show: bool) {
        let Some(task) = self.task.clone() else {
            return;
        };
        self.goal_asked += 1;
        self.goal_show |= show;
        self.call(Call::Goal(task, self.goal_asked), method, params);
    }

    fn goal_read(&mut self, show: bool) {
        if self.supports("goalProtocol") && !self.goal_mutating {
            self.goal_request("harness_goal_get", json!({ "taskId": self.task }), show);
        }
    }

    fn goal_command(&mut self, args: &str) {
        if self.deleting_active() {
            return self.flash(Self::delete_in_progress());
        }
        if !self.supports("goalProtocol") {
            return self.flash(tr!(
                "Goals are unavailable. Enable runtime.goal on a compatible harness.",
                "Objectifs indisponibles. Active runtime.goal sur un harness compatible."
            ));
        }
        if self.goal_mutating {
            return self.flash(tr!("Updating the goal…", "Mise à jour de l’objectif…"));
        }
        let args = args.trim();
        if args.is_empty() {
            if self.task.is_none() {
                self.flash(tr!(
                    "No session goal. Use /goal <objective>.",
                    "Aucun objectif. Utilise /objectif <texte>."
                ));
            } else {
                self.goal_read(true);
            }
            return;
        }
        let action = match args {
            "pause" => Some("pause"),
            "resume" | "reprendre" => Some("resume"),
            "clear" | "effacer" => Some("clear"),
            _ => None,
        };
        if self.task.is_none() && action.is_some() {
            return self.flash(tr!("No session goal.", "Aucun objectif de session."));
        }
        if self.task.is_none() || self.closed && matches!(action, None | Some("resume")) {
            self.editor.set(format!("/goal {}", action.unwrap_or(args)));
            return self.submit_message();
        }
        self.goal_mutating = true;
        let (method, params) = match action {
            Some(action) => (
                "harness_goal_control",
                json!({ "taskId": self.task, "action": action }),
            ),
            None => (
                "harness_goal_set",
                json!({ "taskId": self.task, "objective": args }),
            ),
        };
        self.goal_request(method, params, true);
    }

    pub fn goal_summary(&self) -> Option<(&str, &str)> {
        let status = match self.goal["status"].as_str()? {
            "active" => tr!("active", "actif"),
            "paused" => tr!("paused", "en pause"),
            "blocked" => tr!("blocked", "bloqué"),
            "budget_limited" => tr!("limit reached", "limite atteinte"),
            "completed" => tr!("reached", "atteint"),
            "error" => tr!("failed", "en échec"),
            "cleared" => return None,
            other => other,
        };
        Some((self.goal["objective"].as_str()?, status))
    }

    fn event(&mut self, event: &Value) {
        if matches!(&self.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Workers)
            && self.worker_coordinator() == event["taskId"].as_str()
            && matches!(
                event["kind"].as_str(),
                Some("worker.spawned" | "plan.declared" | "plan.node" | "plan.held")
            )
        {
            self.read_workers();
        }
        if let (Some("status"), Some(task), Some(state)) = (
            event["type"].as_str(),
            event["taskId"].as_str(),
            event["state"].as_str(),
        ) {
            self.states.insert(task.to_owned(), state.to_owned());
            if matches!(&self.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Workers)
                && self.worker_coordinator().is_some_and(|parent| {
                    task.strip_prefix(parent)
                        .is_some_and(|suffix| suffix.starts_with("-w"))
                })
            {
                self.read_workers();
            }
            if self
                .range_send
                .as_ref()
                .is_some_and(|pending| pending.task == task)
            {
                match state {
                    "idle" => self.read_next_range(),
                    "failed" | "closed" => {
                        self.cancel_range_send();
                        self.flash(event["error"].as_str().unwrap_or_else(|| {
                            tr!(
                                "the session closed before its files could be read",
                                "la session s’est fermée avant la lecture des fichiers"
                            )
                        }));
                    }
                    _ => {}
                }
            }
        }
        // A stopped turn's tail: its text, its entries, its error.
        let tail = matches!(event["type"].as_str(), Some("delta" | "entries"));
        if self.halting && self.mine(event) && tail {
            if self.supports("steerProtocol") {
                for entry in event["entries"].as_array().into_iter().flatten() {
                    self.transcript.live_user_entry(entry, Instant::now());
                }
            }
            return;
        }
        // The turn shows something: it no longer waits.
        if tail && self.mine(event) {
            (self.waiting, self.phase) = (false, None);
            // The model answered: the message reached it. Only the model's own output counts,
            // never the user's text the turn journals as it starts, nor a notice of the harness
            // (a refusal of the turn is one).
            let answered = event["type"] == "delta"
                || event["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|entry| entry["role"] == "assistant");
            if answered {
                self.in_flight = None;
            }
        }
        match event["type"].as_str().unwrap_or_default() {
            "transcriptChanged" if self.mine(event) => self.transcript_changed(event),
            "sessionMetadataChanged" if self.daemon_session_metadata() => {
                self.session_metadata_changed(event);
            }
            // What the task uses and the tools it calls, live (harness 0.2.4+).
            "activity" if self.mine(event) => {
                self.plan_activity(event);
                let seq = event["seq"].as_i64();
                if !self
                    .activity_events
                    .iter()
                    .any(|known| known["seq"].as_i64() == seq)
                {
                    self.activity_events.push(event.clone());
                    self.activity_read();
                }
            }
            "status" if self.mine(event) && self.halting => self.halted(event),
            "delta" if self.mine(event) => {
                self.transcript.delta(
                    event["kind"].as_str().unwrap_or("text"),
                    event["text"].as_str().unwrap_or_default(),
                );
                if self.reduced_motion {
                    self.transcript.show_pending();
                }
            }
            "entries" if self.mine(event) => {
                if event["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|entry| {
                        entry["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|block| {
                                block["kind"] == "goal.status"
                                    || entry["role"] == "user"
                                        && block["text"]
                                            .as_str()
                                            .is_some_and(|text| text.starts_with("/goal "))
                            })
                    })
                {
                    self.goal_read(false);
                }
                let old = self.transcript.items.len();
                self.transcript.live_entries(
                    &event["entries"],
                    self.supports("steerProtocol"),
                    self.supports("codexChecklistProtocol"),
                    event["seq"].as_u64(),
                );
                // A committed message that goes on from the text received adds its end.
                if self.reduced_motion {
                    self.transcript.show_pending();
                }
                if self.transcript.items[old..]
                    .iter()
                    .any(|item| matches!(item, Item::Compacted { .. }))
                {
                    self.read_compactions();
                }
                // The shell command sent goes to the top, its output under it.
                let shell = (old..self.transcript.items.len()).find(|&at| {
                    matches!(&self.transcript.items[at], Item::Tool(tool) if tool.name == crate::tui::transcript::USER_SHELL)
                });
                if let Some(at) = shell.filter(|_| std::mem::take(&mut self.shell_snap)) {
                    self.reading = ReadingPosition {
                        snap: Some(at),
                        revision: self.transcript.revision,
                        ..ReadingPosition::default()
                    };
                }
                self.refresh_agents_picker();
            }
            "status"
                if self.mine(event)
                    && event["state"] == "failed"
                    && self.past.is_none()
                    && self.turns == 0
                    && event["error"]
                        .as_str()
                        .is_some_and(|error| self.refused_here(error)) =>
            {
                self.start_alone(event["error"].as_str().unwrap_or_default().to_owned());
            }
            "status" if self.mine(event) => {
                if self.deleting_active() {
                    return;
                }
                if event["state"] == "running"
                    && !self.busy
                    && (self.plan_waiting_turn
                        || self.plan_proposal.is_some()
                        || self.goal_mutating
                        || self.goal["status"] == "active")
                {
                    self.clear_plan_proposal();
                    self.plan_waiting_turn = false;
                    self.turn_seq = self.latest_activity_seq();
                    self.turn_sent_ms = 0;
                    self.transcript.begin_turn(self.head());
                    self.busy = true;
                    self.stop_asked = false;
                    self.turn_started = Some(Instant::now());
                    self.turn_usd = self.activity.usd;
                }
                if let Some(error) = event["error"].as_str() {
                    if self.settings.engine.as_deref() == Some(OPENAI_COMPATIBLE)
                        && (error.contains(" answered HTTP 401 (")
                            || error.contains(" answered HTTP 403 ("))
                    {
                        self.flash(tr!(
                            "Check the endpoint’s key and permissions, then reconnect with /login.",
                            "Vérifie la clé et les droits de l’endpoint, puis reconnecte-le avec /connexion."
                        ));
                    }
                    // The turn's `turn.failed` notice already said it: one line per failure.
                    let error = Item::Error(error.to_owned());
                    if !self.transcript.turn_shows(&error) {
                        self.transcript.push(error);
                    }
                    // Refused before the model answered (an engine that takes no image, a
                    // budget spent): the message comes back to be changed and sent again.
                    self.restore_sent();
                }
                match event["state"].as_str() {
                    Some("running") if self.compact_requested && !self.busy => {
                        self.compacting_since.get_or_insert_with(Instant::now);
                    }
                    Some("idle") if self.compacting_since.take().is_some() => {
                        self.read_activity();
                    }
                    Some("running") => {
                        self.ran = true;
                        self.read_task_placement();
                        self.hook_session_start();
                    }
                    // `idle` also precedes the first turn of a task that just opened.
                    Some("idle") if self.ran && self.busy => {
                        let plan_turn = std::mem::take(&mut self.plan_turn);
                        let offer = if self.identified_plan() {
                            self.plan_proposal.is_some()
                        } else {
                            plan_turn
                                && (!matches!(
                                    self.settings.engine.as_deref(),
                                    Some("claude" | "codex")
                                ) || self.transcript.turn_has_plan())
                        } && event["error"].is_null()
                            && self.queued.is_empty()
                            && self.steering.is_none();
                        if !event["error"].is_null() {
                            self.clear_plan_proposal();
                        }
                        let before = self.alerts.len();
                        self.turn_ended(Outcome::Done);
                        self.drain();
                        if offer {
                            self.offer_plan();
                            if self.plan_offer.is_some() {
                                self.external_command(
                                    chrome::ExternalCommand::Notify,
                                    Alert::Plan.event(),
                                    Alert::Plan.message(),
                                );
                            }
                        }
                        if let Some((_, alert)) = self.alerts.get_mut(before) {
                            if self.plan_offer.is_some() {
                                *alert = Alert::Plan;
                            } else if self.busy {
                                self.alerts.truncate(before);
                            }
                        }
                    }
                    // A new task could not start: nothing of it is left to send to.
                    Some("failed") if self.past.is_none() && self.turns == 0 => {
                        self.start_failed();
                        self.refused_start();
                    }
                    // Closed for a change of engine: what was sent meanwhile goes now.
                    Some("closed") if self.engine_switch.is_some() => {
                        if let Some(Some(params)) = self.engine_switch.take() {
                            self.call(Call::Resume, "harness_resume", params);
                        }
                    }
                    // A task of the journal stays: the next message resumes it.
                    Some(state @ ("failed" | "closed")) => {
                        self.clear_plan_proposal();
                        self.plan_waiting_turn = false;
                        self.turn_ended(match state {
                            "failed" => Outcome::Failed,
                            _ => Outcome::Stopped,
                        });
                        self.busy = false;
                        self.closed = true;
                        self.restore_queue();
                        self.transcript.push(Item::Info(
                            tr!(
                                "session closed by the harness: the next message resumes it",
                                "session fermée par le harness : le prochain message la reprend"
                            )
                            .to_owned(),
                        ));
                    }
                    _ => {}
                }
            }
            // A card of this task or of one of its workers: only the human answers it.
            "card" => {
                let card = &event["card"];
                if self.bash_harness && self.task.as_deref() != card["taskId"].as_str() {
                    return;
                }
                if !self.cards.iter().any(|known| known["id"] == card["id"]) {
                    self.cards.push_back(card.clone());
                    self.close_inline_menu();
                    self.alert(Alert::Permission);
                }
            }
            "cardClosed" => {
                if self
                    .cards
                    .front()
                    .is_some_and(|card| card["id"] == event["cardId"])
                {
                    self.card_selected = 0;
                }
                self.cards.retain(|card| card["id"] != event["cardId"]);
            }
            "question" => {
                let asked = &event["question"];
                let mine = self.task.is_some() && self.task.as_deref() == asked["taskId"].as_str();
                if mine
                    && !self
                        .questions
                        .iter()
                        .any(|known| known["id"] == asked["id"])
                {
                    self.questions.push_back(asked.clone());
                    self.close_inline_menu();
                    self.alert(Alert::Question);
                }
            }
            // Answered here, timed out, or its turn stopped.
            "questionClosed" => {
                if self
                    .questions
                    .front()
                    .is_some_and(|first| first["id"] == event["questionId"])
                {
                    self.asking = dialog::Asking::default();
                }
                self.questions
                    .retain(|asked| asked["id"] != event["questionId"]);
            }
            _ => {}
        }
    }

    fn turn_ended(&mut self, outcome: Outcome) {
        if !self.busy {
            return;
        }
        self.busy = false;
        (self.waiting, self.phase) = (false, None);
        self.in_flight = None;
        self.turns += u32::from(self.ran);
        self.close_turn(outcome);
        self.read_changes();
        self.read_activity();
        // On a harness without `harness_catalog`, the journal holds the list from now on.
        if self.catalog_from_journal {
            self.load_catalog();
        }
    }

    /// The first turn was refused, by the call or by the task as it opened: there is no
    /// task, the next message starts one. What the harness says of the folder may be why.
    fn start_failed(&mut self) {
        self.task = None;
        self.worktree = None;
        self.worktree_reading = false;
        self.task_creation_read = false;
        self.goal = Value::Null;
        self.goal_mutating = false;
        self.goal_show = false;
        self.task_instance = None;
        // No task: no stopped turn of it to wait for, the queue moves on.
        self.halting = false;
        self.restore_queue();
        match std::mem::take(&mut self.busy) {
            true => self.close_turn(Outcome::Failed),
            false => self.transcript.settle(),
        }
        self.title = None;
        if !self.placement_given {
            self.settings.placement = None;
        }
        // Without a project, the task that failed used its folder: the next one gets another.
        match self.own_folder.as_ref().map(|own| own.reason.clone()) {
            Some(reason) => self.work_alone(reason),
            None => self.check_folder(),
        }
    }

    fn reply(&mut self, call: Call, result: Result<Value, String>) {
        match (call, result) {
            (Call::Worktree(task), result) if self.task.as_ref() == Some(&task) => {
                self.worktree_reading = false;
                if let Ok(events) = result {
                    let created = events.as_array().and_then(|events| events.first());
                    self.task_creation_read = created.is_some();
                    self.worktree = sessions::Worktree::from_journal(&events);
                    if let Some(paths) =
                        created.and_then(|event| event["payload"]["extraDirectories"].as_array())
                    {
                        self.extra_directories = paths
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect();
                    }
                }
            }
            (Call::PlaceOptions(folder), result)
                if self.settings.folder == folder && self.task.is_none() =>
            {
                if let Some(Dialog::Picker(picker)) = &mut self.dialog {
                    if picker.kind == PickerKind::Place {
                        match result {
                            Ok(info) => {
                                let git = info["kind"] == "worktree";
                                picker.choices = vec![Choice::new(
                                    if git { "project-folder" } else { "folder" },
                                    tr!("Project folder", "Dossier du projet"),
                                    tr!(
                                        "Changes go directly into this folder",
                                        "Les changements vont directement dans ce dossier"
                                    ),
                                )];
                                if git {
                                    picker.choices.push(Choice::new(
                                        "worktree",
                                        tr!("Isolated worktree", "Worktree isolé"),
                                        tr!(
                                            "Changes stay separate until /apply",
                                            "Les changements restent isolés jusqu’à /appliquer"
                                        ),
                                    ));
                                }
                                picker.selected = usize::from(
                                    git && self.settings.placement.as_deref() == Some("worktree"),
                                );
                                picker.empty = None;
                            }
                            Err(error) => {
                                picker.empty = Some(tr!(
                                    "Cannot read folder options",
                                    "Impossible de lire les options du dossier"
                                ));
                                self.flash(error);
                            }
                        }
                    }
                }
            }
            (Call::Worktree(_) | Call::PlaceOptions(_), _) => {}
            (Call::Goal(task, asked), result)
                if self.task.as_ref() == Some(&task) && self.goal_asked == asked =>
            {
                let mutated = std::mem::take(&mut self.goal_mutating);
                let show = std::mem::take(&mut self.goal_show);
                match result {
                    Ok(goal) => {
                        self.goal = goal;
                        if show {
                            let message = self.goal_summary().map_or_else(
                                || tr!("No session goal.", "Aucun objectif de session.").to_owned(),
                                |(objective, status)| format!("{status} · {objective}"),
                            );
                            self.toast(message);
                        }
                    }
                    Err(error) if show => self.flash(error),
                    Err(_) => {}
                }
                if show {
                    self.finish_arguments(ArgumentRequest::Goal);
                }
                if mutated {
                    self.goal_read(false);
                }
            }
            (Call::Goal(..), _) => {}
            (Call::Prepare(task), result)
                if self
                    .prepared
                    .as_ref()
                    .is_some_and(|prepared| prepared.task == task) =>
            {
                match result {
                    Ok(view) if view["state"] == "idle" => {
                        self.states.insert(task, "idle".into());
                        self.read_next_range();
                    }
                    Err(error) => {
                        self.states.insert(task.clone(), "failed".into());
                        let waiting = self
                            .range_send
                            .as_ref()
                            .is_some_and(|pending| pending.task == task);
                        if waiting {
                            self.cancel_range_send();
                        }
                        if waiting || matches!(self.project_system, Some(Ok(Some(_)))) {
                            self.flash(error);
                        }
                    }
                    _ => {}
                }
            }
            (Call::Prepare(task), Ok(_))
                if !self.extra_directories.is_empty() && self.task.as_ref() != Some(&task) =>
            {
                self.call(
                    Call::DeletePrepared,
                    "harness_delete",
                    json!({ "taskId": task }),
                );
            }
            (Call::ReadRange(read), result) if read == self.range_reads => {
                self.read_range_result(result);
            }
            (Call::Version, Ok(version)) => {
                self.harness_version = version.as_str().map(str::to_owned)
            }
            (Call::Subscribe, Ok(snapshot)) => {
                for task in snapshot["tasks"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(state)) =
                        (task["taskId"].as_str(), task["state"].as_str())
                    {
                        self.states
                            .entry(id.to_owned())
                            .or_insert_with(|| state.to_owned());
                        if self.daemon_session_metadata() {
                            let metadata = self
                                .session_metadata
                                .entry(id.to_owned())
                                .or_insert_with(|| sessions::Metadata::from_listing(task));
                            if self.task.as_deref() == Some(id) {
                                self.title.clone_from(&metadata.title);
                            }
                        }
                    }
                }
                // Cards and questions already waiting when this client subscribed: no
                // event will announce them again, and unanswered they expire.
                for card in snapshot["cards"].as_array().into_iter().flatten() {
                    self.event(&json!({ "type": "card", "card": card }));
                }
                for question in snapshot["questions"].as_array().into_iter().flatten() {
                    self.event(&json!({ "type": "question", "question": question }));
                }
                self.subscribed();
            }
            (Call::Subscribe, Err(error)) => {
                self.flash(error);
                self.subscribed();
            }
            (Call::Status, Ok(status)) => {
                self.can_prepare = status["prepareProtocol"].as_u64().is_some();
                self.status = status;
                if self.plan_proposal.is_some() {
                    self.offer_plan();
                } else if self.identified_plan() {
                    self.plan_offer = None;
                }
                self.read_task_placement();
                if self.starting {
                    self.subscribe();
                }
            }
            (Call::Status, Err(error)) => {
                self.flash(error);
                if self.starting {
                    self.subscribe();
                }
            }
            (Call::PlanDecision(task, plan, approve), result)
                if self.task.as_ref() == Some(&task)
                    && self.plan_deciding.as_ref() == Some(&plan) =>
            {
                self.plan_deciding = None;
                match result {
                    Ok(_) => {
                        if self.plan_proposal.as_ref() == Some(&plan) {
                            self.clear_plan_proposal();
                        }
                        if approve {
                            self.set_mode("auto".to_owned());
                        } else if self.plan_proposal.is_some() {
                            self.offer_plan();
                        }
                        self.drain();
                    }
                    Err(reason) => {
                        self.plan_waiting_turn = false;
                        if let Some(Dialog::PlanNote { error, .. }) = &mut self.dialog {
                            *error = Some(reason);
                        } else {
                            if self.plan_proposal.as_ref() == Some(&plan) {
                                self.offer_plan();
                            }
                            self.flash(reason);
                        }
                    }
                }
            }
            (Call::Workers(task), result) if self.worker_coordinator() == Some(task.as_str()) => {
                if let Err(error) = result.map(|view| self.show_workers(&view)) {
                    self.flash(error);
                    if matches!(&self.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Workers)
                    {
                        self.dialog = None;
                    }
                }
            }
            (Call::Workers(_), _) => {}
            (Call::WorkerPlan(task), result) => {
                if self.worker_coordinator() == Some(task.as_str()) {
                    match result {
                        Ok(_) => self.open_workers(),
                        Err(error) => self.flash(error),
                    }
                }
            }
            (Call::CardPayload(id), result) => {
                if let Some((current, payload)) = &mut self.card_payload {
                    if *current == id {
                        *payload = Some(result);
                    }
                }
            }
            (Call::CardAnswer(id), result) if self.answering_card.as_ref() == Some(&id) => {
                self.answering_card = None;
                match result {
                    Ok(_) if self.cards.front().is_some_and(|card| card["id"] == id) => {
                        self.cards.pop_front();
                        self.card_selected = 0;
                    }
                    Err(reason) => {
                        if let Some(Dialog::DenialNote { card, error, .. }) = &mut self.dialog {
                            if *card == id {
                                *error = Some(reason);
                                return;
                            }
                        }
                        self.flash(reason);
                    }
                    _ => {}
                }
            }
            (Call::RulesProject(read), result) if read == self.rules_read => {
                if self.rules_picker().is_some() {
                    match result {
                        Ok(trust) => match trust["project"].as_str() {
                            Some(project) => self.call(
                                Call::Rules(read, project.to_owned()),
                                "harness_project_rules",
                                json!({ "project": project }),
                            ),
                            None => self.rules_failed(
                                tr!(
                                    "The harness did not identify this project.",
                                    "Le harness n’a pas identifié ce projet.",
                                )
                                .to_owned(),
                            ),
                        },
                        Err(error) => self.rules_failed(error),
                    }
                }
            }
            (Call::Rules(read, project), result) if read == self.rules_read => match result {
                Ok(rules) => {
                    if let Some(picker) = self.rules_picker() {
                        picker.empty = Some(tr!("no project rules", "aucune règle de projet"));
                        picker.choices = rules
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|rule| {
                                Some(Choice::new(
                                    rule["id"].as_str()?,
                                    rule["tool"].as_str()?,
                                    rule["server"].as_str()?,
                                ))
                            })
                            .collect();
                        self.rules_project = Some(project);
                    }
                }
                Err(error) => self.rules_failed(error),
            },
            (Call::RuleRevoked(read, id), result) if read == self.rules_read => match result {
                Ok(removed) => {
                    if let Some(picker) = self.rules_picker() {
                        picker.choices.retain(|rule| rule.id != id);
                        picker.selected = picker
                            .selected
                            .min(picker.visible().len().saturating_sub(1));
                    }
                    self.flash(if removed == true {
                        tr!("Project rule revoked.", "Règle de projet révoquée.")
                    } else {
                        tr!(
                            "Project rule already gone.",
                            "La règle de projet a déjà disparu."
                        )
                    });
                }
                Err(error) => self.flash(error),
            },
            (Call::AgentInterrupted(task), result) if self.task.as_ref() == Some(&task) => {
                match result {
                    Ok(answer) => {
                        let label = match answer["status"].as_str() {
                            Some("interrupted") => tr!("Stop requested.", "Arrêt demandé."),
                            Some("not_running") => tr!(
                                "Sub-agent is no longer running.",
                                "Le sous-agent ne travaille plus."
                            ),
                            Some("unsupported") => tr!(
                                "This sub-agent cannot be interrupted.",
                                "Ce sous-agent ne peut pas être interrompu."
                            ),
                            _ => tr!(
                                "Unknown interruption result.",
                                "Résultat d’interruption inconnu."
                            ),
                        };
                        self.flash(answer["reason"].as_str().map_or_else(
                            || label.to_owned(),
                            |reason| format!("{label} {reason}"),
                        ));
                    }
                    Err(error) => self.flash(error),
                }
            }
            (Call::Folder, Ok(_)) => {
                self.folder_error = None;
                // In place, as Claude Code, Codex and OpenCode work: what the session changes
                // is what the project's dev server and editor see. A worktree only when asked.
                if !self.placement_given {
                    self.settings.placement = Some("folder".into());
                }
                self.release_pending();
            }
            (Call::Folder, Err(error)) if self.names_folder(&error) => {
                self.work_alone(error);
                self.release_pending();
            }
            (Call::Folder, Err(error)) => {
                self.folder_error = Some(error);
                self.release_pending();
            }
            (Call::SessionFolder(task), result)
                if self.own_folder.as_ref().is_some_and(|own| own.task == task) =>
            {
                match result {
                    Ok(path) => {
                        if let Some(own) = &mut self.own_folder {
                            own.path = path.as_str().map(str::to_owned);
                        }
                        self.settings.placement = Some("folder".into());
                        if let Some(mut params) = self.own_start.take() {
                            self.resolve_again(&mut params);
                            self.launch(params);
                        }
                    }
                    // No folder of its own either: the refusal is said as before.
                    Err(error) => {
                        let reason = self.own_folder.take().map(|own| own.reason);
                        self.folder_error = Some(match reason {
                            Some(reason) => format!("{reason} · {error}"),
                            None => error.clone(),
                        });
                        if self.own_start.take().is_some() {
                            self.transcript.push(Item::Error(error));
                            self.start_failed();
                            self.restore_sent();
                        }
                    }
                }
            }
            (Call::SessionFolder(_), _) => {}
            (Call::SessionDeleted(task), answer) => {
                self.deleting.remove(&task);
                match answer {
                    Ok(_) => {
                        self.all_sessions.retain(|past| past.id != task);
                        if self.task.as_ref() == Some(&task) {
                            self.new_session(false);
                        }
                        self.states.remove(&task);
                        self.toast(tr!("session deleted", "session supprimée"));
                    }
                    // Kept: its row comes back. Deletion may already have closed the engine.
                    Err(error) => {
                        if self.task.as_ref() == Some(&task)
                            && self
                                .states
                                .get(&task)
                                .is_some_and(|state| matches!(state.as_str(), "closed" | "failed"))
                        {
                            self.closed = true;
                        }
                        self.flash(error);
                    }
                }
                self.refresh_session_list();
            }
            (Call::LogoutInstances(attempt), result) => self.logout_instances(attempt, result),
            (Call::LogoutAccount(attempt, engine, provider), result) => {
                if let Some(picker) = self.logout_picker(attempt) {
                    match result {
                        Ok(account) => picker.logout_account(&engine, &provider, &account),
                        Err(_) => picker.logout.failed = true,
                    }
                    picker.logout_read();
                }
            }
            (Call::Logout, result) => {
                self.signing_out = false;
                self.load_accounts();
                match result {
                    Ok(_) => self.flash(tr!("Signed out", "Déconnexion effectuée")),
                    Err(error) => self.logout_error(error),
                }
            }
            (Call::Engines, Ok(engines)) => {
                self.engines = engines.as_array().cloned().unwrap_or_default();
                (self.engines_listed, self.engines_error) = (true, None);
                self.load_accounts();
                if self.settings.engine.is_none() {
                    // The engine of last time, when it is still there: its session is
                    // prepared from the start, not from the moment it is picked again.
                    self.settings.engine = crate::choices::engine(
                        &self.engines,
                        self.kept()["engine"].as_str(),
                        self.bash_harness,
                    );
                }
                self.settle_engine();
                if self.models.is_empty() {
                    self.recall_choice();
                }
                self.login_checked();
                // The engine is known: the skills and agents a task on it would get.
                self.load_catalog();
            }
            (Call::Account(at, generation), result) => {
                let Some(id) = self
                    .engines
                    .get(at)
                    .and_then(|engine| engine["id"].as_str())
                    .map(str::to_owned)
                else {
                    return;
                };
                let login = self.logins.entry(id.clone()).or_default();
                // An answer to an earlier read: a refresh asked again since.
                if login.generation != generation {
                    return;
                }
                let account = result.unwrap_or_else(|error| json!({ "error": error }));
                let connected = account["connected"] == true;
                // A read that failed says nothing of the sign-in (`doctor::signed_out`).
                login.own = Some(match connected || crate::doctor::signed_out(&account) {
                    true => Ok(Own {
                        connected,
                        borrowed: connected && account["borrowed"] == true,
                    }),
                    false => Err(account["error"].as_str().unwrap_or_default().to_owned()),
                });
                self.read_cli_accounts(&id);
                self.login_checked();
            }
            (Call::CliAccount(engine, id, asked, generation), result) => {
                // Only the read still out for that id, as it was asked: one asked again
                // since (another listing, another generation) waits for its own answer.
                let Some(login) = self.logins.get_mut(&engine) else {
                    return;
                };
                if login.generation != generation || login.cli.get(&id) != Some(&(asked, None)) {
                    return;
                }
                let account = result.unwrap_or_else(|error| json!({ "error": error }));
                let read = match account["error"].as_str().filter(|error| !error.is_empty()) {
                    Some(error) => Err(error.to_owned()),
                    None => Ok(account["connected"] == true),
                };
                login.cli.insert(id, (asked, Some(read)));
                self.login_checked();
            }
            (Call::Phase(task, at), result)
                if self.task.as_ref() == Some(&task) && self.turn_sent_ms == at =>
            {
                self.phase_asked = Some(self.tick);
                if let (Ok(events), true) = (result, self.busy && self.waiting) {
                    self.phase = Some(phase_of(&events, self.turn_sent_ms));
                    if self.settings.engine.as_deref() == Some("claude") {
                        for event in events.as_array().into_iter().flatten().filter(|event| {
                            matches!(
                                event["kind"].as_str(),
                                Some("engine.claude.init" | "turn.started")
                            ) && event["tsMs"].as_u64().is_some_and(|ts| ts >= at)
                        }) {
                            let seq = event["seq"].as_u64();
                            if !self
                                .activity_events
                                .iter()
                                .any(|known| known["seq"].as_u64() == seq)
                            {
                                self.activity_events.push(event.clone());
                            }
                        }
                        self.activity_read();
                    }
                }
            }
            // Closed meanwhile: the answers are for nobody.
            (Call::Doctor, Ok(answers)) => {
                if let Some(Dialog::Report(report)) = &mut self.dialog {
                    if report.status.is_some() || report.command.is_some() {
                        return;
                    }
                    report.answers = Some(answers);
                }
            }
            (Call::Quotas(id), Ok(account)) if id == self.quota_reads => self.quotas = account,
            (Call::StatusReport(id, read), result) => {
                if let Some(status) = match &mut self.dialog {
                    Some(Dialog::Report(report)) => {
                        report.status.as_mut().filter(|status| status.id == id)
                    }
                    _ => None,
                } {
                    status.pending -= 1;
                    if let Ok(value) = result {
                        match read {
                            StatusRead::Account => status.account = value,
                            StatusRead::Usage => status.usage = value,
                            StatusRead::Journal => status.journal = value,
                            StatusRead::Context => status.context = value,
                        }
                    }
                }
            }
            (Call::CommandReport(id, read), result) => {
                if let Some(report) = match &mut self.dialog {
                    Some(Dialog::Report(report)) => {
                        report.command.as_mut().filter(|report| report.id == id)
                    }
                    _ => None,
                } {
                    report.received(read, result);
                }
            }
            // A listing refused holds no instance: no key kept, and a destination that
            // needs the CLI's login fails with its error.
            (Call::Instances(listed), result) => {
                if listed != self.listing_generation {
                    return;
                }
                self.keys_reading = false;
                match result {
                    Ok(instances) => {
                        self.instances = instances.as_array().cloned().unwrap_or_default();
                        self.listing = Some(Ok(()));
                    }
                    Err(error) => {
                        self.instances.clear();
                        self.listing = Some(Err(error));
                    }
                }
                let ids: Vec<String> = self.logins.keys().cloned().collect();
                for id in ids {
                    if self.listing == Some(Ok(())) {
                        let ready = self.ready_cli(&id);
                        if let Some(login) = self.logins.get_mut(&id) {
                            login.cli.retain(|instance, _| ready.contains(instance));
                        }
                    }
                    self.read_cli_accounts(&id);
                }
                self.settle_engine();
                self.openrouter_listed();
                self.endpoints_listed();
                self.login_checked();
            }
            (
                call @ (Call::Login(_)
                | Call::LoginUrl(_)
                | Call::LoginDeviceCode(_)
                | Call::LoginCode(_)
                | Call::LoginTerminal
                | Call::KeyAdd(_)),
                result,
            ) => self.signed(call, result),
            (Call::OpenRouterCatalog(request), result) => self.openrouter_preview(request, result),
            (Call::OpenRouterModels(request), result) => self.openrouter_catalog(request, result),
            (Call::EndpointAdd(attempt), result) => self.endpoint_added(attempt, result),
            (Call::EndpointModels(attempt), result) => self.endpoint_catalog_ready(attempt, result),
            // An answer to an older request: the engine or its instance changed since.
            (Call::Models(asked), _) if asked != self.models_asked => {}
            (Call::Models(_), Ok(models)) => {
                self.models = models.as_array().cloned().unwrap_or_default();
                self.models_error = None;
                self.models_answered = true;
                if self.activity.tokens.is_some()
                    && (self.activity.window.is_none() || self.activity.catalog_window)
                    && matches!(
                        self.settings.engine.as_deref(),
                        Some("grok" | "openrouter" | "openai-compatible")
                    )
                {
                    self.activity_read();
                }
                self.refresh_model_picker();
                // The name shown next time, before the list comes.
                self.remember_choice();
                self.release_pending();
            }
            // The models of an engine that is not signed in, or is off: the model list
            // says why, as the harness said it.
            (Call::Models(_), Err(error)) => {
                self.models.clear();
                self.models_error = Some(error);
                self.models_answered = true;
                self.refresh_model_picker();
                self.release_pending();
            }
            // An answer about a task left meanwhile (another session opened, `/new`): it
            // tells nothing of the one on screen.
            (
                Call::Changes(task, _)
                | Call::Diff(task)
                | Call::Transcript(task)
                | Call::Compactions(task)
                | Call::Activity(task),
                _,
            ) if self.task.as_ref() != Some(&task) => {}
            (Call::Diff(_), answer) => {
                if let Some(Dialog::Diff(viewer)) = &mut self.dialog {
                    viewer.receive(answer.and_then(|value| {
                        serde_json::from_value(value).map_err(|error| error.to_string())
                    }));
                }
            }
            (Call::ForkPoints(task), answer)
                if self.task.as_ref() == Some(&task)
                    && matches!(&self.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Fork) =>
            {
                self.show_fork_points(task, answer);
            }
            (Call::ForkPrompts(task), answer)
                if self.task.as_ref() == Some(&task)
                    && matches!(&self.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Fork) =>
            {
                if let Ok(entries) = answer {
                    sessions::fill_fork_prompts(&mut self.fork_points, &entries);
                }
                self.fill_fork_picker();
            }
            (Call::Forked(source, mut past, prompt), answer) => {
                match answer {
                    Ok(fork)
                        if self.task.as_ref() == Some(&source) && !self.busy && !self.halting =>
                    {
                        self.dialog = None;
                        if let Some(repo) = fork["repo"].as_str() {
                            past.repo = PathBuf::from(repo);
                        }
                        if fork["worktree"] == false {
                            past.placement = "folder".into();
                        }
                        // The daemon opens forks closed. Its next turn receives the checkpoint recap.
                        self.open_past(*past);
                        if let Some(prompt) = prompt {
                            let before = self.snapshot();
                            self.editor.set(prompt);
                            self.clipboard_read = None;
                            self.remember_edit(before);
                        }
                    }
                    Ok(_) => self.flash(trf!(
                        "fork created: orcli -s {}",
                        "bifurcation créée : orcli -s {}",
                        past.id
                    )),
                    Err(error) => {
                        if matches!(&self.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Fork)
                        {
                            self.dialog = None;
                        }
                        self.flash(error);
                    }
                }
            }
            (Call::Changes(_, revision), Ok(changes)) if revision == self.edit_revision => {
                self.update_changes(&changes);
            }
            (Call::TurnEdit(task, redo), answer) if self.task.as_ref() == Some(&task) => {
                self.turn_edited(task, redo, answer);
            }
            (Call::EditedTranscript(task, seq, reverted), answer)
                if self.task.as_ref() == Some(&task) && self.edit_revision == Some(seq) =>
            {
                let entries = answer.unwrap_or_else(|error| {
                    self.flash(error);
                    Value::Null
                });
                self.call(
                    Call::EditedChanges(task.clone(), seq, reverted, entries),
                    "harness_changes",
                    json!({ "taskId": task }),
                );
            }
            (Call::EditedChanges(task, seq, reverted, entries), answer)
                if self.task.as_ref() == Some(&task) && self.edit_revision == Some(seq) =>
            {
                self.show_edited_transcript(&entries, reverted, answer);
            }
            (Call::Compact(task), answer) if self.task.as_ref() == Some(&task) => {
                self.compact_requested = false;
                self.compacting_since = None;
                if let Err(error) = answer {
                    self.flash(error);
                }
                self.drain();
            }
            (Call::Apply, Ok(_)) => {
                self.transcript.push(Item::Info(
                    tr!(
                        "changes applied to the folder",
                        "changements appliqués au dossier"
                    )
                    .to_owned(),
                ));
                self.read_changes();
            }
            (Call::SessionListing(asked, epoch), answer) if asked == self.sessions_asked.get() => {
                match answer {
                    Ok(_) if epoch != self.metadata_epoch => self.read_session_metadata(asked),
                    Ok(rows) => {
                        for row in rows.as_array().into_iter().flatten() {
                            if let Some(task) = row["taskId"].as_str() {
                                let metadata = sessions::Metadata::from_listing(row);
                                if self.task.as_deref() == Some(task) {
                                    self.title.clone_from(&metadata.title);
                                }
                                self.session_metadata.insert(task.to_owned(), metadata);
                            }
                        }
                        self.list_sessions_from_journal(asked);
                    }
                    Err(error) => {
                        self.settings.resume = None;
                        self.pending_send = None;
                        if matches!(self.dialog, Some(Dialog::LoadingSessions)) {
                            self.dialog = Some(Dialog::Notice {
                                title: dialog::command_title("resume"),
                                message: error,
                            });
                        } else {
                            self.flash(error);
                        }
                    }
                }
            }
            (Call::SessionTitle(task), answer) => match answer {
                Ok(_) => self.finish_rename(&task),
                Err(reason) => {
                    if let Some(Dialog::Rename {
                        task: open,
                        saving,
                        error,
                        ..
                    }) = &mut self.dialog
                    {
                        if *open == task && *saving {
                            *saving = false;
                            *error = Some(reason);
                            return;
                        }
                    }
                    self.flash(reason);
                }
            },
            (Call::SessionArchive(archived), answer) => match answer {
                Ok(_) => self.toast(if archived {
                    tr!("session archived", "session archivée")
                } else {
                    tr!("session restored", "session restaurée")
                }),
                Err(error) => self.flash(error),
            },
            // An older reading of the sessions: a newer one was asked since.
            (Call::Created(asked) | Call::Turns(asked), _)
                if asked != self.sessions_asked.get() => {}
            (Call::Created(asked), Ok(created)) => {
                self.created = Some(created);
                let params = json!({
                    "limit": sessions::JOURNAL_LIMIT, "kinds": ["turn.started", "task.engine_changed"]
                });
                self.call(Call::Turns(asked), "harness_journal", params);
            }
            (Call::Turns(_), Ok(turns)) => {
                let created = self.created.take().unwrap_or_default();
                self.sessions_listed(created, &turns);
                self.login_checked();
            }
            // No journal: the resume asked for ends here, a message no longer waits for it,
            // and its error stays on screen.
            (Call::Created(_) | Call::Turns(_), Err(error)) => {
                self.settings.resume = None;
                self.pending_send = None;
                self.flash(trf!(
                    "unreadable sessions: {error}",
                    "sessions illisibles : {error}"
                ));
            }
            (Call::Transcript(_), _) if self.edit_revision.is_some() => {}
            (Call::Transcript(_), Ok(entries)) => {
                // What was sent meanwhile stays after the past conversation.
                let typed = std::mem::take(&mut self.transcript);
                let head = Head {
                    // The model of a past turn is not journaled with it.
                    model: String::new(),
                    effort: None,
                    ..self.head()
                };
                self.transcript.history(&entries, Some(head));
                self.transcript.append(typed);
                self.refresh_agents_picker();
                if self
                    .transcript
                    .items
                    .iter()
                    .any(|item| matches!(item, Item::Compacted { .. }))
                {
                    self.read_compactions();
                }
            }
            (Call::Compactions(_), Ok(events)) => self.transcript.update_compactions(&events),
            (Call::Transcript(_), Err(error)) => self.transcript.push(Item::Error(trf!(
                "unreadable conversation: {error}",
                "conversation illisible : {error}"
            ))),
            (Call::SideQuestion(id, task), result) => {
                if self.task.as_deref() != Some(task.as_str()) {
                    return;
                }
                let Some(Dialog::Report(Report {
                    side_question: Some(dialog),
                    ..
                })) = &mut self.dialog
                else {
                    return;
                };
                if dialog.id != id {
                    return;
                }
                let failed = || {
                    tr!(
                        "Could not answer the side question.",
                        "Impossible de répondre à la question à part."
                    )
                };
                dialog.answer = Some(match result {
                    Ok(value) => value["answer"]
                        .as_str()
                        .filter(|answer| !answer.trim().is_empty())
                        .map(str::to_owned)
                        .ok_or_else(failed),
                    Err(error)
                        if ["timeout", "timed out", "did not answer", "n’a pas répondu"]
                            .iter()
                            .any(|text| error.contains(text)) =>
                    {
                        Err(tr!(
                            "The side question timed out.",
                            "Le délai de réponse à la question à part est dépassé."
                        ))
                    }
                    Err(_) => Err(failed()),
                });
            }
            (Call::Export(request, export), result) => {
                let path = export.path.display();
                match result {
                    Ok(entries) => match export.write(&entries) {
                        Ok(()) => self.toast(trf!("Exported to {path}", "Exporté vers {path}")),
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            self.flash(trf!(
                                "{path} already exists. Use --force to overwrite it.",
                                "{path} existe déjà. Utilise --force pour le remplacer."
                            ));
                        }
                        Err(error) => self.flash(trf!(
                            "Could not write {path}: {error}",
                            "Impossible d’écrire {path} : {error}"
                        )),
                    },
                    Err(error) => self.flash(error),
                }
                self.finish_arguments(ArgumentRequest::Export(request));
            }
            (Call::ReviewChoices(read, kind), result) if read == self.review_reads => {
                let Some(Dialog::Picker(picker)) = &mut self.dialog else {
                    return;
                };
                if picker.kind != kind {
                    return;
                }
                match result {
                    Ok(rows) => {
                        picker.choices = rows
                            .as_str()
                            .unwrap_or_default()
                            .lines()
                            .map(|line| {
                                if kind == PickerKind::ReviewBase {
                                    Choice::new(line, line, "")
                                } else {
                                    let mut fields = line.splitn(3, '\t');
                                    let id = fields.next().unwrap_or_default();
                                    let short = fields.next().unwrap_or(id);
                                    let subject = fields.next().unwrap_or_default();
                                    Choice::new(id, &format!("{short} {subject}"), "")
                                }
                            })
                            .collect();
                        picker.empty = Some(tr!(
                            "no Git references found",
                            "aucune référence Git trouvée"
                        ));
                    }
                    Err(error) => {
                        self.leave_picker();
                        self.flash(error);
                    }
                }
            }
            (Call::SessionPreview(task, generation), result)
                if generation == self.preview_generation =>
            {
                if let Some((id, preview)) = &mut self.session_preview {
                    if *id == task {
                        *preview = match result {
                            Ok(entries) => {
                                let exchanges = sessions::preview(&entries);
                                if let Some(outcome) = sessions::outcome(&exchanges) {
                                    self.session_outcomes.insert(task, outcome);
                                }
                                sessions::Preview::Loaded(exchanges)
                            }
                            Err(error) => sessions::Preview::Error(error),
                        };
                    }
                }
            }
            (Call::Activity(_), Ok(events)) => {
                let mut journal = events.as_array().cloned().unwrap_or_default();
                let last = journal
                    .iter()
                    .filter_map(|event| event["seq"].as_u64())
                    .max()
                    .unwrap_or(0);
                journal.extend(
                    self.activity_events
                        .drain(..)
                        .filter(|live| live["seq"].as_u64().is_some_and(|seq| seq > last)),
                );
                self.activity_events = journal;
                self.activity_read();
            }
            // The answer to an older request: the latest one stands.
            (
                call @ (Call::McpStatuses(_)
                | Call::McpProject(..)
                | Call::McpOrigins(_)
                | Call::McpJournal(_)
                | Call::McpSwitch(_)
                | Call::McpProbe(..)
                | Call::McpEnable { .. }
                | Call::McpAdd(_)
                | Call::McpRemove(..)
                | Call::McpLogin(_)
                | Call::McpLoginState(_)
                | Call::McpLoginCancel),
                result,
            ) => self.mcp_answer(call, result),
            (Call::Catalog(asked) | Call::CatalogJournal(asked), _)
                if asked != self.catalog_asked => {}
            (Call::Catalog(_), Ok(answer)) => {
                self.catalog = Catalog::Loaded(catalog::read(&answer));
                self.transcript.set_mentions(self.mention_names());
            }
            // An older harness: the journal of the task has the list.
            (Call::Catalog(_), Err(error)) if catalog::unknown_method(&error) => {
                self.catalog_from_journal = true;
                self.load_catalog();
            }
            (Call::Catalog(_), Err(_)) => self.catalog = Catalog::Loaded(Vec::new()),
            (Call::McpPrompts(task, asked), result) if asked == self.prompts_asked => {
                self.prompts_listing = None;
                let current_task = self.task.as_ref() == Some(&task);
                match result {
                    Ok(answer) if current_task => {
                        self.mcp_prompts = Some((task.clone(), prompts::read(&answer)));
                        self.refresh_prompt_choices();
                    }
                    Ok(_) => {}
                    // A harness before 0.2.28 has no prompts and is not asked again.
                    // Any other failure keeps the last list, unsaid.
                    Err(error) => {
                        self.prompts_read_at = None;
                        if catalog::unknown_method(&error) && error.contains("harness_mcp_prompts")
                        {
                            self.mcp_prompts_unsupported = true;
                        }
                    }
                }
                if let Some(TurnEditProgress::WaitingForPrompts { redo }) = self.turn_edit {
                    self.turn_edit = None;
                    if current_task {
                        self.request_turn_edit(task, redo);
                    }
                }
            }
            (Call::McpPrompt(task, _), _) if self.task.as_deref() != Some(task.as_str()) => {}
            (Call::McpPrompt(_, run), result) => {
                // Only the latest request answers, for its draft unedited since: the
                // revision also catches a draft replaced between two messages.
                let latest = self
                    .prompt_pending
                    .is_none_or(|(pending, _)| pending == run);
                let current = self.prompt_pending == Some((run, self.editor.revision));
                if latest {
                    self.prompt_pending = None;
                }
                match result {
                    _ if !latest => {}
                    Ok(_) if !current => self.flash(tr!(
                        "the input changed: the prompt was not sent",
                        "la saisie a changé : le prompt n’est pas parti"
                    )),
                    Ok(answer) => {
                        let text = answer["text"].as_str().unwrap_or_default();
                        if text.trim().is_empty() {
                            self.flash(tr!(
                                "the prompt gave no text",
                                "le prompt n’a donné aucun texte"
                            ));
                        } else {
                            self.dialog = None;
                            self.editor.set(text.to_owned());
                            self.submit_message();
                            return;
                        }
                    }
                    Err(error) => self.flash(error),
                }
                if latest {
                    self.finish_arguments(ArgumentRequest::Prompt(run));
                }
            }
            (Call::CatalogJournal(_), Ok(events)) => {
                self.catalog = Catalog::Loaded(catalog::from_journal(&events));
                self.transcript.set_mentions(self.mention_names());
            }
            (Call::CatalogJournal(_), Err(_)) => {
                if !matches!(self.catalog, Catalog::Loaded(_)) {
                    self.catalog = Catalog::Loaded(Vec::new());
                }
            }
            // The harness had no such open task: nothing to wait for before resuming it.
            (Call::Close, Err(_)) if self.engine_switch.is_some() => {
                if let Some(Some(params)) = self.engine_switch.take() {
                    self.call(Call::Resume, "harness_resume", params);
                }
            }
            (Call::Resume, Err(error)) => {
                self.closed = true;
                // Not reopened: no status of a stopped turn will come, the queue moves on.
                self.halting = false;
                self.transcript.push(Item::Error(error));
                self.restore_queue();
                self.restore_sent();
                // The turn it began ends on screen, failed, as a refused send's does.
                if std::mem::take(&mut self.busy) {
                    self.close_turn(Outcome::Failed);
                }
            }
            // The launch folder's start, refused: the folder of its own took its place.
            (Call::Start, _) if self.own_folder.is_some() => {}
            (Call::Start, Err(error)) if self.refused_here(&error) => self.start_alone(error),
            (Call::Start, Err(error)) => {
                self.transcript.push(Item::Error(error));
                self.start_failed();
                self.restore_sent();
                self.refused_start();
            }
            (Call::StartOwn(task), Err(error)) if self.task.as_ref() == Some(&task) => {
                self.transcript.push(Item::Error(error));
                self.start_failed();
                self.restore_sent();
                self.refused_start();
            }
            (Call::Steer(task), result) => {
                if let Some(Steering {
                    message,
                    force_first,
                }) = self.steering.take()
                {
                    match result
                        .as_ref()
                        .ok()
                        .and_then(|value| value["status"].as_str())
                    {
                        Some("steered") => self.history.push(&message.text, &self.settings.folder),
                        Some("busy" | "unsupported" | "unavailable" | "rejected") => {
                            let at = usize::from(force_first && !self.queued.is_empty());
                            self.queued.insert(at, message);
                            self.flash(tr!(
                                "The turn could not take the message. Message queued.",
                                "Le tour n’a pas pu recevoir le message. Message mis en file."
                            ));
                        }
                        _ => {
                            let notice = tr!(
                                "Delivery uncertain. The message was not queued.",
                                "Envoi incertain. Le message n’a pas été mis en file."
                            );
                            self.flash(match result {
                                Ok(_) => notice.to_owned(),
                                Err(reason) => format!("{notice} {reason}"),
                            });
                        }
                    }
                    if self.task.as_ref() == Some(&task) {
                        self.drain();
                    } else {
                        self.restore_queue();
                    }
                }
            }
            (Call::UserShell(task), result) => {
                if let Some(revision) = self
                    .shell_pending
                    .take()
                    .filter(|_| self.task.as_ref() == Some(&task))
                {
                    match result {
                        Ok(answer) => {
                            if self.shell_mode && revision == self.editor.revision {
                                self.leave_shell();
                            }
                            if let Some(code) =
                                answer["exitCode"].as_i64().filter(|code| *code != 0)
                            {
                                self.flash(trf!(
                                    "Shell exited with code {code}.",
                                    "Le shell a quitté avec le code {code}."
                                ));
                            } else if let Some(error) = answer["error"].as_str() {
                                self.flash(error.to_owned());
                            }
                        }
                        Err(error) => {
                            self.shell_snap = false;
                            self.flash(error);
                        }
                    }
                    self.drain();
                }
            }
            (Call::SwitchEngine(task, params), result) if self.task.as_ref() == Some(&task) => {
                let Some(previous) = self.previous_engine.take() else {
                    return;
                };
                match result {
                    Ok(_) => {
                        if let Some(past) = &mut self.past {
                            (past.account, past.instance) = (None, None);
                        }
                    }
                    Err(error) if error == "this session has workers: close it, then resume it on the other engine" => {
                        self.engine_switch = Some(Some(*params));
                        self.call(Call::Close, "harness_close", json!({ "taskId": task }));
                    }
                    Err(error) => {
                        if previous.id == OPENAI_COMPATIBLE {
                            self.custom_instance = previous.instance.clone().flatten();
                        }
                        self.settings.engine = Some(previous.id.clone());
                        self.task_instance = previous.instance;
                        self.settings.model = previous.model;
                        self.settings.effort = previous.effort;
                        self.speed_fast = previous.fast;
                        self.remember_engine(&previous.id);
                        self.sync_models();
                        self.load_catalog();
                        self.refused_send(error);
                    }
                }
            }
            (Call::Send, Err(error)) => self.refused_send(error),
            (Call::Apply, Err(error)) => self.transcript.push(Item::Error(error)),
            (Call::Stop, Err(error)) if catalog::unknown_method(&error) => {
                if let Some(task) = &self.task {
                    self.call(Call::Stop, "harness_interrupt", json!({ "taskId": task }));
                }
            }
            // No engine list: where a message goes then says why.
            (Call::Engines, Err(error)) => {
                self.engines_error = Some(error.clone());
                self.flash(error);
                self.login_checked();
            }
            (Call::Stop | Call::Answer, Err(error)) => self.flash(error),
            _ => {}
        }
    }

    fn refused_send(&mut self, error: String) {
        self.transcript.push(Item::Error(error));
        self.restore_queue();
        self.restore_sent();
        if std::mem::take(&mut self.busy) {
            self.close_turn(Outcome::Failed);
        }
    }

    /// The model list of where the next message goes answered, and nothing asks it again.
    fn models_settled(&self) -> bool {
        let Some(engine) = self.settings.engine.clone() else {
            return false;
        };
        self.models_answered
            && !self.models_stale
            && self.models_key == Some((engine, self.instance()))
    }

    /// Asks the model list of the engine in use, through the instance it runs on.
    fn load_models(&mut self) {
        self.models.clear();
        self.models_error = None;
        // Whatever an earlier request answers now is for another engine or instance.
        self.models_asked += 1;
        (self.models_key, self.models_stale, self.models_answered) = (None, false, false);
        self.refresh_model_picker();
        if let Some(engine) = self.settings.engine.clone() {
            let instance = self.instance();
            let mut params = json!({ "engine": engine });
            if let Some(instance) = &instance {
                params["instance"] = json!(instance);
            }
            self.models_key = Some((engine, instance));
            self.call(Call::Models(self.models_asked), "harness_models", params);
        }
    }

    /// Asks the model list again when where the next message goes changed: another
    /// engine, another instance. Not before the harness announced the engine (a past
    /// session's may still be an instance), nor while its destination is read.
    fn sync_models(&mut self) {
        let Some(engine) = self.settings.engine.clone() else {
            return;
        };
        let unknown = !self.engines.iter().any(|one| one["id"] == engine.as_str());
        if unknown || (self.task.is_none() && self.destination(&engine) == Destination::Reading) {
            // Another engine than the list shown: it goes now, and so does the request
            // still out for it, rather than stay offered to a message of this one.
            if self
                .models_key
                .as_ref()
                .is_some_and(|(shown, _)| *shown != engine)
            {
                self.models.clear();
                self.models_error = None;
                self.models_asked += 1;
                (self.models_key, self.models_answered) = (None, false);
            }
            return;
        }
        let key = (engine, self.instance());
        if self.models_stale || self.models_key.as_ref() != Some(&key) {
            self.load_models();
        }
    }

    /// Whether the links on screen answer the mouse: those of the conversation, or the
    /// page of a sign-in in its box. Under any other dialog none does.
    fn links_live(&self) -> bool {
        matches!(self.dialog, None | Some(Dialog::SignIn(_)))
    }

    /// The mouse, as in OpenCode: the wheel scrolls the conversation (or moves in a list); a
    /// click in the input selects the placeholder under it or puts the cursor there; a drag
    /// selects text, in the input or the conversation, and its release copies it.
    fn mouse(&mut self, mouse: MouseEvent) {
        let (column, row) = (mouse.column, mouse.row);
        let link = |app: &Self| {
            let drawn = app.drawn.borrow();
            let over = |link: &&LinkArea| link.row == row && (link.from..link.to).contains(&column);
            drawn.links.iter().find(over).cloned()
        };
        match mouse.kind {
            // Over a link: it is underlined and the footer says where it leads.
            MouseEventKind::Moved => {
                self.hover = link(self).filter(|_| self.links_live());
            }
            // A click on a link with ctrl held opens its page, as a terminal does.
            MouseEventKind::Down(MouseButton::Left)
                if self.links_live()
                    && mouse.modifiers.contains(KeyModifiers::CONTROL)
                    && link(self).is_some() =>
            {
                self.drag = None;
                if let Some(link) = link(self) {
                    self.open_link(&link.url);
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.clear_screen_selection();
                self.hover = None;
                let up = mouse.kind == MouseEventKind::ScrollUp;
                match &mut self.dialog {
                    Some(Dialog::Picker(picker)) => picker.step_within(!up),
                    Some(Dialog::Mcp) => {
                        self.mcps.step(self.task.is_some(), if up { -1 } else { 1 })
                    }
                    Some(Dialog::Report(report)) if up => {
                        report.scroll = report.scroll.saturating_sub(WHEEL_ROWS)
                    }
                    Some(Dialog::Report(report)) => report.scroll += WHEEL_ROWS,
                    Some(Dialog::Reader(reader)) => reader.wheel(up, WHEEL_ROWS),
                    Some(Dialog::Agent { offset, .. }) => {
                        let (first, last, _) = self.drawn.borrow().agent_scroll;
                        let next = if up {
                            first.saturating_sub(WHEEL_ROWS)
                        } else {
                            first + WHEEL_ROWS
                        };
                        *offset = (next < last).then_some(next);
                    }
                    Some(_) => {}
                    None => self.scroll_conversation(up, WHEEL_ROWS),
                }
                if !up {
                    self.read_older_if_needed();
                }
            }
            MouseEventKind::Down(MouseButton::Left)
                if self.dialog.is_some()
                    && self
                        .drawn
                        .borrow()
                        .close
                        .is_some_and(|area| area.contains(column, row)) =>
            {
                self.drag = None;
                // The reader closes at once, whether a search is typed in it or not.
                if matches!(self.dialog, Some(Dialog::Reader(_))) {
                    self.dialog = None;
                } else if let Some(cancel) = self.keys.event(KeyAction::Cancel) {
                    self.key(cancel);
                }
            }
            MouseEventKind::Down(MouseButton::Left)
                if self.dialog.is_some()
                    && self
                        .drawn
                        .borrow()
                        .dialog
                        .is_some_and(|area| !area.contains(column, row)) =>
            {
                self.drag = None;
                self.hover = None;
                if let Some(cancel) = self.keys.event(KeyAction::Cancel) {
                    self.key(cancel);
                }
            }
            // A click on a row of the MCP panel selects it, as the arrows do.
            MouseEventKind::Down(MouseButton::Left) if self.mcp_open() => {
                self.drag = None;
                let row = self
                    .drawn
                    .borrow()
                    .mcp_rows
                    .iter()
                    .find(|(area, _)| area.contains(column, row))
                    .map(|(_, sel)| sel.clone());
                if let Some(sel) = row {
                    self.mcps.panel.selected = Some(sel);
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.dialog.is_none() => {
                self.clear_screen_selection();
                self.drag = None;
                // A click gives the keyboard back to the composer, as Grok's does.
                self.leave_focus();
                let back = self
                    .drawn
                    .borrow()
                    .back_to_bottom
                    .is_some_and(|area| area.contains(column, row));
                if back {
                    return self.follow_conversation();
                }
                let path = self
                    .drawn
                    .borrow()
                    .changed_files
                    .iter()
                    .find(|(area, _)| area.contains(column, row))
                    .map(|(_, path)| path.clone());
                if path.is_some() {
                    return self.open_diff(path);
                }
                let worktree = self
                    .drawn
                    .borrow()
                    .worktree_path
                    .as_ref()
                    .filter(|(area, _)| area.contains(column, row))
                    .map(|(_, path)| path.clone());
                if let Some(path) = worktree {
                    return self.copied(path);
                }
                let (input, conversation, tool) = {
                    let drawn = self.drawn.borrow();
                    let tool = drawn
                        .toolbar
                        .iter()
                        .find(|(area, _)| area.contains(column, row))
                        .map(|(_, command)| *command);
                    (drawn.input, drawn.conversation, tool)
                };
                // A label of the composer's border opens its list, as its command does;
                // the sidebar's toggle works whatever waits.
                if let Some(command) =
                    tool.filter(|command| self.cards.is_empty() || *command == "sidebar")
                {
                    return self.command(command);
                }
                if let Some(at) = input.and_then(|area| self.input_index(&area, column, row)) {
                    if !self.cards.is_empty() {
                        return;
                    }
                    if self.editor.expand_paste_at(at) {
                        return;
                    }
                    let found = self.editor.image_ranges().find(|range| range.contains(&at));
                    match found {
                        Some(range) => self.editor.select(range),
                        None => self.editor.place(at),
                    }
                    let anchor = self
                        .editor
                        .selection()
                        .map_or(self.editor.cursor(), |range| range.start);
                    self.drag = Some(Drag::Input {
                        anchor,
                        moved: false,
                    });
                } else if let Some(area) = conversation.filter(|area| area.contains(column, row)) {
                    self.drag = Some(Drag::Screen {
                        area,
                        from: (column, row),
                    });
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => match self.drag {
                Some(Drag::Input { anchor, .. }) => {
                    let Some(area) = self.drawn.borrow().input else {
                        return;
                    };
                    let bounds = Area {
                        x: area.x,
                        y: area.y,
                        width: area.width,
                        height: area.height,
                    };
                    let (x, y) = bounds.clamp(column, row);
                    if let Some(head) = self.input_index(&area, x, y) {
                        self.editor.select_between(anchor, head);
                        self.drag = Some(Drag::Input {
                            anchor,
                            moved: true,
                        });
                    }
                }
                Some(Drag::Screen { area, from }) => {
                    if self.screen_selection.is_none() {
                        let drawn = self.drawn.borrow();
                        if let Some((rows, height)) = &drawn.viewport {
                            self.reading.anchor = rows.anchor(self.first_row(rows, *height));
                            self.reading.sent = false;
                        }
                    }
                    self.screen_selection = Some(ScreenSelection {
                        area,
                        from,
                        to: area.clamp(column, row),
                    });
                }
                None => {}
            },
            MouseEventKind::Up(MouseButton::Left) => match self.drag.take() {
                Some(Drag::Input { moved: true, .. }) => {
                    if let Some(range) = self.editor.selection() {
                        let text = self.editor.text()[range].to_owned();
                        if !text.trim().is_empty() {
                            self.copied(text);
                        }
                    }
                }
                Some(Drag::Screen { .. }) if self.screen_selection.is_some() => {
                    self.copy_screen = true;
                }
                // A click without a drag on a block's button copies what it holds; on the
                // row of a reasoning or a step, it opens or closes it.
                Some(Drag::Screen { area, from }) if from == (column, row) => {
                    let copy = self
                        .drawn
                        .borrow()
                        .buttons
                        .iter()
                        .find(|(button, _)| button.contains(column, row))
                        .map(|(_, copy)| copy.clone());
                    if let Some(copy) = copy.filter(|_| area.contains(column, row)) {
                        return self.copied(copy);
                    }
                    let found = self
                        .drawn
                        .borrow()
                        .opens
                        .iter()
                        .find(|(at, _)| *at == row)
                        .map(|(_, item)| *item);
                    if let Some(action) = found.filter(|_| area.contains(column, row)) {
                        self.transcript.act(action);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// Opens the page of `url` in the browser, and says so, or why it could not.
    fn open_link(&mut self, url: &str) {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return;
        }
        // A test opens nothing on the machine that runs it.
        let opened = match cfg!(test) {
            true => Ok(()),
            false => open_page(url),
        };
        match opened {
            Ok(()) => {
                self.opened = Some(url.to_owned());
                self.flash(trf!("opened {url}", "ouvert : {url}"));
            }
            Err(error) => self.flash(trf!(
                "the browser did not open: {error}",
                "le navigateur ne s’est pas ouvert : {error}"
            )),
        }
    }

    /// The byte index of the input's text under `(column, row)`, if the input is there.
    fn input_index(&self, area: &InputArea, column: u16, row: u16) -> Option<usize> {
        let inside = (area.x..area.x + area.width).contains(&column)
            && (area.y..area.y + area.height).contains(&row);
        inside.then(|| {
            let row = area.first + usize::from(row - area.y);
            self.editor
                .index_at(area.columns, row, usize::from(column - area.x))
        })
    }

    /// `text` goes to the clipboard after the next frame, and a toast says so.
    pub fn copied(&mut self, text: String) {
        *self.copy.borrow_mut() = Some(text);
        self.toast(tr!("copied", "copié"));
    }

    fn copy_answer(&mut self, choose: bool) {
        let Some(answer) = self.transcript.last_answer(self.busy || self.halting) else {
            return self.flash(tr!("no answer to copy", "aucune réponse à copier"));
        };
        let blocks = markdown::fenced_blocks(answer);
        if blocks.is_empty() && !choose {
            return self.copied(answer.to_owned());
        }
        let mut choices = vec![Choice::new(
            answer,
            tr!("whole answer", "réponse entière"),
            "",
        )];
        for (language, code) in blocks {
            let label = if language.is_empty() {
                tr!("code", "code")
            } else {
                language
            };
            let first = code.lines().next().unwrap_or_default().trim();
            choices.push(Choice::new(&code, label, first));
        }
        self.dialog = Some(Dialog::Picker(Picker::new(
            PickerKind::Copy,
            tr!("Copy to clipboard", "Copier dans le presse-papiers"),
            choices,
        )));
    }

    pub(super) fn clear_screen_selection(&mut self) {
        self.screen_selection = None;
        self.selection_frame = None;
        self.copy_screen = false;
        self.follow_after_copy = false;
    }

    pub(super) fn follow_conversation(&mut self) {
        self.reading = ReadingPosition {
            revision: self.transcript.revision,
            ..ReadingPosition::default()
        };
    }

    fn scroll_conversation(&mut self, up: bool, count: usize) {
        let drawn = self.drawn.borrow();
        let Some((rows, height)) = &drawn.viewport else {
            return;
        };
        let last = rows.total.saturating_sub(*height);
        let first = self.first_row(rows, *height);
        let next = if up {
            first.saturating_sub(count)
        } else {
            (first + count).min(last)
        };
        if next == last {
            drop(drawn);
            self.follow_conversation();
        } else {
            self.reading.anchor = rows.anchor(next);
            // Up from a snapped prompt with blank rows under it keeps them until the
            // conversation fills the screen.
            self.reading.snapped = next > last;
            self.reading.sent = false;
        }
    }

    /// The first row of the conversation on screen, as the last frame drew it: the
    /// anchor's row, or the end when it follows; a snapped prompt may stand past the end.
    fn first_row(&self, rows: &Rows, height: usize) -> usize {
        let last = rows.total.saturating_sub(height);
        match self.reading.anchor.and_then(|anchor| rows.row(anchor)) {
            Some(row) if self.reading.snapped => row.min(rows.total.saturating_sub(1)),
            Some(row) => row.min(last),
            None => last,
        }
    }

    /// Tab on an empty composer, as Grok's: the focus goes to the conversation, on the last
    /// item whose top is on screen, framed; the composer dims.
    fn enter_focus(&mut self) {
        let target = {
            let drawn = self.drawn.borrow();
            let fallback;
            let (rows, height) = match &drawn.viewport {
                Some((rows, height)) => (rows, *height),
                None => {
                    fallback = self
                        .transcript
                        .rows(usize::from(drawn.columns.max(40)), self.expanded);
                    (&fallback, usize::MAX)
                }
            };
            let units = self.transcript.units(rows);
            let first = self.first_row(rows, height.min(rows.total));
            let end = first.saturating_add(height);
            units
                .iter()
                .rev()
                .find(|unit| (first..end).contains(&unit.rows.start))
                .or(units.last())
                .map(|unit| unit.target)
        };
        // Nothing to read yet (the opening screen): Tab does nothing, as before.
        let Some(target) = target else {
            return;
        };
        self.focused = Some(target);
        self.focus_seek = true;
        self.composer_idle = true;
    }

    /// The focus goes back to the composer.
    pub fn leave_focus(&mut self) {
        self.focused = None;
        self.focus_seek = false;
        self.composer_idle = false;
    }

    /// The keys while the conversation has the focus: the arrows (or `j` `k`) go from one
    /// item to the next, Enter opens the item, the quote key puts it in the draft, Space or
    /// Esc give the focus back to the composer. Text typed goes to the composer.
    fn focus_key(&mut self, action: Option<KeyAction>, key: KeyEvent, ctrl: bool) {
        use KeyAction::*;
        match action {
            Some(FocusPrompt | Cancel | FocusConversation) => self.leave_focus(),
            Some(Up | FocusPrevious) => self.move_focus(false),
            Some(Down | FocusNext) => self.move_focus(true),
            Some(Submit) => self.open_focused(),
            Some(FocusQuote) => self.quote_focused(),
            Some(Details) => self.expanded = !self.expanded,
            Some(MoreOutput) => {
                if let Some(at) = self.drawn.borrow().more_output {
                    self.transcript.act(super::transcript::Action::Output(at));
                }
            }
            Some(ScrollUp) => self.scroll_conversation(true, 1),
            Some(ScrollDown) => self.scroll_conversation(false, 1),
            Some(PageUp) => self.scroll_conversation(true, 10),
            Some(PageDown) => self.scroll_conversation(false, 10),
            Some(Follow) => {
                self.follow_conversation();
                self.focused = None;
                self.enter_focus();
            }
            Some(CycleMode) => self.cycle_mode(),
            Some(CycleEffort) => self.cycle_effort(),
            Some(Find) => {
                self.leave_focus();
                self.open_find();
            }
            Some(Commands) => {
                self.leave_focus();
                self.open_commands(String::new());
            }
            Some(Command(id)) => {
                self.leave_focus();
                self.command(id);
            }
            None if !ctrl => {
                if let KeyCode::Char(ch) = key.code {
                    self.leave_focus();
                    self.type_character(ch);
                }
            }
            _ => {}
        }
    }

    /// The units of the conversation as the last frame laid it out.
    fn focus_units(&self) -> Vec<transcript::Unit> {
        let drawn = self.drawn.borrow();
        match &drawn.viewport {
            Some((rows, _)) => self.transcript.units(rows),
            None => self.transcript.units(
                &self
                    .transcript
                    .rows(usize::from(drawn.columns.max(40)), self.expanded),
            ),
        }
    }

    /// The next item of the conversation, or the one before: the focus stops at either end.
    fn move_focus(&mut self, down: bool) {
        let units = self.focus_units();
        let Some(focused) = self.focused else {
            return;
        };
        let at = units
            .iter()
            .position(|unit| unit.target == focused)
            .or_else(|| {
                units
                    .iter()
                    .rposition(|unit| unit.target.item() <= focused.item())
            })
            .unwrap_or(0);
        let next = match down {
            true => (at + 1).min(units.len().saturating_sub(1)),
            false => at.saturating_sub(1),
        };
        if let Some(unit) = units.get(next) {
            self.focused = Some(unit.target);
        }
        self.focus_seek = true;
    }

    /// Enter on the focused item: a message, an answer or a plan opens in the reader; a
    /// step, a reasoning or a group opens or closes, as `ctrl+o` does for all of them.
    fn open_focused(&mut self) {
        let Some(target) = self.focused else {
            return;
        };
        let opened = match (target, self.transcript.items.get(target.item())) {
            (Target::Item(_), Some(Item::User(text))) => Some((reader::Kind::User, text)),
            (Target::Item(_), Some(Item::Assistant { text, .. })) => {
                Some((reader::Kind::Answer, text))
            }
            (Target::Item(_), Some(Item::Plan(text))) => Some((reader::Kind::Plan, text)),
            _ => None,
        };
        match opened {
            Some((kind, text)) => {
                self.dialog = Some(Dialog::Reader(Reader::new(kind, text.clone())));
            }
            None => {
                self.transcript.toggle_target(target);
                self.focus_seek = true;
            }
        }
    }

    /// The focused item goes into the draft as a quote; the focus stays on it.
    fn quote_focused(&mut self) {
        let Some(target) = self.focused else {
            return;
        };
        let text = {
            let drawn = self.drawn.borrow();
            match &drawn.viewport {
                Some((rows, _)) => self.transcript.quoted(target, rows),
                None => {
                    let rows = self
                        .transcript
                        .rows(usize::from(drawn.columns.max(40)), self.expanded);
                    self.transcript.quoted(target, &rows)
                }
            }
        };
        match text {
            Some(text) => {
                self.insert_quote(&text);
                self.toast(tr!("quoted in the draft", "cité dans la saisie"));
            }
            None => self.flash(tr!("nothing to quote here", "rien à citer ici")),
        }
    }

    /// `text` as a `> ` quote at the end of the draft, on a line of its own, the cursor
    /// under it. Undo takes it back out.
    fn insert_quote(&mut self, text: &str) {
        self.remember_edit(self.snapshot());
        self.history_at = None;
        self.draft = None;
        self.editor.forget_selection();
        self.editor.place(self.editor.text().len());
        if !self.editor.is_empty() && !self.editor.text().ends_with('\n') {
            self.editor.insert('\n');
        }
        self.editor.insert_str(&reader::quote(text));
    }

    fn open_find(&mut self) {
        self.find = Some(Find {
            editor: Editor::default(),
            selected: 0,
            total: 0,
            movement: 0,
            seek: false,
            size: (0, 0),
            before: self.reading,
        });
    }

    fn close_find(&mut self) {
        if matches!(self.dialog, Some(Dialog::Find)) {
            self.dialog = None;
        }
        if let Some(find) = self.find.take() {
            self.reading = find.before;
        }
    }

    pub fn finding(&self) -> bool {
        self.find.is_some() && self.cards.is_empty() && self.questions.is_empty()
    }

    fn find_key(&mut self, key: KeyEvent, ctrl: bool) {
        if matches!(key.code, KeyCode::Esc | KeyCode::F(3)) {
            return self.close_find();
        }
        let Some(find) = self.find.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Enter => {
                find.movement += if key.modifiers.contains(KeyModifiers::SHIFT) {
                    -1
                } else {
                    1
                };
                find.seek = true;
                return;
            }
            KeyCode::Left if ctrl => return find.editor.word_left(),
            KeyCode::Right if ctrl => return find.editor.word_right(),
            KeyCode::Left => return find.editor.left(),
            KeyCode::Right => return find.editor.right(),
            KeyCode::Home => return find.editor.home(),
            KeyCode::End => return find.editor.end(),
            KeyCode::Backspace if ctrl => find.editor.delete_word(),
            KeyCode::Backspace => find.editor.backspace(),
            KeyCode::Delete => find.editor.delete(),
            KeyCode::Char('u') if ctrl => {
                find.editor.take();
            }
            KeyCode::Char(ch) if !ctrl => find.editor.insert(ch),
            _ => return,
        }
        find.selected = 0;
        find.movement = 0;
        find.seek = true;
    }

    fn key(&mut self, key: KeyEvent) {
        use KeyAction::*;
        if self.screen_selection.is_some() && self.dialog.is_none() {
            match (key.code, key.modifiers) {
                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    self.copy_screen = true;
                    return;
                }
                (KeyCode::Enter, KeyModifiers::NONE) => {
                    self.copy_screen = true;
                    self.follow_after_copy = true;
                    return;
                }
                (KeyCode::Esc, KeyModifiers::NONE) => {
                    self.clear_screen_selection();
                    return;
                }
                _ => {}
            }
        }
        self.clear_screen_selection();
        // AltGr is Ctrl+Alt on Windows: `\`, `@`, `#`, `{` are text, not shortcuts.
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL) && !paste::altgr(&key);
        let scope = match &self.dialog {
            Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Session => {
                keymap::Scope::Session
            }
            Some(Dialog::Picker(picker))
                if matches!(
                    picker.kind,
                    PickerKind::Model | PickerKind::OpenRouterModels
                ) =>
            {
                keymap::Scope::Model
            }
            Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Agents => {
                keymap::Scope::Agent
            }
            Some(Dialog::Diff(_)) => keymap::Scope::Diff,
            Some(Dialog::Report(_)) => keymap::Scope::Report,
            Some(Dialog::Reader(_)) => keymap::Scope::Reader,
            None if !self.cards.is_empty() => keymap::Scope::Card,
            None if self.cards.is_empty() && !self.questions.is_empty() => keymap::Scope::Question,
            None if self.focused.is_some() && self.find.is_none() => keymap::Scope::Conversation,
            // An empty composer: `!` enters the shell, the focus can go to the conversation.
            None if self.find.is_none()
                && self.history_search.is_none()
                && !self.shell_mode
                && self.editor.is_empty() =>
            {
                keymap::Scope::Composer
            }

            None if self.cards.is_empty()
                && self.find.is_none()
                && self.history_search.is_none()
                && self.picked_file == Some((self.editor.revision, self.editor.cursor())) =>
            {
                keymap::Scope::FileMention
            }
            _ => keymap::Scope::Shared,
        };
        let action = self.keys.action_in(scope, key);
        // Any other key forgets the first Ctrl+C, and the footer stops saying a second quits.
        if action != Some(Interrupt) && self.quit_armed.take().is_some() {
            self.flash = None;
        }
        if action.is_none() && self.keys.removed_in(scope, key) {
            return;
        }
        let dialog_key = self.keys.dialog(action, key);
        if self.sidebar_overlay {
            if matches!(action, Some(Cancel | Sidebar)) {
                self.sidebar_overlay = false;
            }
            return;
        }
        if self.dialog.is_none() && action == Some(Sidebar) {
            return self.toggle_sidebar();
        }
        if self.history_search.is_some() && self.cards.is_empty() && self.questions.is_empty() {
            let ctrl =
                dialog_key.modifiers.contains(KeyModifiers::CONTROL) && !paste::altgr(&dialog_key);
            return self.history_key(dialog_key, ctrl);
        }
        if action == Some(Interrupt) {
            if self.finding() {
                return self.close_find();
            }
            return self.interrupt_or_quit();
        }
        if self.typing()
            && self.cards.is_empty()
            && self.questions.is_empty()
            && matches!(action, Some(Undo | Redo))
        {
            self.dialog = None;
            return self.undo_edit(action == Some(Redo));
        }
        if self.dialog.is_some() {
            return self.dialog_key(dialog_key, key, action);
        }
        if self.focused.is_some() {
            // A card or a question takes the keys back: it waits for an answer.
            if self.cards.is_empty() && self.questions.is_empty() && self.find.is_none() {
                // The key that gave the focus to the conversation gives it back.
                let action = match self.keys.action_in(keymap::Scope::Composer, key) {
                    Some(FocusConversation) => Some(FocusConversation),
                    _ => action,
                };
                return self.focus_key(action, key, ctrl);
            }
            self.leave_focus();
        }
        if action == Some(Follow) {
            return self.follow_conversation();
        }
        if action == Some(MoreOutput) {
            if let Some(at) = self.drawn.borrow().more_output {
                self.transcript.act(super::transcript::Action::Output(at));
            }
            return;
        }
        if !self.cards.is_empty() {
            // Commands can unfold the tool, but only the confirm binding or a card's
            // plain answer mnemonic can authorize it.
            if action == Some(Details) {
                self.expanded = !self.expanded;
            } else if action == Some(CardDetails) && self.supports("cardPayloadProtocol") {
                if let Some(card) = self.cards.front().and_then(|card| card["id"].as_str()) {
                    self.dialog = Some(Dialog::Report(Report {
                        card: Some(card.to_owned()),
                        ..Default::default()
                    }));
                }
            } else if action == Some(CardDenyNote) && self.supports("denialNoteProtocol") {
                if let Some(card) = self.cards.front().and_then(|card| card["id"].as_str()) {
                    self.dialog = Some(Dialog::DenialNote {
                        card: card.to_owned(),
                        input: super::editor::Editor::default(),
                        error: None,
                    });
                }
            } else if action == Some(CardAllowProject) {
                self.allow_project();
            } else if !dialog_key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && (dialog_key.code != KeyCode::Enter || action == Some(Submit))
            {
                self.card_key(dialog_key);
            }
            return;
        }
        if !self.questions.is_empty() {
            if action == Some(Details) {
                self.expanded = !self.expanded;
            } else {
                self.question_key(action, key);
            }
            return;
        }
        if self.find.is_some() {
            let ctrl =
                dialog_key.modifiers.contains(KeyModifiers::CONTROL) && !paste::altgr(&dialog_key);
            return self.find_key(dialog_key, ctrl);
        }
        if action == Some(Find) {
            return self.open_find();
        }
        if action == Some(Clipboard) {
            return self.read_clipboard();
        }
        if action == Some(Editor) {
            return self.open_editor();
        }
        if action == Some(CycleEffort) {
            return self.cycle_effort();
        }
        if action == Some(History) && !self.shell_mode {
            self.plan_offer = None;
            self.clipboard_read = None;
            self.history_search = Some(HistorySearch {
                original: self.snapshot(),
                ..HistorySearch::default()
            });
            return self.preview_match(None);
        }
        if let Some(selected) = self.plan_offer {
            let rows = self.plan_choices();
            match action {
                Some(Up | CycleMode) => {
                    return self.plan_offer = Some((selected + rows.len() - 1) % rows.len())
                }
                Some(Down | Complete | FocusConversation) => {
                    return self.plan_offer = Some((selected + 1) % rows.len())
                }
                Some(Submit) => {
                    self.plan_offer = None;
                    return self.take_plan(rows[selected].0);
                }
                Some(Cancel) => return self.plan_offer = None,
                // Text typed refines the plan: the choice closes and the key goes to the
                // input, still in plan mode. Any other key keeps the choice and does its work.
                None if matches!(key.code, KeyCode::Char(_)) && !ctrl => self.plan_offer = None,
                _ => {}
            }
        }
        if self.settings.chrome.vim == Some(true) && !self.shell_mode {
            if action == Some(Cancel) {
                if !self.vim_normal {
                    self.vim_normal = true;
                    self.editor.forget_selection();
                    self.editor.vim_normal_cursor();
                    return;
                }
                if self.vim_operator.take().is_some() {
                    return;
                }
            }
            if self.vim_normal
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                if let KeyCode::Char(ch) = key.code {
                    self.vim_key(ch);
                    return;
                }
            }
            self.vim_operator = None;
        }
        // Text or a placeholder selected with the mouse: Backspace and Delete remove it,
        // typed text takes its place, any other key forgets the selection.
        if self.editor.selection().is_some() {
            match (action, key.code) {
                (Some(Backspace | Delete), _) | (Some(DeleteWord), KeyCode::Backspace) => {
                    self.editor.delete_selection();
                    return;
                }
                (None, KeyCode::Char(_)) if !ctrl => {
                    self.editor.delete_selection();
                }
                _ => self.editor.forget_selection(),
            }
        }
        match action {
            Some(FocusConversation) => self.enter_focus(),
            // An older harness runs no shell: the character is text.
            Some(ShellMode) if !self.supports("userShellProtocol") => {
                if let KeyCode::Char(ch) = key.code {
                    self.type_character(ch);
                }
            }
            Some(ShellMode) => {
                self.plan_offer = None;
                self.history_at = None;
                self.draft = None;
                self.clipboard_read = None;
                self.shell_mode = true;
            }
            Some(Cancel) if self.shell_mode => self.leave_shell(),
            Some(Backspace) if self.shell_mode && self.editor.is_empty() => self.leave_shell(),
            Some(Cancel) if self.busy => self.stop(),
            Some(Cancel) if self.range_send.is_some() => self.cancel_range_send(),
            Some(FileRange) => {
                self.editor.backspace();
                self.editor.insert('#');
            }
            Some(ReopenMention) if !self.shell_mode => self.reopen_mention(),
            Some(CycleMode) => self.cycle_mode(),
            Some(Commands) => self.open_commands(String::new()),
            Some(Details) => self.expanded = !self.expanded,
            Some(Command(id)) => self.command(id),
            Some(QuitEmpty) if self.editor.is_empty() => self.quit = true,
            Some(Newline) => self.editor.insert('\n'),
            Some(Kill) => {
                if let Some(editor) = self.editor.kill_to_end() {
                    self.killed = Some(editor);
                }
            }
            Some(Yank) if !self.shell_mode => {
                if let Some(editor) = self.killed.clone() {
                    self.editor.insert_fragment(editor);
                }
            }
            Some(ClearDraft) => {
                self.editor.take();
            }
            Some(DeleteWord) => self.editor.delete_word(),
            Some(Force) if !self.shell_mode => self.force(),
            Some(Submit) => self.submit(),
            Some(Backspace) => self.editor.backspace(),
            Some(Delete) => self.editor.delete(),
            Some(WordLeft) => self.editor.word_left(),
            Some(WordRight) => self.editor.word_right(),
            Some(Left) => self.editor.left(),
            Some(Right) => self.editor.right(),
            Some(Home) => self.editor.home(),
            Some(End) => self.editor.end(),
            Some(ScrollUp) => self.scroll_conversation(true, 1),
            Some(ScrollDown) => self.scroll_conversation(false, 1),
            // The last message in line comes back to be edited.
            Some(Up) if !self.shell_mode && self.editor.is_empty() && !self.queued.is_empty() => {
                if let Some(message) = self.queued.pop_back() {
                    self.insert_outgoing(message);
                }
            }
            Some(Up) => self.move_in_draft(false),
            Some(Down) => self.move_in_draft(true),
            Some(PageUp) => self.scroll_conversation(true, 10),
            Some(PageDown) => self.scroll_conversation(false, 10),
            None if !ctrl => {
                if let KeyCode::Char(ch) = key.code {
                    self.type_character(ch);
                }
            }
            _ => {}
        }
    }

    fn vim_key(&mut self, ch: char) {
        self.editor.forget_selection();
        match (self.vim_operator.take(), ch) {
            (Some('d'), 'd') => self.editor.vim_delete_line(),
            (Some(operator @ ('d' | 'c')), 'w') => {
                self.editor.vim_delete_word(operator == 'c');
                self.vim_normal = operator != 'c';
            }
            (None, 'd' | 'c') => self.vim_operator = Some(ch),
            (None, 'h' | 'l') => self.editor.vim_horizontal(ch == 'l'),
            (None, 'j' | 'k') => {
                let width = self
                    .drawn
                    .borrow()
                    .input
                    .as_ref()
                    .map_or(80, |input| input.width);
                self.editor.vertical(usize::from(width), ch == 'j');
                self.editor.vim_normal_cursor();
            }
            (None, 'w') => {
                self.editor.vim_next_word();
                self.editor.vim_normal_cursor();
            }
            (None, 'b') => self.editor.vim_previous_word(),
            (None, 'e') => {
                self.editor.vim_word_end();
                self.editor.vim_normal_cursor();
            }
            (None, '0') => self.editor.home(),
            (None, '$') => {
                self.editor.end();
                self.editor.vim_normal_cursor();
            }
            (None, 'i' | 'a' | 'o') => {
                if ch == 'a' && self.editor.split().1.starts_with(|ch| ch != '\n') {
                    self.editor.right();
                } else if ch == 'o' {
                    self.editor.end();
                    self.editor.insert('\n');
                }
                self.vim_normal = false;
            }
            (None, 'x') => {
                if !self.editor.split().1.starts_with('\n') {
                    self.editor.delete();
                    self.editor.vim_normal_cursor();
                }
            }
            (None, 'u') => {
                self.undo_edit(false);
                self.editor.vim_normal_cursor();
            }
            _ => {}
        }
    }

    fn type_character(&mut self, ch: char) {
        if self.shell_mode {
            self.editor.insert(ch);
            return;
        }
        // The markup stays in the message while it opens a menu.
        match ch {
            '/' if self.editor.is_empty() => {
                self.editor.insert('/');
                self.open_slash(String::new());
            }
            '$' if self.word_starts() => {
                self.editor.insert('$');
                self.open_skills(Some(String::new()));
            }
            '@' if self.ssh_host().is_none() && self.word_starts() => {
                self.editor.insert('@');
                self.open_files(String::new());
            }
            _ => {
                self.editor.insert(ch);
                if !ch.is_whitespace() {
                    self.reopen_mention();
                }
            }
        }
    }

    fn reopen_mention(&mut self) {
        let (before, after) = self.editor.split();
        if !after.is_empty() && !after.starts_with(char::is_whitespace) {
            return;
        }
        let word = before
            .rsplit(char::is_whitespace)
            .next()
            .unwrap_or_default();
        if let Some(filter) = word.strip_prefix('@').filter(|_| self.ssh_host().is_none()) {
            self.open_files(filter.to_owned());
        } else if let Some(filter) = word.strip_prefix('$') {
            self.open_skills(Some(filter.to_owned()));
        }
    }

    fn move_in_draft(&mut self, down: bool) {
        let columns = self
            .drawn
            .borrow()
            .input
            .map_or(usize::MAX, |input| input.columns);
        if !self.editor.vertical(columns, down) && !self.shell_mode {
            self.recall(down);
        }
    }

    pub fn history_query(&self) -> Option<&str> {
        self.history_search
            .as_ref()
            .map(|search| search.query.as_str())
    }

    fn history_key(&mut self, key: KeyEvent, ctrl: bool) {
        match key.code {
            KeyCode::Esc => self.finish_history_search(false),
            KeyCode::Char('c') if ctrl => self.finish_history_search(false),
            KeyCode::Enter => self.finish_history_search(true),
            KeyCode::Char('r') if ctrl => self.preview_match(Some(false)),
            KeyCode::Up => self.preview_match(Some(false)),
            KeyCode::Down => self.preview_match(Some(true)),
            KeyCode::Backspace => {
                if let Some(search) = &mut self.history_search {
                    search.query.pop();
                }
                self.preview_match(None);
            }
            KeyCode::Char(ch) if !ctrl => {
                if let Some(search) = &mut self.history_search {
                    search.query.push(ch);
                }
                self.preview_match(None);
            }
            _ => {}
        }
    }

    fn preview_match(&mut self, direction: Option<bool>) {
        let Some(search) = &mut self.history_search else {
            return;
        };
        let entries = &self.history.entries;
        let query = search.query.to_lowercase();
        let matches = |entry: &String| entry.to_lowercase().contains(&query);
        search.matched = match (direction, search.matched) {
            (Some(false), Some(at)) => entries[..at].iter().rposition(matches).or(Some(at)),
            (Some(true), Some(at)) => entries[at + 1..]
                .iter()
                .position(matches)
                .map(|found| at + 1 + found)
                .or(Some(at)),
            _ => entries.iter().rposition(matches),
        };
        let preview = search
            .matched
            .map_or_else(String::new, |at| entries[at].clone());
        self.editor.set(preview);
    }

    fn finish_history_search(&mut self, accept: bool) {
        if let Some(search) = self.history_search.take() {
            if accept && search.matched.is_some() {
                self.remember_edit(search.original);
                self.draft = None;
                self.history_at = None;
            } else {
                self.restore_draft(search.original);
            }
        }
    }

    /// The cursor is at the start of the message or after a space.
    fn word_starts(&self) -> bool {
        let before = self.editor.split().0.chars().next_back();
        before.is_none_or(char::is_whitespace)
    }

    fn cycle_mode(&mut self) {
        let next = crate::MODES
            .iter()
            .position(|&mode| mode == self.settings.mode)
            .map_or(0, |at| (at + 1) % crate::MODES.len());
        self.set_mode(crate::MODES[next].to_owned());
        self.announce_mode();
    }

    fn set_mode(&mut self, mode: String) {
        if mode != PLAN {
            self.build_mode.clone_from(&mode);
            self.plan_offer = None;
        }
        self.settings.mode = mode;
    }

    /// `/plan`: switch between Plan and the last build mode.
    fn toggle_plan(&mut self) {
        let mode = if self.settings.mode == PLAN {
            self.build_mode.clone()
        } else {
            PLAN.to_owned()
        };
        self.set_mode(mode);
        self.announce_mode();
    }

    fn announce_mode(&mut self) {
        match self.settings.mode.as_str() {
            PLAN => self.toast(tr!(
                "plan mode: the next turn reads and plans, and changes nothing",
                "mode plan : le prochain tour lit et planifie, sans rien modifier"
            )),
            mode => {
                let mode = if mode == BYPASS { "yolo" } else { mode };
                self.toast(trf!(
                    "build mode ({mode}): the next turn may change files",
                    "mode construction ({mode}) : le prochain tour peut modifier les fichiers"
                ));
            }
        }
    }

    pub fn identified_plan(&self) -> bool {
        self.plan_proposal.is_some() || self.supports("planDecisionProtocol")
    }

    pub fn plan_choices(&self) -> Vec<(&'static str, &'static str, &'static str)> {
        dialog::plan_choices(self.bash_harness, self.identified_plan())
    }

    fn clear_plan_proposal(&mut self) {
        self.plan_proposal = None;
        self.plan_offer = None;
        if matches!(self.dialog, Some(Dialog::PlanNote { .. })) {
            self.dialog = None;
        }
    }

    fn plan_activity(&mut self, event: &Value) {
        let Some(seq) = event["seq"].as_u64() else {
            return;
        };
        if self.plan_seq.is_some_and(|known| seq <= known) {
            return;
        }
        match event["kind"].as_str() {
            Some("plan.proposed") if !self.halting => {
                let payload = &event["payload"];
                let (Some(id), Some(text)) = (
                    payload["planId"].as_str().filter(|id| !id.is_empty()),
                    payload["text"]
                        .as_str()
                        .filter(|text| !text.trim().is_empty()),
                ) else {
                    return;
                };
                self.plan_seq = Some(seq);
                self.clear_plan_proposal();
                self.plan_proposal = Some(id.to_owned());
                self.transcript.show_proposed_plan(text);
                self.offer_plan();
            }
            Some(
                "turn.started"
                | "task.mode_changed"
                | "checkpoint.restored"
                | "task.rebased"
                | "task.engine_changed",
            ) => {
                self.plan_seq = Some(seq);
                self.clear_plan_proposal();
            }
            _ => {}
        }
    }

    /// Once the plan turn is idle, show its choice in the composer's place.
    fn offer_plan(&mut self) {
        if self.busy || self.halting || self.dialog.is_some() || self.settings.mode != PLAN {
            return;
        }
        if self.identified_plan() {
            if self.plan_proposal.is_some()
                && self.plan_deciding.is_none()
                && self.queued.is_empty()
                && self.steering.is_none()
                && self.supports("planDecisionProtocol")
                && self
                    .task
                    .as_ref()
                    .and_then(|task| self.states.get(task))
                    .is_some_and(|state| state == "idle")
            {
                self.plan_offer = Some(0);
            }
            return;
        }
        // The mode used before the plan comes first to hand.
        let at = self
            .plan_choices()
            .iter()
            .position(|(id, _, _)| *id == self.build_mode);
        self.plan_offer = Some(at.unwrap_or(0));
    }

    /// What was chosen after a plan: a build mode carries it out from the next turn on,
    /// `plan` keeps planning.
    fn take_plan(&mut self, id: &str) {
        if self.identified_plan() {
            if id == PLAN {
                self.dialog = Some(Dialog::PlanNote {
                    input: Editor::default(),
                    error: None,
                });
            } else if id == "auto" {
                self.decide_plan(true, None);
            }
            return;
        }
        if id == PLAN {
            return self.flash(tr!(
                "still in plan mode: say what to change",
                "toujours en mode plan : dis ce qu’il faut changer"
            ));
        }
        self.set_mode(id.to_owned());
        let message = Outgoing {
            text: tr!("Carry out the plan.", "Exécute le plan.").to_owned(),
            ..Outgoing::default()
        };
        if let Err(error) = self.send(message) {
            self.flash(error);
        }
    }

    fn decide_plan(&mut self, approve: bool, note: Option<&str>) {
        let (Some(task), Some(plan)) = (self.task.clone(), self.plan_proposal.clone()) else {
            return;
        };
        if self.plan_deciding.is_some()
            || self.busy
            || !self.supports("planDecisionProtocol")
            || !self.states.get(&task).is_some_and(|state| state == "idle")
        {
            return;
        }
        let mut params = json!({
            "taskId": task,
            "planId": plan,
            "decision": if approve { "approve" } else { "keep_planning" },
        });
        if approve {
            params["mode"] = json!("auto");
        } else if let Some(note) = note.filter(|note| !note.trim().is_empty()) {
            params["note"] = json!(note);
        }
        self.plan_deciding = Some(plan.clone());
        self.plan_waiting_turn = true;
        self.call(
            Call::PlanDecision(task, plan, approve),
            "harness_plan_decide",
            params,
        );
    }

    fn plan_note_key(&mut self, action: Option<KeyAction>, key: KeyEvent) {
        use KeyAction::*;
        let Some(Dialog::PlanNote { input, error }) = &mut self.dialog else {
            return;
        };
        if self.plan_deciding.is_some() {
            return;
        }
        match action {
            Some(Cancel) => {
                self.dialog = None;
                self.offer_plan();
                if self.plan_offer.is_some() {
                    self.plan_offer = Some(1);
                }
            }
            Some(Submit) => {
                let note = input.text().to_owned();
                self.decide_plan(false, Some(&note));
            }
            _ => edit_line(input, error, action, key),
        }
    }

    /// No question of the model waits any more, nor the choice that follows a plan.
    fn forget_asked(&mut self) {
        self.questions.clear();
        self.asking = dialog::Asking::default();
        self.clear_plan_proposal();
        self.plan_seq = None;
        self.plan_deciding = None;
        self.plan_waiting_turn = false;
    }

    /// The question card keeps every draft until the whole request is sent or skipped.
    fn question_key(&mut self, action: Option<KeyAction>, key: KeyEvent) {
        use KeyAction::*;
        let Some(request) = self.questions.front().cloned() else {
            return;
        };
        let list = dialog::question_list(&request);
        if action == Some(Cancel) || list.is_empty() {
            return self.answer_question(&request, None);
        }
        let asking = &mut self.asking;
        if action == Some(QuestionPrevious) {
            asking.at = asking.at.saturating_sub(1);
            asking.confirm_blanks = false;
            asking.review_scroll = 0;
            return;
        }
        if asking.at == list.len() {
            match action {
                Some(Up) => asking.review_scroll = asking.review_scroll.saturating_sub(1),
                Some(Down) => asking.review_scroll = asking.review_scroll.saturating_add(1),
                Some(Submit) => {
                    let answers: serde_json::Map<String, Value> = list
                        .iter()
                        .enumerate()
                        .filter_map(|(at, question)| {
                            let answer = asking.draft(at)?.answer(question);
                            (!answer.is_empty()).then(|| (question_id(question, at), json!(answer)))
                        })
                        .collect();
                    if answers.len() == list.len() || asking.confirm_blanks {
                        self.answer_question(&request, Some(answers));
                    } else {
                        asking.confirm_blanks = true;
                    }
                }
                _ => {}
            }
            return;
        }
        let at = asking.at;
        let question = &list[at];
        if action == Some(QuestionNext) && list.len() > 1 {
            asking.at += 1;
            return;
        }
        let free = question["options"].as_array().map_or(0, Vec::len);
        let rows = free + 1;
        let multi = question["multiSelect"] == true;
        let draft = asking.draft_mut();
        let selected = draft.selected.unwrap_or_default().min(free);
        match action {
            Some(Up) => draft.selected = Some((selected + rows - 1) % rows),
            Some(Down | QuestionNext) => draft.selected = Some((selected + 1) % rows),
            Some(Backspace) if selected == free => {
                draft.other.pop();
            }
            Some(QuestionCheck) if multi && selected < free => {
                match draft
                    .checked
                    .iter()
                    .position(|checked| *checked == selected)
                {
                    Some(known) => drop(draft.checked.remove(known)),
                    None => draft.checked.push(selected),
                }
            }
            Some(Submit) => {
                draft.selected = Some(selected);
                if multi && selected < free && draft.answer(question).is_empty() {
                    draft.checked.push(selected);
                }
                if list.len() > 1 {
                    asking.at += 1;
                } else {
                    let answer = draft.answer(question);
                    if !answer.is_empty() {
                        let answers = serde_json::Map::from_iter([(
                            question_id(question, at),
                            json!(answer),
                        )]);
                        self.answer_question(&request, Some(answers));
                    }
                }
            }
            _ => {
                // Space also types a space when there is no box to check. AltGr is text.
                let space = action == Some(QuestionCheck) && key.code == KeyCode::Char(' ');
                if (action.is_none() || space)
                    && (!key.modifiers.contains(KeyModifiers::CONTROL) || paste::altgr(&key))
                {
                    if let KeyCode::Char(ch) = key.code {
                        draft.selected = Some(free);
                        draft.other.push(ch);
                    }
                }
            }
        }
    }

    /// The answers go to the harness; `None`: skipped, the model goes on without them.
    fn answer_question(
        &mut self,
        request: &Value,
        answers: Option<serde_json::Map<String, Value>>,
    ) {
        self.questions.retain(|asked| asked["id"] != request["id"]);
        self.asking = dialog::Asking::default();
        // The panel goes: the conversation keeps what was asked and what was answered.
        for (at, question) in dialog::question_list(request).iter().enumerate() {
            let id = question_id(question, at);
            let given = answers.as_ref().and_then(|answers| answers.get(&id));
            let given: Vec<&str> = given
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let answer = match given.is_empty() {
                true => tr!("skipped", "passée").to_owned(),
                false => given.join(", "),
            };
            let question = question["question"].as_str().unwrap_or_default();
            self.transcript
                .push(Item::Info(format!("{question} → {answer}")));
        }
        let params = json!({ "questionId": request["id"], "answers": answers.unwrap_or_default() });
        self.call(Call::Answer, "harness_answer_question", params);
    }

    /// The list of the skills and agents to name; `typed`: opened on a `$` of the input.
    fn open_skills(&mut self, filter: Option<String>) {
        let mut choices: Vec<Choice> = match &self.catalog {
            Catalog::Loaded(entries) => entries
                .iter()
                .map(|entry| {
                    let kind = match entry.kind {
                        catalog::Kind::Skill => tr!("skill", "compétence"),
                        catalog::Kind::Agent => tr!("agent", "agent"),
                    };
                    let hint = match entry.description.is_empty() {
                        true => kind.to_owned(),
                        false => format!("{kind} · {}", entry.description),
                    };
                    Choice::new(&entry.name, &entry.name, &hint)
                })
                .collect(),
            _ => Vec::new(),
        };
        for plugin in &self.plugins {
            let origin = plugin.name.as_str();
            for skill in plugin.skills.keys() {
                let name = format!("{origin}:{skill}");
                choices.push(Choice::new(
                    &format!("plugin:{name}"),
                    &name,
                    &trf!("skill · plugin {origin}", "compétence · plugin {origin}"),
                ));
            }
        }
        let empty = match &self.catalog {
            Catalog::Loading => tr!("the list is loading…", "la liste se charge…"),
            Catalog::Unsupported => tr!(
                "the list comes with the first message, or with a harness update",
                "la liste vient avec le premier message, ou une mise à jour du harness"
            ),
            Catalog::Loaded(_) => tr!(
                "no skill or agent for this folder",
                "aucune compétence ni agent pour ce dossier"
            ),
        };
        let mut picker = Picker::new(
            PickerKind::Skill,
            tr!("Skills & agents", "Compétences et agents"),
            choices,
        );
        picker.empty = Some(empty);
        picker.inline = filter.is_some();
        picker.filter = filter.unwrap_or_default();
        self.dialog = Some(Dialog::Picker(picker));
    }

    /// The files and folders of the session's folder, to name one in the message as
    /// `@path`, as Claude Code and Codex do: the engine reads it from there.
    ///
    /// The list opens at once and fills when the listing, run on its own thread (a large
    /// repository or a slow disk never freezes the screen), comes back.
    fn open_files(&mut self, filter: String) {
        let mut picker = Picker::new(
            PickerKind::File,
            tr!("Files & folders", "Fichiers et dossiers"),
            Vec::new(),
        );
        let prefix = files::external_prefix(&filter).to_owned();
        picker.filter = filter;
        picker.inline = true;
        self.dialog = Some(Dialog::Picker(picker));
        self.browse_files(prefix);
    }

    fn browse_files(&mut self, prefix: String) {
        let Some(Dialog::Picker(picker)) = &mut self.dialog else {
            return;
        };
        picker.file_folder = prefix.clone();
        picker.choices.clear();
        picker.empty = Some(tr!("the list is loading…", "la liste se charge…"));
        let folder = self.settings.folder.clone();
        let key = (folder.clone(), prefix.clone());
        if self.files_listing.as_ref() != Some(&key) {
            self.files_listing = Some(key);
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let listed = if prefix.is_empty() {
                    Ok(files::paths(&folder))
                } else {
                    files::external_paths(&folder, &prefix).map_err(|error| error.to_string())
                };
                let _ = tx.send(Msg::Reply(
                    Call::Files(folder, prefix),
                    listed.map(|paths| json!(paths)),
                ));
            });
        }
    }

    /// The listing of `@` for `folder` came back: the list open fills, its filter kept. A
    /// listing of another folder than the session's (one left meanwhile) is dropped.
    fn listed_files(&mut self, folder: PathBuf, prefix: String, paths: Result<Value, String>) {
        if self
            .files_listing
            .as_ref()
            .is_some_and(|key| key.0 == folder && key.1 == prefix)
        {
            self.files_listing = None;
        }
        if folder != self.settings.folder {
            return;
        }
        let Some(Dialog::Picker(picker)) = &mut self.dialog else {
            return;
        };
        if picker.kind != PickerKind::File || files::external_prefix(&picker.filter) != prefix {
            return;
        }
        let Ok(paths) = paths else {
            picker.empty = Some(tr!(
                "cannot list this folder",
                "impossible de lister ce dossier"
            ));
            return;
        };
        picker.choices = paths
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|path| {
                let hint = match path.ends_with('/') {
                    true => tr!("folder", "dossier"),
                    false => "",
                };
                Choice::new(path, path, hint)
            })
            .collect();
        picker.empty = Some(tr!(
            "no file in this folder",
            "aucun fichier dans ce dossier"
        ));
    }

    /// The language as a choice, the current one selected.
    fn open_languages(&mut self) {
        let mut picker = Picker::new(
            PickerKind::Lang,
            "Language / Langue",
            self.value_choices(PickerKind::Lang),
        );
        picker.selected = usize::from(i18n::lang() == Lang::Fr);
        self.dialog = Some(Dialog::Picker(picker));
    }

    /// Ctrl-C: stops the turn, else clears what is typed, else leaves.
    fn interrupt_or_quit(&mut self) {
        if matches!(self.dialog, Some(Dialog::LoadingSessions)) {
            return self.cancel_session_listing();
        }
        if matches!(self.dialog, Some(Dialog::Arguments(_))) {
            self.prompt_pending = None;
            self.dialog = None;
            return;
        }
        // The session screen is a screen of its own: leaving it leaves orcli.
        if let Some(Dialog::Picker(picker)) = &self.dialog {
            if picker.kind == PickerKind::Session && self.task.is_none() && !self.sessions_modal {
                self.quit = true;
                return;
            }
        }
        // A sign-in leaves as with Esc: the harness stops waiting for it too.
        if matches!(self.dialog, Some(Dialog::SignIn(_))) {
            return self.sign_in_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
        if matches!(self.dialog, Some(Dialog::Confirm { .. })) {
            return self.confirm_key(Some(KeyAction::Cancel));
        }
        if self.dialog.take().is_some() {
            return;
        }
        if self.busy {
            return self.stop();
        }
        if self.range_send.is_some() {
            return self.cancel_range_send();
        }
        if !self.editor.is_empty() {
            self.editor.take();
            return;
        }
        // As Codex does: a first Ctrl+C says how to quit, a second one, while the footer
        // still says it and no other key came, quits.
        if self.quit_armed.is_some_and(|until| self.tick < until) {
            self.quit = true;
            return;
        }
        self.quit_armed = Some(self.tick + FLASH_TICKS);
        if let Some(key) = self.keys.label(KeyAction::Interrupt) {
            self.flash(trf!(
                "{key} again to quit",
                "{key} encore une fois pour quitter"
            ));
        }
    }

    /// Leaves a list: one opened from the palette goes back to it, on the row it came
    /// from; any other closes.
    fn leave_picker(&mut self) {
        if let Some(Dialog::Picker(picker)) = &self.dialog {
            if matches!(
                picker.kind,
                PickerKind::ReviewBase | PickerKind::ReviewCommit | PickerKind::ReviewCustom
            ) {
                let back = picker.back.clone();
                let scope = match picker.kind {
                    PickerKind::ReviewBase => 1,
                    PickerKind::ReviewCommit => 2,
                    _ => 3,
                };
                self.open_review();
                if let Some(Dialog::Picker(review)) = &mut self.dialog {
                    review.back = back;
                    review.selected = scope;
                }
                return;
            }
        }
        let back = match &mut self.dialog {
            Some(Dialog::Picker(picker)) => picker.back.take(),
            _ => None,
        };
        self.dialog = None;
        let Some(id) = back else {
            return;
        };
        self.open_commands(String::new());
        if let Some(Dialog::Picker(palette)) = &mut self.dialog {
            let at = palette.choices.iter().position(|choice| choice.id == id);
            palette.selected = at.unwrap_or(0);
        }
    }

    /// An earlier message, or a later one, in place of what is typed.
    fn recall(&mut self, later: bool) {
        let entries = &self.history.entries;
        let at = match (self.history_at, later) {
            (None, false) if !entries.is_empty() => {
                // What is being typed waits for the way back down, its images with it: they
                // never go with a recalled message's `[Image #N]`.
                self.draft = Some(std::mem::take(&mut self.editor));
                Some(entries.len() - 1)
            }
            (Some(at), false) => Some(at.saturating_sub(1)),
            (Some(at), true) if at + 1 < entries.len() => Some(at + 1),
            (Some(_), true) => {
                self.history_at = None;
                if let Some(draft) = self.draft.take() {
                    self.restore_draft(draft);
                }
                return;
            }
            _ => return,
        };
        self.history_at = at;
        if let Some(text) = at.and_then(|at| self.history.entries.get(at)) {
            self.editor.set(text.clone());
        }
    }

    /// Esc: the turn stops on screen at once, as the user asked; the harness stops it
    /// meanwhile, and what it still sends of that turn is left out.
    fn stop(&mut self) {
        if !self.busy {
            return;
        }
        // A start waiting for the folder of its own: nothing ran, so nothing is stopped.
        if self.own_start.take().is_some() {
            self.busy = false;
            (self.task, self.task_instance, self.title) = (None, None, None);
            self.close_turn(Outcome::Stopped);
            // No task ran: no status of it will come to send what Ctrl+Enter put first.
            match self.forcing {
                true => self.drain(),
                false => self.restore_queue(),
            }
            return;
        }
        self.busy = false;
        self.halting = true;
        self.clear_plan_proposal();
        self.turns += u32::from(self.ran);
        self.close_turn(Outcome::Stopped);
        if let Some(task) = &self.task {
            self.call(Call::Stop, "harness_stop", json!({ "taskId": task }));
        }
        // Esc gives the messages in line back to edit; Ctrl+Enter keeps them to go first.
        if !self.forcing {
            self.restore_queue();
        }
    }

    /// A status of the task while a stopped turn ends: once that turn is over, its
    /// changes and activity are read, and a message sent meanwhile goes.
    fn halted(&mut self, event: &Value) {
        let over = match event["state"].as_str() {
            Some("idle") => true,
            // A stopped turn of a task that fails or closes: the next message resumes it.
            Some("failed" | "closed") => {
                self.closed = self.task.is_some();
                true
            }
            _ => false,
        };
        if !over {
            return;
        }
        self.halting = false;
        self.read_changes();
        self.read_activity();
        self.drain();
    }

    fn submit(&mut self) {
        if self.shell_mode {
            return self.submit_shell();
        }
        let typed = self.editor.text().trim_start();
        if typed.trim_end().is_empty() {
            return;
        }
        if typed.starts_with('/') && self.submit_slash() {
            return;
        }
        self.submit_message();
    }

    /// The input goes as a message: now, steering the turn, or in line after it.
    fn submit_message(&mut self) {
        if self.deleting_active() {
            return self.flash(Self::delete_in_progress());
        }
        if self.lost {
            return self.flash(tr!(
                "the daemon stopped: restart orcli",
                "le daemon s’est arrêté : relance orcli"
            ));
        }
        // A resume is pending: the message is for the session it opens, never the queue
        // of the one still open; it stays in the input.
        if self.settings.resume.is_some() {
            self.pending_send = Some(self.pending_input());
            return self.flash(tr!("loading the session…", "session en chargement…"));
        }
        let message = self.outgoing();
        if let Some((task, turn)) = self.steering_target().filter(|_| {
            message.files.is_empty() && message.images.is_empty() && Self::steerable(&message.text)
        }) {
            let task = task.to_owned();
            let params = json!({ "taskId": task, "expectedTurn": turn, "text": message.text });
            self.steering = Some(Steering {
                message,
                force_first: false,
            });
            self.take_input();
            self.history_at = None;
            self.draft = None;
            self.call(Call::Steer(task), "harness_steer", params);
            return;
        }
        // It waits in line with its images.
        if self.busy || self.halting || self.steering.is_some() || self.shell_pending.is_some() {
            self.take_input();
            self.history_at = None;
            self.draft = None;
            self.queued.push_back(message);
            return self.flash(tr!(
                "message queued: it goes when the turn ends",
                "message en file : il part à la fin du tour"
            ));
        }
        match self.send_with_ranges(message, Some(self.editor.revision)) {
            Ok(true) => self.take_input(),
            Ok(false) => {}
            Err(error) => self.flash(error),
        }
    }

    fn steering_target(&self) -> Option<(&str, u64)> {
        if !self.busy
            || self.halting
            || self.steering.is_some()
            || !self.queued.is_empty()
            || self.settings.chrome.queue_during_turn == Some(true)
            || !self.supports("steerProtocol")
        {
            return None;
        }
        let engine = self.settings.engine.as_deref()?;
        self.status["steeringEngines"]
            .as_array()?
            .iter()
            .any(|id| id == engine)
            .then_some((self.task.as_deref()?, self.transcript.live_user_turn?))
    }

    /// Whether the engine of an open session may change now: between two turns, with no
    /// shell command, follow-up or earlier change still waiting.
    fn can_switch_engine(&self) -> bool {
        !self.busy
            && !self.halting
            && self.steering.is_none()
            && self.shell_pending.is_none()
            && self.engine_switch.is_none()
    }

    /// Omitting the instance on a resumed task reuses its journaled CLI
    /// account. Replace only a login that this check found signed out.
    fn reconnect_signed_out_cli(&mut self, engine: &str) {
        if self.settings.engine.as_deref() != Some(engine)
            || self.task.is_none()
            || !self.can_switch_engine()
            || (!self.closed && !self.can_switch_in_place(engine))
        {
            return;
        }
        let Some(Some(current)) = &self.task_instance else {
            return;
        };
        let checked = self
            .logins
            .get(engine)
            .and_then(|login| login.cli.get(current));
        if !matches!(checked, Some((_, Some(Ok(false))))) {
            return;
        }
        let managed = self.instances.iter().find(|row| {
            row["driver"] == engine
                && row["auth"] == "subscription"
                && row["default"] == true
                && row["borrowed"] == false
                && row["availability"]["state"] == "ready"
        });
        if let Some(id) = managed.and_then(|row| row["id"].as_str()) {
            self.set_task_engine(engine.to_owned(), Some(id.to_owned()));
        }
    }

    fn use_connected_engine(&mut self, engine: String) {
        if !self.can_switch_engine() {
            return self.flash(busy());
        }
        if self.settings.engine.as_deref() != Some(&engine) {
            self.select_engine(engine);
        }
    }

    fn select_engine(&mut self, engine: String) {
        self.set_engine(engine);
        self.sync_models();
        self.load_catalog();
        self.release_pending();
    }

    fn set_engine(&mut self, engine: String) {
        if self.settings.engine.as_deref() != Some(&engine) {
            self.forget_context();
        }
        let instance = self.instance_for(&engine);
        self.set_task_engine(engine.clone(), instance);
        self.remember_engine(&engine);
        self.settings.model = None;
        self.settings.effort = None;
        self.recall_choice();
    }

    fn can_switch_in_place(&self, engine: &str) -> bool {
        self.task.is_some()
            && !self.closed
            && self.supports("engineSwitchProtocol")
            && !self.settings.workers
            && self.settings.engine.as_deref() != Some("agy")
            && engine != "agy"
    }

    fn set_task_engine(&mut self, engine: String, instance: Option<String>) {
        if self.can_switch_in_place(&engine) {
            if let Some(current) = &self.settings.engine {
                let previous = self.previous_engine.get_or_insert_with(|| PreviousEngine {
                    id: current.clone(),
                    instance: self.task_instance.clone(),
                    model: self.settings.model.clone(),
                    effort: self.settings.effort.clone(),
                    fast: self.speed_fast,
                });
                if previous.id == engine
                    && previous.instance.as_ref().and_then(Option::as_ref) == instance.as_ref()
                {
                    self.previous_engine = None;
                }
            }
            self.settings.engine = Some(engine);
            self.task_instance = Some(instance);
            let name = self.engine_name();
            self.flash(trf!(
                "{name} will receive the next message",
                "{name} recevra le prochain message"
            ));
        } else {
            let from = self.task.is_some().then(|| self.engine_name());
            self.settings.engine = Some(engine);
            if let Some(from) = from {
                self.switch_engine(&from, instance);
            }
        }
    }

    fn switch_engine(&mut self, from: &str, instance: Option<String>) {
        let Some(task) = self.task.clone() else {
            return;
        };
        if !self.closed {
            self.call(Call::Close, "harness_close", json!({ "taskId": task }));
            self.engine_switch = Some(None);
            self.closed = true;
        }
        // The new engine's own account or key, never the former one's.
        if let Some(past) = &mut self.past {
            (past.account, past.instance) = (None, None);
        }
        self.task_instance = Some(instance);
        // The conversation says it with the next message, from the journal (`task.engine_changed`).
        let to = self.engine_name();
        self.flash(trf!(
            "engine: {from} → {to}, the next message resumes the session with a summary",
            "moteur : {from} → {to}, le prochain message reprend la session avec un résumé"
        ));
    }

    fn submit_shell(&mut self) {
        if self.deleting_active() {
            return self.flash(Self::delete_in_progress());
        }
        if self.shell_pending.is_some() || self.editor.text().trim().is_empty() {
            return;
        }
        let Some(task) = self.task.clone() else {
            return self.flash(tr!(
                "A shell command needs an open session.",
                "Une commande shell nécessite une session ouverte."
            ));
        };
        let command = self.editor.expanded();
        self.shell_pending = Some(self.editor.revision);
        self.shell_snap = self.settings.chrome.snap_prompt_to_top != Some(false);
        self.call(
            Call::UserShell(task.clone()),
            "harness_user_shell",
            json!({
                "taskId": task, "command": command
            }),
        );
    }

    fn leave_shell(&mut self) {
        self.shell_mode = false;
        self.take_input();
    }

    pub fn shell_waiting(&self) -> bool {
        self.shell_pending.is_some()
    }

    fn steerable(text: &str) -> bool {
        text.len() <= 16_384
            && !text.contains('\0')
            && matches!(super::ranges::mentions(text), Ok(ranges) if ranges.is_empty())
    }

    pub fn composer_steers(&self) -> bool {
        self.steering_target().is_some()
            && !self.editor.has_files()
            && self.editor.image_ranges().next().is_none()
            && Self::steerable(&self.editor.expanded())
    }

    fn outgoing(&self) -> Outgoing {
        let (text, files, images) = self.editor.expanded_with_attachments();
        Outgoing {
            text,
            files,
            images,
        }
    }

    /// What the input holds now, for the session open now (`PendingSend`).
    fn pending_input(&self) -> PendingSend {
        PendingSend {
            typed: self.editor.text().to_owned(),
            message: self.outgoing(),
            task: self.task.clone(),
        }
    }

    /// The input is empty again: what it held went, or waits in line, with its images.
    fn take_input(&mut self) {
        self.editor.take();
        self.undo.clear();
        self.redo.clear();
    }

    /// Ctrl+Enter: what is typed, or else the first message in line, goes now; the turn
    /// that runs is stopped for it.
    fn force(&mut self) {
        if !self.busy && !self.halting {
            return self.submit();
        }
        if !self.editor.text().trim().is_empty() {
            let message = self.outgoing();
            self.take_input();
            self.history_at = None;
            self.draft = None;
            self.queued.push_front(message);
        } else if self.queued.is_empty() {
            return;
        }
        if let Some(steering) = &mut self.steering {
            steering.force_first = true;
        }
        self.forcing = true;
        self.stop();
        self.forcing = false;
    }

    /// The turn is over: the next message in line goes.
    fn drain(&mut self) {
        if self.busy
            || self.halting
            || self.editing_turn()
            || self.compact_requested
            || self.range_send.is_some()
            || self.steering.is_some()
            || self.plan_waiting_turn
            || self.shell_pending.is_some()
        {
            return;
        }
        let Some(message) = self.queued.pop_front() else {
            return;
        };
        if let Err(error) = self.send_with_ranges(message.clone(), None) {
            self.queued.push_front(message);
            self.restore_queue();
            self.flash(error);
        }
    }

    fn range_task(&self) -> Option<&str> {
        self.task.as_deref().or_else(|| {
            let engine = self.settings.engine.as_deref()?;
            let prepared = self.prepared.as_ref()?;
            prepared
                .is_for(engine, &self.instance_for(engine), &self.settings.placement)
                .then_some(prepared.task.as_str())
        })
    }

    /// Reads file ranges before a message is committed. A first turn uses the worktree
    /// made by harness_prepare, which the first harness_start will claim.
    fn send_with_ranges(
        &mut self,
        message: Outgoing,
        revision: Option<u64>,
    ) -> Result<bool, String> {
        self.check_conversation_update()?;
        if self.range_send.is_some() {
            return Err(tr!("reading file lines…", "lecture des lignes de fichier…").into());
        }
        let ranges = super::ranges::mentions(&message.text)?;
        if ranges.is_empty() {
            return self.send(message).map(|()| true);
        }
        if self.task.is_none() {
            self.project_system()?;
            if self.prepared.as_ref().is_some_and(|prepared| {
                self.states
                    .get(&prepared.task)
                    .is_some_and(|state| state == "failed")
            }) {
                self.drop_prepared();
            }
            self.prepare_ahead();
        }
        let task = self
            .range_task()
            .ok_or_else(|| {
                tr!(
                    "file ranges need a session folder prepared by the harness",
                    "les plages de lignes nécessitent un dossier de session préparé par le harness"
                )
            })?
            .to_owned();
        self.range_reads += 1;
        self.range_send = Some(RangeSend {
            task,
            message,
            revision,
            remaining: ranges.into(),
            blocks: Vec::new(),
            reading: false,
        });
        self.flash(tr!("reading file lines…", "lecture des lignes de fichier…"));
        self.read_next_range();
        Ok(false)
    }

    fn read_next_range(&mut self) {
        let Some(pending) = &mut self.range_send else {
            return;
        };
        let ready = self.task.as_ref() == Some(&pending.task)
            || self
                .states
                .get(&pending.task)
                .is_some_and(|state| state == "idle");
        if pending.reading || !ready {
            return;
        }
        if let Some(range) = pending.remaining.front() {
            let params = json!({ "taskId": pending.task, "path": range.path });
            pending.reading = true;
            self.call(
                Call::ReadRange(self.range_reads),
                "harness_read_file",
                params,
            );
        }
    }

    fn read_range_result(&mut self, result: Result<Value, String>) {
        let Some(pending) = &self.range_send else {
            return;
        };
        if self.range_task() != Some(pending.task.as_str()) || self.settings.resume.is_some() {
            self.cancel_range_send();
            self.flash(tr!(
                "the session changed while reading files",
                "la session a changé pendant la lecture des fichiers"
            ));
            return;
        }
        let Some(range) = pending.remaining.front() else {
            return;
        };
        let block = result.and_then(|file| range.block(file));
        match block {
            Ok(block) => {
                let pending = self.range_send.as_mut().expect("a range is being read");
                pending.remaining.pop_front();
                pending.blocks.push(block);
                pending.reading = false;
                if !pending.remaining.is_empty() {
                    self.read_next_range();
                    return;
                }
            }
            Err(error) => {
                self.cancel_range_send();
                self.flash(error);
                return;
            }
        }
        let pending = self
            .range_send
            .take()
            .expect("a message holds the read ranges");
        match self.send_with_context(pending.message.clone(), None, &pending.blocks) {
            Ok(()) => {
                self.flash = None;
                if pending.revision.is_some() {
                    self.take_input();
                }
            }
            Err(error) => {
                if pending.revision.is_none() {
                    self.queued.push_front(pending.message);
                    self.restore_queue();
                }
                self.flash(error);
            }
        }
    }

    fn cancel_range_send(&mut self) {
        if let Some(pending) = self
            .range_send
            .take()
            .filter(|pending| pending.revision.is_none())
        {
            self.queued.push_front(pending.message);
            self.restore_queue();
        }
    }

    fn send_command_prompt(&mut self, text: String, mode: Option<&str>) {
        if self.busy || self.halting || self.range_send.is_some() {
            return self.flash(busy());
        }
        if self.lost {
            return self.flash(tr!(
                "the daemon stopped: restart orcli",
                "le daemon s’est arrêté : relance orcli"
            ));
        }
        if self.settings.resume.is_some() {
            return self.flash(tr!("loading the session…", "session en chargement…"));
        }
        let message = Outgoing {
            text,
            ..Outgoing::default()
        };
        if let Err(error) = self.send_with_context(message, mode, &[]) {
            self.flash(error);
        }
    }

    /// The messages in line go back to the input, before what is typed, to be sent again.
    fn restore_queue(&mut self) {
        let messages: Vec<Outgoing> = self.queued.drain(..).collect();
        self.put_back(messages);
    }

    /// The message the harness refused goes back to the start of the input with its images,
    /// so that it can be changed and sent again.
    fn restore_sent(&mut self) {
        if let Some(message) = self.in_flight.take() {
            self.put_back(vec![message]);
        }
    }

    /// `messages` go back to the input before what it holds, each with its own images:
    /// numbered one after the other, a marker never names another message's image.
    fn put_back(&mut self, messages: Vec<Outgoing>) {
        if messages.is_empty() {
            return;
        }
        self.finish_history_search(false);
        let typed = self.outgoing();
        self.editor.take();
        for message in messages.into_iter().chain([typed]) {
            if message.text.is_empty() {
                continue;
            }
            if !self.editor.is_empty() {
                self.editor.insert('\n');
            }
            self.insert_outgoing(message);
        }
        self.editor.number_images();
    }

    fn insert_outgoing(&mut self, message: Outgoing) {
        let mut images = message.images.into_iter().peekable();
        let mut start = 0;
        for file in message.files {
            while images
                .peek()
                .is_some_and(|image| image.range.end <= file.range.start)
            {
                let image = images.next().expect("peeked image");
                self.editor
                    .insert_verbatim(&message.text[start..image.range.start]);
                self.editor.insert_image(image.image);
                start = image.range.end;
            }
            self.editor
                .insert_verbatim(&message.text[start..file.range.start]);
            start = file.range.end;
            self.editor.join_file(&message.text[file.range], file.block);
        }
        for image in images {
            self.editor
                .insert_verbatim(&message.text[start..image.range.start]);
            self.editor.insert_image(image.image);
            start = image.range.end;
        }
        self.editor.insert_verbatim(&message.text[start..]);
    }

    /// Sends a message, or says why it cannot go yet, having sent nothing.
    fn send(&mut self, message: Outgoing) -> Result<(), String> {
        self.send_with_context(message, None, &[])
    }

    fn send_with_context(
        &mut self,
        message: Outgoing,
        mode: Option<&str>,
        blocks: &[String],
    ) -> Result<(), String> {
        if self.plan_waiting_turn {
            return Err(tr!(
                "Waiting for the plan decision to start its turn…",
                "En attente du démarrage du tour de décision du plan…"
            )
            .to_owned());
        }
        if self.signing_out {
            return Err(tr!("Signing out…", "Déconnexion en cours…").to_owned());
        }
        if self.starting {
            return Err(tr!(
                "the harness is still starting, try again in a moment",
                "le harness démarre encore, réessaie dans un instant"
            )
            .to_owned());
        }
        if self.task.is_none()
            && !self.extra_directories.is_empty()
            && !self.extra_directories_supported()
        {
            return Err(Self::extra_directories_unavailable().to_owned());
        }
        let system = if self.task.is_none() {
            self.project_system()?.cloned()
        } else {
            None
        };
        self.check_conversation_update()?;
        if self.task.is_none() && self.ssh_host().is_some() {
            return Err(tr!(
                "Choose a remote session with /resume first",
                "Choisis d’abord une session distante avec /reprendre"
            )
            .to_owned());
        }
        let Some(engine) = self.settings.engine.clone() else {
            if self.engines_error.take().is_some() {
                self.engines_listed = false;
                self.call(Call::Engines, "harness_engines", Value::Null);
            }
            if self.bash_harness && self.engines_listed {
                return Err(tr!(
                    "No Bash engine is available. Check /doctor.",
                    "Aucun moteur Bash disponible. Consulte /diagnostic."
                )
                .to_owned());
            }
            return Err(tr!(
                "the harness is still starting, try again in a moment",
                "le harness démarre encore, réessaie dans un instant"
            )
            .to_owned());
        };
        // A task starts where the harness said: its refusal of the folder is shown, and
        // asked again in case the folder changed since.
        let placement = self.settings.placement.clone();
        if self.task.is_none() && placement.is_none() {
            return Err(match self.folder_error.clone() {
                Some(error) => {
                    self.check_folder();
                    error
                }
                None => tr!(
                    "the harness is still looking at the folder, try again in a moment",
                    "le harness regarde encore le dossier, réessaie dans un instant"
                )
                .to_owned(),
            });
        }
        // Where it goes must be known first: until then the text and its images stay in the
        // input and go by itself once known (`login_checked`); a read that failed is read
        // again. A command's prompt is not in the input: it is not held.
        let typed = self.pending_input();
        let held = (message == typed.message).then_some(typed);
        match self.send_destination() {
            Destination::Own | Destination::Cli(_) => {}
            Destination::Reading => {
                self.pending_send = held.or(self.pending_send.take());
                return Err(tr!("checking the sign-in…", "connexion en vérification…").to_owned());
            }
            Destination::Failed(error) => {
                self.reread(&engine);
                // A past session's instance missing from a listing: listed again.
                if self.past_instance_only().is_some() && self.listing.is_some() {
                    self.refresh_listing();
                }
                self.pending_send = held.or(self.pending_send.take());
                return Err(trf!(
                    "{error} · checking again…",
                    "{error} · nouvelle vérification…"
                ));
            }
        }
        let mut params = self.message(&message)?;
        if let Some(system) = system {
            system.put(&mut params);
        }
        if self.settings.workers
            && (self.task.is_none()
                || self.closed
                    && self
                        .past
                        .as_ref()
                        .is_none_or(|past| past.coordinator.is_none()))
        {
            if !self.supports("workersProtocol") {
                return Err(crate::workers_unavailable().to_owned());
            }
            if self.settings.placement.as_deref() != Some("worktree") || self.own_folder.is_some() {
                return Err(tr!(
                    "Writing workers require a Git worktree",
                    "Les travailleurs qui modifient le code exigent un worktree Git"
                )
                .to_owned());
            }
            params["workers"] = json!(true);
        }
        if !blocks.is_empty() || !message.files.is_empty() {
            let consigne = std::iter::once(message.text.as_str())
                .chain(message.files.iter().map(|file| file.block.as_ref()))
                .chain(blocks.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join("\n\n");
            if !message.files.is_empty() && consigne.len() > files::PROMPT_BYTES {
                return Err(tr!(
                    "the message and its joined files exceed 64 KiB",
                    "le message et ses fichiers joints dépassent 64 Kio"
                )
                .into());
            }
            params["consigne"] = json!(consigne);
        }
        // What waited goes now, by this Enter or by itself: never a second time.
        self.pending_send = None;
        self.retry = None;
        self.sent_input = held.map(|held| held.message);
        if let Some(mode) = mode {
            params["permissionMode"] = json!(mode);
        }
        let model = params["model"].as_str().or_else(|| {
            self.past
                .is_none()
                .then(|| self.model_entry()?.get("id")?.as_str())
                .flatten()
        });
        if let Some(model) = model.filter(|id| !id.is_empty()).map(str::to_owned) {
            let order = self.model_order.entry(engine.clone()).or_default();
            if order.recent.first() != Some(&model) {
                order.recent.retain(|id| id != &model);
                order.recent.insert(0, model);
                self.remember_model_order(&engine);
            }
        }
        self.plan_turn = mode.is_none() && self.settings.mode == PLAN;
        self.clear_plan_proposal();
        let text = message.text.clone();
        // A scoped review can be retried from its picker with the same permissions.
        self.in_flight = mode.is_none().then_some(message);
        self.history.push(&text, &self.settings.folder);
        self.history_at = None;
        self.draft = None;
        self.transcript.push(Item::User(text.clone()));
        // As Grok's "Snap prompt to top on send": the prompt goes to the top of the
        // conversation and its answer fills the page under it.
        if self.settings.chrome.snap_prompt_to_top != Some(false) {
            self.reading = ReadingPosition {
                snap: Some(self.transcript.items.len() - 1),
                revision: self.transcript.revision,
                ..ReadingPosition::default()
            };
        }
        self.transcript.begin_turn(self.head());
        (self.busy, self.ran, self.stop_asked) = (true, false, false);
        self.turn_started = Some(Instant::now());
        self.turn_sent_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        (self.waiting, self.phase, self.phase_asked) = (true, None, Some(self.tick));
        // A new task has spent nothing yet; a past one, what its journal says once read.
        self.turn_usd = self.activity.usd.or(self.past.is_none().then_some(0.0));
        self.turn_seq = self.latest_activity_seq();
        self.footer_open = false;
        match &self.task {
            Some(_) => self.send_turn(params),
            None => self.start_task(params, &engine),
        }
        Ok(())
    }

    /// Starts the task of this session with its first message (`params` of `message`):
    /// on the task prepared for exactly this start, else a new one.
    fn start_task(&mut self, mut params: Value, engine: &str) {
        let engine = engine.to_owned();
        let placement = self.settings.placement.clone();
        let instance = self.instance_for(&engine);
        let text = params["consigne"].as_str().unwrap_or_default().to_owned();
        // The task prepared ahead for exactly this start, else a new one. Named
        // before the call answers: the first events of the task come first.
        // One prepared for something else is removed, and none is asked for now:
        // a preparation sent beside its own first message would race it.
        let task = match self.prepared.take() {
            Some(prepared) if prepared.is_for(&engine, &instance, &placement) => prepared.task,
            other => {
                self.prepared = other;
                self.drop_prepared();
                new_task_id()
            }
        };
        params["taskId"] = json!(task);
        params["engine"] = json!(engine);
        if let Some(instance) = &instance {
            params["instance"] = json!(instance);
        }
        self.optimistic = (self.read_destination(&engine) == Destination::Reading
            && self.remembered.contains_key(&engine))
        .then(|| (engine.clone(), instance.clone()));
        self.remember_engine(&engine);
        self.title = text.lines().next().map(str::to_owned);
        self.task_instance = Some(instance);
        self.launch(params);
    }

    /// The parameters of a turn carrying `text`, its pasted images in `images` (never as
    /// files in `attachments`), before the task is named.
    fn message(&self, message: &Outgoing) -> Result<Value, String> {
        let mut params = json!({
            "consigne": message.text,
            "attachments": [],
            "permissionMode": self.settings.mode,
        });
        let images = Self::images(message)?;
        if !images.is_empty() {
            params["images"] = json!(images);
        }
        if let Some(model) = &self.settings.model {
            params["model"] = json!(model);
        }
        if let Some(effort) = &self.settings.effort {
            params["effort"] = json!(effort);
        }
        if let Some(speed_fast) = self.speed_fast {
            if let Some(tier) = self.fast_tier().filter(|_| speed_fast) {
                params["fast"] = tier["id"].clone();
            } else if params["model"].is_null() && params["effort"].is_null() {
                // With no named choice, the daemon keeps the session's last tier.
                // Naming the default model clears that tier when Standard is chosen.
                if let Some(id) = self.model_entry().and_then(|model| model["id"].as_str()) {
                    params["model"] = json!(id);
                }
            }
        }
        Ok(params)
    }

    /// A message to the task of this session: resumed when it is closed, else sent.
    fn send_turn(&mut self, mut params: Value) {
        let (Some(task), Some(engine)) = (self.task.clone(), self.settings.engine.clone()) else {
            return;
        };
        match &self.task {
            // A past task: the harness opens it again with this message.
            Some(_) if self.closed => {
                if let (Some(_), Some(past)) = (self.previous_engine.take(), &mut self.past) {
                    (past.account, past.instance) = (None, None);
                }
                params["taskId"] = json!(task);
                params["engine"] = json!(engine);
                if let Some(account) = self.past.as_ref().and_then(|past| past.account.as_ref()) {
                    params["account"] = json!(account);
                }
                // The past session's instance, else the task's: after a change of engine,
                // the one chosen with it (`switch_engine`).
                let instance = self.past.as_ref().and_then(|past| past.instance.as_ref());
                if let Some(instance) =
                    instance.or(self.task_instance.as_ref().and_then(Option::as_ref))
                {
                    params["instance"] = json!(instance);
                }
                self.closed = false;
                // Not closed yet in the harness: it goes once it is.
                if let Some(waiting) = &mut self.engine_switch {
                    *waiting = Some(params);
                    return;
                }
                self.call(Call::Resume, "harness_resume", params);
            }
            _ if self.previous_engine.is_some() => {
                params["taskId"] = json!(task);
                params["engine"] = json!(engine);
                if let Some(instance) = self.instance() {
                    params["instance"] = json!(instance);
                }
                self.call(
                    Call::SwitchEngine(task, Box::new(params.clone())),
                    "harness_send",
                    params,
                );
            }
            _ => {
                params["taskId"] = json!(task);
                self.call(Call::Send, "harness_send", params);
            }
        }
    }

    fn custom_commands(&self) -> std::collections::BTreeMap<String, super::custom::Custom> {
        let project = self
            .ssh_host()
            .is_none()
            .then_some(self.settings.folder.as_path());
        let mut commands = super::custom::commands(self.settings.user.as_deref(), project);
        for plugin in &self.plugins {
            for (name, body) in &plugin.commands {
                commands
                    .entry(format!("{}:{name}", plugin.name))
                    .or_insert_with(|| super::custom::Custom::from_plugin(&plugin.name, body));
            }
        }
        commands
    }

    fn run_custom(&mut self, name: &str, args: &str) -> bool {
        if dialog::command_of(name).is_some() {
            self.flash(tr!("built-in name reserved", "nom intégré réservé"));
            return true;
        }
        let Some(command) = self.custom_commands().remove(name) else {
            return false;
        };
        match command.expand(args) {
            Ok(draft) => self.editor.set(draft),
            Err(error) => self.flash(error),
        }
        true
    }

    /// The prompt of the task's last listing that `name` (lowercase, without its `/`) calls,
    /// unless a built-in or file command has that name: those win.
    fn prompt_named(&self, name: &str) -> Option<&prompts::Prompt> {
        let (task, list) = self.mcp_prompts.as_ref()?;
        if self.task.as_ref() != Some(task)
            || dialog::command_of(name).is_some()
            || self.custom_commands().contains_key(name)
        {
            return None;
        }
        list.iter()
            .find(|prompt| prompt.command.to_lowercase() == name)
    }

    /// Fetch the prompt after its arguments have been confirmed.
    fn run_prompt(&mut self, name: &str, args: &str) -> bool {
        let (Some(prompt), Some(task)) = (self.prompt_named(name), self.task.clone()) else {
            return false;
        };
        if self.busy || self.halting {
            self.flash(busy());
            return true;
        }
        match prompt.params(&task, args) {
            Ok(params) => {
                self.prompts_run += 1;
                self.prompt_pending = Some((self.prompts_run, self.editor.revision));
                let call = Call::McpPrompt(task, self.prompts_run);
                self.call(call, "harness_mcp_prompt", params);
            }
            Err(error) => self.flash(error),
        }
        true
    }

    /// The task's prompts the menu offers: those whose name no other command takes, and
    /// none during a turn, when the harness refuses them.
    fn prompt_choices(&self) -> Vec<Choice> {
        let Some((task, list)) = &self.mcp_prompts else {
            return Vec::new();
        };
        if self.task.as_ref() != Some(task) || self.busy || self.halting {
            return Vec::new();
        }
        let custom = self.custom_commands();
        list.iter()
            .filter(|prompt| {
                let name = prompt.command.to_lowercase();
                dialog::command_of(&name).is_none() && !custom.contains_key(&name)
            })
            .map(prompts::Prompt::choice)
            .collect()
    }

    /// A new listing of the prompts reaches the slash menu still open.
    fn refresh_prompt_choices(&mut self) {
        let choices = self.prompt_choices();
        if let Some(Dialog::Picker(picker)) = &mut self.dialog {
            if picker.kind == PickerKind::Command && picker.inline {
                // The row highlighted stays the same command, wherever the new list puts it.
                let selected = picker.chosen().map(|choice| choice.id);
                picker
                    .choices
                    .retain(|choice| !choice.id.starts_with("mcp:"));
                picker.choices.extend(choices);
                let visible = picker.visible();
                let at = selected.and_then(|id| visible.iter().position(|row| row.id == id));
                picker.selected = at.unwrap_or(0);
            }
        }
    }

    /// Asks the harness for the task's prompts, between two turns only: it refuses during
    /// one. Without a task there are none (the harness needs one). Once per task until a
    /// turn ends or `/mcps` changes a connection, with no overlapping listing or turn edit.
    fn ask_prompts(&mut self) {
        if self.mcp_prompts_unsupported
            || self.busy
            || self.halting
            || self.prompts_listing.is_some()
            || self.editing_turn()
        {
            return;
        }
        let Some(task) = self.task.clone() else {
            return;
        };
        let listed = self.mcp_prompts.as_ref().is_some_and(|(of, _)| *of == task);
        if listed && self.prompts_read_at == Some(self.turns) {
            return;
        }
        self.prompts_asked += 1;
        self.prompts_listing = Some(task.clone());
        self.prompts_read_at = Some(self.turns);
        let params = json!({ "taskId": task });
        let call = Call::McpPrompts(task, self.prompts_asked);
        self.call(call, "harness_mcp_prompts", params);
    }

    fn open_slash(&mut self, filter: String) {
        let mut choices: Vec<_> = dialog::slash_commands()
            .into_iter()
            .filter(|(id, _, _)| self.command_available(id))
            .map(|(id, name, what)| Choice::new(id, &name, what))
            .collect();
        choices.extend(
            self.custom_commands()
                .into_iter()
                .map(|(name, command)| command.choice(&name)),
        );
        choices.extend(self.prompt_choices());
        self.ask_prompts();
        let mut picker = Picker::new(PickerKind::Command, tr!("Commands", "Commandes"), choices);
        picker.filter = filter;
        picker.inline = true;
        self.dialog = Some(Dialog::Picker(picker));
    }

    fn engine_choices(&self) -> Vec<Choice> {
        self.engines
            .iter()
            .map(|engine| {
                Choice::new(
                    engine["id"].as_str().unwrap_or_default(),
                    engine["name"].as_str().unwrap_or_default(),
                    &self.engine_hint(engine),
                )
            })
            .collect()
    }

    fn value_choices(&self, kind: PickerKind) -> Vec<Choice> {
        match kind {
            PickerKind::Engine | PickerKind::Login => self.engine_choices(),
            PickerKind::Model => self.model_choices(false),
            PickerKind::Effort => self
                .efforts()
                .iter()
                .map(|effort| Choice::new(effort, effort, ""))
                .collect(),
            PickerKind::Lang => vec![
                Choice::new("en", "English", ""),
                Choice::new("fr", "Français", ""),
            ],
            _ => Vec::new(),
        }
    }

    fn open_values(&mut self, name: &str) {
        let Some(kind) = dialog::command_of(name).and_then(dialog::value_kind) else {
            return;
        };
        let choices = self
            .value_choices(kind)
            .into_iter()
            .filter(|choice| !choice.id.is_empty())
            .map(|choice| {
                let hint = if choice.label == choice.id {
                    &choice.hint
                } else {
                    &choice.label
                };
                Choice::new(&choice.id, &choice.id, hint)
            })
            .collect();
        let mut picker = Picker::new(kind, tr!("Values", "Valeurs"), choices);
        picker.inline = true;
        self.dialog = Some(Dialog::Picker(picker));
    }

    fn open_diff(&mut self, path: Option<String>) {
        let mut viewer = super::diff::Viewer {
            requested_path: path,
            palette: self.palette(),
            custom_theme: self.custom_theme(),
            ..Default::default()
        };
        if let Some(task) = &self.task {
            self.call(
                Call::Diff(task.clone()),
                "harness_changes",
                json!({ "taskId": task }),
            );
        } else {
            viewer.receive(Ok(super::diff::Changes {
                state: "ready".into(),
                files: Vec::new(),
                truncated: false,
            }));
        }
        self.dialog = Some(Dialog::Diff(viewer));
    }

    fn editing_turn(&self) -> bool {
        self.turn_edit.is_some() || self.edit_reloading
    }

    fn check_conversation_update(&self) -> Result<(), String> {
        if self.editing_turn() {
            return Err(turn_edit_wait().to_owned());
        }
        if self.compact_requested {
            return Err(tr!(
                "context compaction is in progress",
                "la compaction du contexte est en cours"
            )
            .to_owned());
        }
        Ok(())
    }

    fn compact(&mut self) {
        if !self.supports("compactionProtocol") {
            return self.flash(tr!(
                "the harness is too old to compact context",
                "le harness est trop ancien pour compacter le contexte"
            ));
        }
        let Some(task) = self.task.clone() else {
            return self.flash(tr!(
                "no task in this session",
                "aucune tâche dans cette session"
            ));
        };
        if let Err(error) = self.check_conversation_update() {
            return self.flash(error);
        }
        if self.range_send.is_some() {
            return self.flash(tr!("reading file lines…", "lecture des lignes de fichier…"));
        }
        self.compact_requested = true;
        self.call(
            Call::Compact(task.clone()),
            "harness_compact",
            json!({ "taskId": task }),
        );
    }

    fn reset_turn_edits(&mut self) {
        self.turn_edit = None;
        self.edit_revision = None;
        self.edit_reloading = false;
        self.changes.clear();
        self.change_files = None;
    }

    fn edit_turn(&mut self, redo: bool, confirmed: bool) {
        if !self.supports("turnEditProtocol") {
            return self.flash(tr!(
                "the harness is too old to undo or redo a turn",
                "le harness est trop ancien pour annuler ou rétablir un tour"
            ));
        }
        let Some(task) = self.task.clone() else {
            return self.flash(tr!(
                "no task in this session",
                "aucune tâche dans cette session"
            ));
        };
        if self.editing_turn() {
            return self.flash(turn_edit_wait());
        }
        if self.range_send.is_some() {
            return self.flash(tr!("reading file lines…", "lecture des lignes de fichier…"));
        }
        if !redo && !confirmed && !self.undo_confirmed.contains(&task) {
            self.dialog = Some(Dialog::ConfirmUndo);
            return;
        }
        // The daemon holds this task until the prompt listing answers.
        if self.prompts_listing.as_ref() == Some(&task) {
            self.turn_edit = Some(TurnEditProgress::WaitingForPrompts { redo });
        } else {
            self.request_turn_edit(task, redo);
        }
    }

    fn request_turn_edit(&mut self, task: String, redo: bool) {
        self.turn_edit = Some(TurnEditProgress::Requested);
        self.call(
            Call::TurnEdit(task.clone(), redo),
            if redo {
                "harness_redo_turn"
            } else {
                "harness_undo_turn"
            },
            json!({ "taskId": task }),
        );
    }

    fn turn_edited(&mut self, task: String, redo: bool, answer: Result<Value, String>) {
        let result = match answer {
            Ok(result) => result,
            Err(error) => {
                self.turn_edit = None;
                self.flash(error);
                self.drain();
                return;
            }
        };
        self.turn_edit = match self.turn_edit {
            Some(TurnEditProgress::Requested) => Some(TurnEditProgress::Answered),
            _ => None,
        };
        if !redo {
            self.undo_confirmed.insert(task);
        }
        if let Some(prompt) = result["prompt"].as_str() {
            if !redo
                || (self.editor.image_ranges().next().is_none() && self.editor.expanded() == prompt)
            {
                self.finish_history_search(false);
                let before = self.snapshot();
                self.editor.set(if redo {
                    String::new()
                } else {
                    prompt.to_owned()
                });
                self.clipboard_read = None;
                self.history_at = None;
                self.draft = None;
                self.remember_edit(before);
            }
        }
        self.drain();
    }

    fn transcript_changed(&mut self, event: &Value) {
        let (Some(task), Some(seq), Some(reverted)) = (
            self.task.clone(),
            event["seq"].as_i64(),
            event["reverted"].as_bool(),
        ) else {
            return;
        };
        if self.edit_revision.is_some_and(|known| known >= seq) {
            return;
        }
        if let Ok(seq) = u64::try_from(seq) {
            if self.plan_seq.is_none_or(|known| seq > known) {
                self.plan_seq = Some(seq);
                self.clear_plan_proposal();
            }
        }
        self.turn_edit = match self.turn_edit {
            Some(TurnEditProgress::Requested) => Some(TurnEditProgress::Notified),
            Some(TurnEditProgress::Answered) => None,
            other => other,
        };
        self.edit_revision = Some(seq);
        self.edit_reloading = true;
        self.call(
            Call::EditedTranscript(task.clone(), seq, reverted),
            "harness_transcript",
            json!({ "taskId": task }),
        );
    }

    fn update_changes(&mut self, changes: &Value) {
        let files = changes["files"].as_array();
        self.change_files = files
            .filter(|_| changes["state"] == "ready" && changes["truncated"] == false)
            .cloned();
        self.changes = files
            .into_iter()
            .flatten()
            .map(|file| Change {
                status: file["status"].as_str().unwrap_or("M").to_owned(),
                path: file["path"].as_str().unwrap_or_default().to_owned(),
                add: file["add"].as_u64().unwrap_or(0),
                del: file["del"].as_u64().unwrap_or(0),
            })
            .collect();
    }

    fn show_edited_transcript(
        &mut self,
        entries: &Value,
        reverted: bool,
        answer: Result<Value, String>,
    ) {
        let mut paths = Vec::new();
        match answer {
            Ok(changes) => {
                if reverted && changes["state"] == "ready" && changes["truncated"] == false {
                    if let (Some(before), Some(after)) =
                        (&self.change_files, changes["files"].as_array())
                    {
                        paths = before
                            .iter()
                            .filter(|file| !after.contains(file))
                            .chain(after.iter().filter(|file| !before.contains(file)))
                            .filter_map(|file| file["path"].as_str())
                            .map(str::to_owned)
                            .collect();
                        paths.sort_unstable();
                        paths.dedup();
                    }
                }
                self.update_changes(&changes);
            }
            Err(error) => self.flash(error),
        }
        if entries.is_array() {
            let head = Head {
                model: String::new(),
                effort: None,
                ..self.head()
            };
            self.transcript = Transcript::default();
            self.transcript.set_mentions(self.mention_names());
            self.transcript.history(entries, Some(head));
            self.turns = self
                .transcript
                .items
                .iter()
                .filter(|item| matches!(item, Item::User(_)))
                .count() as u32;
            self.footer_open = false;
            self.find = None;
            self.follow_conversation();
            self.refresh_agents_picker();
            if self
                .transcript
                .items
                .iter()
                .any(|item| matches!(item, Item::Compacted { .. }))
            {
                self.read_compactions();
            }
        }
        let mut notice = if reverted {
            tr!(
                "1 turn undone · /redo to restore it",
                "1 tour annulé · /retablir pour le restaurer"
            )
        } else {
            tr!("1 turn restored", "1 tour rétabli")
        }
        .to_owned();
        if !paths.is_empty() {
            let paths = paths.join(", ");
            notice.push_str(&trf!(
                " · files restored: {paths}",
                " · fichiers restaurés : {paths}"
            ));
        }
        self.transcript.push(Item::Info(notice));
        self.edit_reloading = false;
        self.read_activity();
        self.drain();
    }

    fn open_fork(&mut self) {
        if self.busy || self.halting {
            return self.flash(busy());
        }
        let Some(task) = self.task.clone() else {
            return self.flash(tr!(
                "no task in this session",
                "aucune tâche dans cette session"
            ));
        };
        let mut picker = Picker::new(
            PickerKind::Fork,
            tr!("Fork session", "Bifurquer la session"),
            Vec::new(),
        );
        picker.empty = Some(tr!("reading checkpoints…", "lecture des checkpoints…"));
        self.dialog = Some(Dialog::Picker(picker));
        self.fork_points.clear();
        self.call(Call::ForkPoints(task.clone()), "harness_journal", json!({
            "taskId": task, "limit": 2000,
            "kinds": ["checkpoint.created", "checkpoint.restored", "task.rebased", "turn.started"]
        }));
    }

    fn show_fork_points(&mut self, task: String, answer: Result<Value, String>) {
        let events = match answer {
            Ok(events) => events,
            Err(error) => {
                self.dialog = None;
                return self.flash(error);
            }
        };
        self.fork_points = sessions::fork_points(&events);
        if self
            .fork_points
            .iter()
            .any(|point| point.turn.is_some() && point.prompt.is_none())
        {
            self.call(
                Call::ForkPrompts(task.clone()),
                "harness_transcript",
                json!({ "taskId": task }),
            );
        } else {
            self.fill_fork_picker();
        }
    }

    fn fill_fork_picker(&mut self) {
        let Some(Dialog::Picker(picker)) = &mut self.dialog else {
            return;
        };
        picker.empty = Some(tr!(
            "no checkpoint available",
            "aucun checkpoint disponible"
        ));
        picker.choices = self
            .fork_points
            .iter()
            .enumerate()
            .map(|(index, point)| {
                let label = match (index, point.turn) {
                    (0, _) => tr!("Latest checkpoint", "Dernier checkpoint").to_owned(),
                    (_, Some(turn)) => trf!("Turn {turn}", "Tour {turn}"),
                    _ => String::new(),
                };
                let hint = point
                    .prompt
                    .as_deref()
                    .map(sessions::first_line)
                    .unwrap_or_default();
                Choice::new(&index.to_string(), &label, &hint)
            })
            .collect();
    }

    fn fork(&mut self, choice: &Choice) {
        if self.busy || self.halting {
            return self.flash(busy());
        }
        let Some(source) = self.task.clone() else {
            return;
        };
        let Some(index) = choice.id.parse::<usize>().ok() else {
            return;
        };
        let Some(point) = self.fork_points.get(index) else {
            return;
        };
        let id = new_task_id();
        let past = Past {
            id: id.clone(),
            coordinator: None,
            origin: Some(sessions::ForkOrigin {
                task: source.clone(),
                turn: point.turn,
            }),
            repo: self.settings.folder.clone(),
            engine: self.settings.engine.clone().unwrap_or_default(),
            engine_named: true,
            instance: self.task_instance.clone().flatten(),
            account: self.past.as_ref().and_then(|past| past.account.clone()),
            placement: "worktree".into(),
            at_ms: sessions::now_ms(),
            created_ms: sessions::now_ms(),
            title: self.title.clone().unwrap_or_default(),
            turns: 0,
        };
        let prompt = (index != 0).then(|| point.prompt.clone()).flatten();
        self.call(
            Call::Forked(source.clone(), Box::new(past), prompt),
            "harness_fork_task",
            json!({
                "taskId": source, "checkpoint": point.checkpoint, "forkId": id
            }),
        );
        let mut picker = Picker::new(
            PickerKind::Fork,
            tr!("Fork session", "Bifurquer la session"),
            Vec::new(),
        );
        picker.empty = Some(tr!("creating the fork…", "création de la bifurcation…"));
        self.dialog = Some(Dialog::Picker(picker));
    }

    fn open_rules(&mut self) {
        if !self.supports("projectRuleProtocol") {
            return self.flash(tr!(
                "Project rules are unavailable with this harness.",
                "Les règles de projet sont indisponibles avec ce harness."
            ));
        }
        self.rules_read += 1;
        self.rules_project = None;
        let mut picker = Picker::new(
            PickerKind::Rules,
            tr!("Project approval rules", "Règles d’autorisation du projet"),
            Vec::new(),
        );
        picker.empty = Some(tr!("asking the harness…", "interrogation du harness…"));
        self.dialog = Some(Dialog::Picker(picker));
        self.call(
            Call::RulesProject(self.rules_read),
            "harness_project_trust",
            json!({
                "folder": self.settings.folder
            }),
        );
    }

    fn rules_picker(&mut self) -> Option<&mut Picker> {
        match &mut self.dialog {
            Some(
                Dialog::Picker(picker)
                | Dialog::Confirm {
                    picker: Some(picker),
                    ..
                },
            ) if picker.kind == PickerKind::Rules => Some(picker),
            _ => None,
        }
    }

    fn rules_failed(&mut self, reason: String) {
        if let Some(picker) = self.rules_picker() {
            picker.empty = Some(tr!(
                "could not read project rules",
                "lecture des règles impossible"
            ));
            self.flash(reason);
        }
    }

    fn confirm_revoke_rule(&mut self) {
        let Some(project) = self.rules_project.clone() else {
            return;
        };
        let Some(choice) = self.rules_picker().and_then(|picker| picker.chosen()) else {
            return;
        };
        let (tool, server) = (choice.label, choice.hint);
        if let Some(Dialog::Picker(picker)) = self.dialog.take() {
            self.dialog = Some(Dialog::Confirm {
                title: tr!("Revoke project rule?", "Révoquer la règle du projet ?"),
                message: trf!("{tool} on {server}", "{tool} sur {server}"),
                picker: Some(picker),
                action: Confirmation::RevokeRule {
                    project,
                    rule: choice.id,
                },
            });
        }
    }

    fn confirm_key(&mut self, action: Option<KeyAction>) {
        if !matches!(action, Some(KeyAction::Submit | KeyAction::Cancel)) {
            return;
        }
        let Some(Dialog::Confirm {
            picker,
            action: pending,
            ..
        }) = self.dialog.take()
        else {
            return;
        };
        self.dialog = picker.map(Dialog::Picker);
        if action == Some(KeyAction::Submit) {
            match pending {
                Confirmation::Command(id) => self.execute_slash(id),
                Confirmation::Logout(target) => {
                    self.dialog = None;
                    if self.busy || self.halting || self.starting || self.signing_out {
                        return self.flash(busy());
                    }
                    self.signing_out = true;
                    self.drop_prepared();
                    self.call(Call::Logout, target.method, target.params);
                    self.flash(tr!("Signing out…", "Déconnexion en cours…"));
                }
                Confirmation::RevokeRule { project, rule } => self.call(
                    Call::RuleRevoked(self.rules_read, rule.clone()),
                    "harness_project_rule_revoke",
                    json!({ "project": project, "ruleId": rule }),
                ),
                Confirmation::InterruptAgent { task, turn, agent } => self.call(
                    Call::AgentInterrupted(task.clone()),
                    "harness_interrupt_agent",
                    json!({ "taskId": task, "expectedTurn": turn, "agentId": agent }),
                ),
                Confirmation::DeleteSession { task } => {
                    if self.task.as_ref() == Some(&task) && !self.can_delete_current() {
                        return self.flash(tr!(
                            "Wait for the current turn to finish before deleting the session.",
                            "Attends la fin du tour pour supprimer la session."
                        ));
                    }
                    self.call(
                        Call::SessionDeleted(task.clone()),
                        "harness_delete",
                        json!({ "taskId": task }),
                    );
                    // Out of the list at once: neither resumed nor deleted twice meanwhile.
                    self.deleting.insert(task);
                    self.refresh_session_list();
                }
                Confirmation::UseProjectFolder(folder) if self.settings.folder == folder => {
                    self.set_place("folder");
                }
                Confirmation::UseProjectFolder(_) => {}
            }
        }
    }

    /// The MCP servers panel (`/mcp`, `/mcps`): the session's servers with their live
    /// status, a key per action. Before the task, each opening probes the servers again
    /// ([`Self::mcp_probe_next`]).
    fn open_mcps(&mut self) {
        // Each opening shows every server: a search or a filter left from the last one goes.
        let panel = &mut self.mcps.panel;
        panel.searching = false;
        panel.search.clear();
        panel.filter = mcp_panel::Filter::All;
        panel.adding = None;
        panel.removing = None;
        self.dialog = Some(Dialog::Mcp);
        self.reload_mcps();
    }

    /// A new opening: what the earlier one asked is dropped, everything is read and, before
    /// the task, probed again.
    fn reload_mcps(&mut self) {
        self.mcps.opening += 1;
        // A read of an earlier opening is dropped: this one asks again.
        self.mcps.asked = false;
        self.mcps.queue.clear();
        self.mcps.queued = false;
        self.mcps.probing.clear();
        self.mcps.probed.clear();
        if self.mcps.scope != self.mcp_scope() {
            self.mcps.servers = None;
        }
        self.read_mcps();
    }

    fn mcp_open(&self) -> bool {
        matches!(self.dialog, Some(Dialog::Mcp))
    }

    /// The engine and the task the panel reads for now.
    fn mcp_scope(&self) -> (Option<String>, Option<String>) {
        (self.settings.engine.clone(), self.task.clone())
    }

    /// The statuses of the task's servers, and once per opening the listing for their
    /// origins; before the task, those of the listing, once the engine is known (its
    /// agent's own servers depend on it): until then the panel loads.
    fn read_mcps(&mut self) {
        self.mcps.folder.clone_from(&self.settings.folder);
        self.mcp_forget_other_project();
        if self.task.is_none() && self.settings.engine.is_none() {
            return;
        }
        if std::mem::replace(&mut self.mcps.asked, true) {
            return;
        }
        let opening = self.mcps.opening;
        self.mcps.asked_for = self.mcp_scope();
        let folders = json!({ "folders": [self.settings.folder] });
        match &self.task {
            Some(task) => {
                let params = json!({ "taskId": task });
                self.call(Call::McpStatuses(opening), "harness_mcp_statuses", params);
                // The origins once per opening, after the folder's project: its
                // declarations take precedence as before the task.
                if self.mcps.origins_asked != Some(opening) {
                    self.mcps.origins_asked = Some(opening);
                    // The tools the session listed: the harness gives no other list.
                    let journal = json!({ "taskId": task, "limit": 2000,
                        "kinds": ["mcp.servers", "host.result"] });
                    self.call(Call::McpJournal(opening), "harness_journal", journal);
                    match self.mcps.project {
                        Some(_) => {
                            self.call(Call::McpOrigins(opening), "harness_mcp_servers", folders)
                        }
                        None => self.call(
                            Call::McpProject(opening, self.settings.folder.clone()),
                            "harness_project_trust",
                            json!({ "folder": self.settings.folder }),
                        ),
                    }
                }
            }
            None if self.mcps.project.is_none() => self.call(
                Call::McpProject(opening, self.settings.folder.clone()),
                "harness_project_trust",
                json!({ "folder": self.settings.folder }),
            ),
            None => self.call(Call::McpStatuses(opening), "harness_mcp_servers", folders),
        }
    }

    /// The project read for another folder than the session's is not its project.
    fn mcp_forget_other_project(&mut self) {
        if self.mcps.project_folder.as_ref() != Some(&self.settings.folder) {
            self.mcps.project = None;
        }
    }

    /// A key of the MCP panel: its line of `a` or its confirmation of `x` first, then its
    /// search line, then the rows and their actions.
    fn mcp_key(&mut self, key: KeyEvent, action: Option<KeyAction>) {
        let session = self.task.is_some();
        // A screen too small for a row of the panel sends nothing: its confirmation and
        // its line of `a` wait for a screen that shows them.
        let hidden = self.mcps.panel.hidden.get();
        if let Some((reference, label)) = self.mcps.panel.removing.clone() {
            match action {
                Some(KeyAction::Submit) if hidden => {}
                Some(KeyAction::Submit) => {
                    self.mcps.panel.removing = None;
                    let params = json!({ "name": reference });
                    self.call(
                        Call::McpRemove(reference, label),
                        "harness_mcp_remove",
                        params,
                    );
                }
                Some(KeyAction::Cancel) => self.mcps.panel.removing = None,
                _ => {}
            }
            return;
        }
        if let Some((input, error)) = &mut self.mcps.panel.adding {
            match action {
                Some(KeyAction::Cancel) => self.mcps.panel.adding = None,
                Some(KeyAction::Submit) if hidden => {}
                Some(KeyAction::Submit) => {
                    let parsed = super::custom::words(input.text())
                        .map_err(str::to_owned)
                        .and_then(|words| crate::mcp::add_args(&words));
                    match parsed {
                        Err(refusal) => *error = Some(refusal),
                        Ok((name, config)) => {
                            self.mcps.panel.adding = None;
                            let params = json!({ "name": name, "config": config });
                            self.call(Call::McpAdd(name), "harness_mcp_add", params);
                        }
                    }
                }
                _ => edit_line(input, error, action, key),
            }
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL) && !paste::altgr(&key);
        let panel = &mut self.mcps.panel;
        if panel.searching {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => return panel.searching = false,
                KeyCode::Backspace => {
                    panel.search.pop();
                    return;
                }
                KeyCode::Char(ch) if !ctrl => return panel.search.push(ch),
                _ => {}
            }
        }
        match key.code {
            KeyCode::Esc => self.dialog = None,
            KeyCode::Up => self.mcps.step(session, -1),
            KeyCode::Down => self.mcps.step(session, 1),
            KeyCode::PageUp => self.mcps.step(session, -10),
            KeyCode::PageDown => self.mcps.step(session, 10),
            KeyCode::Enter => self.mcps.fold(session, None),
            KeyCode::Right => self.mcps.fold(session, Some(true)),
            KeyCode::Left => self.mcps.fold(session, Some(false)),
            KeyCode::Char(_) if ctrl => {}
            KeyCode::Char('/') => self.mcps.panel.searching = true,
            KeyCode::Char('f') => self.mcps.panel.filter = self.mcps.panel.filter.next(),
            KeyCode::Char('a') => self.mcps.panel.adding = Some(Default::default()),
            KeyCode::Char(ch @ ('r' | 'i' | ' ' | 'x')) => self.mcp_act(ch),
            _ => {}
        }
    }

    /// `r`, `i`, Space or `x` on the selected row. Rows read for another engine or before
    /// the task: none is acted on.
    fn mcp_act(&mut self, key: char) {
        if self.mcps.scope != self.mcp_scope() || self.mcps.panel.hidden.get() {
            return;
        }
        let session = self.task.is_some();
        let Some((server, status)) = self.mcps.selected(session) else {
            // A header: `r` reads everything again; the others act on a server.
            return match key {
                'r' => self.reload_mcps(),
                _ => self.flash(tr!("select a server first", "choisis d’abord un serveur")),
            };
        };
        let reference = server.reference().to_owned();
        use mcp_panel::Act;
        let act = match key {
            // In a session, the statuses again; before it, this server probed again.
            'r' if session => return self.reload_mcps(),
            'r' if status == "connecting" => Act::Nothing,
            'r' => return self.mcp_switch(&reference, false),
            'i' => mcp_panel::auth(&server, &status),
            ' ' => mcp_panel::space(&server, &status, session),
            _ => mcp_panel::remove(&server, &status),
        };
        match act {
            Act::Nothing => {}
            Act::Refuse(said) => self.flash(said),
            Act::SignIn => self.mcp_sign_in(&reference, &server.name, server.user_source()),
            Act::Connect => {
                let deferred = (self.settings.folder.clone(), server.key());
                self.mcps.deferred.remove(&deferred);
                self.mcp_switch(&reference, false);
            }
            Act::Disconnect => self.mcp_switch(&reference, true),
            Act::Enable(enabled) => {
                self.mcps.busy.insert(reference.clone());
                let params = json!({ "name": reference, "enabled": enabled });
                let (opening, scope) = (self.mcps.opening, self.mcp_scope());
                let call = Call::McpEnable {
                    opening,
                    scope,
                    name: reference,
                    enabled,
                };
                self.call(call, "harness_mcp_enable", params);
            }
            Act::Defer(true) => {
                let deferred = (self.settings.folder.clone(), server.key());
                self.mcps.deferred.insert(deferred);
            }
            Act::Defer(false) => {
                let deferred = (self.settings.folder.clone(), server.key());
                self.mcps.deferred.remove(&deferred);
            }
            Act::Remove => self.mcps.panel.removing = Some((reference, server.name)),
        }
    }

    /// A start that creates a task (`params` of `harness_start`) leaves off from its first
    /// turn the servers turned off before the session for this run (`mcpDisabled`, harness
    /// 0.2.30 on): the names of those declarations its engine and the session's folder
    /// give, resolved now. A start in a folder of its own is the same session starting
    /// elsewhere, so it sends the choices of the session's folder; a name its task lacks
    /// is ignored by the harness.
    fn mcp_disabled_at_start(&mut self, params: &mut Value) {
        let engine = params["engine"].as_str().unwrap_or_default();
        let names = self.mcps.disabled_names(engine, &self.settings.folder);
        if !names.is_empty() {
            params["mcpDisabled"] = json!(names);
        }
    }

    /// Connects the task's server `name`, or turns it off (`off`). Before the task, probes
    /// it again: there is no connection to turn off yet.
    fn mcp_switch(&mut self, name: &str, off: bool) {
        let Some(task) = self.task.clone() else {
            let source = self
                .mcps
                .servers
                .iter()
                .flatten()
                .find(|server| server.reference() == name)
                .and_then(|server| server.user_source().map(str::to_owned));
            // A project's declaration: the harness probes only the user's sources.
            return match source {
                Some(source) => {
                    // First in the queue, once: one queued already moves up.
                    let key = (name.to_owned(), Some(source));
                    let queue = &mut self.mcps.queue;
                    queue.retain(|queued| *queued != key);
                    queue.push(key);
                    self.mcp_probe_next();
                }
                None => self.flash(tr!(
                    "the servers connect with the session: send a first message",
                    "les serveurs se connectent avec la session : envoie un premier message"
                )),
            };
        };
        let method = match off {
            true => "harness_mcp_disconnect",
            false => "harness_mcp_connect",
        };
        self.mcps.busy.insert(name.to_owned());
        let params = json!({ "taskId": task, "name": name });
        self.call(Call::McpSwitch(name.to_owned()), method, params);
    }

    /// The next probes of the queue outside a task (`harness_mcp_probe`), [`MCP_PROBES`] at
    /// most at once, while `/mcps` is open: each starts or connects its server as a session
    /// would, and its row shows what it found.
    fn mcp_probe_next(&mut self) {
        while self.mcps.probing.len() < MCP_PROBES && self.task.is_none() && self.mcp_open() {
            let Some(key) = self.mcps.queue.pop() else {
                break;
            };
            if !self.mcps.probing.insert(key.clone()) {
                continue;
            }
            let params = crate::mcp::server_ref(&key.0, key.1.as_deref());
            self.call(
                Call::McpProbe(self.mcps.opening, key),
                "harness_mcp_probe",
                params,
            );
        }
    }

    /// The OAuth sign-in of server `name`: its box opens at once, its page once the harness
    /// gives it. A sign-in still waiting stops first. Before the task, the declaration of
    /// `source`; with one, none: the harness refuses a source with `taskId`.
    fn mcp_sign_in(&mut self, name: &str, label: &str, source: Option<&str>) {
        self.cancel_mcp_login();
        let mut sign_in = SignIn::new(name, label, SignInKind::Mcp);
        self.sign_ins += 1;
        sign_in.attempt = self.sign_ins;
        self.dialog = Some(Dialog::SignIn(sign_in));
        let params = match &self.task {
            Some(task) => json!({ "name": name, "taskId": task }),
            None => crate::mcp::server_ref(name, source),
        };
        // An earlier start still out ends with its own thread, which cancels its login; one
        // whose answer is still on its way here is cancelled now, its late answer dropped.
        if let Some((_, earlier, _)) = self.mcps.start.take() {
            let mut phase = earlier.lock().unwrap_or_else(|e| e.into_inner());
            match *phase {
                McpStart::Asked => *phase = McpStart::Abandoned,
                McpStart::Answered(Some(login)) => {
                    drop(phase);
                    self.mcps.cancelled.insert(login);
                    let params = json!({ "login": login });
                    self.call(Call::McpLoginCancel, "harness_mcp_login_cancel", params);
                }
                McpStart::Answered(None) | McpStart::Abandoned => {}
            }
        }
        let start = Arc::new(std::sync::Mutex::new(McpStart::Asked));
        let (over, done) = std::sync::mpsc::channel();
        self.mcps.start = Some((self.sign_ins, start.clone(), done));
        #[cfg(test)]
        self.sent
            .borrow_mut()
            .push(("harness_mcp_login", params.clone()));
        let Some(daemon) = self.daemon.clone() else {
            return;
        };
        let (tx, attempt) = (self.tx.clone(), self.sign_ins);
        std::thread::spawn(move || {
            let result = daemon.call("harness_mcp_login", params);
            let login = result
                .as_ref()
                .ok()
                .and_then(|login| login["login"].as_u64());
            let mut phase = start.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*phase, McpStart::Abandoned) {
                drop(phase);
                if let Some(login) = login {
                    let _ = daemon.call("harness_mcp_login_cancel", json!({ "login": login }));
                }
            } else {
                *phase = McpStart::Answered(login);
                drop(phase);
                let _ = tx.send(Msg::Reply(Call::McpLogin(attempt), result));
            }
            let _ = over.send(());
        });
    }

    fn cancel_mcp_login(&mut self) {
        if let Some((login, _)) = self.mcps.login.take() {
            let params = json!({ "login": login });
            self.call(Call::McpLoginCancel, "harness_mcp_login_cancel", params);
        }
    }

    /// The box of the MCP sign-in of that attempt, while it is open and has not ended.
    fn mcp_sign_in_box(&mut self, attempt: Option<u32>) -> Option<&mut SignIn> {
        match &mut self.dialog {
            Some(Dialog::SignIn(sign_in))
                if sign_in.kind == SignInKind::Mcp
                    && attempt.is_none_or(|attempt| attempt == sign_in.attempt)
                    && !sign_in.ended =>
            {
                Some(sign_in)
            }
            _ => None,
        }
    }

    /// What the harness answered for `/mcps` and its sign-in.
    fn mcp_answer(&mut self, call: Call, result: Result<Value, String>) {
        match (call, result) {
            // A folder outside any project, or a harness that cannot say: none.
            (
                Call::McpProject(opening, _)
                | Call::McpStatuses(opening)
                | Call::McpOrigins(opening),
                _,
            ) if opening != self.mcps.opening => {}
            // Asked for a folder the session left meanwhile: not this folder's project. The
            // next read asks again for this one.
            (Call::McpProject(_, folder), _) if folder != self.settings.folder => {
                self.mcps.asked = false;
                self.mcps.origins_asked = None;
            }
            (Call::McpProject(_, folder), result) => {
                let project = result
                    .ok()
                    .and_then(|trust| trust["project"].as_str().map(str::to_owned));
                self.mcps.project = Some(project);
                self.mcps.project_folder = Some(folder);
                // In a session the statuses are out already: only the origins follow.
                if self.task.is_some() {
                    let folders = json!({ "folders": [self.settings.folder] });
                    let call = Call::McpOrigins(self.mcps.opening);
                    return self.call(call, "harness_mcp_servers", folders);
                }
                self.mcps.asked = false;
                self.read_mcps();
            }
            // A session's servers have no origin in their statuses: the listing's rows of
            // the engine and of the folder's project give it by name, with the precedence
            // a task applies.
            (Call::McpOrigins(_), Ok(listing)) => {
                self.mcp_forget_other_project();
                let project = self.mcps.project.clone().flatten();
                let engine = self.settings.engine.as_deref().unwrap_or_default();
                let agents = crate::mcp::Agents::Of(engine);
                let rows = crate::mcp::folder_servers(&listing, project.as_deref(), agents);
                self.mcps.origins = rows
                    .into_iter()
                    .filter_map(Server::read)
                    .map(|server| (server.reference().to_owned(), server))
                    .collect();
                let read_for = (self.settings.engine.clone(), self.settings.folder.clone());
                self.mcps.origins_for = Some(read_for);
                if let Some(servers) = self.mcps.servers.take() {
                    let servers = servers
                        .into_iter()
                        .map(|server| self.mcps.with_origin(server));
                    self.mcps.servers = Some(servers.collect());
                }
            }
            (Call::McpOrigins(_), Err(_)) => {}
            (Call::McpJournal(opening), _) if opening != self.mcps.opening => {}
            // The read holds the newest 2000 events of those kinds only (the harness
            // filters by kind, not by method): a list read before stays for the task
            // when the events that held it have left that window.
            (Call::McpJournal(_), Ok(events)) => {
                let journaled = mcp_panel::journal_tools(&events);
                self.mcps.journaled.extend(journaled);
                if let Some(servers) = self.mcps.servers.take() {
                    let servers = servers
                        .into_iter()
                        .map(|server| self.mcps.with_origin(server));
                    self.mcps.servers = Some(servers.collect());
                }
            }
            (Call::McpJournal(_), Err(_)) => {}
            (Call::McpStatuses(_), result) => {
                self.mcps.asked = false;
                // Asked for another engine or before the task: not this panel's, asked again.
                if self.mcps.asked_for != self.mcp_scope() {
                    if self.mcp_open() {
                        self.read_mcps();
                    }
                    return;
                }
                // The engine resolved or the task started since: what was probed is not it.
                if self.mcps.scope != self.mcps.asked_for {
                    self.mcps.scope = self.mcps.asked_for.clone();
                    // Another task's journal is not this one's.
                    self.mcps.journaled.clear();
                    self.mcps.opening += 1;
                    self.mcps.queue.clear();
                    self.mcps.queued = false;
                    self.mcps.probing.clear();
                    self.mcps.probed.clear();
                }
                match result {
                    // The task's statuses are a list; the listing has the user's servers
                    // and the folder's project declarations.
                    Ok(answer) => {
                        let project = self.mcps.project.clone().flatten();
                        let engine = self.settings.engine.as_deref().unwrap_or_default();
                        let agents = crate::mcp::Agents::Of(engine);
                        let rows = match answer.as_array() {
                            Some(rows) => rows.iter().collect(),
                            None => crate::mcp::folder_servers(&answer, project.as_deref(), agents),
                        };
                        let mut servers: Vec<Server> =
                            rows.into_iter().filter_map(Server::read).collect();
                        let listing = answer.is_object() && self.task.is_none();
                        if listing {
                            self.mcps.origins = servers
                                .iter()
                                .map(|server| (server.reference().to_owned(), server.clone()))
                                .collect();
                            let read_for =
                                (self.settings.engine.clone(), self.settings.folder.clone());
                            self.mcps.origins_for = Some(read_for);
                        }
                        for server in &mut servers {
                            match self.mcps.probed.get(&server.key()) {
                                Some(probed) if listing => *server = probed.clone(),
                                None if listing => {
                                    server.tools = self.mcps.found.get(&server.key()).cloned();
                                }
                                _ => *server = self.mcps.with_origin(server.clone()),
                            }
                        }
                        servers.sort_by(|a, b| {
                            (&a.name, &a.source, a.reference()).cmp(&(
                                &b.name,
                                &b.source,
                                b.reference(),
                            ))
                        });
                        servers.dedup_by(|a, b| {
                            a.reference() == b.reference() && a.source == b.source
                        });
                        // Once per opening, before the task: every server the harness may
                        // start, a few at a time; never one turned off or not trusted.
                        // One asked by `r` meanwhile stays first, and none goes twice.
                        if listing && !std::mem::replace(&mut self.mcps.queued, true) {
                            let mcps = &self.mcps;
                            let queue: Vec<McpKey> = servers
                                .iter()
                                .rev()
                                .filter(|server| {
                                    !matches!(server.status.as_str(), "disabled" | "untrusted")
                                })
                                .filter_map(|server| {
                                    let source = server.user_source()?;
                                    Some((server.reference().to_owned(), Some(source.to_owned())))
                                })
                                .filter(|key| {
                                    !mcps.queue.contains(key) && !mcps.probing.contains(key)
                                })
                                .collect();
                            self.mcps.queue.splice(0..0, queue);
                        }
                        self.mcps.servers = Some(servers);
                        self.mcp_probe_next();
                    }
                    Err(error) => {
                        self.mcps.servers.get_or_insert_with(Vec::new);
                        if self.mcp_open() {
                            self.flash(error);
                        }
                    }
                }
            }
            (Call::McpSwitch(name), result) => {
                self.mcps.busy.remove(&name);
                // A server connected or gone: its prompts too.
                self.prompts_read_at = None;
                match result {
                    Ok(status) => {
                        let server = json!({ "status": status });
                        let (status, error) = crate::mcp::status_of(&server);
                        if let Some(server) = self
                            .mcps
                            .servers
                            .iter_mut()
                            .flatten()
                            .find(|server| server.reference() == name)
                        {
                            server.status = status.to_owned();
                            server.error = error.map(str::to_owned);
                        }
                    }
                    Err(error) => self.flash(error),
                }
            }
            (Call::McpProbe(opening, _), _) if opening != self.mcps.opening => {}
            (Call::McpProbe(_, key), result) => {
                self.mcps.probing.remove(&key);
                // A session started meanwhile: its own statuses stand.
                let before_task = self.task.is_none();
                let known = self
                    .mcps
                    .servers
                    .iter_mut()
                    .flatten()
                    .find(|server| server.key() == key)
                    .filter(|_| before_task);
                if let Some(server) = known {
                    match result {
                        Ok(probe) => {
                            let (status, error) = crate::mcp::status_of(&probe);
                            server.status = status.to_owned();
                            server.error = error.map(str::to_owned);
                            server.tools = mcp_panel::tools_of(&probe);
                        }
                        Err(error) => {
                            server.status = "failed".into();
                            server.error = Some(error);
                            server.tools = None;
                        }
                    }
                    if let Some(tools) = &server.tools {
                        self.mcps.found.insert(key.clone(), tools.clone());
                    }
                    self.mcps.probed.insert(key, server.clone());
                }
                self.mcp_probe_next();
            }
            // The harness's own file switched: the row says it at once, the listing read
            // again confirms it, and a server turned on is probed again. An answer of
            // another opening, engine or task (a session resumed meanwhile) changes no row
            // and connects nothing: the file is switched, the next read says so.
            (
                Call::McpEnable {
                    opening,
                    scope,
                    name,
                    enabled,
                },
                result,
            ) => {
                self.mcps.busy.remove(&name);
                if let Err(error) = result {
                    return self.flash(error);
                }
                if opening != self.mcps.opening || scope != self.mcp_scope() {
                    return;
                }
                let key = (name.clone(), Some("user".to_owned()));
                self.mcps.probed.remove(&key);
                self.mcps.queue.retain(|queued| *queued != key);
                if let Some(server) = self
                    .mcps
                    .servers
                    .iter_mut()
                    .flatten()
                    .find(|server| server.key() == key)
                {
                    server.status = if enabled { "pending" } else { "disabled" }.into();
                    server.error = None;
                    server.tools = None;
                }
                if enabled {
                    self.mcp_switch(&name, false);
                }
            }
            (Call::McpAdd(name), Ok(_)) => {
                self.toast(trf!(
                    "MCP server \"{name}\" added",
                    "Serveur MCP « {name} » ajouté"
                ));
                self.reload_mcps();
            }
            (Call::McpRemove(reference, name), Ok(_)) => {
                self.toast(trf!(
                    "MCP server \"{name}\" removed",
                    "Serveur MCP « {name} » retiré"
                ));
                let key = (reference, Some("user".to_owned()));
                if let Some(servers) = &mut self.mcps.servers {
                    servers.retain(|server| server.key() != key);
                }
                self.mcps.probed.remove(&key);
                self.mcps.queue.retain(|queued| *queued != key);
            }
            (Call::McpAdd(_) | Call::McpRemove(..), Err(error)) => self.flash(error),
            (Call::McpLogin(attempt), result) => {
                if self
                    .mcps
                    .start
                    .as_ref()
                    .is_some_and(|(latest, _, _)| *latest == attempt)
                {
                    self.mcps.start = None;
                }
                let login = result
                    .as_ref()
                    .ok()
                    .and_then(|login| login["login"].as_u64());
                // Cancelled already, as its start was replaced: nothing more to do with it.
                if login.is_some_and(|login| self.mcps.cancelled.remove(&login)) {
                    return;
                }
                let Some(sign_in) = self.mcp_sign_in_box(Some(attempt)) else {
                    // Its box closed before the harness answered: nothing waits for it.
                    if let Some(login) = login {
                        let params = json!({ "login": login });
                        self.call(Call::McpLoginCancel, "harness_mcp_login_cancel", params);
                    }
                    return;
                };
                match (result, login) {
                    (Ok(answer), Some(login)) => {
                        let url = answer["url"].as_str().unwrap_or_default().to_owned();
                        sign_in.url = Some(url.clone());
                        let server = sign_in.engine.clone();
                        self.mcps.login = Some((login, server));
                        self.mcps.login_asked = false;
                        self.open_link(&url);
                    }
                    (Ok(_), None) => {
                        sign_in.ended = true;
                        sign_in.error = Some(
                            tr!(
                                "the harness gave no sign-in",
                                "le harness n’a donné aucune connexion"
                            )
                            .to_owned(),
                        );
                    }
                    (Err(error), _) => {
                        sign_in.ended = true;
                        sign_in.error = Some(error);
                    }
                }
            }
            (Call::McpLoginState(login), result) => {
                self.mcps.login_asked = false;
                let Some((_, server)) = self
                    .mcps
                    .login
                    .clone()
                    .filter(|(waiting, _)| *waiting == login)
                else {
                    return;
                };
                let state = match result {
                    Ok(answer) => answer["state"].clone(),
                    // A pasted address the harness refused: said, and the sign-in waits on.
                    Err(error) => {
                        match self.mcp_sign_in_box(None) {
                            Some(sign_in) => sign_in.error = Some(error),
                            None => self.flash(error),
                        }
                        return;
                    }
                };
                match state["status"].as_str() {
                    Some("done") => {
                        self.mcps.login = None;
                        let shown = self.mcp_sign_in_box(None).is_some();
                        self.toast(trf!("signed in to {server}", "connecté à {server}"));
                        // Back to the list, where the server now connects.
                        if shown {
                            self.open_mcps();
                        }
                        if self.task.is_some() {
                            self.mcp_switch(&server, false);
                        }
                    }
                    Some("failed") => {
                        self.mcps.login = None;
                        let error = state["error"].as_str().unwrap_or_default().to_owned();
                        match self.mcp_sign_in_box(None) {
                            Some(sign_in) => {
                                sign_in.ended = true;
                                sign_in.error = Some(error);
                            }
                            None => self.flash(error),
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn open_agents(&mut self) {
        let mut picker = Picker::new(
            PickerKind::Agents,
            tr!("Session sub-agents", "Sous-agents de la session"),
            Vec::new(),
        );
        picker.empty = Some(tr!(
            "no sub-agents in this session",
            "aucun sous-agent dans cette session"
        ));
        self.dialog = Some(Dialog::Picker(picker));
        self.refresh_agents_picker();
    }

    fn worker_coordinator(&self) -> Option<&str> {
        self.past
            .as_ref()
            .and_then(|past| past.coordinator.as_deref())
            .or(self.task.as_deref())
    }

    fn read_workers(&self) {
        if let Some(task) = self.worker_coordinator() {
            self.call(
                Call::Workers(task.to_owned()),
                "harness_workers",
                json!({ "taskId": task }),
            );
        }
    }

    fn open_workers(&mut self) {
        if !self.supports("workersProtocol") {
            return self.flash(crate::workers_unavailable());
        }
        if self.task.is_none() {
            return self.flash(if self.settings.workers {
                tr!("Workers requested for the next session", "Travailleurs demandés pour la prochaine session")
            } else {
                tr!("Start with --workers to enable writing workers", "Lance orcli avec --workers pour activer les travailleurs qui modifient le code")
            });
        }
        let mut picker = Picker::new(
            PickerKind::Workers,
            tr!("Workers", "Travailleurs"),
            Vec::new(),
        );
        picker.empty = Some(tr!("Reading workers…", "Lecture des travailleurs…"));
        self.dialog = Some(Dialog::Picker(picker));
        self.read_workers();
    }

    fn show_workers(&mut self, view: &Value) {
        let current = self.task.as_deref();
        let parent = self
            .past
            .as_ref()
            .and_then(|past| past.coordinator.as_deref());
        let Some(Dialog::Picker(picker)) = &mut self.dialog else {
            return;
        };
        if picker.kind != PickerKind::Workers {
            return;
        }
        let mut choices = Vec::new();
        if let Some(parent) = parent {
            choices.push(Choice::new(
                parent,
                tr!("Coordinator", "Coordinateur"),
                parent,
            ));
        }
        for worker in view["workers"].as_array().into_iter().flatten() {
            let Some(id) = worker["taskId"].as_str() else {
                continue;
            };
            if current == Some(id) {
                continue;
            }
            let state = match worker["state"].as_str() {
                Some("starting") => tr!("Starting", "Démarrage"),
                Some("working") => tr!("Working", "En cours"),
                Some("queued") => tr!("Queued", "En attente"),
                Some("waiting_for_user") => tr!("Waiting for you", "Attend ta réponse"),
                Some("done") => tr!("Done", "Terminé"),
                Some("failed") => tr!("Failed", "Échec"),
                Some("interrupted") => tr!("Interrupted", "Interrompu"),
                _ => tr!("Unknown state", "État inconnu"),
            };
            let mut hint = format!("{state} · {id}");
            for detail in ["detail", "checkpoint"]
                .into_iter()
                .filter_map(|field| worker[field].as_str())
            {
                hint.push_str(" · ");
                hint.push_str(detail);
            }
            choices.push(Choice::new(
                id,
                worker["title"]
                    .as_str()
                    .filter(|title| !title.is_empty())
                    .unwrap_or(id),
                &hint,
            ));
        }
        if let Some(plan) = view.get("plan").filter(|plan| plan.is_object()) {
            if let Some(holds) = plan["holds"].as_array() {
                for hold in holds {
                    let Some(node) = hold["node"].as_str() else {
                        continue;
                    };
                    let reason = hold["reason"].as_str().unwrap_or_default();
                    choices.push(Choice::new(":hold", node, reason));
                }
            }
            if plan["paused"] == true {
                choices.push(Choice::new(
                    ":resume",
                    tr!("Resume plan", "Reprendre le plan"),
                    "",
                ));
            } else {
                choices.push(Choice::new(
                    ":pause",
                    tr!("Pause plan", "Mettre le plan en pause"),
                    "",
                ));
            }
            choices.push(Choice::new(
                ":stop",
                tr!("Stop plan", "Arrêter le plan"),
                "",
            ));
        }
        picker.empty = Some(if view["enabled"] == true {
            tr!(
                "No workers launched yet",
                "Aucun travailleur lancé pour le moment"
            )
        } else {
            tr!(
                "Workers are off in this session",
                "Les travailleurs sont désactivés dans cette session"
            )
        });
        let selected = picker.chosen().map(|choice| choice.id);
        picker.choices = choices;
        picker.selected = selected
            .and_then(|id| picker.visible().iter().position(|choice| choice.id == id))
            .unwrap_or(0);
    }

    fn pick_worker(&mut self, id: String) {
        if id == ":hold" {
            return self.open_workers();
        }
        if let Some(action) = id.strip_prefix(':') {
            if let Some(task) = self.worker_coordinator().map(str::to_owned) {
                self.call(
                    Call::WorkerPlan(task.clone()),
                    "harness_plan_control",
                    json!({ "taskId": task, "action": action }),
                );
            }
        } else if self.halting
            || self.pending_send.is_some()
            || !self.queued.is_empty()
            || self.steering.is_some()
        {
            self.flash(tr!(
                "Finish sending your queued messages first",
                "Attends l’envoi de tes messages en attente"
            ));
        } else {
            self.settings.resume = Some(Resume::Id(id));
            self.list_sessions();
        }
    }

    pub fn agent_interrupt_target(&self, id: &str) -> Option<(&str, u64)> {
        let task = self.task.as_deref()?;
        if !self.supports("agentInterruptProtocol")
            || self.halting
            || !(self.busy
                || self
                    .states
                    .get(task)
                    .is_some_and(|state| state == "running"))
        {
            return None;
        }
        let mut turn = None;
        for step in self.transcript.agent_steps().filter(|step| step.id == id) {
            match step.step.as_str() {
                "started" => turn = step.turn,
                "finished" if step.turn == turn => turn = None,
                _ => {}
            }
        }
        Some((task, turn?))
    }

    fn confirm_interrupt_agent(&mut self) {
        let Some(Dialog::Picker(picker)) = &self.dialog else {
            return;
        };
        let Some(choice) = picker.chosen() else {
            return;
        };
        let Some((task, turn)) = self.agent_interrupt_target(&choice.id) else {
            return;
        };
        let task = task.to_owned();
        let label = choice.label;
        if let Some(Dialog::Picker(picker)) = self.dialog.take() {
            self.dialog = Some(Dialog::Confirm {
                title: tr!("Interrupt sub-agent?", "Interrompre le sous-agent ?"),
                message: trf!("Stop {label}?", "Arrêter {label} ?"),
                picker: Some(picker),
                action: Confirmation::InterruptAgent {
                    task,
                    turn,
                    agent: choice.id,
                },
            });
        }
    }

    fn refresh_agents_picker(&mut self) {
        let Some(Dialog::Picker(picker)) = &mut self.dialog else {
            return;
        };
        if picker.kind != PickerKind::Agents {
            return;
        }
        let previous = picker.chosen();
        let mut groups = Vec::<(
            &transcript::AgentStep,
            &transcript::AgentStep,
            Option<&transcript::AgentStep>,
        )>::new();
        let mut ids = HashMap::new();
        for step in self
            .transcript
            .agent_steps()
            .filter(|step| !step.id.is_empty())
        {
            let index = *ids.entry(&step.id).or_insert(groups.len());
            if index == groups.len() {
                groups.push((step, step, None));
            }
            let (first, last, finished) = &mut groups[index];
            if step.step == "started" {
                *first = step;
            }
            *last = step;
            if step.step == "finished" {
                *finished = Some(step);
            }
        }
        picker.choices = groups
            .into_iter()
            .map(|(first, last, finished)| {
                let engine = if first.engine.is_empty() {
                    "…"
                } else {
                    &first.engine
                };
                let label = format!("{} · {engine}", first.name);
                let hint = format!(
                    "{} · {}",
                    transcript::agent_state(finished),
                    transcript::step_said(last)
                );
                Choice::new(&first.id, &label, &hint)
            })
            .collect();
        if let Some(previous) = previous {
            picker.selected = picker
                .visible()
                .iter()
                .position(|choice| choice.id == previous.id)
                .unwrap_or(0);
        }
    }

    fn agent_key(&mut self, action: Option<KeyAction>) {
        if action == Some(KeyAction::Cancel) {
            if let Some(Dialog::Agent { picker, .. }) = self.dialog.take() {
                self.dialog = Some(Dialog::Picker(picker));
                self.refresh_agents_picker();
            }
            return;
        }
        let Some(Dialog::Agent { offset, .. }) = &mut self.dialog else {
            return;
        };
        let (first, last, page) = self.drawn.borrow().agent_scroll;
        let next = match action {
            Some(KeyAction::Up) => first.saturating_sub(1),
            Some(KeyAction::Down) => first.saturating_add(1),
            Some(KeyAction::PageUp) => first.saturating_sub(page),
            Some(KeyAction::PageDown) => first.saturating_add(page),
            Some(KeyAction::Home) => 0,
            Some(KeyAction::End) => last,
            _ => return,
        };
        *offset = (next < last).then_some(next);
    }

    fn open_commands(&mut self, filter: String) {
        let mut choices: Vec<_> = dialog::commands()
            .into_iter()
            .filter(|(id, _, _)| self.command_available(id))
            .map(|(id, label, hint)| Choice::new(id, label, &self.keys.command_hint(id, hint)))
            .collect();
        choices.extend(
            self.custom_commands()
                .into_iter()
                .map(|(name, command)| command.choice(&name)),
        );
        let mut picker = Picker::new(PickerKind::Command, tr!("Commands", "Commandes"), choices);
        picker.filter = filter;
        self.dialog = Some(Dialog::Picker(picker));
    }

    fn export(&mut self, args: &str) -> bool {
        let Some(task) = &self.task else {
            self.flash(tr!("no session to export", "aucune session à exporter"));
            return false;
        };
        let local;
        let folder = if self.ssh_host().is_some() {
            local = match std::env::current_dir() {
                Ok(folder) => folder,
                Err(error) => {
                    self.flash(trf!("current folder: {error}", "dossier courant : {error}"));
                    return false;
                }
            };
            &local
        } else {
            &self.settings.folder
        };
        match super::export::Export::parse(args, task, folder) {
            Ok(export) => {
                self.exports += 1;
                self.call(
                    Call::Export(self.exports, export),
                    "harness_transcript",
                    json!({ "taskId": task }),
                );
                true
            }
            Err(error) => {
                self.flash(error);
                false
            }
        }
    }

    fn open_review(&mut self) {
        let choices = vec![
            Choice::new(
                "working",
                tr!("Uncommitted changes", "Changements non commités"),
                "",
            ),
            Choice::new(
                "base",
                tr!(
                    "Changes against a base branch",
                    "Changements par rapport à une branche"
                ),
                "",
            ),
            Choice::new("commit", tr!("One commit", "Un commit"), ""),
            Choice::new(
                "custom",
                tr!("Custom instructions", "Consignes personnalisées"),
                "",
            ),
        ];
        self.dialog = Some(Dialog::Picker(Picker::new(
            PickerKind::Review,
            tr!("Select a review scope", "Choisir le périmètre de la revue"),
            choices,
        )));
    }

    fn review_refs(&mut self, kind: PickerKind) {
        let (title, args): (_, &[_]) = match kind {
            PickerKind::ReviewBase => (
                tr!("Base branch", "Branche de base"),
                &[
                    "for-each-ref",
                    "--format=%(refname:short)",
                    "refs/heads",
                    "refs/remotes",
                ],
            ),
            _ => (
                tr!("Recent commits", "Commits récents"),
                &["log", "-50", "--format=%H%x09%h%x09%s"],
            ),
        };
        let mut picker = Picker::new(kind, title, Vec::new());
        picker.empty = Some(tr!(
            "reading Git references…",
            "lecture des références Git…"
        ));
        self.dialog = Some(Dialog::Picker(picker));
        self.review_reads += 1;
        let read = self.review_reads;
        let folder = self.settings.folder.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = std::process::Command::new("git")
                .args(args)
                .current_dir(folder)
                .output()
                .map_err(|error| error.to_string())
                .and_then(|output| {
                    if output.status.success() {
                        Ok(json!(String::from_utf8_lossy(&output.stdout)))
                    } else {
                        Err(String::from_utf8_lossy(&output.stderr)
                            .trim_end()
                            .to_owned())
                    }
                });
            let _ = tx.send(Msg::Reply(Call::ReviewChoices(read, kind), result));
        });
    }

    fn run_review(&mut self, scope: &str) {
        self.send_command_prompt(crate::review::prompt(scope), Some(PLAN));
    }

    fn toggle_session_preview(&mut self) {
        let Some(Dialog::Picker(picker)) = &self.dialog else {
            return;
        };
        let Some(choice) = picker.chosen() else {
            return;
        };
        if self
            .session_preview
            .as_ref()
            .is_some_and(|(id, _)| *id == choice.id)
        {
            self.session_preview = None;
            return;
        }
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.call(
            Call::SessionPreview(choice.id.clone(), self.preview_generation),
            "harness_transcript",
            json!({ "taskId": choice.id }),
        );
        self.session_preview = Some((choice.id, sessions::Preview::Loading));
    }

    fn open_rename(&mut self, task: String, title: String, picker: Option<Picker>) {
        let mut input = Editor::default();
        input.set(title);
        self.dialog = Some(Dialog::Rename {
            task,
            input,
            picker,
            error: None,
            saving: false,
        });
    }

    /// Returns true while a daemon save is pending.
    fn save_title(&mut self, task: &str, title: &str) -> Result<bool, String> {
        let title = title.trim();
        if title.is_empty() || title.chars().any(char::is_control) {
            return Err(
                tr!("enter a title on one line", "saisis un titre sur une ligne").to_owned(),
            );
        }
        if self.daemon_session_metadata() {
            self.call(
                Call::SessionTitle(task.to_owned()),
                "harness_session_title_set",
                json!({ "taskId": task, "title": title }),
            );
            return Ok(true);
        }
        let Some(path) = &self.titles_path else {
            return Err(tr!(
                "orcli’s data folder is unavailable",
                "le dossier de données de orcli est indisponible"
            )
            .to_owned());
        };
        sessions::rename(path, task, title).map_err(|error| {
            trf!(
                "could not save the title: {error}",
                "impossible d’enregistrer le titre : {error}"
            )
        })?;
        self.display_title(task, title);
        Ok(false)
    }

    fn display_title(&mut self, task: &str, title: &str) {
        if self.task.as_deref() == Some(task) {
            self.title = Some(title.to_owned());
        }
        for past in self.all_sessions.iter_mut().chain(&mut self.sessions) {
            if past.id == task {
                past.title = title.to_owned();
            }
        }
    }

    fn session_metadata_changed(&mut self, event: &Value) {
        let Some(task) = event["taskId"].as_str() else {
            return;
        };
        self.metadata_epoch += 1;
        self.session_metadata
            .entry(task.to_owned())
            .or_default()
            .update(event);
        if let Some(title) = event["title"].as_str() {
            self.display_title(task, title);
        }
        self.refresh_session_picker();
    }

    fn refresh_session_picker(&mut self) {
        let picker = match &self.dialog {
            Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Session => picker,
            Some(Dialog::Rename {
                picker: Some(picker),
                ..
            }) => picker,
            _ => return,
        };
        let filter = picker.filter.clone();
        let tree = picker.session_tree;
        let selected = picker.chosen();
        let index = picker.selected;
        self.sort_sessions();
        let mut picker = self.session_picker_layout(filter, tree);
        let visible = picker.visible();
        picker.selected = selected
            .and_then(|choice| visible.iter().position(|row| row.id == choice.id))
            .unwrap_or_else(|| index.min(visible.len().saturating_sub(1)));
        match &mut self.dialog {
            Some(Dialog::Rename {
                picker: previous, ..
            }) => *previous = Some(picker),
            _ => self.dialog = Some(Dialog::Picker(picker)),
        }
        self.read_older_if_needed();
    }

    fn finish_rename(&mut self, task: &str) {
        if let Some(Dialog::Rename { task: open, .. }) = &self.dialog {
            if open == task {
                self.refresh_session_picker();
                if let Some(Dialog::Rename { picker, .. }) = &mut self.dialog {
                    self.dialog = picker.take().map(Dialog::Picker);
                }
            }
        }
        self.toast(tr!("session renamed", "session renommée"));
    }

    fn rename_key(&mut self, action: Option<KeyAction>, key: KeyEvent) {
        use KeyAction::*;
        let Some(Dialog::Rename {
            task,
            input,
            picker,
            error,
            saving: false,
        }) = &mut self.dialog
        else {
            return;
        };
        match action {
            Some(Cancel) => {
                self.dialog = picker.take().map(Dialog::Picker);
            }
            Some(Submit) => {
                let (task, title) = (task.clone(), input.text().to_owned());
                match self.save_title(&task, &title) {
                    Ok(false) => self.finish_rename(&task),
                    Ok(true) => {
                        if let Some(Dialog::Rename { error, saving, .. }) = &mut self.dialog {
                            *saving = true;
                            *error = None;
                        }
                    }
                    Err(reason) => {
                        if let Some(Dialog::Rename { error, .. }) = &mut self.dialog {
                            *error = Some(reason);
                        }
                    }
                }
            }
            _ => edit_line(input, error, action, key),
        }
    }

    fn new_session(&mut self, close: bool) {
        self.cancel_range_send();
        if let Some(previous) = self.project_system.take() {
            let current = config::project_system(&self.settings.folder);
            if previous != current {
                self.drop_prepared();
            }
            self.project_system = Some(current);
        }
        self.engine_switch = None;
        self.previous_engine = None;
        if let Some(task) = self.task.take() {
            if close {
                self.call(Call::Close, "harness_close", json!({ "taskId": task }));
            }
            // Without a project, the new session gets a folder of its own too.
            if let Some(own) = self.own_folder.clone().filter(|own| own.task == task) {
                self.work_alone(own.reason);
            }
        }
        // A turn stopped on the task left behind ends there: its idle no longer
        // concerns this session, whose messages go at once.
        self.halting = false;
        self.compact_requested = false;
        self.compacting_since = None;
        self.task_instance = None;
        self.worktree = None;
        self.worktree_reading = false;
        self.task_creation_read = false;
        self.extra_directories.clear();
        self.goal = Value::Null;
        self.goal_mutating = false;
        self.goal_show = false;
        self.transcript = Transcript::default();
        self.title = None;
        self.activity = Activity::default();
        self.activity_events.clear();
        self.context_after = 0;
        self.turn_seq = 0;
        self.turn_sent_ms = 0;
        self.reset_turn_edits();
        self.cards.clear();
        self.forget_asked();
        // The input keeps its text and its images together for the new session.
        (self.past, self.closed) = (None, false);
        self.turns = 0;
        self.reading = ReadingPosition::default();
        self.find = None;
        // A new session: where it goes is read again, its model list follows.
        if let Some(engine) = self.settings.engine.clone() {
            self.refresh_login(&engine);
        }
        self.sync_models();
    }

    fn command(&mut self, id: &str) {
        self.dialog = None;
        if self.deleting_active() && id != "quit" {
            return self.flash(Self::delete_in_progress());
        }
        match id {
            "new" | "review" if self.ssh_host().is_some() => self.flash(tr!(
                "Use /resume to choose an existing SSH session",
                "Utilise /reprendre pour choisir une session SSH existante"
            )),
            "new" | "resume" | "fork" if self.shell_pending.is_some() => self.flash(tr!(
                "Waiting for the shell command…",
                "En attente de la commande shell…"
            )),
            "new" | "resume" | "fork" if self.steering.is_some() => self.flash(tr!(
                "Waiting for the turn to receive the follow-up…",
                "En attente de la réponse du tour au message…"
            )),
            "new" if self.busy => self.flash(busy()),
            "new" => self.new_session(true),
            "delete" => self.current_delete(),
            "place" => self.open_place(),
            "add-dir" => {
                self.add_directory("");
            }

            "engine" if self.task.is_some() && !self.can_switch_engine() => self.flash(busy()),
            "engine" => {
                // Every engine the harness announced: one that is off or not signed in
                // says so, rather than missing from the list.
                self.dialog = Some(Dialog::Picker(Picker::new(
                    PickerKind::Engine,
                    tr!("Engine", "Moteur"),
                    self.engine_choices(),
                )));
            }
            "model"
                if self.settings.engine.as_deref() == Some(OPENROUTER) && !self.bash_harness =>
            {
                self.open_openrouter();
            }
            "model" => {
                let mut picker = Picker::new(PickerKind::Model, tr!("Model", "Modèle"), Vec::new());
                picker.empty = Some(tr!("Loading models…", "Chargement des modèles…"));
                self.dialog = Some(Dialog::Picker(picker));
                self.refresh_model_picker();
            }
            "effort" => {
                if !self.open_efforts() {
                    self.flash(tr!(
                        "this model has no reasoning effort to choose",
                        "ce modèle n’a pas d’effort de raisonnement à choisir"
                    ));
                }
            }
            "speed" => {
                let Some(tier) = self.fast_tier() else {
                    return self.flash(tr!(
                        "this model has no fast tier",
                        "ce modèle ne propose pas de vitesse rapide"
                    ));
                };
                let choices = vec![
                    Choice::new("standard", tr!("Standard", "Standard"), ""),
                    Choice::new(
                        "fast",
                        tr!("Fast", "Rapide"),
                        tier["description"].as_str().unwrap_or_default(),
                    ),
                ];
                let mut picker = Picker::new(
                    PickerKind::Speed,
                    tr!("Model speed", "Vitesse du modèle"),
                    choices,
                );
                picker.selected = usize::from(self.speed_fast == Some(true));
                self.dialog = Some(Dialog::Picker(picker));
            }
            "mode" => {
                self.dialog = Some(Dialog::Picker(Picker::new(
                    PickerKind::Mode,
                    tr!("Permission mode", "Mode de permissions"),
                    dialog::modes(self.bash_harness)
                        .into_iter()
                        .map(|(id, label, hint)| Choice::new(id, label, hint))
                        .collect(),
                )));
            }
            "apply" => match &self.task {
                Some(task) if !self.busy => self.call(
                    Call::Apply,
                    "harness_apply_changes",
                    json!({ "taskId": task }),
                ),
                Some(_) => self.flash(tr!(
                    "a turn is running: wait for its end to apply",
                    "un tour est en cours : attends sa fin pour appliquer"
                )),
                None => self.flash(tr!(
                    "no task in this session",
                    "aucune tâche dans cette session"
                )),
            },
            "resume" if self.busy => self.flash(busy()),
            "resume" => {
                self.sessions_modal = false;
                self.settings.resume = Some(Resume::Pick {
                    all: self.ssh_host().is_some(),
                });
                self.list_sessions();
            }
            "details" => self.expanded = !self.expanded,
            "sidebar" => self.toggle_sidebar(),
            // `[stop]` on the status line: as esc stops a turn.
            "stop" => self.stop(),
            // `[↓]` on the status line: back to the end of the conversation, as ctrl+end.
            "follow" => self.follow_conversation(),
            "plan" => self.toggle_plan(),
            "goal" => self.goal_command(""),
            "btw" => self.side_question(""),
            "vim" => {
                let enabled = self.settings.chrome.vim != Some(true);
                self.settings.chrome.vim = Some(enabled);
                self.vim_normal = false;
                self.vim_operator = None;
                self.toast(if enabled {
                    tr!("Vim composer enabled", "Saisie Vim activée")
                } else {
                    tr!("Vim composer disabled", "Saisie Vim désactivée")
                });
            }
            "skills" => self.open_skills(None),
            "agents" => self.open_agents(),
            "workers" => self.open_workers(),
            "rules" => self.open_rules(),
            "init" => self.send_command_prompt(INIT_PROMPT.into(), None),
            "review" => self.open_review(),
            "lang" => self.open_languages(),
            "config" => {
                let hint = if self.settings.chrome.show_composer_context() {
                    tr!("On · Select to hide", "Activé · Choisir pour masquer")
                } else {
                    tr!("Off · Select to show", "Désactivé · Choisir pour afficher")
                };
                self.dialog = Some(Dialog::Picker(Picker::new(
                    PickerKind::Config,
                    tr!("Settings", "Réglages"),
                    vec![Choice::new(
                        "composer_context",
                        tr!("Composer context", "Contexte dans la saisie"),
                        hint,
                    )],
                )));
            }
            "theme" => {
                let mut choices = vec![
                    Choice::new("auto", tr!("Automatic", "Automatique"), ""),
                    Choice::new("dark", tr!("Dark", "Sombre"), ""),
                    Choice::new("light", tr!("Light", "Clair"), ""),
                ];
                if let Some(user) = &self.settings.user {
                    choices.extend(theme::names(user).into_iter().map(|name| {
                        Choice::new(&name, &name, tr!("user theme", "thème utilisateur"))
                    }));
                }
                let active = self
                    .settings
                    .chrome
                    .theme
                    .as_ref()
                    .map_or("auto", theme::Preference::name);
                let mut picker = Picker::new(PickerKind::Theme, tr!("Theme", "Thème"), choices);
                picker.selected = picker
                    .choices
                    .iter()
                    .position(|choice| choice.id == active)
                    .unwrap_or_default();
                self.dialog = Some(Dialog::Picker(picker));
            }
            "density" => {
                let choices = chrome::Density::ALL
                    .iter()
                    .map(|density| Choice::new(density.id(), density.name(), density.description()))
                    .collect();
                let mut picker = Picker::new(
                    PickerKind::Density,
                    tr!("Tool density", "Densité des outils"),
                    choices,
                );
                let current = self.settings.chrome.density.unwrap_or_default();
                picker.selected = chrome::Density::ALL
                    .iter()
                    .position(|density| *density == current)
                    .unwrap_or_default();
                self.dialog = Some(Dialog::Picker(picker));
            }
            "login" => self.open_login(),
            "logout" => self.open_logout(),
            "doctor" => self.open_doctor(),
            "update" => self.start_update(),
            "status" => self.open_status(),
            "mcp" | "mcps" => self.open_mcps(),
            "ps" => self.open_command_report(super::reports::Kind::Jobs),
            "editor" => self.open_editor(),
            "find" => self.open_find(),
            "diff" => self.open_diff(None),
            "fork" => self.open_fork(),
            "undo" => self.edit_turn(false, false),
            "redo" => self.edit_turn(true, false),
            "compact" => self.compact(),
            "rename" => match self.task.clone() {
                Some(task) => self.open_rename(task, self.title.clone().unwrap_or_default(), None),
                None => self.flash(tr!(
                    "no task in this session",
                    "aucune tâche dans cette session"
                )),
            },
            "copy" => self.copy_answer(false),
            "export" => {
                self.export("");
            }
            "help" => self.dialog = Some(Dialog::Help(Default::default())),
            "quit" => self.quit = true,
            _ => {}
        }
    }

    fn toggle_sidebar(&mut self) {
        if self.drawn.borrow().columns < super::view::WIDE {
            self.sidebar_overlay = !self.sidebar_overlay;
            self.hover = None;
            self.clear_screen_selection();
            self.drag = None;
        } else {
            self.sidebar_hidden = !self.sidebar_hidden;
            self.keep(|kept| kept["sidebar"] = json!(!self.sidebar_hidden));
        }
    }

    /// The names of the skills and agents known: a `$name` of them is drawn in blue.
    pub fn mention_names(&self) -> Vec<String> {
        match &self.catalog {
            Catalog::Loaded(entries) => entries.iter().map(|entry| entry.name.clone()).collect(),
            _ => Vec::new(),
        }
    }

    fn dialog_key(&mut self, key: KeyEvent, raw: KeyEvent, action: Option<KeyAction>) {
        match self.dialog {
            Some(Dialog::Arguments(_)) => return self.arguments_key(action, raw),
            Some(Dialog::Find) => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL) && !paste::altgr(&key);
                return self.find_key(key, ctrl);
            }
            Some(Dialog::LoadingSessions) => {
                if action == Some(KeyAction::Cancel) {
                    self.cancel_session_listing();
                }
                return;
            }
            Some(Dialog::CheckingLogin { .. }) => {
                if action == Some(KeyAction::Cancel) {
                    self.dialog = None;
                }
                return;
            }
            Some(Dialog::Notice { .. }) => {
                if matches!(action, Some(KeyAction::Cancel | KeyAction::Submit)) {
                    self.dialog = None;
                }
                return;
            }
            _ => {}
        }
        if let Some(Dialog::Reader(reader)) = &mut self.dialog {
            match reader.key(action, raw) {
                reader::Outcome::Stay => {}
                // Back to the conversation, the focus where it was.
                reader::Outcome::Close => self.dialog = None,
                reader::Outcome::Quote => {
                    let text = reader.text.clone();
                    self.dialog = None;
                    self.insert_quote(&text);
                    self.leave_focus();
                }
            }
            return;
        }
        if matches!(self.dialog, Some(Dialog::ConfirmUndo)) {
            match action {
                Some(KeyAction::Cancel) => self.dialog = None,
                Some(KeyAction::Submit) => {
                    self.dialog = None;
                    self.edit_turn(false, true);
                }
                _ => {}
            }
            return;
        }
        if matches!(self.dialog, Some(Dialog::Agent { .. })) {
            return self.agent_key(action);
        }
        if let Some(Dialog::Diff(viewer)) = &mut self.dialog {
            if action == Some(KeyAction::Cancel) {
                self.dialog = None;
            } else if let Some(action) = action {
                viewer.key(action);
            }
            return;
        }
        if matches!(self.dialog, Some(Dialog::Rename { .. })) {
            return self.rename_key(action, raw);
        }
        if self.sessions_key(action) {
            return;
        }
        if matches!(self.dialog, Some(Dialog::SignIn(_))) {
            return self.sign_in_key(key);
        }
        if self.mcp_open() {
            return self.mcp_key(key, action);
        }
        if matches!(self.dialog, Some(Dialog::Report(_))) {
            return self.report_key(action);
        }
        if matches!(self.dialog, Some(Dialog::DenialNote { .. })) {
            return self.denial_note_key(action, key);
        }
        if matches!(self.dialog, Some(Dialog::PlanNote { .. })) {
            return self.plan_note_key(action, key);
        }
        if matches!(self.dialog, Some(Dialog::Confirm { .. })) {
            return self.confirm_key(action);
        }
        if action == Some(KeyAction::AgentInterrupt) {
            return self.confirm_interrupt_agent();
        }
        if matches!(&self.dialog, Some(Dialog::Picker(picker)) if picker.inline) {
            return self.menu_key(key, raw);
        }
        if action == Some(KeyAction::ModelFavorite)
            && matches!(&self.dialog, Some(Dialog::Picker(picker))
                if matches!(picker.kind, PickerKind::Model | PickerKind::OpenRouterModels))
        {
            if let Some(Dialog::Picker(mut picker)) = self.dialog.take() {
                let engine = match picker.kind {
                    PickerKind::OpenRouterModels => Some(OPENROUTER.to_owned()),
                    _ => self.settings.engine.clone(),
                };
                if let (Some(engine), Some(choice)) = (
                    engine,
                    picker.chosen().filter(|choice| !choice.id.is_empty()),
                ) {
                    let favorite = self.toggle_favorite(&engine, &choice.id);
                    if picker.kind == PickerKind::OpenRouterModels {
                        if let Some(row) = picker.choices.iter_mut().find(|row| row.id == choice.id)
                        {
                            row.favorite = favorite;
                        }
                    } else {
                        picker.choices = self.model_choices(!picker.model_argument);
                    }
                    picker.selected = picker
                        .visible()
                        .iter()
                        .position(|row| row.id == choice.id)
                        .unwrap_or_default();
                }
                self.dialog = Some(Dialog::Picker(picker));
            }
            return;
        }
        // In the list of skills and agents, or of files, Tab takes the one selected, as
        // Enter does.
        let is_skill_list = matches!(&self.dialog, Some(Dialog::Picker(picker))
            if matches!(picker.kind, PickerKind::Skill | PickerKind::File));
        let key = match (key.code, is_skill_list) {
            (KeyCode::Tab, true) => KeyEvent::new(KeyCode::Enter, key.modifiers),
            _ => key,
        };
        if matches!(self.dialog, Some(Dialog::Help(_))) {
            return super::help::key(self, key, action);
        }
        let Some(Dialog::Picker(picker)) = &mut self.dialog else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.leave_picker(),
            KeyCode::Left
                if picker.back.is_some()
                    || matches!(
                        picker.kind,
                        PickerKind::ReviewBase
                            | PickerKind::ReviewCommit
                            | PickerKind::ReviewCustom
                    ) =>
            {
                self.leave_picker()
            }
            KeyCode::Up => picker.step(false),
            KeyCode::Down
                if picker.kind == PickerKind::Session && self.sessions_before.is_some() =>
            {
                picker.step_within(true);
            }
            KeyCode::Down | KeyCode::Tab => picker.step(true),
            KeyCode::PageUp => (0..10).for_each(|_| picker.step_within(false)),
            KeyCode::PageDown => (0..10).for_each(|_| picker.step_within(true)),
            KeyCode::Backspace if picker.filter.is_empty() => self.leave_picker(),
            KeyCode::Backspace => picker.erase(),
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL) || paste::altgr(&key) =>
            {
                picker.type_char(ch)
            }
            KeyCode::Enter if picker.kind == PickerKind::ReviewCustom => {
                let scope = picker.filter.trim().to_owned();
                if !scope.is_empty() {
                    self.dialog = None;
                    self.run_review(&scope);
                }
            }
            KeyCode::Enter => {
                if picker.kind == PickerKind::Logout {
                    return self.confirm_logout();
                }
                if picker.kind == PickerKind::Rules {
                    return self.confirm_revoke_rule();
                }
                if picker.kind == PickerKind::Agents {
                    if let Some(choice) = picker.chosen() {
                        if let Some(Dialog::Picker(picker)) = self.dialog.take() {
                            self.dialog = Some(Dialog::Agent {
                                id: choice.id,
                                picker,
                                offset: None,
                            });
                        }
                    }
                    return;
                }
                let (kind, chosen) = (picker.kind, picker.chosen());
                if kind == PickerKind::OpenRouterModels {
                    if let Some(choice) = chosen {
                        self.pick(kind, choice);
                    }
                    return;
                }
                if kind == PickerKind::EndpointModels {
                    if let (Some(choice), Some(catalog)) = (chosen, picker.endpoint_models.take()) {
                        self.dialog = None;
                        self.select_endpoint_model(catalog, choice.id);
                    }
                    return;
                }
                if chosen.is_none()
                    && (!picker.filter.is_empty()
                        || matches!(
                            kind,
                            PickerKind::Model
                                | PickerKind::Endpoints
                                | PickerKind::ReviewBase
                                | PickerKind::ReviewCommit
                        ))
                {
                    return;
                }
                let title = picker.title;
                let model_argument = picker.model_argument;
                let back = picker.back.take();
                self.dialog = None;
                if let Some(choice) = chosen {
                    let back = if kind == PickerKind::Command {
                        Some(choice.id.clone())
                    } else {
                        back
                    };
                    if model_argument {
                        self.set_model(choice.id);
                    } else if matches!(
                        kind,
                        PickerKind::Config | PickerKind::Theme | PickerKind::Density
                    ) {
                        self.flash = None;
                        self.pick(kind, choice);
                        self.show_command_error(title);
                    } else {
                        self.pick(kind, choice);
                    }
                    // A list the palette opened, or the one that follows it (a model's
                    // effort), leads back to the palette.
                    if let Some(Dialog::Picker(next)) = &mut self.dialog {
                        if next.kind != PickerKind::Session {
                            next.back = back;
                        }
                    }
                }
            }
            _ => {}
        }
        if matches!(
            key.code,
            KeyCode::Down | KeyCode::PageDown | KeyCode::Char(_) | KeyCode::Backspace
        ) {
            self.read_older_if_needed();
        }
    }

    fn pick(&mut self, kind: PickerKind, choice: Choice) {
        match kind {
            PickerKind::Command => {
                if let Some(name) = choice.id.strip_prefix("custom:") {
                    self.run_custom(name, "");
                } else if choice.id.starts_with("mcp:") {
                    self.open_slash_choice(&choice);
                } else {
                    self.command(&choice.id);
                }
            }
            PickerKind::Copy => self.copied(choice.id),
            PickerKind::Fork => self.fork(&choice),
            PickerKind::Agents | PickerKind::Rules | PickerKind::Logout => {}
            PickerKind::Workers => self.pick_worker(choice.id),
            PickerKind::Review => match choice.id.as_str() {
                "working" => {
                    self.run_review("Uncommitted changes: staged, unstaged and untracked files.")
                }
                "base" => self.review_refs(PickerKind::ReviewBase),
                "commit" => self.review_refs(PickerKind::ReviewCommit),
                _ => {
                    let mut picker = Picker::new(
                        PickerKind::ReviewCustom,
                        tr!("Custom instructions", "Consignes personnalisées"),
                        Vec::new(),
                    );
                    picker.empty = Some(tr!("What should be reviewed?", "Que faut-il examiner ?"));
                    self.dialog = Some(Dialog::Picker(picker));
                }
            },
            PickerKind::ReviewBase => self.run_review(&format!(
                "Changes from the merge base with Git branch `{}` to HEAD.",
                choice.id
            )),
            PickerKind::ReviewCommit => self.run_review(&format!("Git commit {}.", choice.id)),
            PickerKind::ReviewCustom => {}
            PickerKind::Login => self.choose_login(&choice.id, false),
            PickerKind::CodexLogin { select_engine } => match choice.id.as_str() {
                "browser" | "device" => {
                    self.start_oauth("codex", "Codex", "chatgpt", Some(&choice.id), select_engine)
                }
                _ => self.flash(crate::doctor::via_cli("codex")),
            },
            PickerKind::GrokLogin => match choice.id.as_str() {
                "device" => self.start_oauth("grok", "Grok", "grok", Some("device"), false),
                "cli" => self.flash(crate::doctor::via_cli("grok")),
                _ => {}
            },
            PickerKind::OpenRouterModels => self.pick_openrouter_model(choice),
            PickerKind::EndpointModels => {}
            PickerKind::Endpoints => {
                self.sign_ins += 1;
                let attempt = self.sign_ins;
                let mut sign_in = SignIn::new(
                    OPENAI_COMPATIBLE,
                    &choice.label,
                    SignInKind::Endpoint(EndpointForm {
                        step: EndpointStep::Catalog(choice.id.clone()),
                        base_url: String::new(),
                        model: String::new(),
                    }),
                );
                sign_in.attempt = attempt;
                sign_in.saving = true;
                self.dialog = Some(Dialog::SignIn(sign_in));
                self.endpoint_catalog(attempt, &choice.id);
            }
            // The session may have started since the list opened.
            PickerKind::Engine if self.task.is_some() && !self.can_switch_engine() => {
                self.flash(busy())
            }
            PickerKind::Engine if choice.id == OPENROUTER && !self.bash_harness => {
                if self
                    .engines
                    .iter()
                    .any(|engine| engine["id"] == OPENROUTER && engine["enabled"] == false)
                {
                    self.flash(tr!(
                        "OpenRouter is off on this machine.",
                        "OpenRouter est désactivé sur cette machine."
                    ));
                } else {
                    self.open_openrouter();
                }
            }
            PickerKind::Engine if choice.id == OPENAI_COMPATIBLE && !self.bash_harness => {
                self.open_endpoints();
            }
            PickerKind::Engine => {
                if self.bash_engine_to_check.take().is_some() {
                    self.pending_send = None;
                }
                let engine = self.engines.iter().find(|engine| engine["id"] == choice.id);
                if engine.is_some_and(|engine| engine["enabled"] == false) {
                    let message = if self.bash_harness {
                        trf!(
                            "{}: install its CLI, then use /connect",
                            "{} : installe son CLI, puis utilise /connect",
                            choice.label
                        )
                    } else {
                        trf!(
                            "{} is off on this machine",
                            "{} est désactivé sur cette machine",
                            choice.label
                        )
                    };
                    self.flash(message);
                    return;
                }
                if self.bash_harness {
                    self.refresh_login(&choice.id);
                    self.bash_engine_to_check = Some(choice.id);
                    self.flash(tr!(
                        "Checking the engine's sign-in…",
                        "Vérification de la connexion du moteur…"
                    ));
                    return;
                }
                if engine.is_some_and(|one| {
                    one["accounts"] == true && one["api"] != true && one["provider"].is_string()
                }) && self.signed_in(&choice.id) != Some(true)
                    && !self.via_cli(&choice.id)
                {
                    return self.choose_login(&choice.id, true);
                }
                if self.settings.engine.as_deref() == Some(choice.id.as_str()) {
                    return self.toast(trf!(
                        "{} is already selected",
                        "{} est déjà sélectionné",
                        choice.label
                    ));
                }
                let no_key = engine.is_some_and(|engine| engine["api"] == true)
                    && self.key_instance(&choice.id).is_none();
                let signed_out =
                    self.signed_in(&choice.id) == Some(false) && !self.via_cli(&choice.id);
                if signed_out || no_key {
                    self.flash(trf!(
                        "{}: not signed in, its turns will be refused: /connect",
                        "{} : non connecté, ses tours seront refusés : /connect",
                        choice.label
                    ));
                }
                self.select_engine(choice.id);
            }
            // The effort of the model follows, as Codex asks it.
            PickerKind::Model => {
                self.set_model(choice.id);
                self.open_efforts();
            }
            PickerKind::Effort => {
                self.settings.effort = Some(choice.id).filter(|id| !id.is_empty());
                self.remember_choice();
            }
            PickerKind::Speed => {
                self.speed_fast = Some(choice.id == "fast");
                self.remember_choice();
            }
            PickerKind::Mode => self.set_mode(choice.id),
            PickerKind::Place if choice.id == "project-folder" => {
                self.dialog = Some(Dialog::Confirm {
                    title: tr!(
                        "Work in the project folder?",
                        "Travailler dans le dossier du projet ?"
                    ),
                    message: tr!(
                        "The session will change the project files directly.",
                        "La session modifiera directement les fichiers du projet."
                    )
                    .to_owned(),
                    picker: None,
                    action: Confirmation::UseProjectFolder(self.settings.folder.clone()),
                });
            }
            PickerKind::Place => self.set_place(&choice.id),
            PickerKind::Lang => {
                i18n::set(if choice.id == "fr" {
                    Lang::Fr
                } else {
                    Lang::En
                });
                self.toast(tr!("Language: English", "Langue : français"));
            }
            PickerKind::Config => {
                let show = !self.settings.chrome.show_composer_context();
                if let Some(user) = &self.settings.user {
                    if let Err(error) = crate::config::set(
                        &user.join("config.json"),
                        "composer_context",
                        Value::Bool(show),
                    ) {
                        return self.flash(error);
                    }
                }
                self.settings.chrome.composer_context = Some(show);
                self.toast(if show {
                    tr!("Composer context shown", "Contexte affiché dans la saisie")
                } else {
                    tr!("Composer context hidden", "Contexte masqué dans la saisie")
                });
            }
            PickerKind::Theme => {
                let name = choice.id.as_str();
                match theme::Preference::read(name, self.settings.user.as_deref()) {
                    Ok(preference) => {
                        self.settings.chrome.theme = Some(preference);
                        if let Some(user) = &self.settings.user {
                            if let Err(error) = crate::config::set(
                                &user.join("config.json"),
                                "theme",
                                Value::from(name),
                            ) {
                                self.flash(error);
                            }
                        }
                    }
                    Err(error) => self.flash(error),
                }
            }
            PickerKind::Density => {
                let Some(density) = chrome::Density::of(&choice.id) else {
                    return;
                };
                self.settings.chrome.density = Some(density);
                // Chosen in the list, it is kept for the next sessions: `config.json` says
                // `"density"` from now on.
                let saved = match &self.settings.user {
                    Some(user) => crate::config::set(
                        &user.join("config.json"),
                        "density",
                        Value::from(density.id()),
                    ),
                    None => Ok(()),
                };
                let name = density.name();
                match saved {
                    Ok(()) => {
                        self.toast(trf!("Tool density: {name}", "Densité des outils : {name}"))
                    }
                    Err(error) => self.flash(trf!(
                        "Tool density: {name}, not saved: {error}",
                        "Densité des outils : {name}, non enregistrée : {error}"
                    )),
                }
            }
            // The `$` typed is replaced by the name, a space after it.
            PickerKind::Skill => {
                if let Some((plugin, skill)) = choice
                    .id
                    .strip_prefix("plugin:")
                    .and_then(|id| id.split_once(':'))
                {
                    let body = self
                        .plugins
                        .iter()
                        .find(|package| package.name == plugin)
                        .and_then(|package| package.skills.get(skill));
                    if let Some(body) = body {
                        let label = trf!(
                            "Plugin skill {plugin}:{skill}",
                            "Compétence du plugin {plugin}:{skill}"
                        );
                        let context = super::ranges::text_block(&label, body);
                        self.editor
                            .join_file(&format!("${plugin}:{skill}"), context.into());
                        self.editor.insert(' ');
                    }
                } else {
                    self.editor.insert_str(&format!("${} ", choice.id));
                }
            }
            // The `@` typed becomes `@path`, a space after it.
            PickerKind::File => {
                let path = choice.id;
                if path.ends_with('/') {
                    self.editor.insert_str(&format!("@{path} "));
                } else {
                    self.editor
                        .insert_str(&format!("{} ", files::mention(&path)));
                    self.picked_file = Some((self.editor.revision, self.editor.cursor()));
                }
            }
            PickerKind::Session => {
                if let Some(past) = self.sessions.iter().find(|past| past.id == choice.id) {
                    let past = past.clone();
                    self.open_past(past);
                }
            }
        }
    }

    /// A card or a question takes the input's place, and with it the menu the message opened
    /// (`/`, `$`, `@`), drawn only with the input: it closes, the draft kept, so that no key
    /// drives a list the screen no longer shows.
    fn close_inline_menu(&mut self) {
        if matches!(&self.dialog, Some(Dialog::Picker(picker)) if picker.inline) {
            self.dialog = None;
        }
    }

    /// Whether the input takes what is typed: no dialog, or a menu the message opened.
    pub fn typing(&self) -> bool {
        !self.sidebar_overlay
            && self.history_search.is_none()
            && match &self.dialog {
                None => true,
                Some(Dialog::Picker(picker)) => picker.inline,
                Some(_) => false,
            }
    }

    fn open_editor(&mut self) {
        self.external_editor = ["VISUAL", "EDITOR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .find(|cmd| !cmd.to_string_lossy().trim().is_empty());
        if self.external_editor.is_none() {
            self.flash(tr!(
                "set $VISUAL or $EDITOR to open the draft",
                "définis $VISUAL ou $EDITOR pour ouvrir le brouillon"
            ));
        }
    }

    /// External editing uses unique placeholders so ordinary text can never acquire an image.
    pub fn external_draft(&self) -> (String, Vec<(String, Image)>) {
        let (mut text, _, images) = self.editor.expanded_with_attachments();
        let draft = new_task_id();
        let mut tags = Vec::new();
        for (index, image) in images.into_iter().enumerate().rev() {
            let tag = format!("[Image #{} {draft}]", index + 1);
            text.replace_range(image.range, &tag);
            tags.push((tag, image.image));
        }
        (text, tags)
    }

    pub fn edited_externally(
        &mut self,
        result: Result<String, String>,
        tags: Vec<(String, Image)>,
    ) {
        match result {
            Ok(text) => {
                let before = self.snapshot();
                let mut images: Vec<_> = tags
                    .into_iter()
                    .filter_map(|(tag, image)| {
                        let start = text.find(&tag)?;
                        Some(paste::JoinedImage {
                            range: start..start + tag.len(),
                            image,
                        })
                    })
                    .collect();
                images.sort_by_key(|image| image.range.start);
                self.editor.take();
                let mut start = 0;
                for image in images {
                    self.editor.insert_verbatim(&text[start..image.range.start]);
                    self.editor.insert_image(image.image);
                    start = image.range.end;
                }
                self.editor.insert_verbatim(&text[start..]);
                self.remember_edit(before);
                self.clipboard_read = None;
                self.plan_offer = None;
            }
            Err(error) => self.flash(error),
        }
    }

    /// A key while a menu the message opened (`/`, `$`, `@`) shows: what is typed goes to
    /// the input and filters the menu, the arrows choose, Tab completes, Enter takes the
    /// choice, Esc closes and leaves the text. A space ends the name: the menu closes.
    fn menu_key(&mut self, key: KeyEvent, raw: KeyEvent) {
        let Some(Dialog::Picker(picker)) = &mut self.dialog else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL) && !paste::altgr(&key);
        // The character that opened the menu, then its filter.
        let typed = picker.filter.chars().count() + 1;
        let kind = picker.kind;
        let parent = files::external_prefix(&picker.filter).to_owned();
        let values = !matches!(
            kind,
            PickerKind::Command | PickerKind::Skill | PickerKind::File
        );
        let chosen = matches!(key.code, KeyCode::Enter | KeyCode::Tab)
            .then(|| picker.chosen())
            .flatten();
        let erase = |app: &mut Self| (0..typed).for_each(|_| app.editor.backspace());
        match key.code {
            KeyCode::Esc => self.dialog = None,
            KeyCode::Up => picker.step(false),
            KeyCode::Down => picker.step(true),
            KeyCode::PageUp => (0..8).for_each(|_| picker.step_within(false)),
            KeyCode::PageDown => (0..8).for_each(|_| picker.step_within(true)),
            KeyCode::Backspace if values && picker.filter.is_empty() => {
                self.editor.backspace();
                let filter = self.editor.split().0.trim_start_matches('/').to_owned();
                self.open_slash(filter);
            }
            KeyCode::Backspace if picker.filter.is_empty() => {
                self.dialog = None;
                self.editor.backspace();
            }
            KeyCode::Backspace => {
                picker.erase();
                self.editor.backspace();
            }
            // A command is completed, to be read or given more before Enter runs it; a
            // name (`$`, `@`) is taken, as Enter does.
            KeyCode::Tab if kind == PickerKind::Command => {
                if let Some(choice) = chosen {
                    if choice
                        .id
                        .strip_prefix("custom:")
                        .is_some_and(|name| dialog::command_of(name).is_some())
                    {
                        self.flash(tr!("built-in name reserved", "nom intégré réservé"));
                        return;
                    }
                    self.dialog = None;
                    erase(self);
                    self.editor.insert_str(&format!("{} ", choice.label));
                    self.open_values(&choice.label);
                }
            }
            KeyCode::Tab if values => {
                if let Some(choice) = chosen {
                    for _ in 1..typed {
                        self.editor.backspace();
                    }
                    self.editor.insert_str(&choice.label);
                    picker.filter = choice.label;
                    picker.selected = 0;
                }
            }
            KeyCode::Enter if values => {
                let bare_engine = matches!(kind, PickerKind::Engine | PickerKind::Login)
                    && picker.filter.is_empty()
                    && picker.selected == 0;
                self.dialog = None;
                if let Some(choice) = chosen.filter(|_| !bare_engine) {
                    let line = self.editor.take();
                    if let Some(command) = dialog::command_of(dialog::slash_parts(&line).0) {
                        self.open_slash_command(command, &choice.id);
                    }
                } else {
                    self.submit();
                }
            }
            KeyCode::Enter | KeyCode::Tab
                if kind == PickerKind::File
                    && (key.code == KeyCode::Tab || !parent.is_empty())
                    && chosen
                        .as_ref()
                        .is_some_and(|choice| choice.id.ends_with('/')) =>
            {
                if let Some(choice) = chosen {
                    for _ in 1..typed {
                        self.editor.backspace();
                    }
                    self.editor.insert_str(&choice.id);
                    picker.filter = choice.id.clone();
                    picker.file_folder = choice.id;
                    picker.selected = 0;
                }
            }
            KeyCode::Enter | KeyCode::Tab => {
                let typed_command = (kind == PickerKind::Command
                    && key.code == KeyCode::Enter
                    && picker.selected == 0)
                    .then(|| dialog::command_of(&picker.filter))
                    .flatten();
                if let Some(choice) = chosen.as_ref().filter(|choice| {
                    kind == PickerKind::File
                        && !files::external_prefix(&choice.id).is_empty()
                        && !choice.id.ends_with('/')
                }) {
                    let name = &choice.id;
                    match files::selected_text(&self.settings.folder, name) {
                        Ok(content) => {
                            let mention = files::mention(name);
                            let label = trf!("Attached file {name}", "Fichier joint {name}");
                            let block = super::ranges::text_block(&label, &content);
                            self.dialog = None;
                            erase(self);
                            self.editor.join_file(&mention, block.into());
                            self.editor.insert(' ');
                        }
                        Err(error) => {
                            self.dialog = None;
                            self.flash(error);
                        }
                    }
                    return;
                }
                self.dialog = None;
                if typed_command.is_some_and(|id| !self.command_available(id)) {
                    return self.submit();
                }
                match chosen {
                    Some(choice) if kind == PickerKind::Command => {
                        erase(self);
                        self.open_slash_choice(&choice);
                    }
                    Some(choice) => {
                        erase(self);
                        self.pick(kind, choice);
                    }
                    // No command of that name: the line is a message like any other.
                    None if kind == PickerKind::Command && key.code == KeyCode::Enter => {
                        self.submit()
                    }
                    None => {}
                }
            }
            KeyCode::Char(ch) if !ctrl => {
                if ch == ' ' && !values {
                    self.dialog = None;
                    if kind == PickerKind::Command {
                        let name = self.editor.split().0.to_owned();
                        self.open_values(&name);
                    }
                } else {
                    picker.type_char(ch);
                }
                self.editor.insert(ch);
            }
            // Any other key leaves the menu and does its work on the input.
            _ => {
                self.dialog = None;
                self.key(raw);
            }
        }
        if kind == PickerKind::File {
            if let Some(Dialog::Picker(picker)) = &self.dialog {
                let prefix = files::external_prefix(&picker.filter);
                if picker.kind == PickerKind::File && parent != prefix {
                    self.browse_files(prefix.to_owned());
                }
            }
        }
    }

    fn read_card_payload(&mut self) {
        let current = self.cards.front().and_then(|card| card["id"].as_str());
        if self.card_shown.as_ref().map(|(id, _)| id.as_str()) != current {
            self.card_shown = current.map(|id| (id.to_owned(), Instant::now()));
        }
        if matches!(&self.dialog, Some(Dialog::Report(report))
            if report.card.as_deref().is_some_and(|id| Some(id) != current))
            || matches!(&self.dialog, Some(Dialog::DenialNote { card, .. })
                if Some(card.as_str()) != current)
        {
            self.dialog = None;
        }
        if self.answering_card.as_deref() != current {
            self.answering_card = None;
        }
        if !self.supports("cardPayloadProtocol") {
            return;
        }
        if self.card_payload.as_ref().map(|(id, _)| id.as_str()) == current {
            return;
        }
        self.card_payload = current.map(|id| (id.to_owned(), None));
        if let Some(id) = current {
            self.call(
                Call::CardPayload(id.to_owned()),
                "harness_card_payload",
                json!({ "cardId": id }),
            );
        }
    }

    pub fn card_payload(&self) -> Option<&Result<Value, String>> {
        self.card_payload
            .as_ref()
            .and_then(|(_, payload)| payload.as_ref())
    }

    pub fn card_project_rule(&self) -> Option<(&str, &str)> {
        if !self.supports("projectRuleProtocol") {
            return None;
        }
        let payload = self.card_payload()?.as_ref().ok()?;
        let proposal = &payload["projectRule"];
        Some((proposal["tool"].as_str()?, proposal["server"].as_str()?))
    }

    fn allow_project(&mut self) {
        if self.card_project_rule().is_some() && self.answering_card.is_none() {
            if let Some(id) = self.cards.front().and_then(|card| card["id"].as_str()) {
                self.answer_card(id.to_owned(), "allow", "project", None);
            }
        }
    }

    fn card_key(&mut self, key: KeyEvent) {
        let Some(card) = self.cards.front() else {
            return;
        };
        if self.answering_card.is_some() {
            return;
        }
        let answers = dialog::card_answers(card);
        let refuse = answers.len() - 1;
        let count = answers.len() + usize::from(self.card_project_rule().is_some());
        let chosen = match key.code {
            KeyCode::Left | KeyCode::Up => {
                self.card_selected = (self.card_selected + count - 1) % count;
                return;
            }
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => {
                self.card_selected = (self.card_selected + 1) % count;
                return;
            }
            // A card that just came, or keys typed in a burst: they were meant for the
            // composer, never an answer. Only a key after a pause answers.
            _ if [
                self.card_shown.as_ref().map(|(_, at)| *at),
                self.previous_key,
            ]
            .into_iter()
            .flatten()
            .any(|at| at.elapsed() < self.card_grace) =>
            {
                return;
            }
            KeyCode::Enter if self.card_selected == answers.len() && count > answers.len() => {
                return self.allow_project();
            }
            KeyCode::Enter => self.card_selected.min(refuse),
            KeyCode::Esc => refuse,
            // The digit of an answer, as the card numbers them from 1, chooses and answers.
            KeyCode::Char(digit @ '1'..='9') => {
                let at = digit as usize - '1' as usize;
                if at == answers.len() && count > answers.len() {
                    return self.allow_project();
                }
                if at >= answers.len() {
                    return;
                }
                at
            }
            KeyCode::Char(ch) => match answers.iter().position(|answer| answer.1 == ch) {
                Some(at) => at,
                None => return,
            },
            _ => return,
        };
        let (_, _, decision, scope) = answers[chosen];
        // The card leaves once the harness took the answer: on an error it can be answered
        // again (#179).
        if let Some(id) = card["id"].as_str().map(str::to_owned) {
            self.answer_card(id, decision, scope, None);
        }
    }

    fn denial_note_key(&mut self, action: Option<KeyAction>, key: KeyEvent) {
        use KeyAction::*;
        let Some(Dialog::DenialNote { card, input, error }) = &mut self.dialog else {
            return;
        };
        if action == Some(Cancel) {
            self.dialog = None;
            return;
        }
        if self.answering_card.as_ref() == Some(card) {
            return;
        }
        match action {
            Some(Submit) => {
                let note = input.text();
                if note.trim().is_empty() || note.chars().count() > 2_000 {
                    *error = Some(
                        tr!(
                            "Enter a note of 1 to 2,000 characters.",
                            "Saisis une note de 1 à 2 000 caractères."
                        )
                        .into(),
                    );
                    return;
                }
                let (card, note) = (card.clone(), note.to_owned());
                self.answer_card(card, "deny", "once", Some(&note));
            }
            _ => edit_line(input, error, action, key),
        }
    }

    /// The harness took the answer being sent: what its reply to `harness_answer` does.
    #[cfg(test)]
    pub fn acknowledge_card(&mut self) {
        let id = self.answering_card.clone().expect("no answer sent");
        self.update(Msg::Reply(Call::CardAnswer(id), Ok(Value::Null)));
    }

    fn answer_card(&mut self, card: String, decision: &str, scope: &str, note: Option<&str>) {
        let mut params = json!({ "cardId": card, "decision": decision, "scope": scope });
        if let Some(note) = note {
            params["note"] = json!(note);
        }
        self.answering_card = Some(card.clone());
        self.call(Call::CardAnswer(card), "harness_answer", params);
    }
}

pub(super) fn claude_model_name(id: &str) -> String {
    let Some((family, version)) = id.strip_prefix("claude-").and_then(|id| id.split_once('-'))
    else {
        return id.to_owned();
    };
    let mut family = family.chars();
    let first = family.next().map(|c| c.to_uppercase().collect::<String>());
    format!(
        "{}{} {}",
        first.unwrap_or_default(),
        family.as_str(),
        version.replace('-', ".")
    )
}

fn edit_line(
    input: &mut Editor,
    error: &mut Option<String>,
    action: Option<KeyAction>,
    key: KeyEvent,
) {
    use KeyAction::*;
    match action {
        Some(Backspace) => input.backspace(),
        Some(Delete) => input.delete(),
        Some(Home) => input.home(),
        Some(End) => input.end(),
        Some(Left) => input.left(),
        Some(Right) => input.right(),
        Some(ClearDraft) => input.set(String::new()),
        None if !key.modifiers.contains(KeyModifiers::CONTROL) || paste::altgr(&key) => {
            if let KeyCode::Char(ch) = key.code {
                input.insert(ch);
                *error = None;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    /// The own account of the engine at `at` answers the read in progress.
    fn account(app: &mut App, at: usize, answer: Result<Value, String>) {
        let id = app.engines[at]["id"].as_str().unwrap().to_owned();
        let generation = app.logins.get(&id).map_or(0, |login| login.generation);
        app.update(Msg::Reply(Call::Account(at, generation), answer));
    }

    /// The instance listing in progress answers.
    fn listing(app: &mut App, answer: Result<Value, String>) {
        let listed = app.listing_generation;
        app.update(Msg::Reply(Call::Instances(listed), answer));
    }

    /// The account of the instance at `at` of the listing answers the read in progress.
    fn cli_account(app: &mut App, at: usize, answer: Result<Value, String>) {
        let engine = app.instances[at]["driver"].as_str().unwrap().to_owned();
        let id = app.instances[at]["id"].as_str().unwrap().to_owned();
        let login = app.logins.get(&engine);
        let generation = login.map_or(0, |login| login.generation);
        let asked = login
            .and_then(|login| login.cli.get(&id))
            .map_or(app.listing_generation, |(asked, _)| *asked);
        let call = Call::CliAccount(engine, id, asked, generation);
        app.update(Msg::Reply(call, answer));
    }

    pub fn app() -> App {
        let (tx, _) = channel();
        let mut app = App::new(
            None,
            tx,
            Settings {
                folder: PathBuf::from("/projets/demo"),
                engine: None,
                model: None,
                mode: "auto".into(),
                placement: Some("worktree".into()),
                workers: false,
                resume: None,
                effort: None,
                history: None,
                last: None,
                user: None,
                chrome: Default::default(),
            },
        );
        app.update(Msg::Reply(
            Call::Engines,
            Ok(json!([
                { "id": "opencode", "name": "OpenCode", "enabled": false },
                { "id": "codex", "name": "Codex", "providerName": "ChatGPT" },
                { "id": "claude", "name": "Claude Code", "providerName": "Claude" },
            ])),
        ));
        app
    }

    #[test]
    fn opening_a_worker_keeps_its_live_coordinator_open() {
        let mut app = app();
        let parent = "desk-coordinator";
        let child = "desk-coordinator-w1";
        app.task = Some(parent.into());
        app.busy = true;
        app.states.insert(child.into(), "running".into());
        let created = json!([{"taskId": child, "payload": {
            "repo": "/projets/demo", "engine": "codex", "worker": {"coordinator": parent}
        }}]);
        let past = sessions::read_with_workers(&created, &Value::Null)
            .pop()
            .unwrap();
        app.open_past(past);
        assert_eq!(app.task.as_deref(), Some(child));
        assert_eq!(app.worker_coordinator(), Some(parent));
        assert!(app.busy);
        assert!(calls_of(&app, "harness_close").is_empty());
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.update(Msg::Term(Event::Key(KeyEvent::new(code, modifiers))));
    }

    fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            press(app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
    }

    fn pushed(app: &mut App, event: Value) {
        app.update(Msg::Daemon(Incoming::Event(event)));
    }

    #[test]
    fn the_engine_list_shows_every_engine_with_why_it_cannot_run() {
        let mut app = app();
        // Claude Code (index 2) is not signed in, Codex (index 1) is.
        account(&mut app, 2, Ok(json!({ "connected": false })));
        account(&mut app, 1, Ok(json!({ "connected": true })));
        app.command("engine");
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("no engine list");
        };
        let rows: Vec<_> = picker
            .choices
            .iter()
            .map(|choice| (choice.id.as_str(), choice.hint.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("opencode", "désactivé"),
                ("codex", "ChatGPT · connecté"),
                ("claude", "Claude · non connecté"),
            ]
        );
        crate::i18n::with(Lang::En, || {
            assert_eq!(app.engine_hint(&app.engines[2]), "Claude · not signed in");
        });
        // An engine that is off is not chosen: the footer says why.
        app.dialog = None;
        app.pick(PickerKind::Engine, Choice::new("opencode", "OpenCode", ""));
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        assert!(app.flash_text().unwrap().contains("désactivé"));
        // One that is not signed in is, with a warning.
        app.pick(PickerKind::Engine, Choice::new("claude", "Claude Code", ""));
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        assert!(app.flash_text().unwrap().contains("non connecté"));
    }

    #[test]
    fn a_turn_s_phase_is_read_from_what_its_task_journaled_since_it_was_sent() {
        // As the real journal holds a first Claude turn, newest first.
        let journal = |upto: u64| {
            let all = [
                (10, 900, "turn.finished"),
                (11, 1000, "task.created"),
                (12, 1130, "engine.claude.program"),
                (13, 2610, "engine.claude.isolation"),
                (14, 2610, "session.engine_ready"),
                (15, 2610, "turn.started"),
                (16, 8670, "engine.claude.init"),
                (17, 10780, "engine.claude.request"),
            ];
            let events: Vec<Value> = all
                .iter()
                .rev()
                .filter(|(seq, ..)| *seq <= upto)
                .map(|(seq, at, kind)| json!({ "seq": seq, "tsMs": at, "kind": kind }))
                .collect();
            Value::Array(events)
        };
        assert_eq!(phase_of(&json!([]), 1000), Phase::Preparing);
        // Only an earlier turn's end: nothing of this one yet.
        assert_eq!(phase_of(&journal(10), 1000), Phase::Preparing);
        assert_eq!(phase_of(&journal(14), 1000), Phase::Preparing);
        // What the engine journaled before the turn started is its set-up, not its word.
        assert_eq!(phase_of(&journal(15), 1000), Phase::Starting);
        assert_eq!(phase_of(&journal(16), 1000), Phase::Model);
        assert_eq!(phase_of(&journal(17), 1000), Phase::Model);
        // An earlier turn's events do not count for one sent after them.
        assert_eq!(phase_of(&journal(17), 20_000), Phase::Preparing);
    }

    #[test]
    fn a_waiting_turn_reads_its_phase_until_it_shows_something() {
        let mut app = app();
        type_text(&mut app, "bonjour");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.busy && app.phase.is_none());
        let task = app.task.clone().unwrap();
        let now = app.turn_sent_ms;
        let started = json!([{ "seq": 2, "tsMs": now + 5, "kind": "turn.started" }]);
        app.update(Msg::Reply(Call::Phase(task.clone(), now), Ok(started)));
        assert_eq!(app.phase, Some(Phase::Starting));
        // A reading that fails keeps what was known.
        app.update(Msg::Reply(
            Call::Phase(task.clone(), now),
            Err("occupé".into()),
        ));
        assert_eq!(app.phase, Some(Phase::Starting));
        // The first text of the turn ends the wait; a late reading changes nothing.
        pushed(
            &mut app,
            json!({ "type": "delta", "taskId": task, "kind": "text", "text": "salut" }),
        );
        assert_eq!(app.phase, None);
        app.update(Msg::Reply(Call::Phase(task, now), Ok(json!([]))));
        assert_eq!(app.phase, None);
    }

    #[test]
    fn a_waiting_claude_turn_reads_the_init_from_its_own_journal() {
        let mut app = claude_app();
        let task = "desk-model";
        app.task = Some(task.into());
        app.busy = true;
        app.waiting = true;
        app.turn_sent_ms = 100;
        let events = json!([
            {"seq":11,"tsMs":108,"turn":2,"kind":"engine.claude.init",
                "payload":{"model":"claude-sonnet-5-5"}},
            {"seq":10,"tsMs":105,"turn":2,"kind":"turn.started"},
            {"seq":8,"tsMs":95,"turn":1,"kind":"engine.claude.init",
                "payload":{"model":"claude-opus-5-5"}}
        ]);
        for reply in [
            Call::Phase("other-task".into(), 100),
            Call::Phase(task.into(), 99),
        ] {
            app.update(Msg::Reply(reply, Ok(events.clone())));
            assert!(app.running_claude_model().is_none());
        }
        app.update(Msg::Reply(Call::Phase(task.into(), 100), Ok(events)));
        assert_eq!(app.running_claude_model(), Some("claude-sonnet-5-5"));
        assert!(app.last_claude_response().is_none());
    }

    #[test]
    fn extra_directories_replace_preparation_and_only_travel_with_the_first_turn() {
        let mut app = app();
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({"prepareProtocol": 1, "extraDirectoriesProtocol": 1})),
        ));
        let prepared = app.prepared.as_ref().unwrap().task.clone();
        let command = r#"/ajouter-dossier "../shared files""#;
        type_text(&mut app, command);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.extra_directories.is_empty());
        confirm_arguments(&mut app, r#""../shared files""#);
        assert!(app.editor.is_empty());
        assert_eq!(app.extra_directories, ["../shared files"]);
        assert!(app.prepared.is_none());
        assert_eq!(
            calls_of(&app, "harness_delete"),
            [json!({"taskId": prepared})]
        );
        app.update(Msg::Reply(
            Call::Prepare(prepared.clone()),
            Ok(json!({"state": "idle"})),
        ));
        assert_eq!(
            calls_of(&app, "harness_delete"),
            [json!({"taskId": prepared}), json!({"taskId": prepared})]
        );

        send_text(&mut app, "/add-dir /another");
        confirm_arguments(&mut app, "/another");
        let task = running(&mut app);
        let prepared_calls = calls_of(&app, "harness_prepare");
        assert_eq!(prepared_calls.len(), 1);
        assert!(prepared_calls[0].get("extraDirectories").is_none());
        let start = &calls_of(&app, "harness_start")[0];
        assert_eq!(
            start["extraDirectories"],
            json!(["../shared files", "/another"])
        );
        assert_ne!(start["taskId"], prepared);
        app.update(Msg::Reply(
            Call::Worktree(task.clone()),
            Ok(json!([{
                "kind": "task.created", "payload": {
                    "extraDirectories": ["/canonical/shared files", "/another"]
                }
            }])),
        ));
        assert_eq!(
            app.extra_directories,
            ["/canonical/shared files", "/another"]
        );
        let journal_reads = calls_of(&app, "harness_journal")
            .iter()
            .filter(|params| params["kind"] == "task.created")
            .count();
        app.read_task_placement();
        assert_eq!(
            calls_of(&app, "harness_journal")
                .iter()
                .filter(|params| params["kind"] == "task.created")
                .count(),
            journal_reads
        );
        idle(&mut app, &task);
        send_text(&mut app, "/add-dir /denied");
        assert_eq!(
            app.extra_directories,
            ["/canonical/shared files", "/another"]
        );
        dismiss_notice(&mut app, "avant le premier tour");
        assert!(app.editor.is_empty());
        assert!(calls_of(&app, "harness_send").is_empty());
        app.editor.take();
        send_text(&mut app, "next");
        assert!(calls_of(&app, "harness_send")[0]
            .get("extraDirectories")
            .is_none());
    }

    #[test]
    fn an_in_place_resume_reads_recorded_directories_and_an_old_harness_refuses_startup_dirs() {
        let mut app = app();
        app.set_extra_directories(vec!["/wanted".to_owned()]);
        send_text(&mut app, "attempt");
        assert!(app
            .flash_text()
            .unwrap()
            .contains("Kernel local compatible"));
        assert!(calls_of(&app, "harness_start").is_empty());

        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({"extraDirectoriesProtocol": 1})),
        ));
        app.open_past(cli_past());
        assert!(app.extra_directories.is_empty());
        assert!(calls_of(&app, "harness_journal")
            .iter()
            .any(|params| { params["taskId"] == "desk-cli" && params["kind"] == "task.created" }));
        app.update(Msg::Reply(
            Call::Worktree("desk-cli".to_owned()),
            Ok(json!([{
                "kind":"task.created", "payload":{"extraDirectories":["/recorded"]}
            }])),
        ));
        app.update(Msg::Reply(
            Call::Worktree("other".to_owned()),
            Ok(json!([{
                "kind":"task.created", "payload":{"extraDirectories":["/wrong"]}
            }])),
        ));
        assert_eq!(app.extra_directories, ["/recorded"]);
        app.new_session(false);
        assert!(app.extra_directories.is_empty());
    }

    #[test]
    fn a_session_prepares_its_task_ahead_and_the_first_message_uses_it() {
        let mut app = app();
        // A harness that does not prepare: nothing is asked of it.
        app.update(Msg::Reply(Call::Status, Ok(json!({ "sandbox": "x" }))));
        assert_eq!(app.prepared, None);
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "sandbox": "x", "prepareProtocol": 1 })),
        ));
        let first = app.prepared.clone().expect("a task prepared for Codex");
        assert_eq!(
            (first.engine.as_str(), first.placement.as_str()),
            ("codex", "worktree")
        );
        // Nothing changed: the same task stays prepared, whatever answers come.
        app.update(Msg::Reply(
            Call::Prepare(first.task.clone()),
            Err("refusé".into()),
        ));
        app.update(Msg::Reply(Call::Models(app.models_asked), Ok(json!([]))));
        assert_eq!(app.prepared.as_ref(), Some(&first));
        // Another engine: another task is prepared for it.
        std::thread::sleep(std::time::Duration::from_millis(2));
        app.pick(PickerKind::Engine, Choice::new("claude", "Claude Code", ""));
        app.update(Msg::Reply(Call::Models(app.models_asked), Ok(json!([]))));
        let second = app.prepared.clone().expect("a task prepared for Claude");
        assert_eq!(second.engine, "claude");
        assert_ne!(second.task, first.task);
        // The first message starts the prepared task; none is prepared behind it.
        type_text(&mut app, "bonjour");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.task.as_deref(), Some(second.task.as_str()));
        app.update(Msg::Reply(Call::Start, Ok(json!({}))));
        assert_eq!(app.prepared, None);
        // A new session prepares again; a folder the harness refuses prepares nothing.
        std::thread::sleep(std::time::Duration::from_millis(2));
        app.busy = false;
        app.command("new");
        app.update(Msg::Reply(Call::Models(app.models_asked), Ok(json!([]))));
        let third = app.prepared.clone().expect("a task prepared after /new");
        assert_ne!(third.task, second.task);
        app.update(Msg::Reply(Call::Folder, Err("trop gros".into())));
        assert_eq!(app.prepared, None);
    }

    #[test]
    fn project_system_on_interactive_prepare_and_start_cannot_fall_back() {
        let project = tempfile::tempdir().unwrap();
        let config = project.path().join(".orcli/system.json");
        std::fs::create_dir(config.parent().unwrap()).unwrap();
        let old = "a".repeat(64);
        let new = "b".repeat(64);
        let write_system = |digest: &str| {
            std::fs::write(
                &config,
                json!({ "id": "shared", "digest": digest }).to_string(),
            )
            .unwrap();
        };
        write_system(&old);
        let mut app = app();
        app.settings.folder = project.path().to_owned();
        let hello = || Outgoing {
            text: "hello".into(),
            ..Outgoing::default()
        };

        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "prepareProtocol": 1 })),
        ));
        assert!(calls_of(&app, "harness_prepare").is_empty());
        assert!(app.send(hello()).unwrap_err().contains("system.json"));
        assert!(calls_of(&app, "harness_start").is_empty());

        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "prepareProtocol": 1, "systemDigestProtocol": 1 })),
        ));
        let prepared = calls_of(&app, "harness_prepare").pop().unwrap();
        assert_eq!(prepared["system"], "shared");
        assert_eq!(prepared["systemDigest"], old);

        write_system(&new);
        app.send(hello()).unwrap();
        let start = calls_of(&app, "harness_start").pop().unwrap();
        for field in ["taskId", "repo", "system", "systemDigest", "permissionMode"] {
            assert_eq!(start[field], prepared[field], "{field}");
        }
        let refused = format!("{}: system digest is not trusted", project.path().display());
        app.update(Msg::Reply(Call::Start, Err(refused.clone())));
        assert!(app.own_folder.is_none());
        assert!(calls_of(&app, "harness_session_folder").is_empty());
        assert!(app
            .transcript
            .items
            .iter()
            .any(|item| matches!(item, Item::Error(error) if error == &refused)));

        app.command("new");
        app.update(Msg::Reply(Call::Models(app.models_asked), Ok(json!([]))));
        let prepared = calls_of(&app, "harness_prepare").pop().unwrap();
        assert_eq!(prepared["systemDigest"], new);
    }

    /// The model and the effort chosen come back with the engine at the next session, and
    /// the model's name shows before the harness lists the models.
    #[test]
    fn the_next_session_keeps_the_model_and_effort_chosen_for_each_engine() {
        let folder = tempfile::tempdir().unwrap();
        let last = folder.path().join("last.json");
        let open = || {
            let mut app = app();
            app.settings.last = Some(last.clone());
            app.settings.engine = None;
            app
        };
        let announced = || {
            Msg::Reply(
                Call::Engines,
                Ok(
                    json!([{ "id": "codex", "name": "Codex" }, { "id": "claude", "name": "Claude Code" }]),
                ),
            )
        };
        let models = json!([
            { "id": "default", "name": "Default (recommended)", "description": "Opus 5.5 · Best" },
            { "id": "sonnet", "name": "Sonnet 5.5", "efforts": ["low", "high"] },
        ]);
        let mut app = open();
        app.update(announced());
        app.pick(PickerKind::Engine, Choice::new("claude", "Claude Code", ""));
        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Ok(models.clone()),
        ));
        app.pick(PickerKind::Model, Choice::new("sonnet", "Sonnet 5.5", ""));
        app.pick(PickerKind::Effort, Choice::new("high", "high", ""));
        // Another engine has its own choice: none yet.
        app.pick(PickerKind::Engine, Choice::new("codex", "Codex", ""));
        assert_eq!(
            (
                app.settings.model.as_deref(),
                app.settings.effort.as_deref()
            ),
            (None, None)
        );
        app.pick(PickerKind::Engine, Choice::new("claude", "Claude Code", ""));
        // The next session: Claude, Sonnet, high, named before the list comes.
        let mut app = open();
        app.update(announced());
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        assert_eq!(app.settings.model.as_deref(), Some("sonnet"));
        assert_eq!(app.settings.effort.as_deref(), Some("high"));
        assert!(app.models.is_empty());
        assert_eq!(app.model_name(), "Sonnet 5.5");
        assert_eq!(app.effort_name().as_deref(), Some("high"));
        // An explicit model wins over the kept one, with the effort still read.
        let mut app = open();
        app.settings.model = Some("opus".into());
        app.update(announced());
        assert_eq!(
            (
                app.settings.model.as_deref(),
                app.settings.effort.as_deref()
            ),
            (Some("opus"), Some("high"))
        );
        assert_eq!(app.model_name(), "opus");
    }

    #[test]
    fn the_next_session_opens_on_the_engine_last_used() {
        let folder = tempfile::tempdir().unwrap();
        let last = folder.path().join("last.json");
        let open = || {
            let mut app = app();
            app.settings.last = Some(last.clone());
            app.settings.engine = None;
            app
        };
        let announced = || {
            Msg::Reply(
                Call::Engines,
                Ok(json!([
                    { "id": "opencode", "name": "OpenCode", "enabled": false },
                    { "id": "codex", "name": "Codex" },
                    { "id": "claude", "name": "Claude Code" },
                ])),
            )
        };
        // Nothing kept yet: the first engine that is not off.
        let mut app = open();
        app.update(announced());
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        app.pick(PickerKind::Engine, Choice::new("claude", "Claude Code", ""));
        // The next one opens on Claude; an engine named on the command line wins.
        let mut app = open();
        app.update(announced());
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        let mut app = open();
        app.settings.engine = Some("codex".into());
        app.update(announced());
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        // One kept that is off, gone, or unreadable: the first usable again.
        for kept in [
            r#"{"engine":"opencode"}"#,
            r#"{"engine":"grok"}"#,
            "pas du json",
        ] {
            std::fs::write(&last, kept).unwrap();
            let mut app = open();
            app.update(announced());
            assert_eq!(app.settings.engine.as_deref(), Some("codex"), "{kept}");
        }
    }

    #[test]
    fn doctor_opens_the_diagnosis_in_both_languages_and_esc_closes_it() {
        for name in ["/doctor", "/diagnostic"] {
            let mut app = app();
            app.editor.set(name.into());
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            let Some(Dialog::Report(report)) = &app.dialog else {
                panic!("no diagnosis for {name}");
            };
            // Asked, not answered yet.
            assert_eq!(report, &Report::default());
            app.update(Msg::Reply(
                Call::Doctor,
                Ok(json!({ "version": { "ok": "0.2.4" } })),
            ));
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
            press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
            press(&mut app, KeyCode::Up, KeyModifiers::NONE);
            let Some(Dialog::Report(report)) = &app.dialog else {
                panic!("the diagnosis closed on a scroll key");
            };
            assert_eq!(report.scroll, 10);
            assert_eq!(report.answers.as_ref().unwrap()["version"]["ok"], "0.2.4");
            // A letter is not typed behind it, and Esc closes it.
            press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
            assert!(app.dialog.is_some() && app.editor.text().is_empty());
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            assert!(app.dialog.is_none());
            // Answers that come after it closed open nothing.
            app.update(Msg::Reply(Call::Doctor, Ok(json!({}))));
            assert!(app.dialog.is_none());
        }
    }

    #[test]
    fn status_reads_the_tasks_instance_and_ignores_a_reply_to_a_closed_report() {
        let mut app = app();
        app.engines[1]["provider"] = json!("chatgpt");
        app.task = Some("desk-existing".to_owned());
        app.task_instance = Some(Some("codex-cli".to_owned()));
        for command in ["/status", "/etat"] {
            app.editor.set(command.into());
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert!(matches!(&app.dialog, Some(Dialog::Report(report)) if report.status.is_some()));
            let sent = app.sent.borrow();
            let calls = &sent[sent.len() - 4..];
            assert_eq!(calls[0].0, "harness_usage_summary");
            let start = calls[0].1["sinceMs"].as_i64().unwrap();
            let end = calls[0].1["untilMs"].as_i64().unwrap();
            assert_eq!(start % status::SLOT_MS, 0);
            assert_eq!(end % status::SLOT_MS, 0);
            assert_eq!(end - start, status::HISTORY_DAYS * status::DAY_MS);
            assert_eq!(
                calls[1],
                (
                    "harness_account",
                    json!({
                        "provider": "chatgpt", "instance": "codex-cli"
                    })
                )
            );
            assert_eq!(calls[2].1["taskId"], "desk-existing");
            // What fills the context is read from the task's journal, never estimated.
            assert_eq!(calls[3].0, "harness_journal");
            assert_eq!(calls[3].1["taskId"], "desk-existing");
            assert!(calls[3].1["kind"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("engine.") && kind.ends_with(".context")));
            drop(sent);
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        }
        app.command("status");
        app.update(Msg::Reply(
            Call::StatusReport(app.status_reports - 1, StatusRead::Account),
            Ok(json!({ "account": "old" })),
        ));
        let Some(Dialog::Report(report)) = app.dialog else {
            panic!("status did not open");
        };
        let status = report.status.unwrap();
        assert_eq!(status.pending, 4);
        assert!(status.account.is_null());
    }

    fn sign_in(app: &App) -> &SignIn {
        match &app.dialog {
            Some(Dialog::SignIn(sign_in)) => sign_in,
            _ => panic!("no sign-in"),
        }
    }

    /// Codex and Claude sign in; Claude is the engine in use, and its reads start again
    /// from a first generation, nothing answered yet.
    fn claude_app() -> App {
        let mut app = app();
        for (at, provider) in [(1, "chatgpt"), (2, "claude")] {
            app.engines[at]["accounts"] = json!(true);
            app.engines[at]["provider"] = json!(provider);
        }
        app.settings.engine = Some("claude".into());
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "sandbox": "x", "prepareProtocol": 1 })),
        ));
        app.load_accounts();
        app
    }

    /// A listing with Claude's CLI instance ready.
    fn cli_listing() -> Value {
        json!([
            { "id": "claude", "driver": "claude", "auth": "subscription", "borrowed": false,
              "availability": { "state": "ready" } },
            { "id": "claude-cli", "driver": "claude", "auth": "subscription",
              "borrowed": true, "availability": { "state": "ready" } },
        ])
    }

    /// The calls of `method` the App made, their parameters in order.
    fn calls_of(app: &App, method: &str) -> Vec<Value> {
        app.sent
            .borrow()
            .iter()
            .filter(|(called, _)| *called == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    /// Reads of Claude's CLI account asked so far.
    fn cli_reads(app: &App) -> usize {
        calls_of(app, "harness_account")
            .iter()
            .filter(|params| params["instance"] == "claude-cli")
            .count()
    }

    /// Claude's own account signed out, its CLI's signed in: the sessions run there.
    fn on_claude_cli() -> App {
        let mut app = claude_app();
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(cli_listing()));
        cli_account(
            &mut app,
            1,
            Ok(json!({ "connected": true, "borrowed": true })),
        );
        app
    }

    fn confirm_command(app: &mut App, id: &str) {
        assert!(
            matches!(&app.dialog, Some(Dialog::Confirm {
            action: Confirmation::Command(name), ..
        }) if *name == id),
            "expected confirmation for /{id}"
        );
        press(app, KeyCode::Enter, KeyModifiers::NONE);
    }

    fn confirm_arguments(app: &mut App, expected: &str) {
        let Some(Dialog::Arguments(form)) = &app.dialog else {
            panic!("expected an editable command");
        };
        assert_eq!(form.input.text(), expected);
        assert!(form.waiting.is_none());
        assert!(app.editor.is_empty());
        press(app, KeyCode::Enter, KeyModifiers::NONE);
    }

    fn dismiss_notice(app: &mut App, expected: &str) {
        let Some(Dialog::Notice { message, .. }) = &app.dialog else {
            panic!("expected a notice containing {expected}");
        };
        assert!(message.contains(expected), "{message}");
        press(app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
    }

    fn send_text(app: &mut App, text: &str) {
        type_text(app, text);
        press(app, KeyCode::Enter, KeyModifiers::NONE);
    }

    /// `claude_app` launched with `kept` as `last.json`, nothing read yet.
    fn launched_with(kept: Value) -> (App, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let last = dir.path().join("last.json");
        std::fs::write(&last, kept.to_string()).unwrap();
        let mut app = app();
        app.settings.last = Some(last);
        for (at, provider) in [(1, "chatgpt"), (2, "claude")] {
            app.engines[at]["accounts"] = json!(true);
            app.engines[at]["provider"] = json!(provider);
        }
        app.settings.engine = Some("claude".into());
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "sandbox": "x", "prepareProtocol": 1 })),
        ));
        app.load_accounts();
        (app, dir)
    }

    /// The read of Claude's CLI instance asked at launch answers.
    /// Several sessions share `last.json`: what each keeps is read, changed and replaced as
    /// one step, so a change made by another meanwhile is not lost, and no session ever
    /// reads a file half written.
    #[test]
    fn what_several_sessions_keep_at_once_is_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let last = dir.path().join("last.json");
        let sessions: Vec<_> = (0..4)
            .map(|session| {
                let last = last.clone();
                std::thread::spawn(move || {
                    for round in 0..50 {
                        keep_in(&last, |kept| kept[format!("s{session}")] = json!(round));
                    }
                })
            })
            .collect();
        for session in sessions {
            session.join().unwrap();
        }
        assert_eq!(
            crate::choices::read(Some(&last)),
            json!({ "s0": 49, "s1": 49, "s2": 49, "s3": 49 })
        );
        // Nothing is left beside it: no lock, no file on its way.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    fn kept_cli_answers(app: &mut App, answer: Value) {
        let login = &app.logins["claude"];
        let (asked, _) = login.cli["claude-cli"].clone();
        let call = Call::CliAccount(
            "claude".into(),
            "claude-cli".into(),
            asked,
            login.generation,
        );
        app.update(Msg::Reply(call, Ok(answer)));
    }

    fn kept_cli() -> Value {
        json!({ "signIn": { "claude": { "instance": "claude-cli", "connected": true } } })
    }

    #[test]
    fn a_sign_in_kept_connected_sends_the_first_message_at_once_on_its_instance() {
        let (mut app, _dir) = launched_with(kept_cli());
        // Its CLI instance is read at once, beside the own account.
        assert_eq!(cli_reads(&app), 1);
        send_text(&mut app, "salut");
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["instance"], "claude-cli");
        assert!(app.busy && app.editor.is_empty());
        assert_eq!(app.flash_text(), None);
        // The reads still run and confirm it.
        account(&mut app, 2, Ok(json!({ "connected": false })));
        kept_cli_answers(&mut app, json!({ "connected": true, "borrowed": true }));
        listing(&mut app, Ok(cli_listing()));
        assert_eq!(cli_reads(&app), 1);
        assert_eq!(app.kept()["signIn"], kept_cli()["signIn"]);
    }

    #[test]
    fn no_sign_in_kept_holds_the_message_then_keeps_what_the_read_found() {
        let (mut app, _dir) = launched_with(json!({}));
        assert_eq!(cli_reads(&app), 0);
        send_text(&mut app, "salut");
        assert!(calls_of(&app, "harness_start").is_empty());
        assert_eq!(app.flash_text(), Some("connexion en vérification…"));
        // Once its message's time went, the footer says it in the language in use.
        for _ in 0..=FLASH_TICKS {
            app.update(Msg::Tick);
        }
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(app.flash_text(), Some("checking the sign-in…"));
        });
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(cli_listing()));
        cli_account(
            &mut app,
            1,
            Ok(json!({ "connected": true, "borrowed": true })),
        );
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["instance"], "claude-cli");
        assert_eq!(app.kept()["signIn"], kept_cli()["signIn"]);
    }

    #[test]
    fn a_read_that_disagrees_before_the_message_goes_decides_and_is_kept() {
        let (mut app, _dir) = launched_with(kept_cli());
        assert_eq!(cli_reads(&app), 1);
        // Signed in here since: the own account goes, not the CLI kept.
        account(&mut app, 2, Ok(json!({ "connected": true })));
        assert_eq!(app.destination("claude"), Destination::Own);
        send_text(&mut app, "salut");
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["instance"], Value::Null);
        assert_eq!(
            app.kept()["signIn"]["claude"],
            json!({ "instance": null, "connected": true })
        );
    }

    #[test]
    fn a_sign_in_refused_after_a_kept_start_is_shown_and_the_next_launch_waits() {
        let kept = json!({ "signIn": { "claude": { "instance": null, "connected": true } } });
        let (mut app, dir) = launched_with(kept);
        send_text(&mut app, "salut");
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["instance"], Value::Null);
        // Signed out since: the harness refuses, as it says it.
        let refusal = "Not logged in · Please run /login";
        app.update(Msg::Reply(Call::Start, Err(refusal.into())));
        assert!(app.task.is_none() && !app.busy);
        assert_eq!(app.transcript.items[1], Item::Error(refusal.into()));
        assert_eq!(app.editor.text(), "salut");
        // Kept signed out at once, before any read answered: quitting now is enough.
        let last = dir.path().join("last.json");
        let kept = crate::choices::read(Some(&last));
        assert_eq!(
            kept["signIn"]["claude"],
            json!({ "instance": null, "connected": false })
        );
        assert_eq!(app.destination("claude"), Destination::Reading);
        // Nowhere else connected: it stays in the input, never sent again by itself.
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(json!([])));
        assert_eq!(calls_of(&app, "harness_start").len(), 1);
        assert_eq!(app.editor.text(), "salut");
        // The next launch reads it before sending.
        let (mut next, _next_dir) = launched_with(kept);
        send_text(&mut next, "salut");
        assert!(calls_of(&next, "harness_start").is_empty());
        for _ in 0..=FLASH_TICKS {
            next.update(Msg::Tick);
        }
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(next.flash_text(), Some("checking the sign-in…"));
        });
    }

    #[test]
    fn a_kept_start_refused_goes_once_to_the_connected_cli_the_reads_find() {
        let kept = json!({ "signIn": { "claude": { "instance": null, "connected": true } } });
        let (mut app, dir) = launched_with(kept);
        send_text(&mut app, "salut");
        let refusal = "Not logged in · Please run /login";
        app.update(Msg::Reply(Call::Start, Err(refusal.into())));
        assert_eq!(app.editor.text(), "salut");
        // Its own account signed out, Claude Code's signed in: it goes there by itself.
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(cli_listing()));
        cli_account(
            &mut app,
            1,
            Ok(json!({ "connected": true, "borrowed": true })),
        );
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 2);
        assert_eq!(started[1]["instance"], "claude-cli");
        assert_eq!(started[1]["consigne"], "salut");
        assert!(app.busy && app.editor.is_empty());
        assert_eq!(
            crate::choices::read(Some(&dir.path().join("last.json")))["signIn"],
            kept_cli()["signIn"]
        );
        // Refused there too: it stays in the input, never a third time.
        app.update(Msg::Reply(Call::Start, Err(refusal.into())));
        assert_eq!(app.editor.text(), "salut");
        listing(&mut app, Ok(cli_listing()));
        assert_eq!(calls_of(&app, "harness_start").len(), 2);
    }

    #[test]
    fn a_kept_destination_its_own_read_contradicts_no_longer_counts() {
        // The kept CLI reads signed out, the own account still out: nothing goes.
        let (mut app, _dir) = launched_with(kept_cli());
        kept_cli_answers(&mut app, json!({ "connected": false }));
        assert_eq!(app.destination("claude"), Destination::Reading);
        send_text(&mut app, "salut");
        assert!(calls_of(&app, "harness_start").is_empty());
        // The kept own account reads signed out, the listing still out: same.
        let kept = json!({ "signIn": { "claude": { "instance": null, "connected": true } } });
        let (mut app, _dir) = launched_with(kept);
        account(&mut app, 2, Ok(json!({ "connected": false })));
        assert_eq!(app.destination("claude"), Destination::Reading);
        send_text(&mut app, "salut");
        assert!(calls_of(&app, "harness_start").is_empty());
    }

    /// Claude kept signed in on its own account, the first message `salut` sent on it.
    fn sent_on_kept_own() -> (App, tempfile::TempDir) {
        let kept = json!({ "signIn": { "claude": { "instance": null, "connected": true } } });
        let (mut app, dir) = launched_with(kept);
        send_text(&mut app, "salut");
        assert_eq!(calls_of(&app, "harness_start").len(), 1);
        (app, dir)
    }

    /// Its own account signed out, Claude Code's signed in.
    fn reads_find_the_cli(app: &mut App) {
        account(app, 2, Ok(json!({ "connected": false })));
        listing(app, Ok(cli_listing()));
        cli_account(app, 1, Ok(json!({ "connected": true, "borrowed": true })));
    }

    #[test]
    fn a_refused_start_typed_into_meanwhile_is_not_sent_again_by_itself() {
        let (mut app, _dir) = sent_on_kept_own();
        type_text(&mut app, "encore");
        let refusal = "Not logged in · Please run /login";
        app.update(Msg::Reply(Call::Start, Err(refusal.into())));
        reads_find_the_cli(&mut app);
        assert_eq!(calls_of(&app, "harness_start").len(), 1);
        assert!(app.editor.text().contains("salut") && app.editor.text().contains("encore"));
        assert_eq!(app.flash_text(), Some("prêt : appuie sur entrée"));
    }

    #[test]
    fn a_refused_start_with_its_placement_inferred_goes_again_once_the_folder_answers() {
        let (mut app, _dir) = sent_on_kept_own();
        app.placement_given = false;
        // The other destination is known before the refusal comes.
        reads_find_the_cli(&mut app);
        let refusal = "Not logged in · Please run /login";
        app.update(Msg::Reply(Call::Start, Err(refusal.into())));
        // Its placement is read again: it waits for it.
        assert_eq!(app.settings.placement, None);
        assert_eq!(calls_of(&app, "harness_start").len(), 1);
        assert_eq!(app.editor.text(), "salut");
        // The footer says what it waits for, once its message's time went.
        for _ in 0..=FLASH_TICKS {
            app.update(Msg::Tick);
        }
        assert_eq!(app.flash_text(), Some("dossier en vérification…"));
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(app.flash_text(), Some("checking the folder…"));
        });
        app.update(Msg::Reply(Call::Folder, Ok(json!({ "kind": "worktree" }))));
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 2);
        assert_eq!(started[1]["instance"], "claude-cli");
        // A repository is worked in place unless a worktree was asked for.
        assert_eq!(started[1]["placement"], "folder");
        assert!(app.editor.is_empty());
    }

    #[test]
    fn a_worktree_asked_for_stays_a_worktree_in_a_repository() {
        let (mut app, _dir) = launched_with(kept_cli());
        (app.settings.placement, app.placement_given) = (Some("worktree".into()), true);
        app.update(Msg::Reply(Call::Folder, Ok(json!({ "kind": "worktree" }))));
        assert_eq!(app.settings.placement.as_deref(), Some("worktree"));
    }

    #[test]
    fn a_start_waiting_for_its_own_folder_goes_where_the_reads_say_by_then() {
        let (mut app, _dir) = launched_with(kept_cli());
        (app.settings.placement, app.placement_given) = (None, false);
        let refusal = "/projets/demo est trop gros pour une tâche sans git : initialise git ou choisis un sous-dossier";
        app.update(Msg::Reply(Call::Folder, Err(refusal.into())));
        send_text(&mut app, "salut");
        let asked = calls_of(&app, "harness_session_folder");
        let task = asked[0]["taskId"].as_str().unwrap().to_owned();
        // Signed in here since the message was sent on the CLI kept.
        account(&mut app, 2, Ok(json!({ "connected": true })));
        app.update(Msg::Reply(
            Call::SessionFolder(task.clone()),
            Ok(json!(format!("/données/sessions/{task}"))),
        ));
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["instance"], Value::Null);
        assert_eq!(app.instance(), None);
    }

    #[test]
    fn an_engine_signed_out_runs_on_its_cli_s_login_and_login_says_so() {
        let mut app = on_claude_cli();
        account(
            &mut app,
            1,
            Ok(json!({ "connected": true, "borrowed": true })),
        );
        assert_eq!(
            app.destination("claude"),
            Destination::Cli("claude-cli".into())
        );
        assert_eq!(app.instance().as_deref(), Some("claude-cli"));
        assert_eq!(
            app.engine_hint(&app.engines[2]),
            "Claude · connecté via Claude Code"
        );
        assert_eq!(
            app.engine_hint(&app.engines[1]),
            "ChatGPT · connecté via le CLI Codex"
        );
        // /login reads the sign-in again first, then says where it comes from.
        app.pick(PickerKind::Login, Choice::new("claude", "Claude Code", ""));
        assert!(
            matches!(&app.dialog, Some(Dialog::CheckingLogin {engine, select_engine:false,..}) if engine=="claude")
        );
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(cli_listing()));
        cli_account(
            &mut app,
            1,
            Ok(json!({ "connected": true, "borrowed": true })),
        );
        assert!(app.dialog.is_none());
        assert_eq!(
            app.flash_text(),
            Some("Claude Code : connecté via Claude Code, rien à connecter")
        );
        app.pick(PickerKind::Login, Choice::new("codex", "Codex", ""));
        account(
            &mut app,
            1,
            Ok(json!({ "connected": true, "borrowed": true })),
        );
        assert_eq!(
            app.flash_text(),
            Some("Codex : connecté via le CLI Codex, rien à connecter")
        );
        // Signed out of Claude Code since: /login finds it out and signs in here.
        app.pick(PickerKind::Login, Choice::new("claude", "Claude Code", ""));
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(cli_listing()));
        assert!(matches!(app.dialog, Some(Dialog::CheckingLogin { .. })));
        cli_account(&mut app, 1, Ok(json!({ "connected": false })));
        assert_eq!(sign_in(&app).provider(), Some("claude"));
    }

    #[test]
    fn a_failed_read_of_the_own_account_keeps_the_cli_login_out() {
        let mut app = claude_app();
        listing(&mut app, Ok(cli_listing()));
        account(
            &mut app,
            2,
            Ok(json!({ "connected": false, "error": "claude auth status : délai dépassé" })),
        );
        assert_eq!(
            app.destination("claude"),
            Destination::Failed("claude auth status : délai dépassé".into())
        );
        assert_eq!((app.instance(), cli_reads(&app)), (None, 0));
    }

    #[test]
    fn a_refresh_reads_the_cli_once_and_only_after_its_own_new_answer() {
        let mut app = on_claude_cli();
        assert_eq!(cli_reads(&app), 1);
        // Signed in since: the listing answers first, the old sign-out no longer counts.
        app.load_accounts();
        listing(&mut app, Ok(cli_listing()));
        assert_eq!(cli_reads(&app), 1);
        account(&mut app, 2, Ok(json!({ "connected": true })));
        assert_eq!(
            (cli_reads(&app), app.destination("claude")),
            (1, Destination::Own)
        );
        // Signed out again, own answer first: exactly one more read.
        app.load_accounts();
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(cli_listing()));
        assert_eq!(cli_reads(&app), 2);
        // A late answer of an earlier generation changes nothing.
        let stale = app.logins["claude"].generation - 1;
        app.update(Msg::Reply(
            Call::Account(2, stale),
            Ok(json!({ "connected": true })),
        ));
        assert_eq!(app.destination("claude"), Destination::Reading);
    }

    /// Claude's own account still read, listed with no CLI ready; `[Image #1] salut` typed
    /// and Enter pressed once.
    fn held_message() -> (App, tempfile::TempDir) {
        let mut app = claude_app();
        listing(&mut app, Ok(json!([])));
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("a.png");
        std::fs::write(&image, b"png").unwrap();
        app.update(Msg::Term(Event::Paste(image.display().to_string())));
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        (app, dir)
    }

    #[test]
    fn enter_during_the_sign_in_read_holds_the_message_then_sends_it_by_itself() {
        let (mut app, _dir) = held_message();
        assert_eq!(app.editor.text(), "[Image #1] salut");
        assert_eq!(app.editor.images().len(), 1);
        assert!(!app.busy && app.transcript.items.is_empty());
        app.prepare_ahead();
        for method in ["harness_start", "harness_resume", "harness_prepare"] {
            assert!(calls_of(&app, method).is_empty(), "{method}");
        }
        // The footer keeps saying what it waits for, after its message's time.
        for _ in 0..=FLASH_TICKS {
            app.update(Msg::Tick);
        }
        assert_eq!(app.flash_text(), Some("connexion en vérification…"));
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(app.flash_text(), Some("checking the sign-in…"));
        });
        // Known: it goes by itself, with its image, and the input is empty.
        account(&mut app, 2, Ok(json!({ "connected": false })));
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["instance"], Value::Null);
        assert_eq!(started[0]["images"].as_array().map(Vec::len), Some(1));
        assert!(app.editor.is_empty() && app.editor.images().is_empty());
        assert!(app.busy && app.flash_text().is_none());
    }

    #[test]
    fn enter_pressed_twice_during_the_read_sends_the_message_once() {
        let (mut app, _dir) = held_message();
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_start").is_empty());
        account(&mut app, 2, Ok(json!({ "connected": false })));
        // A later answer finds nothing held any more.
        listing(&mut app, Ok(json!([])));
        account(&mut app, 1, Ok(json!({ "connected": true })));
        assert_eq!(calls_of(&app, "harness_start").len(), 1);
        let users = app.transcript.items.iter();
        let users = users.filter(|item| matches!(item, Item::User(_))).count();
        assert_eq!(users, 1);
    }

    #[test]
    fn a_message_changed_during_the_read_does_not_go_by_itself() {
        let (mut app, _dir) = held_message();
        type_text(&mut app, " !");
        account(&mut app, 2, Ok(json!({ "connected": false })));
        assert!(calls_of(&app, "harness_start").is_empty());
        assert_eq!(app.editor.text(), "[Image #1] salut !");
        assert_eq!(app.flash_text(), Some("prêt : appuie sur entrée"));
        crate::i18n::with(crate::i18n::Lang::En, || {
            let (mut app, _dir) = held_message();
            type_text(&mut app, " !");
            account(&mut app, 2, Ok(json!({ "connected": false })));
            assert_eq!(app.flash_text(), Some("ready: press enter"));
        });
        // The next Enter sends it as it is now.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_start").len(), 1);
    }

    #[test]
    fn an_image_added_during_the_read_keeps_the_message_from_going_by_itself() {
        let (mut app, dir) = held_message();
        let other = dir.path().join("b.png");
        std::fs::write(&other, b"png").unwrap();
        app.update(Msg::Term(Event::Paste(other.display().to_string())));
        // Same text with the image's marker removed again: only the images differ.
        assert_eq!(app.editor.images().len(), 2);
        app.editor.set("[Image #1] salut".into());
        account(&mut app, 2, Ok(json!({ "connected": false })));
        assert!(calls_of(&app, "harness_start").is_empty());
        assert_eq!(app.flash_text(), Some("prêt : appuie sur entrée"));
    }

    #[test]
    fn a_failed_read_during_the_wait_sends_nothing() {
        let (mut app, _dir) = held_message();
        account(
            &mut app,
            2,
            Ok(json!({ "connected": false, "error": "délai dépassé" })),
        );
        assert!(calls_of(&app, "harness_start").is_empty());
        assert_eq!(app.editor.text(), "[Image #1] salut");
        assert_eq!(
            app.flash_text(),
            Some("délai dépassé · entrée relit la connexion")
        );
    }

    #[test]
    fn an_engine_chosen_during_the_read_takes_the_held_message() {
        let (mut app, _dir) = held_message();
        account(&mut app, 1, Ok(json!({ "connected": true })));
        assert!(calls_of(&app, "harness_start").is_empty());
        // Codex's sign-in is known: the message goes to it as it is chosen, with no other
        // answer to wait for.
        app.pick(PickerKind::Engine, Choice::new("codex", "Codex", ""));
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["engine"], "codex");
        // Claude's read answering late sends nothing more.
        account(&mut app, 2, Ok(json!({ "connected": false })));
        assert_eq!(calls_of(&app, "harness_start").len(), 1);
    }

    #[test]
    fn a_held_message_goes_with_the_fast_tier_kept_for_the_engine_chosen() {
        let (mut app, dir) = held_message();
        let last = dir.path().join("last.json");
        std::fs::write(
            &last,
            r#"{ "engines": { "codex": { "speedFast": true } } }"#,
        )
        .unwrap();
        app.settings.last = Some(last);
        account(&mut app, 1, Ok(json!({ "connected": true })));
        // Codex is signed in, its model list not read yet: the message waits for it.
        app.pick(PickerKind::Engine, Choice::new("codex", "Codex", ""));
        assert!(calls_of(&app, "harness_start").is_empty());
        assert_eq!(app.flash_text(), Some("connexion en vérification…"));
        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Ok(json!([{ "id": "gpt-sol", "name": "GPT-Sol",
                "fast": { "id": "priority" } }])),
        ));
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["engine"], "codex");
        assert_eq!(started[0]["fast"], "priority");
    }

    #[test]
    fn a_failed_read_is_said_and_enter_reads_it_again() {
        let mut app = claude_app();
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(cli_listing()));
        send_text(&mut app, "salut");
        cli_account(&mut app, 1, Err("délai dépassé".into()));
        assert!(app.flash_text().unwrap().contains("délai dépassé"));
        assert_eq!(app.editor.text(), "salut");
        // Enter reads it again, then sends once it is known.
        let reads = calls_of(&app, "harness_account").len();
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_account").len(), reads + 1);
        assert!(calls_of(&app, "harness_start").is_empty());
        account(&mut app, 2, Ok(json!({ "connected": false })));
        cli_account(&mut app, 1, Ok(json!({ "connected": true })));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_start")[0]["instance"], "claude-cli");
    }

    /// A past session journaled on `claude-cli` alone, as the harness writes it.
    fn cli_past() -> Past {
        let created = json!([{ "kind": "task.created", "taskId": "desk-cli", "tsMs": 10,
            "payload": { "repo": "/projets/demo", "instance": "claude-cli", "inPlace": true } }]);
        sessions::read(&created, &json!([])).remove(0)
    }

    #[test]
    fn a_journal_naming_only_a_default_instance_waits_for_the_latest_listing() {
        // As an older harness journaled a task on Claude's default instance: no `engine`.
        let created = json!([{ "kind": "task.created", "taskId": "desk-own", "tsMs": 10,
            "payload": { "repo": "/projets/demo", "instance": "claude", "inPlace": true } }]);
        let past = sessions::read(&created, &json!([])).remove(0);
        assert!(!past.engine_named);
        let mut app = claude_app();
        app.open_past(past);
        // The listing is still read: nothing goes.
        send_text(&mut app, "suite");
        assert!(calls_of(&app, "harness_resume").is_empty());
        // Refused, then without the instance: said, never resumed.
        listing(&mut app, Err("liste refusée".into()));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.flash_text().unwrap().starts_with("liste refusée"));
        listing(&mut app, Ok(json!([])));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_resume").is_empty());
        // Listed with it: resumed once.
        listing(&mut app, Ok(cli_listing()));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let resumed = calls_of(&app, "harness_resume");
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0]["instance"], "claude");
    }

    #[test]
    fn a_past_session_whose_instance_cannot_be_found_says_why_and_reads_again() {
        // The listing refused: said, and Enter lists again.
        let mut app = claude_app();
        listing(&mut app, Err("liste refusée".into()));
        app.open_past(cli_past());
        let listings = calls_of(&app, "harness_provider_instances").len();
        send_text(&mut app, "suite");
        assert!(calls_of(&app, "harness_resume").is_empty());
        assert!(app.flash_text().unwrap().contains("liste refusée"));
        assert_eq!(
            calls_of(&app, "harness_provider_instances").len(),
            listings + 1
        );
        // Still listed again: Enter waits, it does not ask once more.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_provider_instances").len(),
            listings + 1
        );
        // Listed again with its instance: still nothing before the engines asked again
        // answer, the previous list no longer counts; then it resumes on its driver.
        listing(&mut app, Ok(cli_listing()));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_resume").is_empty());
        let engines = json!(app.engines.clone());
        app.update(Msg::Reply(Call::Engines, Ok(engines)));
        // The engines answer asks the instances again: the earlier listing no longer
        // counts, and one without the instance is said, never resumed.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_resume").is_empty());
        listing(&mut app, Ok(json!([])));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_resume").is_empty());
        assert!(app.flash_text().unwrap().contains("claude-cli"));
        // Listed again, with it: resumed on its driver.
        listing(&mut app, Ok(cli_listing()));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let resumed = calls_of(&app, "harness_resume");
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0]["engine"], "claude");
        assert_eq!(resumed[0]["instance"], "claude-cli");
        // A listing without its instance any more: said, never waited for.
        let mut gone = claude_app();
        listing(&mut gone, Ok(json!([])));
        gone.open_past(cli_past());
        send_text(&mut gone, "suite");
        assert!(gone.flash_text().unwrap().contains("claude-cli"));
        assert!(calls_of(&gone, "harness_resume").is_empty());
        // No engine list: said too.
        let mut refused = claude_app();
        refused.update(Msg::Reply(Call::Engines, Err("pas de réponse".into())));
        refused.open_past(cli_past());
        send_text(&mut refused, "suite");
        assert!(refused.flash_text().unwrap().contains("pas de réponse"));
    }

    #[test]
    fn a_journal_naming_only_an_instance_waits_for_the_listing_a_key_asked() {
        let mut app = claude_app();
        listing(&mut app, Ok(cli_listing()));
        app.open_past(cli_past());
        app.update(Msg::Reply(
            Call::KeyAdd(1),
            Ok(json!({ "id": "openrouter-1" })),
        ));
        send_text(&mut app, "suite");
        assert!(calls_of(&app, "harness_resume").is_empty());
        assert_eq!(app.destination("claude-cli"), Destination::Reading);
        // The new listing no longer has the instance: said, never resumed.
        listing(&mut app, Ok(json!([])));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_resume").is_empty());
        assert!(app.flash_text().unwrap().contains("claude-cli"));
    }

    #[test]
    fn esc_before_a_refused_start_or_resume_leaves_the_queue_free() {
        let mut app = claude_app();
        account(&mut app, 2, Ok(json!({ "connected": true })));
        send_text(&mut app, "salut");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.halting);
        app.update(Msg::Reply(Call::Start, Err("refusée".into())));
        assert!(!app.halting);
        // The same for a past session whose resume is refused.
        let mut app = claude_app();
        listing(&mut app, Ok(cli_listing()));
        app.open_past(cli_past());
        send_text(&mut app, "suite");
        assert_eq!(calls_of(&app, "harness_resume").len(), 1);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.halting);
        app.update(Msg::Reply(Call::Resume, Err("refusée".into())));
        assert!(!app.halting);
        // A resume refused while its turn runs ends that turn on screen, failed.
        let mut app = claude_app();
        listing(&mut app, Ok(cli_listing()));
        app.open_past(cli_past());
        send_text(&mut app, "reprends");
        assert!(app.busy);
        app.update(Msg::Reply(Call::Resume, Err("refusée".into())));
        assert!(!app.busy);
        assert!(
            matches!(app.transcript.items.last(), Some(Item::Footer(footer)) if footer.outcome == Outcome::Failed),
            "{:?}",
            app.transcript.items.last()
        );
        app.editor.take();
        send_text(&mut app, "encore");
        assert!(app.queued.is_empty());
        assert_eq!(calls_of(&app, "harness_resume").len(), 2);
    }

    #[test]
    fn another_engine_s_catalog_goes_as_soon_as_the_engine_changes() {
        let mut app = claude_app();
        app.settings.engine = Some("codex".into());
        account(&mut app, 1, Ok(json!({ "connected": true })));
        let codex = app.models_asked;
        app.update(Msg::Reply(
            Call::Models(codex),
            Ok(json!([{ "id": "gpt-sol" }])),
        ));
        assert_eq!(app.models.len(), 1);
        // Keep Codex until Claude is ready, then drop its list and any late answer.
        app.pick(PickerKind::Engine, Choice::new("claude", "Claude Code", ""));
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        assert_eq!(app.models.len(), 1);
        account(&mut app, 2, Ok(json!({ "connected": true })));
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        assert!(app.models.is_empty());
        app.update(Msg::Reply(
            Call::Models(codex),
            Ok(json!([{ "id": "gpt-sol" }])),
        ));
        assert!(app.models.is_empty());
    }

    #[test]
    fn a_key_just_saved_is_waited_for_before_a_task_starts() {
        let mut app = app();
        app.engines.push(json!({
            "id": "openrouter", "name": "OpenRouter", "api": true, "enabled": true,
            "apiEndpoints": [{ "id": "openrouter", "name": "OpenRouter" }],
        }));
        listing(&mut app, Ok(json!([])));
        app.settings.engine = Some("openrouter".into());
        app.update(Msg::Reply(
            Call::KeyAdd(0),
            Ok(json!({ "id": "openrouter-perso" })),
        ));
        send_text(&mut app, "salut");
        assert!(calls_of(&app, "harness_start").is_empty());
        listing(
            &mut app,
            Ok(json!([{ "id": "openrouter-perso", "driver": "openrouter",
            "auth": "api-key", "availability": { "state": "ready" } }])),
        );
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_start")[0]["instance"],
            "openrouter-perso"
        );
    }

    #[test]
    fn new_before_the_listing_still_finds_the_engine_of_the_instance() {
        let mut app = claude_app();
        app.open_past(cli_past());
        app.command("new");
        account(&mut app, 2, Ok(json!({ "connected": true })));
        listing(&mut app, Ok(cli_listing()));
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        send_text(&mut app, "salut");
        assert_eq!(calls_of(&app, "harness_start")[0]["engine"], "claude");
    }

    #[test]
    fn login_lists_again_and_waits_for_the_read_in_flight() {
        let mut app = claude_app();
        // Signed out, and no CLI ready in the last listing.
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(json!([])));
        let own_reads = calls_of(&app, "harness_account").len();
        app.pick(PickerKind::Login, Choice::new("claude", "Claude Code", ""));
        // A second choice while it is read starts no second read of the account.
        app.pick(PickerKind::Login, Choice::new("claude", "Claude Code", ""));
        assert_eq!(calls_of(&app, "harness_account").len(), own_reads + 1);
        // Claude Code became ready meanwhile: the new listing finds it, no browser.
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(cli_listing()));
        cli_account(&mut app, 1, Ok(json!({ "connected": true })));
        assert!(app.dialog.is_none());
        assert!(calls_of(&app, "harness_login").is_empty());
        assert!(app
            .flash_text()
            .unwrap()
            .contains("connecté via Claude Code"));
    }

    #[test]
    fn an_older_login_choice_never_replaces_the_form_open_since() {
        let mut app = claude_app();
        app.engines.push(json!({
            "id": "openrouter", "name": "OpenRouter", "api": true, "enabled": true,
            "apiEndpoints": [{ "id": "openrouter", "name": "OpenRouter" }],
        }));
        app.pick(PickerKind::Login, Choice::new("claude", "Claude Code", ""));
        app.pick(
            PickerKind::Login,
            Choice::new("openrouter", "OpenRouter", ""),
        );
        type_text(&mut app, "sk-or");
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(json!([])));
        assert!(matches!(sign_in(&app).kind, SignInKind::ApiKey { .. }));
        assert_eq!(sign_in(&app).input, "sk-or");
        assert!(calls_of(&app, "harness_login").is_empty());
    }

    #[test]
    fn a_pending_resume_takes_the_draft_with_its_images_never_a_new_task() {
        let mut app = claude_app();
        app.settings.resume = Some(Resume::Last { all: false });
        account(&mut app, 2, Ok(json!({ "connected": true })));
        listing(&mut app, Ok(cli_listing()));
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("a.png");
        std::fs::write(&image, b"png").unwrap();
        app.update(Msg::Term(Event::Paste(image.display().to_string())));
        type_text(&mut app, "suite");
        // The account is known, the journal is not: Enter waits, the draft stays whole.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_start").is_empty());
        assert_eq!(app.editor.text(), "[Image #1] suite");
        let created = json!([{ "kind": "task.created", "taskId": "desk-own", "tsMs": 10,
            "payload": { "repo": "/projets/demo", "instance": "claude", "inPlace": true } }]);
        app.update(Msg::Reply(
            Call::Created(app.sessions_asked.get()),
            Ok(created),
        ));
        app.update(Msg::Reply(
            Call::Turns(app.sessions_asked.get()),
            Ok(json!([])),
        ));
        // The session opened, the draft held by Enter resumes it by itself, with its image.
        assert_eq!(app.task.as_deref(), Some("desk-own"));
        assert_eq!((app.editor.text(), app.editor.images().len()), ("", 0));
        let resumed = calls_of(&app, "harness_resume");
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0]["images"].as_array().map(Vec::len), Some(1));
        assert!(calls_of(&app, "harness_start").is_empty());
        // The turn over, /new closes the task and keeps a draft's images with its text.
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": "desk-own", "state": "running" }),
        );
        idle(&mut app, "desk-own");
        assert!(!app.busy);
        app.update(Msg::Term(Event::Paste(image.display().to_string())));
        app.command("new");
        assert!(app.task.is_none());
        assert_eq!(calls_of(&app, "harness_close")[0]["taskId"], "desk-own");
        assert_eq!(
            (app.editor.text(), app.editor.images().len()),
            ("[Image #1] ", 1)
        );
        // A journal that cannot be read ends the wait.
        let mut unread = claude_app();
        unread.settings.resume = Some(Resume::Last { all: false });
        account(&mut unread, 2, Ok(json!({ "connected": true })));
        unread.update(Msg::Reply(
            Call::Created(unread.sessions_asked.get()),
            Err("journal illisible".into()),
        ));
        send_text(&mut unread, "salut");
        assert_eq!(calls_of(&unread, "harness_start").len(), 1);
    }

    /// Issue #52: the engine was locked for the whole session. Between two turns it now
    /// changes: the task closes, and the next message reopens it on the new engine, once
    /// the harness said it closed, without the former engine's account.
    #[test]
    fn the_engine_changes_between_turns_and_the_next_message_resumes_on_it() {
        let mut app = claude_app();
        account(&mut app, 1, Ok(json!({ "connected": true })));
        account(&mut app, 2, Ok(json!({ "connected": true })));
        let task = running(&mut app);
        let codex = || Choice::new("codex", "Codex", "");
        // During a turn: refused, nothing closed.
        app.pick(PickerKind::Engine, codex());
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        assert_eq!(app.flash_text(), Some(busy()));
        assert!(calls_of(&app, "harness_close").is_empty());
        idle(&mut app, &task);
        app.pick(PickerKind::Engine, codex());
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        assert_eq!(calls_of(&app, "harness_close")[0]["taskId"], json!(task));
        let said = |app: &App, text: &str| {
            app.transcript
                .items
                .iter()
                .any(|item| matches!(item, Item::Info(info) if info.contains(text)))
        };
        assert!(app
            .flash_text()
            .is_some_and(|flash| flash.contains("moteur : Claude → ChatGPT")));
        // Sent before the harness said the task closed: it waits, then goes.
        send_text(&mut app, "encore");
        assert!(calls_of(&app, "harness_resume").is_empty());
        assert!(calls_of(&app, "harness_send").is_empty());
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "closed" }),
        );
        let resumed = calls_of(&app, "harness_resume");
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0]["taskId"], json!(task));
        assert_eq!(resumed[0]["engine"], "codex");
        assert_eq!(resumed[0]["consigne"], "encore");
        assert!(resumed[0].get("account").is_none(), "{}", resumed[0]);
        assert!(!said(&app, "session fermée par le harness"));
        assert!(app.busy);
    }

    #[test]
    fn a_live_engine_change_sends_to_the_target_and_restores_a_refused_draft() {
        let mut app = claude_app();
        account(&mut app, 1, Ok(json!({ "connected": true })));
        account(&mut app, 2, Ok(json!({ "connected": true })));
        app.status["engineSwitchProtocol"] = json!(1);
        let task = running(&mut app);
        idle(&mut app, &task);
        app.pick(PickerKind::Engine, Choice::new("codex", "Codex", ""));
        send_text(&mut app, "reprends");
        assert!(calls_of(&app, "harness_close").is_empty());
        assert!(calls_of(&app, "harness_resume").is_empty());
        let params = calls_of(&app, "harness_send").pop().unwrap();
        assert_eq!(params["taskId"], task);
        assert_eq!(params["engine"], "codex");
        assert_eq!(params["consigne"], "reprends");
        app.update(Msg::Reply(
            Call::SwitchEngine(task, Box::new(params)),
            Err("destination unavailable".into()),
        ));
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        assert_eq!(app.editor.text(), "reprends");
        assert!(!app.closed && !app.busy);
    }

    /// A past session opened by `/resume` changes engine before its first message too: no
    /// task to close, its account stays behind.
    #[test]
    fn a_past_session_resumes_on_the_engine_chosen_before_its_first_message() {
        let mut app = claude_app();
        account(&mut app, 1, Ok(json!({ "connected": true })));
        app.task = Some("desk-past".into());
        app.closed = true;
        app.past = Some(Past {
            id: "desk-past".into(),
            coordinator: None,
            origin: None,
            engine: "claude".into(),
            engine_named: true,
            instance: None,
            account: Some("claude-pro".into()),
            repo: PathBuf::from("/projets/demo"),
            placement: "worktree".into(),
            at_ms: 0,
            created_ms: 0,
            title: "passée".into(),
            turns: 1,
        });
        app.pick(PickerKind::Engine, Choice::new("codex", "Codex", ""));
        assert!(calls_of(&app, "harness_close").is_empty());
        send_text(&mut app, "suite");
        let resumed = calls_of(&app, "harness_resume");
        assert_eq!(resumed.len(), 1, "{:?}", app.flash_text());
        assert_eq!(resumed[0]["engine"], "codex");
        assert!(resumed[0].get("account").is_none(), "{}", resumed[0]);
    }

    #[test]
    fn resume_from_an_open_session_holds_enter_until_its_journal_answers() {
        let mut app = claude_app();
        account(&mut app, 2, Ok(json!({ "connected": true })));
        let task = running(&mut app);
        idle(&mut app, &task);
        assert!(!app.busy);
        app.command("resume");
        app.dialog = None;
        send_text(&mut app, "encore");
        assert!(calls_of(&app, "harness_send").is_empty());
        assert_eq!(app.editor.text(), "encore");
    }

    #[test]
    fn enter_during_a_resume_after_esc_neither_queues_nor_clears() {
        let mut app = claude_app();
        account(&mut app, 2, Ok(json!({ "connected": true })));
        let task = running(&mut app);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.halting);
        app.command("resume");
        send_text(&mut app, "encore");
        assert!(app.queued.is_empty());
        assert_eq!(app.editor.text(), "encore");
        // The stopped turn ends: nothing goes to the task being left.
        idle(&mut app, &task);
        assert!(calls_of(&app, "harness_send").is_empty());
    }

    #[test]
    fn a_resume_ending_without_a_session_keeps_its_reason_on_screen() {
        // An empty journal: « aucune session », never « prêt », even after a late read.
        let mut app = claude_app();
        app.settings.resume = Some(Resume::Last { all: false });
        send_text(&mut app, "salut");
        app.update(Msg::Reply(
            Call::Created(app.sessions_asked.get()),
            Ok(json!([])),
        ));
        app.update(Msg::Reply(
            Call::Turns(app.sessions_asked.get()),
            Ok(json!([])),
        ));
        let none = app.flash_text().unwrap().to_owned();
        assert!(none.contains("aucune session"), "{none}");
        account(&mut app, 2, Ok(json!({ "connected": true })));
        assert_eq!(app.flash_text(), Some(none.as_str()));
        // A journal that fails: its error stays too.
        let mut app = claude_app();
        app.settings.resume = Some(Resume::Last { all: false });
        send_text(&mut app, "salut");
        app.update(Msg::Reply(
            Call::Created(app.sessions_asked.get()),
            Err("journal illisible".into()),
        ));
        account(&mut app, 2, Ok(json!({ "connected": true })));
        assert!(app.flash_text().unwrap().contains("journal illisible"));
    }

    #[test]
    fn an_older_journal_reading_never_ends_a_newer_resume() {
        let mut app = claude_app();
        account(&mut app, 2, Ok(json!({ "connected": true })));
        app.command("resume");
        let first = app.sessions_asked.get();
        app.dialog = None;
        app.command("resume");
        app.update(Msg::SessionsPage(first, Err("délai dépassé".into())));
        // Still waiting for the newer reading: Enter starts nothing.
        send_text(&mut app, "salut");
        assert!(calls_of(&app, "harness_start").is_empty());
        let created = json!([{ "kind": "task.created", "taskId": "desk-own", "tsMs": 10,
            "payload": { "repo": "/projets/demo", "instance": "claude", "inPlace": true } }]);
        app.update(Msg::SessionsPage(
            app.sessions_asked.get(),
            Ok(sessions::Page {
                sessions: sessions::read(&created, &json!([])),
                before: None,
            }),
        ));
        assert!(
            matches!(&app.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Session)
        );
    }

    #[test]
    fn a_refused_listing_fails_an_engine_billed_to_the_api() {
        let mut app = app();
        app.engines.push(json!({
            "id": "openrouter", "name": "OpenRouter", "api": true, "enabled": true,
            "apiEndpoints": [{ "id": "openrouter", "name": "OpenRouter" }],
        }));
        app.settings.engine = Some("openrouter".into());
        listing(&mut app, Err("liste refusée".into()));
        send_text(&mut app, "salut");
        assert!(calls_of(&app, "harness_start").is_empty());
        assert!(app.flash_text().unwrap().starts_with("liste refusée"));
    }

    #[test]
    fn enter_asks_the_engines_again_for_a_past_session_s_unknown_driver() {
        let mut app = claude_app();
        listing(&mut app, Ok(json!([])));
        app.open_past(cli_past());
        let asked = calls_of(&app, "harness_engines").len();
        send_text(&mut app, "suite");
        assert_eq!(calls_of(&app, "harness_engines").len(), asked + 1);
        // Asked: Enter waits for that answer, it does not ask again.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_engines").len(), asked + 1);
        assert!(calls_of(&app, "harness_resume").is_empty());
    }

    #[test]
    fn a_past_session_resolves_its_driver_only_from_the_current_listing() {
        let mut app = claude_app();
        listing(&mut app, Ok(cli_listing()));
        // A listing is read again when the session opens: the previous one does not count.
        app.load_accounts();
        app.open_past(cli_past());
        assert_eq!(app.settings.engine.as_deref(), Some("claude-cli"));
        listing(&mut app, Err("liste refusée".into()));
        send_text(&mut app, "suite");
        assert!(calls_of(&app, "harness_resume").is_empty());
        assert!(app.flash_text().unwrap().starts_with("liste refusée"));
    }

    #[test]
    fn switching_engine_during_the_reads_after_a_sign_in_drops_the_old_list() {
        let mut app = claude_app();
        app.settings.engine = Some("codex".into());
        account(&mut app, 1, Ok(json!({ "connected": true })));
        let codex = app.models_asked;
        app.update(Msg::Reply(
            Call::Models(codex),
            Ok(json!([{ "id": "gpt-sol" }])),
        ));
        // Signed in somewhere: everything is read again, then Claude is picked meanwhile.
        app.load_accounts();
        app.pick(PickerKind::Engine, Choice::new("claude", "Claude Code", ""));
        assert!(matches!(app.dialog, Some(Dialog::CheckingLogin { .. })));
        account(&mut app, 2, Ok(json!({ "connected": true })));
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        assert!(app.models.is_empty());
        app.update(Msg::Reply(
            Call::Models(codex),
            Ok(json!([{ "id": "gpt-sol" }])),
        ));
        assert!(app.models.is_empty());
    }

    #[test]
    fn the_model_list_follows_the_destination_on_new_and_after_login() {
        let mut app = claude_app();
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(cli_listing()));
        let first = app.models_asked;
        cli_account(&mut app, 1, Ok(json!({ "connected": true })));
        let last_models = |app: &App| calls_of(app, "harness_models").last().cloned().unwrap();
        assert_eq!(last_models(&app)["instance"], "claude-cli");
        // A late answer to an earlier request is dropped.
        app.update(Msg::Reply(Call::Models(first), Err("non connecté".into())));
        assert_eq!(app.models_error, None);
        // A session journaled on Claude's own instance keeps it for its models.
        let created = json!([{ "kind": "task.created", "taskId": "desk-own", "tsMs": 10,
            "payload": { "repo": "/projets/demo", "instance": "claude", "inPlace": true } }]);
        app.open_past(sessions::read(&created, &json!([])).remove(0));
        assert_eq!(last_models(&app)["instance"], "claude");
        // /new: read again, then the list of where a new session goes.
        app.command("new");
        account(&mut app, 2, Ok(json!({ "connected": false })));
        cli_account(&mut app, 1, Ok(json!({ "connected": true })));
        assert_eq!(last_models(&app)["instance"], "claude-cli");
        // /login finds the own account signed in now: its own list.
        app.pick(PickerKind::Login, Choice::new("claude", "Claude Code", ""));
        account(&mut app, 2, Ok(json!({ "connected": true })));
        assert_eq!(last_models(&app)["instance"], Value::Null);
    }

    /// The ChatGPT sign-in box open, as /login opens it once Codex reads signed out.
    fn chatgpt_sign_in() -> App {
        let mut app = app();
        app.engines[1]["accounts"] = json!(true);
        app.engines[1]["provider"] = json!("chatgpt");
        app.pick(PickerKind::Login, Choice::new("codex", "Codex", ""));
        account(&mut app, 1, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(json!([])));
        assert_eq!(sign_in(&app).provider(), Some("chatgpt"));
        app
    }

    fn tick(app: &mut App, times: usize) {
        for _ in 0..times {
            app.update(Msg::Tick);
        }
    }

    /// The open box's device code request answers.
    fn device_reply(app: &mut App, answer: Result<Value, String>) {
        let attempt = sign_in(app).attempt;
        app.update(Msg::Reply(Call::LoginDeviceCode(attempt), answer));
    }

    fn device() -> Value {
        json!({ "url": "https://auth.openai.com/codex/device", "code": "ABCD-1234" })
    }

    #[test]
    fn logout_confirms_the_exact_managed_account_then_refreshes() {
        let mut app = claude_app();
        app.command("logout");
        let attempt = app.sign_ins;
        app.update(Msg::Reply(
            Call::LogoutInstances(attempt),
            Ok(cli_listing()),
        ));
        app.update(Msg::Reply(
            Call::LogoutAccount(attempt, "codex".into(), "chatgpt".into()),
            Ok(json!({"connected":true,"borrowed":true})),
        ));
        app.update(Msg::Reply(
            Call::LogoutAccount(attempt, "claude".into(), "claude".into()),
            Ok(json!({"connected":true,"borrowed":false,"account":"default"})),
        ));
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("no accounts")
        };
        assert_eq!(picker.choices.len(), 1);
        assert_eq!(picker.choices[0].label, "claude");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.dialog, Some(Dialog::Confirm { .. })));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_logout").is_empty());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_logout"),
            [json!({"provider":"claude","account":"default"})]
        );
        let checks = calls_of(&app, "harness_account").len();
        app.update(Msg::Reply(Call::Logout, Ok(Value::Null)));
        assert!(calls_of(&app, "harness_account").len() > checks);
        account(&mut app, 2, Ok(json!({"connected":false})));
        listing(&mut app, Ok(json!([])));
        assert!(app.engine_hint(&app.engines[2]).contains("non connecté"));
    }

    #[test]
    fn logout_cannot_race_a_turn_and_rejects_late_listings() {
        let mut app = claude_app();
        app.busy = true;
        app.command("logout");
        assert!(app.dialog.is_none());
        app.busy = false;
        app.command("logout");
        let attempt = app.sign_ins;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.command("logout");
        app.update(Msg::Reply(
            Call::LogoutInstances(attempt),
            Ok(json!([openrouter_key("stale")])),
        ));
        let current = app.sign_ins;
        app.update(Msg::Reply(
            Call::LogoutInstances(current),
            Ok(json!([openrouter_key("current")])),
        ));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.busy = true;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_provider_instance_remove").is_empty());
        app.busy = false;
        app.command("logout");
        app.update(Msg::Reply(
            Call::LogoutInstances(app.sign_ins),
            Ok(json!([openrouter_key("current")])),
        ));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_provider_instance_remove"),
            [json!({"instance":"current"})]
        );
        app.update(Msg::Reply(
            Call::Logout,
            Err("unknown method: harness_provider_instance_remove".into()),
        ));
        assert!(app.flash_text().unwrap().contains("Mets-le à jour"));
    }

    #[test]
    fn logout_selects_one_agent_connection_without_a_secret() {
        let mut app = app();
        app.engines[0]["terminalLogin"] = json!(true);
        app.engines[0]["provider"] = json!("opencode");
        app.command("logout");
        let attempt = app.sign_ins;
        app.update(Msg::Reply(Call::LogoutInstances(attempt), Ok(json!([]))));
        app.update(Msg::Reply(
            Call::LogoutAccount(attempt, "opencode".into(), "opencode".into()),
            Ok(
                json!({"connected":true,"connections":[{"id":"openai","connections":[
                {"id":"first"},{"id":"second","label":"work"}]}]}),
            ),
        ));
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_engine_sign_out"),
            [json!({
            "engine":"opencode","provider":"openai","credential":"second"})]
        );
    }

    fn with_grok(methods: Value) -> App {
        let mut app = app();
        app.engines.push(json!({
            "id": "grok", "name": "Grok", "provider": "grok",
            "accounts": true, "loginMethods": methods,
        }));
        app
    }

    fn grok_login_fixture(borrowed: bool, methods: Value) -> App {
        let mut app = with_grok(methods);
        let index = app.engines.len() - 1;
        app.pick(PickerKind::Login, Choice::new("grok", "Grok", ""));
        account(
            &mut app,
            index,
            Ok(json!({"connected":borrowed,"borrowed":borrowed})),
        );
        listing(&mut app, Ok(json!([])));
        app
    }

    fn grok_account(app: &mut App, connected: bool) {
        let index = app
            .engines
            .iter()
            .position(|row| row["id"] == "grok")
            .unwrap();
        account(app, index, Ok(json!({"connected":connected})));
        listing(app, Ok(json!([])));
    }

    #[test]
    fn connect_engine_rechecks_the_current_signed_out_engine_in_one_enter() {
        for pasted in [false, true] {
            let mut app = with_grok(json!(["device"]));
            app.settings.engine = Some("grok".into());
            app.settings.model = Some("grok-4.7-build-fast".into());
            grok_account(&mut app, false);
            app.sent.borrow_mut().clear();
            if pasted {
                app.update(Msg::Term(Event::Paste("/moteur Grok".into())));
            } else {
                type_text(&mut app, "/engine grok");
                assert!(picker_of(&app).inline);
            }
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert!(app.editor.is_empty());
            assert!(
                !matches!(&app.dialog, Some(Dialog::Picker(p)) if p.kind == PickerKind::Engine)
            );
            assert_eq!(
                calls_of(&app, "harness_account"),
                [json!({"provider":"grok"})]
            );
            grok_account(&mut app, false);
            assert!(sign_in(&app).device_expected);
            assert_eq!(
                calls_of(&app, "harness_login"),
                [json!({"provider":"grok","loginMethod":"device"})]
            );
            assert_eq!(app.settings.model.as_deref(), Some("grok-4.7-build-fast"));
            assert!(calls_of(&app, "harness_start").is_empty());
        }
    }

    #[test]
    fn connect_engine_aliases_choose_a_provider_without_switching_the_conversation() {
        for cmd in ["/connect", "/connexion", "/signin", "/login"] {
            let mut app = with_grok(json!(["device"]));
            grok_account(&mut app, false);
            type_text(&mut app, cmd);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(picker_of(&app).kind, PickerKind::Login, "{cmd}");
            type_text(&mut app, "grok");
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            grok_account(&mut app, false);
            let attempt = sign_in(&app).attempt;
            app.update(Msg::Reply(Call::Login(attempt), Ok(json!("connected"))));
            assert_eq!(app.settings.engine.as_deref(), Some("codex"));
            assert!(calls_of(&app, "harness_start").is_empty());
        }
    }

    #[test]
    fn connect_engine_switch_waits_for_matching_login_and_ignores_a_cancelled_result() {
        let mut app = with_grok(json!(["device"]));
        grok_account(&mut app, false);
        for line in ["/connect grok", "/engine grok"] {
            type_text(&mut app, line);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            grok_account(&mut app, false);
            let attempt = sign_in(&app).attempt;
            assert_eq!(app.settings.engine.as_deref(), Some("codex"));
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            app.update(Msg::Reply(Call::Login(attempt), Ok(json!("connected"))));
            assert_eq!(app.settings.engine.as_deref(), Some("codex"));
            grok_account(&mut app, false);
        }
        type_text(&mut app, "/engine");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        type_text(&mut app, "grok");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        grok_account(&mut app, false);
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(Call::Login(attempt), Ok(json!("connected"))));
        assert_eq!(app.settings.engine.as_deref(), Some("grok"));
        assert!(calls_of(&app, "harness_start").is_empty());
    }

    #[test]
    fn connect_engine_replaces_an_expired_cli_only_after_sign_in_on_the_same_task() {
        for (command, live, instance, cli_connected, expected) in [
            ("/connect grok", false, "grok-cli", false, "grok"),
            ("/engine grok", true, "grok-cli", false, "grok"),
            ("/connect grok", false, "grok-cli", true, "grok-cli"),
            ("/connect grok", false, "grok-named", false, "grok-named"),
        ] {
            let mut app = with_grok(json!(["device"]));
            let task = "desk-grok";
            let account_id = if instance == "grok-cli" {
                "cli"
            } else {
                "named"
            };
            let history = json!([{"kind":"task.created", "taskId":task, "tsMs":10,
                "payload":{"repo":"/projets/demo","engine":"grok","instance":instance,
                    "account":account_id,"inPlace":true}}]);
            if live {
                app.status["engineSwitchProtocol"] = json!(1);
                app.states.insert(task.into(), "idle".into());
            }
            app.open_past(sessions::read(&history, &json!([])).remove(0));
            app.settings.model = Some("grok-4.7-build-fast".into());
            app.settings.effort = Some("high".into());
            let instances = json!([
                {"id":"grok-cli","driver":"grok","auth":"subscription","borrowed":true,
                    "default":false,"availability":{"state":"ready"}},
                {"id":"grok-named","driver":"grok","auth":"subscription","borrowed":false,
                    "default":false,"availability":{"state":"ready"}},
                {"id":"grok","driver":"grok","auth":"subscription","borrowed":false,
                    "default":true,"availability":{"state":"ready"}}
            ]);
            let at = app.engines.len() - 1;
            type_text(&mut app, command);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            account(&mut app, at, Ok(json!({"connected":false})));
            listing(&mut app, Ok(instances));
            cli_account(&mut app, 0, Ok(json!({"connected":cli_connected})));
            if cli_connected {
                assert_eq!(picker_of(&app).kind, PickerKind::GrokLogin);
                press(&mut app, KeyCode::Down, KeyModifiers::NONE);
                press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            }
            assert_eq!(app.instance().as_deref(), Some(instance));
            let attempt = sign_in(&app).attempt;
            app.update(Msg::Reply(Call::Login(attempt), Ok(json!("connected"))));
            assert_eq!(app.settings.model.as_deref(), Some("grok-4.7-build-fast"));
            assert_eq!(app.settings.effort.as_deref(), Some("high"));
            for method in [
                "harness_send",
                "harness_resume",
                "harness_start",
                "harness_close",
            ] {
                assert!(calls_of(&app, method).is_empty());
            }
            send_text(&mut app, "continue");
            let sent = calls_of(
                &app,
                if live {
                    "harness_send"
                } else {
                    "harness_resume"
                },
            );
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["taskId"], task);
            assert_eq!(sent[0]["engine"], "grok");
            assert_eq!(sent[0]["instance"], expected);
            if instance == expected {
                assert_eq!(sent[0]["account"], account_id);
            } else {
                assert!(sent[0].get("account").is_none());
            }
        }
    }

    #[test]
    fn connect_engine_picker_keeps_the_highlight_and_updates_sign_in_in_place() {
        let mut app = claude_app();
        type_text(&mut app, "/connect");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        type_text(&mut app, "clau");
        assert_eq!(picker_of(&app).chosen().unwrap().id, "claude");
        reads_find_the_cli(&mut app);
        let picker = picker_of(&app);
        assert_eq!(picker.filter, "clau");
        let choice = picker.chosen().unwrap();
        assert_eq!(choice.id, "claude");
        assert!(choice.hint.contains(crate::doctor::via_cli("claude")));
        assert!(calls_of(&app, "harness_login").is_empty());
    }

    #[test]
    fn connect_engine_uses_a_login_restored_during_the_check_without_another_prompt() {
        let mut app = with_grok(json!(["device"]));
        grok_account(&mut app, false);
        type_text(&mut app, "/engine grok");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        grok_account(&mut app, true);
        assert_eq!(app.settings.engine.as_deref(), Some("grok"));
        assert!(app.dialog.is_none());
        assert!(calls_of(&app, "harness_login").is_empty());
    }

    #[test]
    fn connect_engine_codex_method_switches_only_when_the_login_succeeds() {
        for success in [false, true] {
            let mut app = claude_app();
            app.engines[1]["loginMethods"] = json!(["browser", "device"]);
            type_text(&mut app, "/engine codex");
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            account(&mut app, 1, Ok(json!({"connected":false})));
            listing(&mut app, Ok(json!([])));
            assert_eq!(
                picker_of(&app).kind,
                PickerKind::CodexLogin {
                    select_engine: true
                }
            );
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            let attempt = sign_in(&app).attempt;
            assert!(sign_in(&app).device_expected);
            assert_eq!(app.settings.engine.as_deref(), Some("claude"));
            let result = if success {
                Ok(json!("connected"))
            } else {
                Err("refused".into())
            };
            app.update(Msg::Reply(Call::Login(attempt), result));
            if success {
                assert!(app.dialog.is_none());
                assert_eq!(app.settings.engine.as_deref(), Some("codex"));
            } else {
                assert_eq!(sign_in(&app).error.as_deref(), Some("refused"));
                assert_eq!(app.settings.engine.as_deref(), Some("claude"));
            }
            assert!(calls_of(&app, "harness_start").is_empty());
        }
    }

    #[test]
    fn connect_engine_cancel_during_account_check_never_opens_a_late_login() {
        let mut app = with_grok(json!(["device"]));
        grok_account(&mut app, false);
        type_text(&mut app, "/connect grok");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.dialog.is_some() && app.editor.is_empty());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        grok_account(&mut app, false);
        assert!(app.dialog.is_none());
        assert!(calls_of(&app, "harness_login").is_empty());
        assert!(calls_of(&app, "harness_start").is_empty());
    }

    #[test]
    fn connect_engine_completions_preserve_bare_commands_and_unmatched_arguments() {
        let mut app = with_grok(json!(["device"]));
        grok_account(&mut app, true);
        for line in [
            "/engine ",
            "/connect ",
            "/engine nowhere",
            "/connect nowhere",
        ] {
            type_text(&mut app, line);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            let picker = picker_of(&app);
            assert!(!picker.inline);
            assert_eq!(picker.filter, line.split_once(' ').unwrap().1);
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        }
        type_text(&mut app, "/engine gr");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "/engine grok");
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.settings.engine.as_deref(), Some("grok"));
        assert!(app.dialog.is_none() && app.editor.is_empty());
        assert!(calls_of(&app, "harness_login").is_empty());
    }

    #[test]
    fn grok_sign_in_uses_the_device_flow_without_requesting_a_browser_url() {
        let mut app = grok_login_fixture(false, json!(["device"]));
        assert_eq!(
            calls_of(&app, "harness_login"),
            [json!({"provider":"grok","loginMethod":"device"})]
        );
        assert!(sign_in(&app).device_expected);
        tick(&mut app, 4);
        assert!(calls_of(&app, "harness_login_url").is_empty());
        assert_eq!(
            calls_of(&app, "harness_login_device_code"),
            [json!({"provider":"grok"})]
        );
        device_reply(
            &mut app,
            Ok(json!({"url":"https://device.example.test", "code":"GROK-FIXTURE"})),
        );
        assert_eq!(sign_in(&app).device.as_ref().unwrap().code, "GROK-FIXTURE");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_login_cancel"),
            [json!({"provider":"grok"})]
        );
        assert!(app.external_login.is_none());
    }

    #[test]
    fn grok_preserves_a_borrowed_cli_and_never_falls_back_to_browser_oauth() {
        let mut borrowed = grok_login_fixture(true, json!(["device"]));
        let Some(Dialog::Picker(picker)) = &borrowed.dialog else {
            panic!("missing login options");
        };
        assert_eq!(picker.kind, PickerKind::GrokLogin);
        assert_eq!(
            picker
                .choices
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            ["cli", "device"]
        );
        press(&mut borrowed, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&borrowed, "harness_login").is_empty());
        assert_eq!(borrowed.flash_text(), Some("connecté via le CLI Grok"));

        let mut unsupported = grok_login_fixture(false, json!(["browser"]));
        assert!(calls_of(&unsupported, "harness_login").is_empty());
        assert!(unsupported
            .flash_text()
            .unwrap()
            .contains("connexion Grok par code"));
        unsupported = grok_login_fixture(false, json!(["device"]));
        tick(&mut unsupported, 4);
        device_reply(
            &mut unsupported,
            Err("unknown method: harness_login_device_code".into()),
        );
        let sign_in = sign_in(&unsupported);
        assert!(
            sign_in.device_expected
                && sign_in
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("code de connexion Grok")
        );
        tick(&mut unsupported, 12);
        assert_eq!(calls_of(&unsupported, "harness_login_device_code").len(), 1);
        assert!(calls_of(&unsupported, "harness_login_url").is_empty());
    }

    #[test]
    fn grok_sign_out_only_targets_the_confirmed_managed_account() {
        let mut app = app();
        app.engines
            .push(json!({"id":"grok", "name":"Grok", "provider":"grok", "accounts":true}));
        app.command("logout");
        let attempt = app.sign_ins;
        app.update(Msg::Reply(Call::LogoutInstances(attempt), Ok(json!([
            {"id":"grok-cli", "driver":"grok", "auth":"subscription", "borrowed":true},
            {"id":"grok-named-first", "driver":"grok", "auth":"subscription", "default":false, "borrowed":false, "legacyAccount":"first"},
            {"id":"grok-named-second", "driver":"grok", "auth":"subscription", "default":false, "borrowed":false, "legacyAccount":"second"}
        ]))));
        let accounts = calls_of(&app, "harness_account");
        assert!(accounts.contains(&json!({"provider":"grok", "account":"first"})));
        assert!(accounts.contains(&json!({"provider":"grok", "account":"second"})));
        for account in [
            json!({"connected":true,"borrowed":true,"account":"cli"}),
            json!({"connected":true,"account":"first"}),
            json!({"connected":true,"account":"second"}),
        ] {
            app.update(Msg::Reply(
                Call::LogoutAccount(attempt, "grok".into(), "grok".into()),
                Ok(account),
            ));
        }
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("missing sign-out picker");
        };
        assert_eq!(
            picker
                .choices
                .iter()
                .map(|choice| choice.hint.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_logout").is_empty());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_logout"),
            [json!({"provider":"grok","account":"second"})]
        );
    }

    #[test]
    fn codex_login_uses_only_advertised_methods_and_keeps_a_cli_login() {
        for (method, borrowed) in [
            ("browser", false),
            ("device", false),
            ("cli", true),
            ("device", true),
        ] {
            let mut app = claude_app();
            app.engines[1]["loginMethods"] = json!(["browser", "device"]);
            app.pick(PickerKind::Login, Choice::new("codex", "Codex", ""));
            account(
                &mut app,
                1,
                Ok(json!({"connected":borrowed,"borrowed":borrowed})),
            );
            listing(&mut app, Ok(json!([])));
            let Some(Dialog::Picker(picker)) = &mut app.dialog else {
                panic!("no method picker")
            };
            assert_eq!(
                picker.kind,
                PickerKind::CodexLogin {
                    select_engine: false
                }
            );
            assert_eq!(
                picker.choices[0].id,
                if borrowed { "cli" } else { "browser" }
            );
            assert_eq!(picker.choices.len(), if borrowed { 3 } else { 2 });
            picker.selected = picker
                .choices
                .iter()
                .position(|row| row.id == method)
                .unwrap();
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            let calls = calls_of(&app, "harness_login");
            if method == "cli" {
                assert!(calls.is_empty());
                continue;
            }
            assert_eq!(calls, [json!({"provider":"chatgpt","loginMethod":method})]);
            assert_eq!(sign_in(&app).device_expected, method == "device");
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            assert_eq!(calls_of(&app, "harness_login_cancel").len(), 1);
        }
    }

    #[test]
    fn a_codex_login_never_forwards_text_to_a_hidden_input() {
        let mut app = chatgpt_sign_in();
        device_reply(&mut app, Ok(device()));
        app.update(Msg::Term(Event::Paste("synthetic-value".into())));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_login_code").is_empty());
        assert!(sign_in(&app).input.is_empty());
    }

    #[test]
    fn a_device_code_sign_in_shows_its_code_and_ctrl_y_copies_it() {
        let mut app = chatgpt_sign_in();
        tick(&mut app, 4);
        assert_eq!(
            calls_of(&app, "harness_login_device_code")[0]["provider"],
            "chatgpt"
        );
        device_reply(&mut app, Ok(device()));
        let shown = sign_in(&app).device.clone().expect("the device code");
        assert_eq!(
            (shown.url.as_str(), shown.code.as_str()),
            ("https://auth.openai.com/codex/device", "ABCD-1234")
        );
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(app.copy.borrow().as_deref(), Some("ABCD-1234"));
        // orcli opens no page for it, and asks the code again while the box is open.
        assert_eq!(app.opened, None);
        tick(&mut app, 4);
        assert_eq!(calls_of(&app, "harness_login_device_code").len(), 2);
    }

    #[test]
    fn a_device_code_that_goes_is_no_longer_shown() {
        let mut app = chatgpt_sign_in();
        device_reply(&mut app, Ok(device()));
        device_reply(&mut app, Ok(Value::Null));
        assert_eq!(sign_in(&app).device, None);
        assert!(sign_in(&app).device_done);
    }

    /// Ctrl+C on a sign-in leaves it as Esc does: the harness is told to stop it.
    #[test]
    fn ctrl_c_on_a_sign_in_cancels_it_in_the_harness() {
        let mut app = chatgpt_sign_in();
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.dialog.is_none());
        assert_eq!(calls_of(&app, "harness_login_cancel").len(), 1);
    }

    #[test]
    fn an_older_harness_without_device_codes_is_asked_once_and_says_nothing() {
        let mut app = chatgpt_sign_in();
        // A slow answer: one request out, none more while it is.
        tick(&mut app, 16);
        assert_eq!(calls_of(&app, "harness_login_device_code").len(), 1);
        let unknown = "méthode inconnue : harness_login_device_code";
        device_reply(&mut app, Err(unknown.into()));
        assert_eq!(sign_in(&app).device, None);
        assert_eq!(sign_in(&app).error, None);
        assert_eq!(app.flash_text(), None);
        tick(&mut app, 12);
        assert_eq!(calls_of(&app, "harness_login_device_code").len(), 1);
        // A harness that answers in English is told apart the same way.
        let mut app = chatgpt_sign_in();
        tick(&mut app, 16);
        device_reply(
            &mut app,
            Err("unknown method: harness_login_device_code".into()),
        );
        assert!(app.device_code_unknown);
    }

    #[test]
    fn a_device_code_for_a_closed_box_never_reaches_the_one_reopened() {
        let mut app = chatgpt_sign_in();
        tick(&mut app, 4);
        let first = sign_in(&app).attempt;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.pick(PickerKind::Login, Choice::new("codex", "Codex", ""));
        account(&mut app, 1, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(json!([])));
        assert_ne!(sign_in(&app).attempt, first);
        app.update(Msg::Reply(Call::LoginDeviceCode(first), Ok(device())));
        assert_eq!(sign_in(&app).device, None);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(*app.copy.borrow(), None);
    }

    #[test]
    fn a_failed_sign_in_stops_asking_for_its_device_code() {
        let mut app = chatgpt_sign_in();
        tick(&mut app, 4);
        device_reply(&mut app, Ok(device()));
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(Call::Login(attempt), Err("code expiré".into())));
        tick(&mut app, 12);
        assert_eq!(calls_of(&app, "harness_login_device_code").len(), 1);
    }

    #[test]
    fn a_device_code_with_control_characters_is_no_code() {
        let mut app = chatgpt_sign_in();
        let noisy = json!({ "url": "https://auth.openai.com/codex/device", "code": "AB\rCD-1234" });
        device_reply(&mut app, Ok(noisy));
        assert_eq!(sign_in(&app).device, None);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(*app.copy.borrow(), None);
    }

    /// OpenRouter beside the others: an engine whose sign-in is a key.
    fn with_openrouter(app: &mut App) {
        app.engines.push(json!({
            "id": "openrouter", "name": "OpenRouter", "api": true, "enabled": true,
            "apiEndpoints": [{ "id": "openrouter", "name": "OpenRouter" }],
        }));
    }

    #[test]
    fn a_late_answer_of_a_closed_sign_in_never_touches_the_box_open_now() {
        // A ChatGPT sign-in left with Esc, then reopened: A's late end only says itself.
        let mut app = chatgpt_sign_in();
        let first = sign_in(&app).attempt;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.pick(PickerKind::Login, Choice::new("codex", "Codex", ""));
        account(&mut app, 1, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(json!([])));
        app.update(Msg::Reply(Call::Login(first), Err("délai dépassé".into())));
        assert!(sign_in(&app).error.is_none() && !sign_in(&app).ended);
        assert_eq!(app.flash_text(), Some("délai dépassé"));
        app.update(Msg::Reply(Call::Login(first), Ok(json!("connected"))));
        assert!(matches!(app.dialog, Some(Dialog::SignIn(_))));
        // Ticket #7: a key saved late never closes the form opened since, nor its input.
        let mut keys = self::app();
        with_openrouter(&mut keys);
        keys.pick(
            PickerKind::Login,
            Choice::new("openrouter", "OpenRouter", ""),
        );
        let saved = sign_in(&keys).attempt;
        type_text(&mut keys, "sk-or-1");
        press(&mut keys, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut keys, KeyCode::Esc, KeyModifiers::NONE);
        keys.pick(
            PickerKind::Login,
            Choice::new("openrouter", "OpenRouter", ""),
        );
        type_text(&mut keys, "sk-or-2");
        keys.update(Msg::Reply(
            Call::KeyAdd(saved),
            Ok(json!({ "id": "openrouter-1" })),
        ));
        assert_eq!(sign_in(&keys).input, "sk-or-2");
        assert_eq!(keys.flash_text(), Some("clé enregistrée"));
    }

    #[test]
    fn a_key_saved_late_reads_no_account_and_the_draft_still_sends() {
        // Claude signed in, its message typed, when an OpenRouter key closed since saves.
        let mut app = claude_app();
        with_openrouter(&mut app);
        account(&mut app, 2, Ok(json!({ "connected": true })));
        listing(&mut app, Ok(json!([])));
        app.pick(
            PickerKind::Login,
            Choice::new("openrouter", "OpenRouter", ""),
        );
        let saved = sign_in(&app).attempt;
        type_text(&mut app, "sk-or-1");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        type_text(&mut app, "salut");
        let reads = calls_of(&app, "harness_account").len();
        app.update(Msg::Reply(
            Call::KeyAdd(saved),
            Ok(json!({ "id": "openrouter-1" })),
        ));
        assert_eq!(calls_of(&app, "harness_account").len(), reads);
        assert_eq!(app.destination("openrouter"), Destination::Reading);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_start").len(), 1);
        // Signed in through its CLI instead: the listing asked again leaves it there.
        let mut cli = on_claude_cli();
        with_openrouter(&mut cli);
        cli.update(Msg::Reply(
            Call::KeyAdd(saved),
            Ok(json!({ "id": "openrouter-1" })),
        ));
        send_text(&mut cli, "salut");
        assert_eq!(calls_of(&cli, "harness_start")[0]["instance"], "claude-cli");
        listing(&mut cli, Ok(cli_listing()));
        assert_eq!(
            cli.destination("claude"),
            Destination::Cli("claude-cli".into())
        );
        // A CLI read still out when the key saves is not asked again: its answer counts.
        let mut out = claude_app();
        with_openrouter(&mut out);
        account(&mut out, 2, Ok(json!({ "connected": false })));
        listing(&mut out, Ok(cli_listing()));
        out.update(Msg::Reply(
            Call::KeyAdd(saved),
            Ok(json!({ "id": "openrouter-1" })),
        ));
        let reads = calls_of(&out, "harness_account").len();
        listing(&mut out, Ok(cli_listing()));
        assert_eq!(calls_of(&out, "harness_account").len(), reads);
        cli_account(&mut out, 1, Ok(json!({ "connected": true })));
        assert_eq!(
            out.destination("claude"),
            Destination::Cli("claude-cli".into())
        );
    }

    #[test]
    fn a_cli_read_asked_between_a_key_and_its_listing_goes_to_its_instance_once() {
        let mut app = claude_app();
        with_openrouter(&mut app);
        listing(&mut app, Ok(cli_listing()));
        app.update(Msg::Reply(
            Call::KeyAdd(1),
            Ok(json!({ "id": "openrouter-1" })),
        ));
        // Claude reads signed out before the new listing: its CLI is read on the old one.
        account(&mut app, 2, Ok(json!({ "connected": false })));
        let asked = app.listing_generation;
        let cli_reads = |app: &App| {
            calls_of(app, "harness_account")
                .iter()
                .filter(|params| params["instance"] == "claude-cli")
                .count()
        };
        assert_eq!(cli_reads(&app), 1);
        // The new listing, in another order, before the answer: not asked twice.
        let reordered = json!([cli_listing()[1], cli_listing()[0]]);
        listing(&mut app, Ok(reordered));
        assert_eq!(cli_reads(&app), 1);
        let generation = app.logins["claude"].generation;
        let call = Call::CliAccount("claude".into(), "claude-cli".into(), asked, generation);
        app.update(Msg::Reply(call, Ok(json!({ "connected": true }))));
        assert_eq!(
            app.destination("claude"),
            Destination::Cli("claude-cli".into())
        );
        assert_eq!(
            app.logins["claude"].cli.get("claude").map(|(_, read)| read),
            None
        );
    }

    #[test]
    fn a_key_saved_late_keeps_the_models_of_another_engine() {
        let mut app = claude_app();
        with_openrouter(&mut app);
        account(&mut app, 2, Ok(json!({ "connected": true })));
        listing(&mut app, Ok(json!([])));
        let model = json!([{ "id": "opus" }]);
        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Ok(model.clone()),
        ));
        let asked = calls_of(&app, "harness_models").len();
        app.update(Msg::Reply(
            Call::KeyAdd(1),
            Ok(json!({ "id": "openrouter-1" })),
        ));
        listing(&mut app, Ok(json!([])));
        assert_eq!(calls_of(&app, "harness_models").len(), asked);
        assert_eq!(json!(app.models), model);
    }

    #[test]
    fn login_regression_retries_a_failed_engine_read_once_per_failure() {
        let mut app = app();
        let engines = std::mem::take(&mut app.engines);
        app.engines_listed = false;
        app.settings.engine = None;
        app.update(Msg::Reply(Call::Engines, Err("offline".into())));
        let before = calls_of(&app, "harness_engines").len();
        send_text(&mut app, "hello");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_engines").len(), before + 1);
        app.update(Msg::Reply(Call::Engines, Ok(json!(engines))));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_start")[0]["consigne"], "hello");
    }

    #[test]
    fn login_regression_rechecks_a_cli_that_disappeared() {
        let mut app = claude_app();
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(cli_listing()));
        let stale = Call::CliAccount(
            "claude".into(),
            "claude-cli".into(),
            app.listing_generation,
            app.logins["claude"].generation,
        );
        app.read_keys();
        listing(&mut app, Ok(json!([])));
        app.update(Msg::Reply(stale, Err("absent".into())));
        app.read_keys();
        listing(&mut app, Ok(cli_listing()));
        assert_eq!(cli_reads(&app), 2);
        cli_account(&mut app, 1, Ok(json!({ "connected": true })));
        send_text(&mut app, "hello");
        assert_eq!(calls_of(&app, "harness_start")[0]["instance"], "claude-cli");
    }

    #[test]
    fn login_regression_a_late_code_acknowledgement_is_visible() {
        let mut app = app();
        claude_sign_in(&mut app);
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Term(Event::Paste("abc#def".into())));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.update(Msg::Reply(Call::LoginCode(attempt), Ok(Value::Null)));
        assert_eq!(app.flash_text(), Some("code transmis"));
        assert!(app.dialog.is_none());
    }

    #[test]
    fn login_regression_failed_browser_login_has_no_copyable_link() {
        let mut app = app();
        claude_sign_in(&mut app);
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(
            Call::LoginUrl(attempt),
            Ok(json!("https://claude.ai/login")),
        ));
        app.update(Msg::Reply(Call::Login(attempt), Err("expired".into())));
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert!(app.copy.borrow().is_none());
        assert!(sign_in(&app).url.is_none());
    }

    #[test]
    fn login_regression_new_key_is_used_for_models_and_new_sessions() {
        let mut app = app();
        with_openrouter(&mut app);
        app.settings.engine = Some(OPENROUTER.into());
        listing(&mut app, Ok(json!([openrouter_key("old")])));
        app.pick(PickerKind::Login, Choice::new(OPENROUTER, "OpenRouter", ""));
        let attempt = sign_in(&app).attempt;
        type_text(&mut app, "synthetic");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.update(Msg::Reply(Call::KeyAdd(attempt), Ok(json!({"id":"new"}))));
        listing(
            &mut app,
            Ok(json!([openrouter_key("old"), openrouter_key("new")])),
        );
        assert_eq!(
            calls_of(&app, "harness_models").last().unwrap()["instance"],
            "new"
        );
        send_text(&mut app, "hello");
        assert_eq!(calls_of(&app, "harness_start")[0]["instance"], "new");
        listing(&mut app, Ok(json!([openrouter_key("old")])));
        assert_eq!(app.key_instance(OPENROUTER), Some("old"));
    }

    #[test]
    fn a_failed_sign_in_drops_its_code_and_one_still_coming() {
        let mut app = chatgpt_sign_in();
        tick(&mut app, 4);
        device_reply(&mut app, Ok(device()));
        tick(&mut app, 4);
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(Call::Login(attempt), Err("code expiré".into())));
        assert_eq!(sign_in(&app).device, None);
        // The read still out answers after the failure: ignored.
        device_reply(&mut app, Ok(device()));
        assert_eq!(sign_in(&app).device, None);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(*app.copy.borrow(), None);
    }

    #[test]
    fn typing_in_a_failed_sign_in_keeps_its_error() {
        let mut app = chatgpt_sign_in();
        device_reply(&mut app, Ok(device()));
        device_reply(&mut app, Ok(Value::Null));
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(Call::Login(attempt), Err("code expiré".into())));
        type_text(&mut app, "x");
        app.update(Msg::Term(Event::Paste("y".into())));
        assert_eq!(sign_in(&app).error.as_deref(), Some("code expiré"));
    }

    /// The Claude sign-in box open, as /login opens it once Claude reads signed out.
    fn claude_sign_in(app: &mut App) {
        app.engines[2]["accounts"] = json!(true);
        app.engines[2]["provider"] = json!("claude");
        app.pick(PickerKind::Login, Choice::new("claude", "Claude Code", ""));
        account(app, 2, Ok(json!({ "connected": false })));
        listing(app, Ok(json!([])));
        assert_eq!(sign_in(app).provider(), Some("claude"));
    }

    #[test]
    fn the_page_of_a_closed_sign_in_reaches_no_box_open_since() {
        let mut app = self::app();
        with_openrouter(&mut app);
        claude_sign_in(&mut app);
        tick(&mut app, 4);
        let first = sign_in(&app).attempt;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.pick(
            PickerKind::Login,
            Choice::new("openrouter", "OpenRouter", ""),
        );
        let page = "https://claude.ai/oauth/authorize?code=true";
        app.update(Msg::Reply(Call::LoginUrl(first), Ok(json!(page))));
        assert_eq!(sign_in(&app).url, None);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(*app.copy.borrow(), None);
        // Claude reopened: its own page is asked, and only its own answer lands.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        claude_sign_in(&mut app);
        let asked = calls_of(&app, "harness_login_url").len();
        app.update(Msg::Reply(Call::LoginUrl(first), Ok(json!(page))));
        assert_eq!(sign_in(&app).url, None);
        tick(&mut app, 4);
        assert_eq!(calls_of(&app, "harness_login_url").len(), asked + 1);
        let attempt = sign_in(&app).attempt;
        let fresh = "https://claude.ai/oauth/authorize?code=fresh";
        app.update(Msg::Reply(Call::LoginUrl(attempt), Ok(json!(fresh))));
        assert_eq!(sign_in(&app).url.as_deref(), Some(fresh));
    }

    /// The harness does not know device codes, said for a box closed since: the box open
    /// now awaits no code and shows its page.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unknown_device_code_method_said_late_frees_the_box_open_now() {
        let mut app = chatgpt_sign_in();
        tick(&mut app, 4);
        let first = sign_in(&app).attempt;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.pick(PickerKind::Login, Choice::new("codex", "Codex", ""));
        account(&mut app, 1, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(json!([])));
        assert!(sign_in(&app).device_expected);
        let unknown = "méthode inconnue : harness_login_device_code";
        app.update(Msg::Reply(
            Call::LoginDeviceCode(first),
            Err(unknown.into()),
        ));
        assert!(!sign_in(&app).device_expected);
        let attempt = sign_in(&app).attempt;
        let page = "https://auth.openai.com/oauth/authorize";
        app.update(Msg::Reply(Call::LoginUrl(attempt), Ok(json!(page))));
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(app.copy.borrow().as_deref(), Some(page));
    }

    #[test]
    fn a_refused_code_of_a_closed_or_ended_sign_in_only_says_itself() {
        let mut app = self::app();
        with_openrouter(&mut app);
        claude_sign_in(&mut app);
        let first = sign_in(&app).attempt;
        app.update(Msg::Term(Event::Paste("abc#def".into())));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.pick(
            PickerKind::Login,
            Choice::new("openrouter", "OpenRouter", ""),
        );
        app.update(Msg::Reply(
            Call::LoginCode(first),
            Err("code refusé".into()),
        ));
        assert_eq!(sign_in(&app).error, None);
        assert_eq!(app.flash_text(), Some("code refusé"));
        // A sign-in that ended keeps its last word.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        claude_sign_in(&mut app);
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Term(Event::Paste("abc#def".into())));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.update(Msg::Reply(Call::Login(attempt), Err("code expiré".into())));
        app.update(Msg::Reply(
            Call::LoginCode(attempt),
            Err("code refusé".into()),
        ));
        assert_eq!(sign_in(&app).error.as_deref(), Some("code expiré"));
    }

    #[test]
    fn enter_in_a_failed_sign_in_sends_no_code_and_keeps_its_error() {
        let mut app = chatgpt_sign_in();
        device_reply(&mut app, Ok(device()));
        device_reply(&mut app, Ok(Value::Null));
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(Call::Login(attempt), Err("code expiré".into())));
        type_text(&mut app, "x");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_login_code").is_empty());
        assert_eq!(sign_in(&app).error.as_deref(), Some("code expiré"));
    }

    #[test]
    fn a_code_with_a_control_character_at_its_end_keeps_the_one_shown() {
        let mut app = chatgpt_sign_in();
        device_reply(&mut app, Ok(device()));
        let url = "https://auth.openai.com/codex/device";
        device_reply(&mut app, Ok(json!({ "url": url, "code": "AUTRE\r" })));
        assert_eq!(
            sign_in(&app).device.as_ref().map(|d| d.code.as_str()),
            Some("ABCD-1234")
        );
    }

    #[test]
    fn a_reopened_box_waits_for_the_device_code_request_still_out() {
        let mut app = chatgpt_sign_in();
        tick(&mut app, 4);
        let first = sign_in(&app).attempt;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.pick(PickerKind::Login, Choice::new("codex", "Codex", ""));
        account(&mut app, 1, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(json!([])));
        tick(&mut app, 8);
        assert_eq!(calls_of(&app, "harness_login_device_code").len(), 1);
        // The first box's answer arrives: the open box asks for its own.
        app.update(Msg::Reply(Call::LoginDeviceCode(first), Ok(device())));
        assert_eq!(sign_in(&app).device, None);
        tick(&mut app, 4);
        assert_eq!(calls_of(&app, "harness_login_device_code").len(), 2);
    }

    #[test]
    fn a_failed_sign_in_stops_asking_for_its_page() {
        let mut app = chatgpt_sign_in();
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(Call::Login(attempt), Err("refusée".into())));
        tick(&mut app, 12);
        assert!(calls_of(&app, "harness_login_url").is_empty());
    }

    /// On Linux the page of a device code sign-in is not shown before its code: ctrl+y has
    /// nothing to copy.
    #[cfg(target_os = "linux")]
    #[test]
    fn ctrl_y_copies_no_hidden_page() {
        let mut app = chatgpt_sign_in();
        let attempt = sign_in(&app).attempt;
        let page = "https://auth.openai.com/codex/device";
        app.update(Msg::Reply(Call::LoginUrl(attempt), Ok(json!(page))));
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(*app.copy.borrow(), None);
    }

    #[test]
    fn a_device_code_is_trimmed_and_a_blank_one_is_none() {
        let mut app = chatgpt_sign_in();
        let spaced =
            json!({ "url": " https://auth.openai.com/codex/device ", "code": " ABCD-1234 " });
        device_reply(&mut app, Ok(spaced));
        let shown = sign_in(&app).device.clone().unwrap();
        assert_eq!(
            (shown.url.as_str(), shown.code.as_str()),
            ("https://auth.openai.com/codex/device", "ABCD-1234")
        );
        // A blank code keeps the one shown.
        device_reply(&mut app, Ok(json!({ "url": "https://x", "code": "   " })));
        assert_eq!(
            sign_in(&app).device.as_ref().map(|d| d.code.as_str()),
            Some("ABCD-1234")
        );
    }

    #[test]
    fn login_lists_every_engine_and_signs_in_to_claude_in_the_browser() {
        let mut app = app();
        app.engines[2]["accounts"] = json!(true);
        app.engines[2]["provider"] = json!("claude");
        listing(&mut app, Ok(json!([])));
        account(&mut app, 2, Ok(json!({ "connected": false })));
        app.editor.set("/connexion".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("no provider list");
        };
        assert_eq!(picker.kind, PickerKind::Login);
        assert_eq!(picker.choices.len(), 3);
        assert_eq!(picker.choices[2].hint, "Claude · non connecté");
        // Claude: its page in the browser, its link once the harness has it.
        app.dialog = None;
        app.pick(PickerKind::Login, Choice::new("claude", "Claude Code", ""));
        account(&mut app, 2, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(json!([])));
        assert_eq!(sign_in(&app).provider(), Some("claude"));
        assert_eq!(sign_in(&app).url, None);
        let attempt = sign_in(&app).attempt;
        let url = "https://claude.ai/oauth/authorize?code=true";
        app.update(Msg::Reply(Call::LoginUrl(attempt), Ok(json!(url))));
        assert_eq!(sign_in(&app).url.as_deref(), Some(url));
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(app.copy.borrow().as_deref(), Some(url));
        // The code the page gives, typed or pasted, goes on Enter.
        app.update(Msg::Term(Event::Paste("  abc#def \n".into())));
        assert_eq!(sign_in(&app).input, "abc#def");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(sign_in(&app).input, "");
        // A refusal stays in the dialog, as the harness said it.
        app.update(Msg::Reply(
            Call::LoginCode(attempt),
            Err("code refusé".into()),
        ));
        assert_eq!(sign_in(&app).error.as_deref(), Some("code refusé"));
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(Call::Login(attempt), Ok(json!("connected"))));
        assert!(app.dialog.is_none());
        assert_eq!(app.flash_text(), Some("connecté à Claude Code"));
        crate::i18n::with(Lang::En, || {
            assert_eq!(
                trf!("signed in to {}", "connecté à {}", "Claude Code"),
                "signed in to Claude Code"
            );
        });
    }

    #[test]
    fn esc_stops_a_sign_in_and_its_late_end_says_nothing() {
        let mut app = app();
        app.engines[1]["accounts"] = json!(true);
        app.engines[1]["provider"] = json!("chatgpt");
        // The harness listed no instance: no CLI's login to wait for.
        listing(&mut app, Ok(json!([])));
        app.pick(PickerKind::Login, Choice::new("codex", "Codex", ""));
        account(&mut app, 1, Ok(json!({ "connected": false })));
        listing(&mut app, Ok(json!([])));
        assert_eq!(sign_in(&app).provider(), Some("chatgpt"));
        let attempt = sign_in(&app).attempt;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
        app.update(Msg::Reply(Call::Login(attempt), Ok(json!("cancelled"))));
        assert!(app.dialog.is_none() && app.flash_text().is_none());
    }

    #[test]
    fn an_api_key_is_pasted_hidden_saved_and_then_used_by_the_engine() {
        let mut app = app();
        app.engines.push(json!({
            "id": "openrouter", "name": "OpenRouter", "providerName": "OpenRouter",
            "api": true, "enabled": true,
            "apiEndpoints": [{ "id": "openrouter", "name": "OpenRouter", "variable": "OPENROUTER_API_KEY" }],
        }));
        assert_eq!(
            app.engine_hint(&app.engines[3]),
            "OpenRouter · pas de clé d’API"
        );
        app.pick(
            PickerKind::Login,
            Choice::new("openrouter", "OpenRouter", ""),
        );
        assert!(matches!(sign_in(&app).kind, SignInKind::ApiKey { .. }));
        app.update(Msg::Term(Event::Paste("sk-or-v1-secret\n".into())));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(sign_in(&app).saving && sign_in(&app).input.is_empty());
        // Nothing typed while it saves.
        type_text(&mut app, "x");
        assert!(sign_in(&app).input.is_empty());
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(Call::KeyAdd(attempt), Err("clé refusée".into())));
        assert!(!sign_in(&app).saving);
        assert_eq!(sign_in(&app).error.as_deref(), Some("clé refusée"));
        app.update(Msg::Reply(
            Call::KeyAdd(attempt),
            Ok(json!({ "id": "openrouter-perso" })),
        ));
        assert!(app.dialog.is_none());
        assert!(app.flash_text().unwrap().contains("clé enregistrée"));
        // Once listed, the key is what the engine's models and sessions go through.
        listing(
            &mut app,
            Ok(json!([
                { "id": "codex", "driver": "codex", "auth": "subscription", "availability": { "state": "ready" } },
                { "id": "openrouter-perso", "driver": "openrouter", "auth": "api-key", "availability": { "state": "ready" } },
            ])),
        );
        assert_eq!(
            app.engine_hint(&app.engines[3]),
            "OpenRouter · clé enregistrée"
        );
        assert_eq!(app.key_instance(OPENROUTER), Some("openrouter-perso"));
    }

    fn with_custom_provider(app: &mut App) {
        app.engines.push(json!({
            "id": OPENAI_COMPATIBLE, "name": "OpenAI-compatible",
            "api": true, "apiEndpoints": [], "accounts": false
        }));
    }

    fn custom_endpoint_instance(id: &str, label: &str) -> Value {
        json!({
            "id": id, "label": label, "driver": OPENAI_COMPATIBLE, "auth": "api-key",
            "availability": { "state": "ready" }
        })
    }

    #[test]
    fn custom_provider_opens_from_the_login_picker() {
        let mut app = app();
        with_custom_provider(&mut app);
        app.editor
            .set("A draft for the configured model".to_owned());
        app.command("login");
        type_text(&mut app, "openai-compatible");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let attempt = sign_in(&app).attempt;
        for field in [
            "Test endpoint",
            "https://provider.example/v1",
            "vendor/model",
            "fixture-key",
        ] {
            app.update(Msg::Term(Event::Paste(field.into())));
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        }
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(sign_in(&app).saving && sign_in(&app).input.is_empty());
        assert!(calls_of(&app, "harness_provider_instance_add").is_empty());
        assert_eq!(
            calls_of(&app, "harness_provider_endpoint_add"),
            [json!({
                "label": "Test endpoint", "baseUrl": "https://provider.example/v1",
                "models": [{ "id": "vendor/model" }], "apiKey": "fixture-key",
            })]
        );
        let saved = custom_endpoint_instance("saved", "Test endpoint");
        app.update(Msg::Reply(Call::EndpointAdd(attempt), Ok(saved.clone())));
        assert_eq!(
            calls_of(&app, "harness_models").last(),
            Some(&json!({
                "engine": OPENAI_COMPATIBLE, "instance": "saved"
            }))
        );
        listing(
            &mut app,
            Ok(json!([custom_endpoint_instance("other", "Other"), saved])),
        );
        app.update(Msg::Reply(
            Call::EndpointModels(attempt),
            Ok(json!([
                { "id": "vendor/model", "name": "Configured model", "efforts": [] }
            ])),
        ));
        assert_eq!(picker_of(&app).kind, PickerKind::EndpointModels);
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        app.pending_send = Some(app.pending_input());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.release_pending();
        assert!(calls_of(&app, "harness_start").is_empty());
        assert_eq!(app.instance().as_deref(), Some("saved"));
        assert_eq!(app.settings.model.as_deref(), Some("vendor/model"));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let start = calls_of(&app, "harness_start");
        assert_eq!(start.len(), 1);
        assert_eq!(start[0]["engine"], OPENAI_COMPATIBLE);
        assert_eq!(start[0]["instance"], "saved");
        assert_eq!(start[0]["model"], "vendor/model");
        assert_eq!(start[0]["consigne"], "A draft for the configured model");
        let task = app.task.clone().unwrap();
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "failed",
            "error": "Test endpoint answered HTTP 401 (authentication refused)" }),
        );
        assert!(app.flash_text().unwrap().contains("/connexion"));
    }

    #[test]
    fn custom_provider_recovers_from_validation_and_discovery_errors() {
        let mut app = app();
        with_custom_provider(&mut app);
        app.command("login");
        type_text(&mut app, OPENAI_COMPATIBLE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let attempt = sign_in(&app).attempt;
        for field in ["Discovery", "http://provider.example/v1", "", "fixture-key"] {
            app.update(Msg::Term(Event::Paste(field.into())));
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        }
        assert!(calls_of(&app, "harness_provider_endpoint_add")[0]["models"].is_null());
        app.update(Msg::Reply(Call::EndpointAdd(attempt), Err(
            "declarative instance: baseUrl in http:// refused, orcharness only sends a key over https://".into()
        )));
        assert!(matches!(
            &sign_in(&app).kind,
            SignInKind::Endpoint(EndpointForm {
                step: EndpointStep::Url,
                ..
            })
        ));
        assert!(sign_in(&app)
            .error
            .as_deref()
            .unwrap()
            .contains("URL de base HTTPS"));
        for field in ["https://provider.example/v1", "", "fixture-key"] {
            app.update(Msg::Term(Event::Paste(field.into())));
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        }
        let saved = custom_endpoint_instance("saved", "Discovery");
        app.update(Msg::Reply(Call::EndpointAdd(attempt), Ok(saved.clone())));
        for (error, guidance) in [
            ("key refused by Discovery (HTTP 403)", "Vérifie la clé"),
            ("model list of Discovery without data", "route /models"),
        ] {
            app.update(Msg::Reply(Call::EndpointModels(attempt), Err(error.into())));
            assert!(sign_in(&app).error.as_deref().unwrap().contains(guidance));
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert!(sign_in(&app).saving);
        }
        assert_eq!(calls_of(&app, "harness_provider_endpoint_add").len(), 2);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.open_slash_command("engine", OPENAI_COMPATIBLE);
        assert_eq!(picker_of(&app).kind, PickerKind::Endpoints);
        listing(
            &mut app,
            Ok(json!([
                saved,
                custom_endpoint_instance("other", "Other endpoint")
            ])),
        );
        type_text(&mut app, "Other endpoint");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let reopened = sign_in(&app).attempt;
        assert_ne!(attempt, reopened);
        assert_eq!(
            calls_of(&app, "harness_models").last(),
            Some(&json!({
                "engine": OPENAI_COMPATIBLE, "instance": "other"
            }))
        );
        app.update(Msg::Reply(
            Call::EndpointModels(attempt),
            Ok(json!([{ "id": "stale" }])),
        ));
        assert!(sign_in(&app).saving);
        app.update(Msg::Reply(
            Call::EndpointModels(reopened),
            Ok(json!([
                { "id": "one" }, { "id": "two" }
            ])),
        ));
        type_text(&mut app, "two");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.instance().as_deref(), Some("other"));
        assert_eq!(app.settings.model.as_deref(), Some("two"));
    }

    fn openrouter_key(id: &str) -> Value {
        json!({
            "id": id, "driver": OPENROUTER, "auth": "api-key",
            "availability": { "state": "ready" }
        })
    }

    fn openrouter_preview(app: &mut App) {
        app.update(Msg::Reply(
            Call::OpenRouterCatalog(app.sign_ins),
            Ok(json!({
                "models": [
                    { "id": "vendor/one", "name": "First", "compatible": true },
                    { "id": "vendor/two", "name": "Second", "compatible": true },
                    { "id": "vendor/image", "name": "Image", "compatible": false }
                ],
                "frontier": ["vendor/image", "vendor/two"]
            })),
        ));
    }

    #[test]
    fn model_command_opens_the_openrouter_modal_without_a_key() {
        let mut app = app();
        with_openrouter(&mut app);
        app.settings.engine = Some(OPENROUTER.into());
        app.models_error = Some("OpenRouter key missing".into());
        type_text(&mut app, "/model");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(picker_of(&app).kind, PickerKind::OpenRouterModels);
        openrouter_preview(&mut app);
        assert_eq!(picker_of(&app).frontier, ["openrouter/vendor/two"]);
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert!(picker_of(&app).choices[0].favorite);
        assert_eq!(app.settings.model, None);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        type_text(&mut app, "model");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(picker_of(&app).kind, PickerKind::OpenRouterModels);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(picker_of(&app).chosen().unwrap().id, "model");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        openrouter_preview(&mut app);
        assert!(picker_of(&app).choices[0].favorite);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        listing(&mut app, Ok(json!([])));
        assert!(matches!(
            &sign_in(&app).kind,
            SignInKind::ApiKey { model: Some(model), .. } if model.id == "openrouter/vendor/two"
        ));
    }

    #[test]
    fn openrouter_frontier_groups_distinct_models_by_provider_and_hides_batch_variants() {
        let mut app = app();
        with_openrouter(&mut app);
        choose_openrouter_from_engine(&mut app);
        app.update(Msg::Reply(
            Call::OpenRouterCatalog(app.sign_ins),
            Ok(json!({
                "models": [
                    { "id": "anthropic/claude-fable-5.2", "compatible": true },
                    { "id": "anthropic/claude-fable-5.2:batch", "compatible": true },
                    { "id": "anthropic/claude-fable-5.2:beta", "compatible": true },
                    { "id": "anthropic/claude-opus-5.5", "compatible": true },
                    { "id": "anthropic/claude-sonnet-5.5", "compatible": true },
                    { "id": "google/gemini-4-neon", "compatible": true },
                    { "id": "google/gemini-4-carbon", "compatible": true },
                    { "id": "vendor/older-model:batch", "compatible": true }
                ],
                "frontier": [
                    "anthropic/claude-fable-5.2", "anthropic/claude-fable-5.2:batch",
                    "google/gemini-4-neon", "anthropic/claude-fable-5.2:beta",
                    "google/gemini-4-carbon", "anthropic/claude-opus-5.5",
                    "anthropic/claude-sonnet-5.5"
                ]
            })),
        ));
        let picker = picker_of(&app);
        assert_eq!(
            picker.frontier,
            [
                "openrouter/anthropic/claude-fable-5.2",
                "openrouter/anthropic/claude-opus-5.5",
                "openrouter/google/gemini-4-neon",
                "openrouter/google/gemini-4-carbon"
            ]
        );
        assert_eq!(
            picker
                .choices
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            [
                "openrouter/anthropic/claude-fable-5.2",
                "openrouter/anthropic/claude-opus-5.5",
                "openrouter/google/gemini-4-neon",
                "openrouter/google/gemini-4-carbon",
                "openrouter/anthropic/claude-fable-5.2:beta",
                "openrouter/anthropic/claude-sonnet-5.5"
            ]
        );
        app.settings.engine = Some(OPENROUTER.to_owned());
        app.models = vec![
            json!({ "id": "openrouter/anthropic/claude-fable-5.2" }),
            json!({ "id": "openrouter/anthropic/claude-fable-5.2:batch" }),
        ];
        assert_eq!(app.model_choices(true).len(), 2);
    }

    fn choose_openrouter_from_engine(app: &mut App) {
        app.command("engine");
        type_text(app, "openrouter");
        press(app, KeyCode::Enter, KeyModifiers::NONE);
    }

    fn openrouter_models(app: &mut App) {
        app.update(Msg::Reply(
            Call::OpenRouterModels(app.sign_ins),
            Ok(json!([
                { "id": "openrouter/vendor/two", "name": "Second" }
            ])),
        ));
    }

    #[test]
    fn openrouter_engine_command_opens_the_catalog_before_asking_for_a_key() {
        let mut app = app();
        with_openrouter(&mut app);
        app.settings.engine = Some("codex".into());
        app.settings.model = Some("previous-model".into());
        app.editor.set("/engine openrouter".into());
        app.sent.borrow_mut().clear();
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        // An explicit engine opens the catalog directly.
        assert!(app.editor.text().is_empty());
        assert_eq!(picker_of(&app).kind, PickerKind::OpenRouterModels);
        assert_eq!(
            app.sent.borrow().as_slice(),
            [(
                "harness_model_catalog",
                json!({ "engine": OPENROUTER, "provider": OPENROUTER })
            )]
        );
        openrouter_preview(&mut app);
        let picker = picker_of(&app);
        assert_eq!(picker.frontier, ["openrouter/vendor/two"]);
        assert_eq!(
            picker
                .choices
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["openrouter/vendor/two", "openrouter/vendor/one"]
        );
        app.update(Msg::Term(Event::Paste("vendor/two".into())));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        listing(&mut app, Ok(json!([])));
        assert!(matches!(&sign_in(&app).kind,
            SignInKind::ApiKey { model: Some(model), .. } if model.id == "openrouter/vendor/two"));
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        assert_eq!(app.settings.model.as_deref(), Some("previous-model"));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!sign_in(&app).saving);
        app.update(Msg::Term(Event::Paste(
            "  synthetic-key
"
            .into(),
        )));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let writes: Vec<_> = app
            .sent
            .borrow()
            .iter()
            .filter(|(method, _)| *method == "harness_provider_instance_add")
            .map(|(_, params)| params.clone())
            .collect();
        assert_eq!(
            writes,
            [json!({
                "driver": OPENROUTER, "label": "OpenRouter", "auth": "api-key",
                "endpoint": OPENROUTER, "apiKey": "synthetic-key"
            })]
        );
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(
            Call::KeyAdd(attempt),
            Ok(json!({ "id": "saved" })),
        ));
        listing(
            &mut app,
            Ok(json!([openrouter_key("other"), openrouter_key("saved")])),
        );
        assert!(app.sent.borrow().iter().any(|(method, params)| {
            *method == "harness_models"
                && *params == json!({ "engine": OPENROUTER, "instance": "saved" })
        }));
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        openrouter_models(&mut app);
        assert!(app.dialog.is_none());
        assert_eq!(app.settings.engine.as_deref(), Some(OPENROUTER));
        assert_eq!(app.settings.model.as_deref(), Some("openrouter/vendor/two"));
        assert!(app
            .sent
            .borrow()
            .iter()
            .all(|(method, _)| *method != "harness_start"));
        type_text(&mut app, "hello");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let sent = app.sent.borrow();
        let start = &sent
            .iter()
            .find(|(method, _)| *method == "harness_start")
            .unwrap()
            .1;
        assert_eq!(start["instance"], "saved");
        assert_eq!(start["model"], "openrouter/vendor/two");
        assert_eq!(start["consigne"], "hello");
    }

    #[test]
    fn openrouter_engine_picker_reuses_the_current_key_and_keeps_the_draft() {
        let mut app = app();
        with_openrouter(&mut app);
        app.settings.engine = Some(OPENROUTER.to_owned());
        app.settings.model = Some("old-model".into());
        app.task = Some("open-task".into());
        app.task_instance = Some(Some("fixed".into()));
        app.editor.set("my draft".into());
        let instances = json!([openrouter_key("other"), openrouter_key("fixed")]);
        choose_openrouter_from_engine(&mut app);
        openrouter_preview(&mut app);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        listing(&mut app, Ok(instances.clone()));
        let stale = app.sign_ins;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        choose_openrouter_from_engine(&mut app);
        openrouter_preview(&mut app);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        listing(&mut app, Ok(instances));
        assert!(app.sent.borrow().iter().any(|(method, params)| {
            *method == "harness_models" && params["instance"] == "fixed"
        }));
        app.update(Msg::Reply(
            Call::OpenRouterModels(stale),
            Ok(json!([
                { "id": "openrouter/vendor/two", "name": "Stale" }
            ])),
        ));
        assert_eq!(app.settings.model.as_deref(), Some("old-model"));
        // A turn that started while choosing only prevents switching engines or instances.
        app.busy = true;
        openrouter_models(&mut app);
        assert_eq!(app.settings.model.as_deref(), Some("openrouter/vendor/two"));
        assert_eq!(app.instance().as_deref(), Some("fixed"));
        assert_eq!(app.task.as_deref(), Some("open-task"));
        assert!(app.busy);
        assert_eq!(app.editor.text(), "my draft");
        assert!(app.sent.borrow().iter().all(|(method, _)| {
            !matches!(*method, "harness_provider_instance_add" | "harness_close")
        }));
    }

    #[test]
    fn openrouter_engine_retries_catalog_reads_without_resaving_a_key() {
        let mut app = app();
        with_openrouter(&mut app);
        choose_openrouter_from_engine(&mut app);
        openrouter_preview(&mut app);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        listing(&mut app, Err("cannot read credentials".into()));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        listing(&mut app, Ok(json!([])));
        type_text(&mut app, "first");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let attempt = sign_in(&app).attempt;
        app.update(Msg::Reply(
            Call::KeyAdd(attempt),
            Err("vault refused the save".into()),
        ));
        assert_eq!(
            sign_in(&app).error.as_deref(),
            Some("vault refused the save")
        );
        assert!(sign_in(&app).input.is_empty());
        assert!(matches!(&sign_in(&app).kind,
            SignInKind::ApiKey { model: Some(model), .. } if model.id == "openrouter/vendor/two"));
        type_text(&mut app, "replacement");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.update(Msg::Reply(
            Call::KeyAdd(attempt),
            Ok(json!({ "id": "saved" })),
        ));
        let instances = json!([openrouter_key("saved")]);
        listing(&mut app, Ok(instances.clone()));
        for result in [Err("catalog refused".into()), Ok(json!([]))] {
            app.update(Msg::Reply(Call::OpenRouterModels(app.sign_ins), result));
            assert!(matches!(
                picker_of(&app).openrouter,
                Some(OpenRouterConnect::Retry { .. })
            ));
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            listing(&mut app, Ok(instances.clone()));
        }
        openrouter_models(&mut app);
        assert_eq!(app.settings.model.as_deref(), Some("openrouter/vendor/two"));
        assert_eq!(
            app.sent
                .borrow()
                .iter()
                .filter(|(method, _)| { *method == "harness_provider_instance_add" })
                .count(),
            2
        );
    }

    #[test]
    fn openrouter_engine_cancels_the_switch_after_a_late_save() {
        let mut app = app();
        with_openrouter(&mut app);
        app.settings.engine = Some("codex".into());
        app.settings.model = Some("previous".into());
        app.editor.set("my draft".into());
        choose_openrouter_from_engine(&mut app);
        openrouter_preview(&mut app);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        listing(&mut app, Ok(json!([])));
        type_text(&mut app, "synthetic");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let attempt = sign_in(&app).attempt;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.command("engine");
        app.update(Msg::Reply(
            Call::KeyAdd(attempt),
            Ok(json!({ "id": "saved" })),
        ));
        listing(&mut app, Ok(json!([openrouter_key("saved")])));
        assert_eq!(picker_of(&app).kind, PickerKind::Engine);
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        assert_eq!(app.settings.model.as_deref(), Some("previous"));
        assert_eq!(app.editor.text(), "my draft");
    }

    #[test]
    fn openrouter_engine_can_choose_offline_and_refuses_a_model_missing_from_the_instance() {
        let mut app = app();
        with_openrouter(&mut app);
        app.settings.engine = Some("codex".into());
        choose_openrouter_from_engine(&mut app);
        app.update(Msg::Reply(
            Call::OpenRouterCatalog(app.sign_ins),
            Ok(json!({
                "error": "public catalog refresh unavailable",
                "models": [{ "id": "vendor/one", "name": "First", "compatible": true }]
            })),
        ));
        let picker = picker_of(&app);
        assert!(picker.frontier.is_empty());
        assert_eq!(picker.choices[0].id, "openrouter/vendor/one");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        listing(&mut app, Ok(json!([openrouter_key("saved")])));
        openrouter_models(&mut app);
        let picker = picker_of(&app);
        assert!(matches!(
            &picker.openrouter,
            Some(OpenRouterConnect::Retry { selection: None, reason })
                if reason.contains("First")
        ));
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        assert!(app.sent.borrow().iter().all(|(method, _)| {
            !matches!(*method, "harness_start" | "harness_provider_instance_add")
        }));
    }

    /// OpenCode, a kernel engine the harness signs in from its own terminal
    /// (`terminalLogin`), goes to that terminal, as a native agent does; never to the
    /// browser sign-in of an account, nor refused.
    #[test]
    fn an_engine_that_signs_in_from_its_terminal_goes_there() {
        let mut app = app();
        app.update(Msg::Reply(
            Call::Engines,
            Ok(json!([
                { "id": "codex", "name": "Codex", "providerName": "ChatGPT" },
                { "id": "opencode", "name": "OpenCode", "terminalLogin": true },
            ])),
        ));
        app.pick(PickerKind::Login, Choice::new("opencode", "OpenCode", ""));
        assert!(app.dialog.is_none());
        assert_eq!(app.flash_text(), None);
    }

    #[test]
    fn an_engine_that_is_off_has_nothing_to_sign_in_to() {
        let mut app = app();
        app.pick(PickerKind::Login, Choice::new("opencode", "OpenCode", ""));
        assert!(app.dialog.is_none());
        assert!(app.flash_text().unwrap().contains("rien à connecter"));
    }

    #[test]
    fn the_model_list_of_an_engine_without_models_says_why_as_the_harness_did() {
        let mut app = app();
        let why = "La session Codex a expiré";
        app.command("model");
        app.update(Msg::Reply(Call::Models(app.models_asked), Err(why.into())));
        assert_eq!(picker_of(&app).kind, PickerKind::Model);
        assert!(picker_of(&app).choices.is_empty());
        assert_eq!(app.models_error.as_deref(), Some(why));
        assert_eq!(app.flash_text(), None);
    }

    #[test]
    fn the_first_usable_engine_is_the_default() {
        assert_eq!(app().settings.engine.as_deref(), Some("codex"));
        // Its provider, not the program behind it.
        assert_eq!(app().engine_name(), "ChatGPT");
    }

    #[test]
    fn a_message_starts_a_task_and_its_turn_ends_on_the_idle_after_running() {
        let mut app = app();
        assert!(app.home());
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let task = app
            .task
            .clone()
            .expect("the task is named when its turn is sent");
        assert!(app.busy && !app.home());
        assert_eq!(app.transcript.items, [Item::User("salut".into())]);
        assert_eq!(app.title.as_deref(), Some("salut"));

        // The idle that precedes the first turn does not end it; another task's events are not ours.
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "idle" }),
        );
        pushed(
            &mut app,
            json!({ "type": "delta", "taskId": "desk-other", "kind": "text", "text": "x" }),
        );
        assert!(app.busy);
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        pushed(
            &mut app,
            json!({ "type": "delta", "taskId": task, "kind": "text", "text": "Bonjour" }),
        );
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "idle" }),
        );
        assert!(!app.busy);
        assert_eq!(app.turns, 1);
        // The turn's header, its answer, its footer.
        assert!(matches!(&app.transcript.items[1], Item::Head(head) if head.engine == "ChatGPT"));
        assert_eq!(
            app.transcript.items[2],
            Item::Assistant {
                text: "Bonjour".into(),
                live: false
            }
        );
        assert!(matches!(
            &app.transcript.items[3],
            Item::Footer(footer) if footer.outcome == Outcome::Done
        ));
    }

    #[test]
    fn a_refused_first_turn_leaves_no_task() {
        let mut app = app();
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.update(Msg::Reply(Call::Start, Err("compte non connecté".into())));
        assert!(app.task.is_none() && !app.busy);
        assert_eq!(
            app.transcript.items[1],
            Item::Error("compte non connecté".into())
        );
        // Then the turn's footer: it failed.
        assert!(matches!(
            &app.transcript.items[2],
            Item::Footer(footer) if footer.outcome == Outcome::Failed
        ));
    }

    /// The harness says a failed turn twice: its journal's `turn.failed` notice, then the
    /// status's error. One red line.
    #[test]
    fn a_new_rate_limit_notice_reads_the_quotas_once_and_keeps_the_last_answer() {
        let mut app = claude_app();
        app.task = Some("desk-quota".to_owned());
        let notice = |status: &str| {
            json!({ "type": "entries", "taskId": "desk-quota", "entries": [
                { "role": "system", "content": [
                    { "type": "notice", "kind": "engine.claude.rate_limit",
                      "text": format!("rate limit seven_day: {status}") },
                ] },
            ] })
        };
        let before = calls_of(&app, "harness_account").len();
        pushed(&mut app, notice("allowed_warning"));
        let asked = calls_of(&app, "harness_account");
        assert_eq!(asked.len(), before + 1);
        assert_eq!(asked[before]["provider"], "claude");
        // The same notice again asks nothing; a refusal after it asks again.
        pushed(&mut app, notice("allowed_warning"));
        assert_eq!(calls_of(&app, "harness_account").len(), before + 1);
        pushed(&mut app, notice("rejected"));
        assert_eq!(calls_of(&app, "harness_account").len(), before + 2);
        // Only the last read's answer is kept.
        let windows = json!({ "windows": [{ "limit": "seven_day", "used": 100 }] });
        app.update(Msg::Reply(
            Call::Quotas(app.quota_reads - 1),
            Ok(json!({ "old": 1 })),
        ));
        assert!(app.quotas.is_null());
        app.update(Msg::Reply(
            Call::Quotas(app.quota_reads),
            Ok(windows.clone()),
        ));
        assert_eq!(app.quotas, windows);
    }

    #[test]
    fn a_limit_loaded_from_history_reads_the_quotas_and_the_same_live_notice_does_not_skip_it() {
        let mut app = claude_app();
        app.task = Some("desk-resumed".to_owned());
        // The session's history already said the limit: the next update reads the quotas.
        app.transcript.limit = Some("seven_day: allowed_warning".to_owned());
        let before = calls_of(&app, "harness_account").len();
        pushed(
            &mut app,
            json!({ "type": "entries", "taskId": "desk-resumed", "entries": [
                { "role": "system", "content": [
                    { "type": "notice", "kind": "engine.claude.rate_limit",
                      "text": "rate limit seven_day: allowed_warning" },
                ] },
            ] }),
        );
        assert_eq!(calls_of(&app, "harness_account").len(), before + 1);
        // Another session without a limit forgets that read: its own limit is read again.
        app.transcript.limit = None;
        app.update(Msg::Tick);
        app.transcript.limit = Some("seven_day: allowed_warning".to_owned());
        app.update(Msg::Tick);
        assert_eq!(calls_of(&app, "harness_account").len(), before + 2);
    }

    #[test]
    fn a_failed_turn_shows_its_error_once() {
        let mut app = app();
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let task = app.task.clone().unwrap();
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        let said = "moteur : aucun compte Claude connecté : (Failed to authenticate)";
        pushed(
            &mut app,
            json!({ "type": "entries", "taskId": task, "entries": [
                { "role": "system", "content": [
                    { "type": "notice", "kind": "turn.failed", "text": said },
                ] },
            ] }),
        );
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "idle", "error": said }),
        );
        let said_items: Vec<_> = app
            .transcript
            .items
            .iter()
            .filter(|item| matches!(item, Item::Error(_) | Item::Notice(_)))
            .collect();
        assert_eq!(said_items, [&Item::Error(said.into())]);
        // A status error the turn has not said is still shown.
        type_text(&mut app, "encore");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "idle", "error": said }),
        );
        let errors = app
            .transcript
            .items
            .iter()
            .filter(|item| matches!(item, Item::Error(_)))
            .count();
        assert_eq!(errors, 2);
    }

    /// The harness answers the start, then the task fails as it opens (a folder too big).
    #[test]
    fn a_task_that_fails_as_it_opens_leaves_no_task_and_no_turn() {
        let mut app = app();
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let task = app.task.clone().unwrap();
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "failed", "error": "trop gros" }),
        );
        assert!(app.task.is_none() && app.title.is_none() && !app.busy);
        assert_eq!(app.turns, 0);
        assert_eq!(app.transcript.items[1], Item::Error("trop gros".into()));
        // The next message starts another task.
        type_text(&mut app, "encore");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.task.is_some());
    }

    #[test]
    fn a_refused_folder_gives_the_session_a_folder_of_its_own_and_a_message_starts_there() {
        let mut app = app();
        (app.settings.placement, app.placement_given) = (None, false);
        let refusal = "/projets/demo est trop gros pour une tâche sans git : initialise git ou choisis un sous-dossier";
        app.update(Msg::Reply(Call::Folder, Err(refusal.into())));
        assert_eq!(app.folder_error, None);
        assert_eq!(app.own_folder.as_ref().unwrap().reason, refusal);
        // Made only once a session starts there.
        assert!(calls_of(&app, "harness_session_folder").is_empty());
        // No other step: the first message starts in the folder of its own.
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let asked = calls_of(&app, "harness_session_folder");
        let task = asked[0]["taskId"].as_str().unwrap().to_owned();
        let path = format!("/données/sessions/{task}");
        app.update(Msg::Reply(
            Call::SessionFolder(task.clone()),
            Ok(json!(path)),
        ));
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(
            (
                &started[0]["taskId"],
                &started[0]["repo"],
                &started[0]["placement"]
            ),
            (&json!(task), &json!(path), &json!("folder"))
        );
        assert!(app.busy && app.task.as_deref() == Some(task.as_str()));
    }

    #[test]
    fn a_folder_refused_as_the_task_opens_sends_the_same_message_to_a_folder_of_its_own() {
        let mut app = app();
        (app.settings.placement, app.placement_given) = (Some("folder".into()), false);
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_start")[0]["repo"], "/projets/demo");
        let refusal =
            "/projets/demo contient /home, que le sandbox doit refuser : lancement refusé";
        app.update(Msg::Reply(Call::Start, Err(refusal.into())));
        // The turn goes on: no error, the message is not handed back.
        assert!(app.busy && app.editor.is_empty());
        assert!(!app
            .transcript
            .items
            .iter()
            .any(|item| matches!(item, Item::Error(_))));
        let task = calls_of(&app, "harness_session_folder")[0]["taskId"]
            .as_str()
            .unwrap()
            .to_owned();
        app.update(Msg::Reply(
            Call::SessionFolder(task.clone()),
            Ok(json!("/données/sessions/x")),
        ));
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 2);
        assert_eq!(
            (
                &started[1]["taskId"],
                &started[1]["repo"],
                &started[1]["placement"],
                &started[1]["consigne"]
            ),
            (
                &json!(task),
                &json!("/données/sessions/x"),
                &json!("folder"),
                &json!("salut")
            )
        );
    }

    /// A refused launch folder and a first message waiting for the folder of its own.
    fn waiting_for_own_folder() -> (App, String) {
        let mut app = app();
        (app.settings.placement, app.placement_given) = (None, false);
        let refusal = "/projets/demo est trop gros pour une tâche sans git";
        app.update(Msg::Reply(Call::Folder, Err(refusal.into())));
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let task = calls_of(&app, "harness_session_folder")[0]["taskId"]
            .as_str()
            .unwrap()
            .to_owned();
        (app, task)
    }

    #[test]
    fn esc_while_the_folder_of_its_own_is_made_cancels_the_start_waiting_for_it() {
        let (mut app, task) = waiting_for_own_folder();
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.busy && app.task.is_none());
        app.update(Msg::Reply(
            Call::SessionFolder(task),
            Ok(json!("/données/sessions/x")),
        ));
        assert!(calls_of(&app, "harness_start").is_empty());
        assert!(calls_of(&app, "harness_stop").is_empty());
    }

    #[test]
    fn a_folder_check_that_fails_without_naming_the_folder_stays_an_error() {
        let mut app = app();
        (app.settings.placement, app.placement_given) = (None, false);
        app.update(Msg::Reply(Call::Folder, Err("délai dépassé".into())));
        assert_eq!(app.folder_error.as_deref(), Some("délai dépassé"));
        assert!(app.own_folder.is_none());
        send_text(&mut app, "salut");
        assert!(calls_of(&app, "harness_start").is_empty());
        assert!(calls_of(&app, "harness_session_folder").is_empty());
    }

    #[test]
    fn a_repository_gone_before_the_first_message_sends_it_to_a_folder_of_its_own() {
        let mut app = app();
        send_text(&mut app, "salut");
        assert_eq!(calls_of(&app, "harness_start")[0]["placement"], "worktree");
        let refusal = "/projets/demo n’est plus un dépôt git";
        app.update(Msg::Reply(Call::Start, Err(refusal.into())));
        assert!(app.busy && app.editor.is_empty());
        let task = calls_of(&app, "harness_session_folder")[0]["taskId"]
            .as_str()
            .unwrap()
            .to_owned();
        app.update(Msg::Reply(
            Call::SessionFolder(task.clone()),
            Ok(json!("/données/sessions/x")),
        ));
        let started = calls_of(&app, "harness_start");
        assert_eq!(
            (
                &started[1]["taskId"],
                &started[1]["placement"],
                &started[1]["consigne"]
            ),
            (&json!(task), &json!("folder"), &json!("salut"))
        );
    }

    #[test]
    fn a_refused_folder_left_unused_leaves_no_session_folder_behind() {
        // Resuming from a refused folder makes no folder of its own.
        let mut app = app();
        let refusal = "/projets/demo est trop gros pour une tâche sans git";
        app.update(Msg::Reply(Call::Folder, Err(refusal.into())));
        app.command("resume");
        app.leave();
        assert!(calls_of(&app, "harness_session_folder").is_empty());
        assert!(calls_of(&app, "harness_delete").is_empty());
        // One made for a start stopped before it ran goes when orcli quits.
        let (mut app, task) = waiting_for_own_folder();
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.leave();
        assert_eq!(
            calls_of(&app, "harness_delete"),
            [json!({ "taskId": task })]
        );
    }

    #[test]
    fn ctrl_enter_while_the_folder_of_its_own_is_made_sends_the_new_message_there() {
        let (mut app, task) = waiting_for_own_folder();
        type_text(&mut app, "autre");
        press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
        app.update(Msg::Reply(
            Call::SessionFolder(task.clone()),
            Ok(json!("/données/sessions/x")),
        ));
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(
            (&started[0]["taskId"], &started[0]["consigne"]),
            (&json!(task), &json!("autre"))
        );
        assert!(app.busy);
    }

    #[cfg(unix)]
    #[test]
    fn quitting_waits_a_bounded_time_for_a_daemon_that_does_not_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = crate::daemon::tests::shell_daemon(dir.path(), "exec cat >/dev/null\n");
        let mut app = app();
        app.daemon = Some(Arc::new(daemon));
        app.prepared = Some(Prepared {
            task: "desk-prepared".into(),
            engine: "codex".into(),
            instance: None,
            placement: "worktree".into(),
        });
        let started = Instant::now();
        app.leave();
        let waited = started.elapsed();
        assert!(waited < std::time::Duration::from_secs(10), "{waited:?}");
    }

    #[cfg(unix)]
    #[test]
    fn quitting_is_bounded_even_when_the_daemon_no_longer_reads_its_input() {
        let dir = tempfile::tempdir().unwrap();
        // Stops reading after the first byte, so the rest of the write fills the pipe.
        let (daemon, writing) = crate::daemon::tests::shell_daemon(dir.path(), "exec sleep 30\n");
        // A call larger than the pipe holds, stuck in its write with the input locked.
        let _stuck = daemon.call_detached(
            "harness_status",
            json!({ "pad": "x".repeat(1 << 20) }),
            std::time::Duration::from_secs(60),
        );
        writing
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the write reached the pipe");
        let mut app = app();
        app.daemon = Some(Arc::new(daemon));
        app.prepared = Some(Prepared {
            task: "desk-prepared".into(),
            engine: "codex".into(),
            instance: None,
            placement: "worktree".into(),
        });
        let started = Instant::now();
        app.leave();
        let waited = started.elapsed();
        // The cleanup's two seconds, then the daemon's ten to exit before it is killed.
        assert!(waited < std::time::Duration::from_secs(14), "{waited:?}");
    }

    #[cfg(unix)]
    #[test]
    fn quitting_ends_a_daemon_that_an_ordinary_call_stuck_writing_still_holds() {
        let dir = tempfile::tempdir().unwrap();
        // Stops reading after the first byte and outlasts the shutdown deadline.
        let (daemon, writing) = crate::daemon::tests::shell_daemon(dir.path(), "exec sleep 60\n");
        let pid = daemon.id().to_string();
        let mut app = app();
        app.daemon = Some(Arc::new(daemon));
        // An ordinary call larger than the pipe holds: its thread keeps the daemon.
        let pad = "x".repeat(1 << 20);
        app.call(Call::Status, "harness_status", json!({ "pad": pad }));
        writing
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the write reached the pipe");
        app.leave();
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "the daemon {pid} still runs");
    }

    /// The resume screen, open on two past sessions.
    fn resume_screen() -> App {
        let mut app = app();
        app.command("resume");
        let created = json!([
            { "kind": "task.created", "taskId": "desk-a", "tsMs": 2,
                "payload": { "repo": "/projets/demo", "engine": "codex" } },
            { "kind": "task.created", "taskId": "desk-b", "tsMs": 1,
                "payload": { "repo": "/projets/demo", "engine": "codex" } },
        ]);
        app.update(Msg::SessionsPage(
            app.sessions_asked.get(),
            Ok(sessions::Page {
                sessions: sessions::read(&created, &json!([])),
                before: None,
            }),
        ));
        app
    }

    #[test]
    fn place_reads_the_locations_and_requires_confirmation_for_the_project_folder() {
        let mut app = app();
        let folder = app.settings.folder.clone();
        send_text(&mut app, "/lieu");
        assert_eq!(
            calls_of(&app, "harness_folder_kind").last(),
            Some(&json!({"folder": folder}))
        );
        app.update(Msg::Reply(
            Call::PlaceOptions(folder.clone()),
            Ok(json!({"kind": "worktree"})),
        ));
        assert_eq!(
            picker_of(&app)
                .choices
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            ["project-folder", "worktree"]
        );
        pick_in_list(&mut app, "Dossier du projet");
        assert!(matches!(app.dialog, Some(Dialog::Confirm { .. })));
        assert_eq!(app.settings.placement.as_deref(), Some("worktree"));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.settings.placement.as_deref(), Some("folder"));
        send_text(&mut app, "bonjour");
        assert_eq!(calls_of(&app, "harness_start")[0]["placement"], "folder");
    }

    #[test]
    fn resume_switches_between_the_list_and_the_fork_tree() {
        let mut app = resume_screen();
        let created = json!([
            { "kind": "task.created", "taskId": "desk-fork", "tsMs": 20,
              "payload": { "repo": "/projets/demo", "engine": "codex",
                           "forkedFrom": { "task": "desk-source", "turn": 4 } } },
            { "kind": "task.created", "taskId": "desk-orphan", "tsMs": 15,
              "payload": { "repo": "/projets/demo", "engine": "codex",
                           "forkedFrom": { "task": "desk-deleted", "turn": 2 } } },
            { "kind": "task.created", "taskId": "desk-source", "tsMs": 10,
              "payload": { "repo": "/projets/demo", "engine": "codex" } },
        ]);
        app.all_sessions = sessions::read(&created, &json!([]));
        app.refresh_session_picker();
        assert_eq!(picker_of(&app).choices[0].id, "desk-fork");
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        let picker = picker_of(&app);
        assert_eq!(picker.chosen().unwrap().id, "desk-fork");
        let rows: Vec<_> = picker
            .choices
            .iter()
            .map(|choice| (choice.id.as_str(), choice.tree_depth))
            .collect();
        assert_eq!(
            rows,
            [("desk-orphan", 0), ("desk-source", 0), ("desk-fork", 1)]
        );
        assert_eq!(
            app.sessions
                .iter()
                .find(|past| past.id == "desk-fork")
                .unwrap()
                .origin
                .as_ref()
                .unwrap()
                .turn,
            Some(4)
        );
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert_eq!(picker_of(&app).choices[0].id, "desk-fork");
    }

    #[test]
    fn deletion_of_the_open_session_checks_the_turn_and_waits_for_the_daemon() {
        let mut app = app();
        let task = running(&mut app);
        send_text(&mut app, "/supprimer");
        dismiss_notice(&mut app, "fin du tour");
        assert!(calls_of(&app, "harness_delete").is_empty());

        idle(&mut app, &task);
        crate::i18n::with(Lang::En, || {
            send_text(&mut app, "/delete");
            let Some(Dialog::Confirm { title, .. }) = &app.dialog else {
                panic!("no deletion confirmation");
            };
            assert_eq!(*title, "Delete this session?");
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            assert!(calls_of(&app, "harness_delete").is_empty());
        });

        send_text(&mut app, "/supprimer");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_delete"), [json!({"taskId": task})]);
        assert_eq!(app.task.as_ref(), Some(&task));
        send_text(&mut app, "brouillon pendant la suppression");
        assert_eq!(app.editor.text(), "brouillon pendant la suppression");
        assert!(calls_of(&app, "harness_send").is_empty());
        app.update(Msg::Reply(Call::SessionDeleted(task), Ok(Value::Null)));
        assert!(app.task.is_none() && app.transcript.items.is_empty());
        assert_eq!(app.editor.text(), "brouillon pendant la suppression");
        assert_eq!(app.toast_text(), Some("session supprimée"));
    }

    #[test]
    fn deleting_a_session_from_resume_asks_first_then_calls_harness_delete() {
        let mut app = resume_screen();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        let Some(Dialog::Confirm { title, message, .. }) = &app.dialog else {
            panic!("no confirmation");
        };
        assert_eq!(*title, "Supprimer cette session ?");
        assert!(message.contains("worktree") && message.contains("non commités"));
        assert!(calls_of(&app, "harness_delete").is_empty());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_delete"),
            [json!({ "taskId": "desk-a" })]
        );
        // Out of the list before the harness answers: Enter resumes the other one.
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("the list is gone");
        };
        assert_eq!(picker.chosen().unwrap().id, "desk-b");
        app.update(Msg::Reply(
            Call::SessionDeleted("desk-a".into()),
            Ok(json!(null)),
        ));
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("the list is gone");
        };
        let ids: Vec<_> = picker
            .choices
            .iter()
            .map(|choice| choice.id.as_str())
            .collect();
        assert_eq!(ids, ["desk-b"]);
    }

    #[test]
    fn cancelling_the_deletion_of_a_session_deletes_nothing() {
        let mut app = resume_screen();
        crate::i18n::with(crate::i18n::Lang::En, || {
            press(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
            let Some(Dialog::Confirm { title, message, .. }) = &app.dialog else {
                panic!("no confirmation");
            };
            assert_eq!(*title, "Delete this session?");
            assert!(message.contains("its worktree and its uncommitted changes are deleted"));
        });
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_delete").is_empty());
        assert!(
            matches!(&app.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Session)
        );
    }

    #[cfg(windows)]
    #[test]
    fn altgr_characters_are_typed_and_not_taken_for_shortcuts() {
        let mut app = app();
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        for ch in ['C', ':'] {
            press(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
        }
        for ch in ['\\', '@', '#', '{'] {
            press(&mut app, KeyCode::Char(ch), altgr);
        }
        assert_eq!(app.editor.text(), "C:\\@#{");
        // Ctrl alone keeps its shortcuts.
        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert!(app.editor.is_empty());
    }

    #[test]
    fn alt_delete_clears_the_draft_as_ctrl_u_does() {
        let mut app = app();
        for modifiers in [KeyModifiers::ALT, KeyModifiers::CONTROL] {
            type_text(&mut app, "salut\nà toi");
            let key = match modifiers {
                KeyModifiers::ALT => KeyCode::Delete,
                _ => KeyCode::Char('u'),
            };
            press(&mut app, key, modifiers);
            assert!(app.editor.is_empty(), "{modifiers:?}");
        }
    }

    #[test]
    fn a_large_paste_keeps_its_text_through_queue_history_and_refusal() {
        let mut app = app();
        let text = format!("  {}\n\tfin  ", "é".repeat(1000));
        app.update(Msg::Term(Event::Paste(text.clone())));
        assert_eq!(app.editor.text(), "[Texte collé 1009 caractères]");
        app.editor.left();
        assert_eq!(app.editor.cursor(), 0);
        app.editor.right();
        assert_eq!(app.editor.cursor(), app.editor.text().len());
        app.busy = true;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.queued[0].text, text);
        app.busy = false;
        app.drain();
        assert_eq!(app.history.entries.last(), Some(&text));
        app.restore_sent();
        assert_eq!(app.editor.text(), text);
    }

    #[test]
    fn undo_and_redo_group_typing_and_keep_images_with_their_cursor() {
        let mut app = app();
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("draft.png");
        std::fs::write(&image, b"png").unwrap();
        type_text(&mut app, "avant");
        app.update(Msg::Term(Event::Paste(image.display().to_string())));
        let pasted = app.editor.text().to_owned();
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!((app.editor.text(), app.editor.cursor()), ("avant", 5));
        assert!(app.editor.images().is_empty());
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert!(app.editor.is_empty());
        press(
            &mut app,
            KeyCode::Char('Z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_eq!(app.editor.text(), "avant");
        press(&mut app, KeyCode::Char('z'), KeyModifiers::ALT);
        assert_eq!(app.editor.text(), pasted);
        assert_eq!(app.editor.cursor(), pasted.len());
        assert_eq!(app.editor.images(), [Image::Path(image)]);
    }

    #[test]
    fn cut_and_yank_keep_an_attachment_and_leave_the_next_line_alone() {
        let mut app = app();
        app.editor.set("voir  ici\nsuite".into());
        app.editor.place(5);
        app.editor.insert_image(Image::Png(vec![1].into()));
        app.editor.place(5);
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(app.editor.text(), "voir \nsuite");
        assert!(app.editor.images().is_empty());
        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(app.editor.text(), "voir [Image #1] ici\nsuite");
        assert_eq!(app.editor.images(), [Image::Png(vec![1].into())]);
    }

    #[test]
    fn history_search_browses_matches_and_cancels_or_accepts_them() {
        let mut app = app();
        app.history.entries = vec![
            "ancienne idée".into(),
            "ailleurs".into(),
            "Nouvelle IDÉE".into(),
        ];
        app.editor.set("brouillon".into());
        app.editor.place(2);
        let search = |app: &mut App| press(app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        search(&mut app);
        type_text(&mut app, "idée");
        assert_eq!(app.history_query(), Some("idée"));
        assert_eq!(app.editor.text(), "Nouvelle IDÉE");
        search(&mut app);
        assert_eq!(app.editor.text(), "ancienne idée");
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "Nouvelle IDÉE");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.history_query(), None);
        assert_eq!((app.editor.text(), app.editor.cursor()), ("brouillon", 2));
        search(&mut app);
        type_text(&mut app, "ancienne");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "ancienne idée");
        assert!(!app.busy);
    }

    #[test]
    fn the_external_editor_keeps_remaining_images_and_preserves_a_failed_draft() {
        let mut app = app();
        app.editor.set("voir ".into());
        app.editor.insert_image(Image::Png(vec![1].into()));
        app.editor.insert(' ');
        app.editor.insert_image(Image::Png(vec![2].into()));
        app.edited_externally(Err("échec".into()), Vec::new());
        assert_eq!(app.editor.text(), "voir [Image #1] [Image #2]");
        assert_eq!(app.flash.as_ref().unwrap().0, "échec");
        let (_, tags) = app.external_draft();
        let tag = &tags
            .iter()
            .find(|(_, image)| *image == Image::Png(vec![2].into()))
            .unwrap()
            .0;
        app.edited_externally(Ok(format!("reste [Image #2] {tag}")), tags);
        assert_eq!(app.editor.text(), "reste [Image #2] [Image #1]");
        assert_eq!(app.editor.images(), [Image::Png(vec![2].into())]);
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(app.editor.text(), "voir [Image #1] [Image #2]");
        assert_eq!(app.editor.images().len(), 2);
    }

    #[test]
    fn a_terminal_paste_goes_into_the_draft_while_completion_is_open() {
        let mut app = app();
        type_text(&mut app, "/mo");
        assert!(app.dialog.is_some());
        let paste = "a".repeat(1001);
        app.update(Msg::Term(Event::Paste(paste.clone())));
        assert!(app.dialog.is_none());
        assert_eq!(app.editor.expanded(), format!("/mo{paste}"));
    }

    #[test]
    fn a_clipboard_image_is_bound_to_the_draft_that_requested_it() {
        let mut app = app();
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let png = encoded.into_inner();
        app.editor.set("voir fin".into());
        app.editor.place(5);
        app.clipboard_read = Some(1);
        app.update(Msg::Clipboard(1, Some(paste::Clipboard::Png(png.clone()))));
        assert_eq!(app.editor.text(), "voir [Image #1] fin");
        let message = app.outgoing();
        let expected = format!("data:image/png;base64,{}", paste::base64(&png));
        assert_eq!(
            app.message(&message).unwrap()["images"][0]["content"],
            expected
        );

        app.clipboard_read = Some(2);
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        press(&mut app, KeyCode::Right, KeyModifiers::NONE);
        app.update(Msg::Clipboard(2, Some(paste::Clipboard::Png(png))));
        assert_eq!(app.editor.images().len(), 1);
        app.clipboard_read = Some(3);
        app.update(Msg::Clipboard(3, None));
        assert!(app.flash.as_ref().unwrap().0.contains("colle le chemin"));
    }

    #[test]
    fn a_pasted_image_is_numbered_and_only_a_named_one_is_joined() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("a.png"), dir.path().join("b.jpg"));
        std::fs::write(&first, b"png").unwrap();
        std::fs::write(&second, b"jpg").unwrap();
        let mut app = app();
        app.update(Msg::Term(Event::Paste(first.display().to_string())));
        type_text(&mut app, "et ");
        app.update(Msg::Term(Event::Paste(format!("\"{}\"", second.display()))));
        assert_eq!(app.editor.text(), "[Image #1] et [Image #2] ");
        // The image goes in `images`, as the harness gives it to the model; nothing is
        // joined as a file.
        app.editor.home();
        app.editor.delete();
        app.editor.number_images();
        let message = app.message(&app.outgoing()).unwrap();
        assert_eq!(
            message["images"],
            json!([{ "name": "image-1.jpg", "content": "data:image/jpeg;base64,anBn" }])
        );
        assert_eq!(message["attachments"], json!([]));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.editor.images().is_empty() && app.busy);
        // A file gone since the paste: the message stays, with what went wrong.
        app.busy = false;
        app.update(Msg::Term(Event::Paste(first.display().to_string())));
        std::fs::remove_file(&first).unwrap();
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "[Image #1] ");
        assert!(app.flash_text().unwrap().starts_with("image #1 illisible"));
    }

    /// Only the harness knows which default applies to the selected catalog entry.
    #[test]
    fn claude_s_default_effort_is_named() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        let levels = json!(["low", "medium", "high", "xhigh", "max"]);
        app.models = vec![
            json!({ "id": "default", "name": "Default (recommended)",
                    "description": "Opus 5.5 · Best", "efforts": levels, "defaultEffort": "medium" }),
            json!({ "id": "claude-opus-4-7", "name": "Opus 4.7", "efforts": levels, "defaultEffort": "xhigh" }),
            json!({ "id": "claude-opus-4-6", "name": "Opus 4.6", "efforts": levels, "defaultEffort": "high" }),
            json!({ "id": "sonnet", "name": "Sonnet 5.5", "efforts": levels, "defaultEffort": null }),
            json!({ "id": "custom", "name": "Opus 5.5", "efforts": levels, "defaultEffort": "low" }),
            json!({ "id": "haiku-4-5", "name": "Haiku 4.5" }),
        ];
        assert_eq!(app.effort_name().as_deref(), Some("medium"));
        // Chosen by its id (`--model default`), the default model is the same Opus 5.5.
        app.settings.model = Some("default".into());
        assert_eq!(app.model_name(), "Opus 5.5");
        assert_eq!(app.effort_name().as_deref(), Some("medium"));
        for (model, effort) in [
            ("claude-opus-4-7", Some("xhigh")),
            ("claude-opus-4-6", Some("high")),
            ("sonnet", None),
            ("custom", Some("low")),
            ("haiku-4-5", None),
        ] {
            app.settings.model = Some(model.into());
            assert_eq!(app.effort_name().as_deref(), effort, "{model}");
        }
        // The one chosen wins; the list names the default on its first row.
        app.settings.model = None;
        app.settings.effort = Some("max".into());
        assert_eq!(app.effort_name().as_deref(), Some("max"));
        app.open_efforts();
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("no list of efforts");
        };
        assert_eq!(picker.choices[0].label, "Défaut du modèle (medium)");
        // Another engine without a default says none.
        app.settings.engine = Some("codex".into());
        app.models = vec![json!({ "id": "gpt", "efforts": levels })];
        app.settings.effort = None;
        assert_eq!(app.effort_name(), None);
    }

    /// Without a model chosen, the composer names the engine's default model, never
    /// "default model": Claude Code's `default` entry by the model its description names.
    #[test]
    fn the_default_model_is_shown_by_its_own_name() {
        let mut app = app();
        assert_eq!(app.model_name(), "…");
        app.models = vec![
            json!({ "id": "default", "name": "Default (recommended)",
                    "description": "Opus 5.5 · Best for everyday, complex tasks" }),
            json!({ "id": "sonnet", "name": "Sonnet 5.5", "description": "Most efficient" }),
        ];
        assert_eq!(app.model_name(), "Opus 5.5");
        app.settings.model = Some("sonnet".into());
        assert_eq!(app.model_name(), "Sonnet 5.5");
        // 09/12/2026: shown "Opus 5.5" while every turn ran on Sonnet. Once a turn ran on
        // the default, the model Claude Code reported is shown; a model chosen still wins.
        app.settings.engine = Some("claude".into());
        app.activity = Activity::read(&json!([
            {"kind":"engine.claude.model_ran","seq":5,"payload":{"model":"claude-sonnet-5-5"}}
        ]));
        assert_eq!(app.model_name(), "Sonnet 5.5");
        app.settings.model = None;
        assert_eq!(app.model_name(), "Sonnet 5.5");
        app.settings.model = Some("default".into());
        assert_eq!(app.model_name(), "Sonnet 5.5");
        app.activity = Activity::read(&json!([
            {"kind":"engine.claude.model_ran","seq":6,"payload":{"model":"claude-opus-4-7"}}
        ]));
        assert_eq!(app.model_name(), "Opus 4.7");
        app.activity = Activity::default();
        // An engine whose first model is a real one (Codex) shows its name.
        app.settings.model = None;
        app.models = vec![json!({ "id": "gpt-sol", "name": "GPT-Sol", "description": "a · b" })];
        assert_eq!(app.model_name(), "GPT-Sol");
    }

    #[test]
    fn the_model_picker_names_the_default_once_and_can_reset_to_it() {
        crate::i18n::with(Lang::En, || {
            let mut app = app();
            app.settings.engine = Some("claude".into());
            app.settings.model = Some("sonnet".into());
            app.models = vec![
                json!({ "id": "default", "name": "Default (recommended)",
                        "description": "Opus 5.5 · Best for everyday, complex tasks" }),
                json!({ "id": "sonnet", "name": "Sonnet 5.5" }),
            ];
            app.command("model");
            let labels: Vec<_> = picker_of(&app)
                .choices
                .iter()
                .map(|choice| choice.label.as_str())
                .collect();
            assert_eq!(labels, ["Default (Opus 5.5)", "Sonnet 5.5"]);

            pick_in_list(&mut app, "Default");
            assert!(app.settings.model.is_none());
            app.open_slash_command("model", "default");
            assert_eq!(picker_of(&app).chosen().unwrap().id, "default");
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(app.settings.model.as_deref(), Some("default"));

            app.models[0]["description"] = json!("Recommended");
            app.command("model");
            assert_eq!(picker_of(&app).choices[0].label, "Default");
        });
    }

    /// The harness refused a 3180x1363 px screenshot (past its 3000 px): it now goes smaller.
    #[test]
    fn an_image_past_the_longest_side_the_harness_takes_is_sent_scaled_down() {
        let dir = tempfile::tempdir().unwrap();
        let wide = dir.path().join("wide.png");
        image::RgbImage::new(3180, 8).save(&wide).unwrap();
        let mut app = app();
        app.editor.insert_image(Image::Path(wide));
        let message = app.message(&app.outgoing()).unwrap();
        let image = &message["images"][0];
        assert_eq!(image["name"], "image-1.jpg");
        let content = image["content"].as_str().unwrap();
        assert!(
            content.starts_with("data:image/jpeg;base64,"),
            "{content:.40}"
        );
    }

    #[test]
    fn images_beyond_what_the_harness_takes_are_refused_before_sending() {
        let dir = tempfile::tempdir().unwrap();
        // A 3 MB screenshot goes; one of 3.76 MB is refused before sending.
        let screenshot = dir.path().join("screenshot.png");
        std::fs::write(&screenshot, vec![0u8; 3_000_000]).unwrap();
        let big = dir.path().join("big.png");
        std::fs::write(&big, vec![0u8; 3_760_000]).unwrap();
        let mut app = app();
        app.editor.insert_image(Image::Path(screenshot));
        assert!(app.message(&app.outgoing()).is_ok());
        app.editor.insert_image(Image::Path(big));
        let error = app.message(&app.outgoing()).unwrap_err();
        assert_eq!(
            error,
            "l’image #2 fait 3,76 Mo : le harness en prend 3,75 Mo au plus"
        );
        assert_eq!(
            i18n::with(Lang::En, || app.message(&app.outgoing())).unwrap_err(),
            "image #2 is 3.76 MB: the harness takes 3.75 MB at most"
        );
        let small = dir.path().join("small.png");
        std::fs::write(&small, b"png").unwrap();
        app.editor.take();
        for _ in 0..=attachment::MAX_IMAGES {
            app.editor.insert_image(Image::Path(small.clone()));
            app.editor.insert(' ');
        }
        let error = i18n::with(Lang::En, || app.message(&app.outgoing())).unwrap_err();
        assert_eq!(
            error,
            "11 images in one message: the harness takes 10 at most"
        );
    }

    fn journal() -> (Value, Value) {
        let here = std::env::current_dir().unwrap().display().to_string();
        let created = json!([
            { "kind": "task.created", "taskId": "desk-new", "tsMs": 20,
              "payload": { "repo": here, "instance": "claude", "account": "pro", "inPlace": false } },
            { "kind": "task.created", "taskId": "desk-old", "tsMs": 10,
              "payload": { "repo": here, "instance": "codex", "inPlace": true } },
            { "kind": "task.created", "taskId": "desk-away", "tsMs": 30,
              "payload": { "repo": "/ailleurs", "instance": "codex" } },
        ]);
        let turns = json!([
            { "kind": "turn.started", "taskId": "desk-new", "tsMs": 25, "payload": { "consigne": "nouveau" } },
            { "kind": "turn.started", "taskId": "desk-old", "tsMs": 15, "payload": { "consigne": "ancien" } },
        ]);
        (created, turns)
    }

    fn resumed(resume: Resume) -> App {
        let mut app = app();
        app.settings.folder = std::env::current_dir().unwrap();
        // The journal names instances only: the listing maps them to their engines.
        listing(
            &mut app,
            Ok(json!([
                { "id": "codex", "driver": "codex", "auth": "subscription",
                  "availability": { "state": "ready" } },
                { "id": "claude", "driver": "claude", "auth": "subscription",
                  "availability": { "state": "ready" } },
            ])),
        );
        fixture_resume(&mut app, resume);
        app
    }

    fn fixture_resume(app: &mut App, resume: Resume) {
        app.settings.resume = Some(resume.clone());
        let asked = app.sessions_asked.get();
        let (created, turns) = journal();
        match resume {
            Resume::Last { .. } => {
                app.update(Msg::Reply(Call::Created(asked), Ok(created)));
                app.update(Msg::Reply(Call::Turns(asked), Ok(turns)));
            }
            Resume::Pick { .. } => {
                app.list_sessions();
                app.update(Msg::SessionsPage(
                    app.sessions_asked.get(),
                    Ok(sessions::Page {
                        sessions: sessions::read(&created, &turns),
                        before: None,
                    }),
                ));
            }
            Resume::Id(id) => {
                let past = sessions::read(&created, &turns)
                    .into_iter()
                    .find(|past| past.id == id);
                app.update(Msg::SessionById(asked, id, Ok(past.map(Box::new))));
            }
        }
    }

    #[test]
    fn resume_lists_this_folder_s_sessions_and_a_pick_opens_one() {
        let mut app = resumed(Resume::Pick { all: false });
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("no list to pick from");
        };
        let ids: Vec<&str> = picker
            .choices
            .iter()
            .map(|choice| choice.id.as_str())
            .collect();
        assert_eq!(ids, ["desk-new", "desk-old"]);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.task.as_deref(), Some("desk-old"));
        assert_eq!(app.title.as_deref(), Some("ancien"));
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        assert_eq!(app.settings.placement.as_deref(), Some("folder"));
        app.update(Msg::Reply(
            Call::Transcript("desk-old".into()),
            Ok(json!([{ "role": "user", "content": [{ "type": "text", "text": "ancien" }] }])),
        ));
        assert_eq!(app.transcript.items, [Item::User("ancien".into())]);
        assert!(!app.home());
    }

    #[test]
    fn the_session_screen_switches_folders_and_order_and_esc_starts_anew() {
        let mut app = resumed(Resume::Pick { all: false });
        let ids = |app: &App| -> Vec<String> {
            app.sessions.iter().map(|past| past.id.clone()).collect()
        };
        assert_eq!(ids(&app), ["desk-new", "desk-old"]);
        type_text(&mut app, "ancien");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(app.sessions_all);
        assert_eq!(ids(&app), ["desk-away", "desk-new", "desk-old"]);
        // The filter typed stays across the switch.
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("the screen closed");
        };
        assert_eq!(picker.filter, "ancien");
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(app.sessions_by_created);
        assert_eq!(ids(&app), ["desk-away", "desk-new", "desk-old"]);
        // An empty filter does not close the screen; `échap` does, for a new session.
        for _ in 0..7 {
            press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        }
        assert!(app.dialog.is_some());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.dialog.is_none() && app.task.is_none() && !app.quit);
        // Ctrl+C on the screen leaves orcli.
        let mut app = resumed(Resume::Pick { all: false });
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.quit);
    }

    #[test]
    fn resume_last_and_by_id_open_without_a_list() {
        let app = resumed(Resume::Last { all: false });
        assert!(app.dialog.is_none());
        assert_eq!(app.task.as_deref(), Some("desk-new"));
        let app = resumed(Resume::Last { all: true });
        assert_eq!(app.task.as_deref(), Some("desk-away"));
        let app = resumed(Resume::Id("desk-old".into()));
        assert_eq!(app.task.as_deref(), Some("desk-old"));
        let app = resumed(Resume::Id("desk-none".into()));
        assert!(app.task.is_none());
        assert_eq!(
            app.transcript.items,
            [Item::Error(
                "aucune session desk-none dans le journal".into()
            )]
        );
    }

    #[test]
    fn a_message_to_a_past_session_resumes_it_then_sends() {
        let mut app = resumed(Resume::Last { all: false });
        type_text(&mut app, "suite");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.busy && !app.closed);
        let task = app.task.clone().unwrap();
        // The harness closes it again: still the same task, resumed by the next message.
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "closed" }),
        );
        assert!(!app.busy && app.closed && app.task.as_deref() == Some(task.as_str()));
        // A refused resume leaves it closed, with the reason, its turn ended as failed.
        type_text(&mut app, "encore");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.update(Msg::Reply(Call::Resume, Err("compte déconnecté".into())));
        assert!(!app.busy && app.closed);
        assert!(app
            .transcript
            .items
            .contains(&Item::Error("compte déconnecté".into())));
        assert!(matches!(
            app.transcript.items.last(),
            Some(Item::Footer(footer)) if footer.outcome == Outcome::Failed
        ));
    }

    /// Open in this daemon (`/reprendre` to a session left idle): it takes messages as it is.
    #[test]
    fn a_past_session_still_open_is_sent_to_not_resumed() {
        let mut app = app();
        app.update(Msg::Reply(
            Call::Subscribe,
            Ok(json!({ "tasks": [{ "taskId": "desk-new", "state": "idle" }], "cards": [] })),
        ));
        app.settings.folder = std::env::current_dir().unwrap();
        app.settings.resume = Some(Resume::Last { all: false });
        let (created, turns) = journal();
        app.update(Msg::Reply(
            Call::Created(app.sessions_asked.get()),
            Ok(created),
        ));
        app.update(Msg::Reply(Call::Turns(app.sessions_asked.get()), Ok(turns)));
        assert_eq!(app.task.as_deref(), Some("desk-new"));
        assert!(!app.closed);
        // Closed since: resumed again.
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": "desk-new", "state": "closed" }),
        );
        assert!(app.closed);
    }

    #[test]
    fn no_session_to_resume_says_so() {
        let none_here = |resume| {
            let mut app = app();
            app.settings.folder = PathBuf::from("/nulle/part");
            fixture_resume(&mut app, resume);
            app
        };
        // The screen opens empty, as in Codex: `tab` shows the other folders' sessions.
        let app = none_here(Resume::Pick { all: false });
        assert!(app.sessions.is_empty() && app.task.is_none());
        assert!(
            matches!(&app.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Session)
        );
        // `--last` has nothing to open, and says so.
        let app = none_here(Resume::Last { all: false });
        assert!(app.dialog.is_none() && app.task.is_none());
        assert!(app.flash_text().unwrap().contains("--all"));
    }

    fn with_models(app: &mut App) {
        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Ok(json!([
                { "id": "gpt-sol", "name": "GPT-Sol", "defaultEffort": "low",
                  "efforts": ["low", "medium", "high", "xhigh"] },
                { "id": "gpt-luna", "name": "GPT-Luna", "defaultEffort": "medium",
                  "efforts": ["low", "medium"] },
                { "id": "plain", "name": "Plain", "efforts": [] },
            ])),
        ));
    }

    fn pick_in_list(app: &mut App, typed: &str) {
        type_text(app, typed);
        press(app, KeyCode::Enter, KeyModifiers::NONE);
    }

    #[test]
    fn speed_is_remembered_per_engine_and_sent_only_for_an_advertised_tier() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app();
        app.settings.last = Some(dir.path().join("last.json"));
        let models = |app: &mut App| {
            with_models(app);
            app.models[0]["fast"] = json!({ "id": "priority", "description": "2x quota" });
        };
        models(&mut app);
        app.settings.effort = Some("high".into());
        app.editor.set("/vitesse".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let picker = picker_of(&app);
        assert_eq!(picker.kind, PickerKind::Speed);
        assert_eq!(picker.choices[1].hint, "2x quota");
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.speed_name(), Some("Rapide"));
        let params = |app: &App| {
            app.message(&Outgoing {
                text: "bonjour".into(),
                ..Outgoing::default()
            })
            .unwrap()
        };
        assert_eq!(params(&app)["fast"], "priority");
        assert_eq!(params(&app)["effort"], "high");
        app.pick(PickerKind::Engine, Choice::new("claude", "Claude Code", ""));
        assert_eq!(app.speed_fast, None);
        app.pick(PickerKind::Engine, Choice::new("codex", "Codex", ""));
        models(&mut app);
        assert_eq!(app.speed_name(), Some("Rapide"));
        app.pick(PickerKind::Model, Choice::new("plain", "Plain", ""));
        assert!(app.speed_name().is_none());
        assert!(params(&app).get("fast").is_none());
        app.pick(PickerKind::Model, Choice::new("", "Default", ""));
        app.editor.set("/speed".into());
        app.dialog = None;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(picker_of(&app).selected, 1);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.speed_name(), Some("Standard"));
        assert!(params(&app).get("fast").is_none());
        assert_eq!(params(&app)["model"], "gpt-sol");
        assert_eq!(app.kept()["engines"]["codex"]["speedFast"], false);
    }

    #[test]
    fn ctrl_t_cycles_the_current_models_effort_without_editing_the_draft() {
        let mut app = app();
        with_models(&mut app);
        type_text(&mut app, "bonjour");
        for effort in ["medium", "high", "xhigh", "low"] {
            press(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
            assert_eq!(app.effort_name().as_deref(), Some(effort));
            assert_eq!(
                app.flash_text(),
                Some(format!("Effort de raisonnement : {effort}").as_str())
            );
        }
        assert_eq!(app.editor.text(), "bonjour");
    }

    #[test]
    fn the_model_picker_keeps_favorites_and_recent_turn_models_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app();
        app.settings.last = Some(dir.path().join("last.json"));
        with_models(&mut app);
        for model in ["gpt-sol", "gpt-luna"] {
            app.settings.model = Some(model.into());
            send_text(&mut app, "bonjour");
            let task = app.task.clone().unwrap();
            app.event(&json!({ "type": "status", "taskId": task, "state": "running" }));
            app.event(&json!({ "type": "status", "taskId": task, "state": "idle" }));
        }
        app.command("model");
        assert_eq!(picker_of(&app).chosen().unwrap().id, "gpt-luna");
        type_text(&mut app, "plain");
        press(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert!(picker_of(&app).chosen().unwrap().favorite);
        assert_eq!(picker_of(&app).filter, "plain");

        let (tx, _) = channel();
        let mut reopened = App::new(None, tx, app.settings);
        with_models(&mut reopened);
        reopened.command("model");
        let ids = |app: &App| {
            picker_of(app)
                .choices
                .iter()
                .map(|row| row.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&reopened), ["plain", "gpt-luna", "gpt-sol", ""]);
        press(&mut reopened, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert_eq!(picker_of(&reopened).chosen().unwrap().id, "plain");
        assert_eq!(ids(&reopened), ["gpt-luna", "gpt-sol", "", "plain"]);
    }

    #[test]
    fn choosing_a_model_then_asks_its_effort() {
        let mut app = app();
        with_models(&mut app);
        assert_eq!(app.effort_name().as_deref(), Some("low"));
        app.editor.set("/model".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        pick_in_list(&mut app, "gpt-sol");
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("no effort list after the model");
        };
        assert_eq!(picker.kind, PickerKind::Effort);
        let ids: Vec<&str> = picker
            .choices
            .iter()
            .map(|choice| choice.id.as_str())
            .collect();
        assert_eq!(ids, ["", "low", "medium", "high", "xhigh"]);
        assert_eq!(picker.choices[0].label, "Défaut du modèle (low)");
        assert_eq!(picker.choices[1].hint, "défaut");
        pick_in_list(&mut app, "xhigh");
        assert_eq!(app.settings.model.as_deref(), Some("gpt-sol"));
        assert_eq!(app.settings.effort.as_deref(), Some("xhigh"));
        // A model without that effort comes back to its own default; `échap` keeps it.
        app.editor.set("/modele".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        pick_in_list(&mut app, "gpt-luna");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.settings.effort, None);
        assert_eq!(app.effort_name().as_deref(), Some("medium"));
    }

    #[test]
    fn effort_opens_on_the_current_one_and_a_model_without_efforts_says_so() {
        let mut app = app();
        with_models(&mut app);
        app.settings.effort = Some("high".into());
        app.editor.set("/effort".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("no effort list");
        };
        assert_eq!(picker.chosen().map(|choice| choice.id), Some("high".into()));
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.settings.effort, None);
        app.settings.model = Some("plain".into());
        app.editor.set("/effort".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        dismiss_notice(&mut app, "effort");
        // Another engine: its own models, its own default effort.
        app.settings.effort = Some("high".into());
        app.pick(PickerKind::Engine, Choice::new("claude", "Claude", ""));
        assert_eq!(app.settings.effort, None);
    }

    #[test]
    fn images_pasted_one_after_another_stay_apart_and_numbered() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = ["a.png", "b.png", "c.png"]
            .iter()
            .map(|name| dir.path().join(name))
            .collect();
        for path in &paths {
            std::fs::write(path, b"png").unwrap();
        }
        let mut app = app();
        for path in &paths {
            // In pieces, as Windows Terminal hands a paste over.
            let text = path.display().to_string();
            let (head, tail) = text.split_at(4);
            app.update(Msg::Term(Event::Paste(head.into())));
            app.update(Msg::Term(Event::Paste(tail.into())));
        }
        assert_eq!(app.editor.text(), "[Image #1] [Image #2] [Image #3] ");
        // Backspace: the space, then the whole third placeholder.
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "[Image #1] [Image #2] ");
        assert_eq!(
            app.editor.images(),
            [Image::Path(paths[0].clone()), Image::Path(paths[1].clone())]
        );
        // The first one goes: the second is #1 now, with its own image.
        press(&mut app, KeyCode::Home, KeyModifiers::NONE);
        press(&mut app, KeyCode::Delete, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), " [Image #1] ");
        assert_eq!(app.editor.images(), [Image::Path(paths[1].clone())]);
    }

    #[test]
    fn tab_takes_a_skill_and_its_mention_is_known() {
        let mut app = app();
        app.update(Msg::Reply(
            Call::Catalog(app.catalog_asked),
            Ok(
                json!({ "skills": [{ "name": "relire", "description": "Relit", "source": "user" }],
                       "agents": [{ "name": "codex-review", "description": "Revue",
                                    "engine": "codex", "access": "read" }] }),
            ),
        ));
        assert_eq!(app.mention_names().len(), 2);
        type_text(&mut app, "$");
        type_text(&mut app, "codex");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
        assert_eq!(app.editor.text(), "$codex-review ");
    }

    /// A first message whose turn runs; its task.
    fn running(app: &mut App) -> String {
        type_text(app, "premier");
        press(app, KeyCode::Enter, KeyModifiers::NONE);
        let task = app.task.clone().expect("a task");
        pushed(
            app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        task
    }

    fn idle(app: &mut App, task: &str) {
        pushed(
            app,
            json!({ "type": "status", "taskId": task, "state": "idle" }),
        );
    }

    fn users(app: &App) -> Vec<&str> {
        app.transcript
            .items
            .iter()
            .filter_map(|item| match item {
                Item::User(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn messages_typed_during_a_turn_wait_and_go_one_per_turn() {
        let mut app = app();
        let task = running(&mut app);
        type_text(&mut app, "deux");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        type_text(&mut app, "trois");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.busy && app.editor.is_empty());
        assert_eq!(app.queued, ["deux", "trois"]);
        assert_eq!(users(&app), ["premier"]);

        idle(&mut app, &task);
        assert!(app.busy);
        assert_eq!(users(&app), ["premier", "deux"]);
        assert_eq!(app.queued, ["trois"]);
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        idle(&mut app, &task);
        assert_eq!(users(&app), ["premier", "deux", "trois"]);
        assert!(app.queued.is_empty());
    }

    #[test]
    fn esc_puts_the_queued_messages_back_in_the_input() {
        let mut app = app();
        let task = running(&mut app);
        type_text(&mut app, "deux");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        type_text(&mut app, "trois");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        type_text(&mut app, "quatre");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.busy && app.queued.is_empty());
        assert_eq!(app.editor.text(), "deux\ntrois\nquatre");
        idle(&mut app, &task);
        assert_eq!(users(&app), ["premier"]);
    }

    /// A turn stopped with Esc, then `/new` before the harness says the old task is idle:
    /// the new session's message goes at once instead of waiting in line forever.
    #[test]
    #[cfg(unix)]
    fn external_notifications_and_hooks_receive_events_from_the_app() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = app();
        app.settings.user = Some(directory.path().to_owned());
        let command = |file: &str| {
            vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("cat > {file}.new && mv {file}.new {file}.json"),
            ]
        };
        app.settings.chrome.notify = Some(command("notify"));
        app.settings.chrome.hooks = Some(chrome::Hooks {
            session_start: Some(command("start")),
            turn_end: Some(command("end")),
        });
        app.task = Some("desk-test".to_owned());
        app.title = Some("Fixture title".to_owned());
        app.focus = Some(true);
        app.hook_session_start();
        app.close_turn(Outcome::Done);
        let read = |file: &str| {
            let path = directory.path().join(format!("{file}.json"));
            let cutoff = Instant::now() + Duration::from_secs(2);
            while Instant::now() < cutoff && !path.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
            serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap()
        };
        assert_eq!(read("start")["event"], "session_start");
        assert_eq!(read("end")["event"], "turn_end");
        let done = read("notify");
        assert_eq!(done["event"], "turn_finished");
        assert_eq!(done["session"], "desk-test");
        assert_eq!(done["title"], "Fixture title");
        assert!(app.alerts.is_empty());
        std::fs::remove_file(directory.path().join("notify.json")).unwrap();
        app.alert(Alert::Permission);
        assert_eq!(read("notify")["event"], "permission_waiting");
    }

    #[test]
    fn vim_normal_motions_and_edits_keep_the_draft_and_cursor_in_sync() {
        let mut app = app();
        assert_ne!(app.settings.chrome.vim, Some(true));
        type_text(&mut app, "/vim");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_command(&mut app, "vim");
        assert_eq!(app.settings.chrome.vim, Some(true));
        assert!(!app.vim_normal);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.vim_normal);
        let text = "one two\ncat";
        for (command, at, expected) in [
            ("h", 1, 0),
            ("l", 0, 1),
            ("j", 1, 9),
            ("k", 9, 1),
            ("w", 0, 4),
            ("b", 4, 0),
            ("e", 0, 2),
            ("0", 2, 0),
            ("$", 0, 6),
        ] {
            app.editor.set(text.to_owned());
            app.editor.place(at);
            type_text(&mut app, command);
            assert_eq!(app.editor.cursor(), expected, "{command}");
            assert_eq!(app.editor.text(), text, "{command}");
        }
        for (command, at, expected, cursor, normal) in [
            ("i", 2, text, 2, false),
            ("a", 2, text, 3, false),
            ("o", 4, "one two\n\ncat", 8, false),
            ("x", 4, "one wo\ncat", 4, true),
            ("dd", 4, "cat", 0, true),
            ("dw", 0, "two\ncat", 0, true),
            ("cw", 0, " two\ncat", 0, false),
            ("xu", 4, text, 4, true),
        ] {
            app.vim_normal = true;
            app.editor.set(text.to_owned());
            app.editor.place(at);
            type_text(&mut app, command);
            assert_eq!(app.editor.text(), expected, "{command}");
            assert_eq!(app.editor.cursor(), cursor, "{command}");
            assert_eq!(app.vim_normal, normal, "{command}");
        }
    }

    #[test]
    fn vim_escape_only_stops_a_turn_from_normal_mode() {
        let mut app = app();
        app.settings.chrome.vim = Some(true);
        let task = running(&mut app);
        type_text(&mut app, "été");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.busy && app.vim_normal);
        assert_eq!(app.editor.cursor(), "ét".len());
        assert!(calls_of(&app, "harness_stop").is_empty());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_stop"), [json!({"taskId": task})]);
    }

    #[test]
    fn side_question_during_a_turn_is_transient_and_ignores_a_stale_reply() {
        let mut app = app();
        let task = running(&mut app);
        let before = app.transcript.items.len();
        let support = "sideQuestionProtocol";
        app.editor.set("/btw Which file?".to_owned());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_side_question").is_empty());
        dismiss_notice(&mut app, "questions à part");

        app.status[support] = json!(1);
        type_text(&mut app, "/btw Which file?");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_side_question").is_empty());
        confirm_arguments(&mut app, "Which file?");
        assert_eq!(
            calls_of(&app, "harness_side_question"),
            [json!({"taskId": task, "question": "Which file?"})]
        );
        let first = app.status_reports;
        assert!(app.editor.text().is_empty());
        app.update(Msg::Reply(
            Call::SideQuestion(first, task.clone()),
            Ok(json!({"answer": "src/lib.rs"})),
        ));
        assert!(matches!(
            &app.dialog,
            Some(Dialog::Report(Report {
                side_question: Some(dialog::SideQuestion { answer: Some(Ok(answer)), .. }),
                ..
            })) if answer == "src/lib.rs"
        ));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.dialog.is_none() && app.busy);

        app.editor.set("/btw What changed?".to_owned());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_arguments(&mut app, "What changed?");
        let current = app.status_reports;
        app.update(Msg::Reply(
            Call::SideQuestion(first, task.clone()),
            Ok(json!({"answer": "stale"})),
        ));
        assert!(matches!(
            &app.dialog,
            Some(Dialog::Report(Report {
                side_question: Some(dialog::SideQuestion { answer: None, .. }),
                ..
            }))
        ));
        app.update(Msg::Reply(
            Call::SideQuestion(current, task),
            Err("the orcharness-kerneld daemon did not answer".to_owned()),
        ));
        assert!(matches!(&app.dialog, Some(Dialog::Report(Report {
            side_question: Some(dialog::SideQuestion { answer: Some(Err(message)), .. }), ..
        })) if message.contains("délai")));
        assert!(app.queued.is_empty() && calls_of(&app, "harness_steer").is_empty());
        assert_eq!(app.transcript.items.len(), before);
        assert!(app.busy);
    }

    #[test]
    fn goal_commands_use_the_harness_and_ignore_an_earlier_state() {
        let mut app = app();
        send_text(&mut app, "/goal");
        dismiss_notice(&mut app, "runtime.goal");
        assert!(calls_of(&app, "harness_start").is_empty());
        app.status = json!({ "goalProtocol": 1 });
        app.task = Some("desk-test".into());
        crate::i18n::with(Lang::En, || {
            send_text(&mut app, "/objectif compléter le test");
            confirm_arguments(&mut app, "compléter le test");
            assert_eq!(
                calls_of(&app, "harness_goal_set"),
                [json!({
                    "taskId": "desk-test", "objective": "compléter le test"
                })]
            );
            app.update(Msg::Reply(
                Call::Goal("desk-test".into(), app.goal_asked),
                Ok(json!({ "objective": "compléter le test", "status": "active" })),
            ));
            assert_eq!(app.goal_summary(), Some(("compléter le test", "active")));
        });
        for (command, action, state) in [
            ("pause", "pause", "paused"),
            ("reprendre", "resume", "active"),
            ("effacer", "clear", "cleared"),
        ] {
            let stale = app.goal_asked;
            send_text(&mut app, &format!("/objectif {command}"));
            confirm_arguments(&mut app, command);
            let calls = calls_of(&app, "harness_goal_control");
            assert_eq!(
                calls.last(),
                Some(&json!({ "taskId": "desk-test", "action": action }))
            );
            let active = app.goal_asked;
            app.update(Msg::Reply(
                Call::Goal("desk-test".into(), active),
                Ok(json!({ "objective": "compléter le test", "status": state })),
            ));
            app.update(Msg::Reply(
                Call::Goal("desk-test".into(), stale),
                Ok(json!({})),
            ));
            assert_eq!(app.goal["status"], state);
        }
        send_text(&mut app, "/objectif");
        confirm_arguments(&mut app, "");
        assert!(calls_of(&app, "harness_goal_get").len() >= 4);
        assert!(app.goal_summary().is_none());
    }

    #[test]
    fn a_new_session_after_a_stop_sends_at_once() {
        let mut app = app();
        let old = running(&mut app);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.halting);
        app.editor.set("/nouveau".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_command(&mut app, "new");
        type_text(&mut app, "bonjour");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            app.queued.is_empty() && app.busy,
            "the message waits in line"
        );
        assert_eq!(users(&app), ["bonjour"]);
        let new = app.task.clone();
        idle(&mut app, &old);
        assert_eq!(app.task, new);
        assert!(app.busy && !app.halting && app.queued.is_empty());
    }

    #[test]
    fn ctrl_enter_stops_the_turn_and_sends_its_message_first() {
        let mut app = app();
        let task = running(&mut app);
        type_text(&mut app, "plus tard");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        type_text(&mut app, "maintenant");
        press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
        // Stopped on screen at once; the message goes once the harness has stopped.
        assert!(!app.busy && app.halting);
        assert_eq!(app.queued, ["maintenant", "plus tard"]);
        idle(&mut app, &task);
        assert!(app.busy);
        assert_eq!(users(&app), ["premier", "maintenant"]);
        assert_eq!(app.queued, ["plus tard"]);

        // With nothing typed, the first in line goes.
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
        idle(&mut app, &task);
        assert_eq!(users(&app), ["premier", "maintenant", "plus tard"]);
        assert!(app.busy && app.queued.is_empty());
    }

    #[test]
    fn ctrl_enter_without_a_turn_sends_like_enter() {
        let mut app = app();
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
        assert!(app.busy && app.queued.is_empty());
        assert_eq!(users(&app), ["salut"]);
    }

    #[test]
    fn up_takes_the_last_queued_message_back() {
        let mut app = app();
        running(&mut app);
        type_text(&mut app, "deux");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        type_text(&mut app, "trois");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "trois");
        assert_eq!(app.queued, ["deux"]);
    }

    #[test]
    fn steering_uses_the_journal_turn_and_queues_only_known_refusals() {
        let mut app = app();
        app.settings.engine = Some("codex".into());
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({
                "steerProtocol": 1, "steeringEngines": ["codex"]
            })),
        ));
        send_text(&mut app, "premier");
        let task = app.task.clone().unwrap();
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        pushed(
            &mut app,
            json!({ "type": "entries", "taskId": task, "entries": [
            { "seq": 91, "role": "user", "turn": 42, "content": [{ "type": "text", "text": "premier" }] }
        ] }),
        );
        assert!(app.composer_steers());
        send_text(&mut app, "plus précis");
        assert_eq!(
            calls_of(&app, "harness_steer"),
            [json!({
                "taskId": task, "expectedTurn": 42, "text": "plus précis"
            })]
        );
        assert!(!app
            .transcript
            .items
            .contains(&Item::User("plus précis".into())));
        pushed(
            &mut app,
            json!({ "type": "entries", "taskId": task, "entries": [
            { "seq": 93, "role": "user", "turn": 42, "content": [{ "type": "text", "text": "texte projeté" }] }
        ] }),
        );
        app.update(Msg::Reply(
            Call::Steer(task.clone()),
            Ok(json!({ "status": "steered" })),
        ));
        assert!(app
            .transcript
            .items
            .contains(&Item::User("texte projeté".into())));
        assert_eq!(
            app.transcript
                .items
                .iter()
                .filter(|item| **item == Item::User("premier".into()))
                .count(),
            1
        );
        assert!(app.queued.is_empty());
        for status in [
            "busy",
            "unsupported",
            "unavailable",
            "rejected",
            "uncertain",
        ] {
            send_text(&mut app, status);
            app.update(Msg::Reply(
                Call::Steer(task.clone()),
                Ok(json!({ "status": status })),
            ));
            if status == "uncertain" {
                assert!(app.queued.is_empty());
                assert!(app.flash_text().unwrap().contains("Envoi incertain"));
            } else {
                assert_eq!(app.queued.pop_front().unwrap(), status);
                assert!(app.flash_text().unwrap().contains("Message mis en file"));
            }
        }
        app.settings.chrome.queue_during_turn = Some(true);
        assert!(!app.composer_steers());
        send_text(&mut app, "file");
        assert_eq!(app.queued.pop_front().unwrap(), "file");
        assert_eq!(calls_of(&app, "harness_steer").len(), 6);
    }

    #[test]
    fn a_refused_send_gives_the_queue_back() {
        let mut app = app();
        running(&mut app);
        type_text(&mut app, "deux");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.update(Msg::Reply(Call::Send, Err("refusé".into())));
        assert!(!app.busy && app.queued.is_empty());
        // The message in flight, which showed nothing yet, comes back before the queue.
        assert_eq!(app.editor.text(), "premier\ndeux");
    }

    /// Pasted through SSH, the path of a screenshot names a file of the other computer.
    #[test]
    fn a_literal_image_marker_cannot_attach_the_file_in_the_same_paste() {
        let directory = tempfile::tempdir().unwrap();
        let screenshot = directory.path().join("screenshot.png");
        std::fs::write(&screenshot, b"fixture").unwrap();
        let mut app = app();
        let pasted = format!("compare [Image #1] et {}", screenshot.display());
        app.update(Msg::Term(Event::Paste(pasted)));
        assert_eq!(app.editor.text(), "compare [Image #1] et [Image #1] ");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let starts = calls_of(&app, "harness_start");
        assert_eq!(starts.len(), 1);
        assert_eq!(
            starts[0]["images"],
            json!([{ "name": "image-1.png", "content": "data:image/png;base64,Zml4dHVyZQ==" }])
        );
    }

    #[test]
    fn a_pasted_image_path_absent_from_this_machine_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("ScreenClip").join("{72C9}.png");
        let mut app = app();
        app.update(Msg::Term(Event::Paste(absent.display().to_string())));
        assert!(app.editor.images().is_empty());
        assert_eq!(app.editor.text(), absent.display().to_string());
        assert!(app
            .flash_text()
            .unwrap()
            .starts_with("cette image n’est pas sur cette machine"));
        // A word that only ends like an image is not a path: nothing is said.
        let mut prose = self::app();
        prose.update(Msg::Term(Event::Paste("regarde shot.png".into())));
        assert_eq!(prose.flash_text(), None);
    }

    #[test]
    fn a_message_whose_image_the_harness_refuses_comes_back_with_its_image() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("shot.png");
        std::fs::write(&shot, b"png").unwrap();
        let mut app = app();
        app.update(Msg::Term(Event::Paste(shot.display().to_string())));
        type_text(&mut app, "regarde");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.editor.is_empty() && app.editor.images().is_empty() && app.busy);
        app.update(Msg::Reply(
            Call::Start,
            Err("images[0] refusée : 4000x10 px, au-delà de 3000 px".into()),
        ));
        assert_eq!(app.editor.text(), "[Image #1] regarde");
        assert_eq!(app.editor.images(), [Image::Path(shot.clone())]);
        // Sent again, it carries its image, not a bare marker.
        let message = app.message(&app.outgoing()).unwrap();
        assert!(message["images"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));

        // An engine that takes no image refuses it once the turn started: back as well.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let task = app.task.clone().unwrap();
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "idle",
                "error": "OpenCode ne prend pas d’image jointe à un message" }),
        );
        assert_eq!(app.editor.text(), "[Image #1] regarde");
        assert_eq!(app.editor.images(), [Image::Path(shot)]);
    }

    #[test]
    fn a_queued_message_keeps_its_own_image_when_the_one_before_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one.png"), dir.path().join("two.png"));
        std::fs::write(&one, b"one").unwrap();
        std::fs::write(&two, b"two").unwrap();
        let mut app = app();
        // A with the first image goes; B, with the second, waits in line.
        app.update(Msg::Term(Event::Paste(one.display().to_string())));
        type_text(&mut app, "a");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        app.update(Msg::Term(Event::Paste(two.display().to_string())));
        type_text(&mut app, "b");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.queued.len(), 1);
        assert_eq!(app.queued[0].images[0].image, Image::Path(two.clone()));
        // A is refused: both come back, each with its own image.
        app.update(Msg::Reply(Call::Start, Err("refusée".into())));
        assert!(app.queued.is_empty());
        assert_eq!(app.editor.text(), "[Image #1] a\n[Image #2] b");
        assert_eq!(
            app.editor.images(),
            [Image::Path(one.clone()), Image::Path(two.clone())]
        );
        // B alone, as the user keeps it: its image is the second, never A's.
        app.editor.select_between(0, "[Image #1] a\n".len());
        assert!(app.editor.delete_selection());
        app.editor.number_images();
        assert_eq!(app.editor.text(), "[Image #1] b");
        assert_eq!(app.editor.images(), [Image::Path(two.clone())]);
        let message = app.message(&app.outgoing()).unwrap();
        assert_eq!(
            message["images"],
            json!([{ "name": "image-1.png", "content": "data:image/png;base64,dHdv" }])
        );
    }

    #[test]
    fn a_turn_refused_after_its_text_was_journaled_gives_the_message_back() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("shot.png");
        std::fs::write(&shot, b"png").unwrap();
        let mut app = app();
        app.update(Msg::Term(Event::Paste(shot.display().to_string())));
        type_text(&mut app, "regarde");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let task = app.task.clone().unwrap();
        // A spent budget: the turn starts, journals the user's text, then is refused before
        // the model is asked.
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        pushed(
            &mut app,
            json!({ "type": "entries", "taskId": task, "entries": [
                { "role": "user", "content": [{ "type": "text", "text": "[Image #1] regarde" }] },
            ] }),
        );
        // The harness's notice of the failed turn (`turn.failed`): not the model's output.
        pushed(
            &mut app,
            json!({ "type": "entries", "taskId": task, "entries": [
                { "role": "system", "content": [{ "type": "text", "text": "budget de la tâche épuisé" }] },
            ] }),
        );
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "idle",
                "error": "budget de la tâche épuisé" }),
        );
        assert_eq!(app.editor.text(), "[Image #1] regarde");
        assert_eq!(app.editor.images(), [Image::Path(shot)]);
        // Once the model answered, an error later in the turn leaves the input alone.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        pushed(
            &mut app,
            json!({ "type": "delta", "taskId": task, "kind": "text", "text": "Je vois" }),
        );
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "idle", "error": "coupé" }),
        );
        assert!(app.editor.is_empty() && app.editor.images().is_empty());
    }

    #[test]
    fn a_typed_image_marker_remains_ordinary_text() {
        let mut app = app();
        type_text(&mut app, "voir [Image #1]");
        assert_eq!(app.editor.text(), "voir [Image #1]");
        assert_eq!(app.editor.image_ranges().count(), 0);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let starts = calls_of(&app, "harness_start");
        assert_eq!(starts[0]["consigne"], "voir [Image #1]");
        assert!(starts[0]["images"].is_null());
    }

    #[test]
    fn a_recalled_marker_queued_and_taken_back_never_takes_an_image_pasted_after() {
        let dir = tempfile::tempdir().unwrap();
        let (first, later) = (dir.path().join("first.png"), dir.path().join("later.png"));
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&later, b"later").unwrap();
        let mut app = app();
        // A message with an image goes: the turn runs, the history holds `[Image #1] voir`.
        app.update(Msg::Term(Event::Paste(first.display().to_string())));
        type_text(&mut app, "voir");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.busy);
        // Recalled from the history (without its image), queued, taken back with up.
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "[Image #1] voir");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.queued.len(), 1);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "[Image #1] voir");
        // A new paste is #1, alone with its image.
        app.editor.end();
        app.update(Msg::Term(Event::Paste(later.display().to_string())));
        assert_eq!(app.editor.text(), "[Image #1] voir[Image #1] ");
        assert_eq!(app.editor.images(), [Image::Path(later.clone())]);
        assert_eq!(
            app.message(&app.outgoing()).unwrap()["images"],
            json!([{ "name": "image-1.png", "content": "data:image/png;base64,bGF0ZXI=" }])
        );
    }

    #[test]
    fn esc_stops_at_once_drops_the_tail_and_sends_the_next_message_when_ready() {
        let mut app = app();
        type_text(&mut app, "long");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let task = app.task.clone().unwrap();
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        pushed(
            &mut app,
            json!({ "type": "delta", "taskId": task, "kind": "text", "text": "Je" }),
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.busy);
        // The turn's footer says it stopped.
        assert!(matches!(
            app.transcript.items.last(),
            Some(Item::Footer(footer)) if footer.outcome == Outcome::Stopped
        ));
        // What the harness still sends of that turn is left out.
        pushed(
            &mut app,
            json!({ "type": "delta", "taskId": task, "kind": "text", "text": " continue" }),
        );
        pushed(
            &mut app,
            json!({ "type": "entries", "taskId": task, "entries": [
            { "role": "system", "content": [{ "type": "notice", "text": "tour arrêté avant sa fin" }] }
        ] }),
        );
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running",
                                 "error": "tour arrêté avant sa fin : arrêté par l'utilisateur" }),
        );
        let errors = app
            .transcript
            .items
            .iter()
            .filter(|item| matches!(item, Item::Error(_) | Item::Notice(_)))
            .count();
        assert_eq!(errors, 0);
        // A message sent before the harness has stopped waits in line, and goes once it has.
        type_text(&mut app, "suite");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!app.busy && app.queued == ["suite"]);
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "idle" }),
        );
        assert!(!app.halting && app.queued.is_empty() && app.busy);
        // From then on, the task's events count again.
        pushed(
            &mut app,
            json!({ "type": "delta", "taskId": task, "kind": "text", "text": "Ok" }),
        );
        assert!(app
            .transcript
            .items
            .iter()
            .any(|item| matches!(item, Item::Assistant { .. })));
    }

    #[test]
    fn activity_comes_live_and_starts_at_zero() {
        let mut app = app();
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let task = app.task.clone().unwrap();
        pushed(
            &mut app,
            json!({ "type": "activity", "taskId": task, "seq": 4, "kind": "tool.requested",
                                 "payload": { "name": "run_code" } }),
        );
        pushed(
            &mut app,
            json!({ "type": "activity", "taskId": task, "seq": 4, "kind": "tool.requested",
                                 "payload": { "name": "run_code" } }),
        );
        pushed(
            &mut app,
            json!({ "type": "activity", "taskId": task, "seq": 6, "kind": "budget.usage",
                                 "payload": { "usd": 0.02, "tokens": 900, "added": { "tokens": 900 } } }),
        );
        pushed(
            &mut app,
            json!({ "type": "activity", "taskId": "desk-other", "seq": 7, "kind": "tool.requested",
                                 "payload": {} }),
        );
        assert_eq!(app.activity.tools, Some(1));
        assert_eq!(app.activity.usd, Some(0.02));
        assert_eq!(app.activity.tokens, Some(900));
    }

    #[test]
    fn the_arrows_bring_back_messages_of_earlier_sessions_and_the_draft() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut first = app();
        first.history = super::super::history::History::open(Some(path.clone()));
        for text in ["un", "deux"] {
            type_text(&mut first, text);
            press(&mut first, KeyCode::Enter, KeyModifiers::NONE);
            first.busy = false;
        }
        // Another session, later: the messages are there.
        let mut app = app();
        app.history = super::super::history::History::open(Some(path));
        app.editor.set("voir ".into());
        app.editor
            .insert_image(Image::Path(PathBuf::from("privee.png")));
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "deux");
        // The draft's image never goes with a recalled message.
        assert!(app.editor.images().is_empty());
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "un");
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "voir [Image #1]");
        assert_eq!(
            app.editor.images(),
            [Image::Path(PathBuf::from("privee.png"))]
        );
    }

    /// `@` at the start of a word lists the files and folders of the session's folder; the
    /// one chosen takes the place of the `@`. In the middle of a word (an email), it is text.
    #[test]
    fn at_names_a_file_or_a_folder_of_the_session() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/tui")).unwrap();
        std::fs::write(dir.path().join("src/tui/app.rs"), "").unwrap();
        std::fs::write(dir.path().join("README.md"), "").unwrap();
        let mut app = app();
        app.settings.folder = dir.path().to_path_buf();
        type_text(&mut app, "lis ");
        press(&mut app, KeyCode::Char('@'), KeyModifiers::NONE);
        let Some(Dialog::Picker(list)) = &app.dialog else {
            panic!("no list of files");
        };
        assert_eq!(list.kind, PickerKind::File);
        // It opens at once, then fills when the listing thread answers.
        assert!(list.choices.is_empty());
        let listed = files::paths(dir.path());
        app.update(Msg::Reply(
            Call::Files(dir.path().to_path_buf(), String::new()),
            Ok(json!(listed)),
        ));
        let Some(Dialog::Picker(list)) = &app.dialog else {
            panic!("no list of files");
        };
        assert_eq!(list.choices.len(), 4);
        type_text(&mut app, "tui/app");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
        assert_eq!(app.editor.text(), "lis @src/tui/app.rs ");
        // A folder too, named with its `/`.
        press(&mut app, KeyCode::Char('@'), KeyModifiers::NONE);
        app.update(Msg::Reply(
            Call::Files(dir.path().to_path_buf(), String::new()),
            Ok(json!(listed)),
        ));
        type_text(&mut app, "src/tui/");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "lis @src/tui/app.rs @src/tui/ ");
        // A listing of a folder left meanwhile fills nothing; the session's own is asked.
        app.editor.set(String::new());
        press(&mut app, KeyCode::Char('@'), KeyModifiers::NONE);
        app.settings.folder = PathBuf::from("/ailleurs");
        app.update(Msg::Reply(
            Call::Files(dir.path().to_path_buf(), String::new()),
            Ok(json!(listed)),
        ));
        let Some(Dialog::Picker(list)) = &app.dialog else {
            panic!("no list of files");
        };
        assert!(list.choices.is_empty());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.editor.set(String::new());
        press(&mut app, KeyCode::Char('@'), KeyModifiers::NONE);
        assert_eq!(
            app.files_listing,
            Some((PathBuf::from("/ailleurs"), String::new()))
        );
        app.dialog = None;
        // Inside a word, `@` is a character.
        app.editor.set("kev".into());
        press(&mut app, KeyCode::Char('@'), KeyModifiers::NONE);
        assert!(app.dialog.is_none());
        assert_eq!(app.editor.text(), "kev@");
    }

    #[test]
    fn tab_on_a_folder_filters_inside_it_until_a_file_is_taken() {
        let mut app = app();
        app.settings.folder = PathBuf::from("src");
        type_text(&mut app, "@");
        app.listed_files(
            app.settings.folder.clone(),
            String::new(),
            Ok(json!([
                "docs/",
                "docs/src/",
                "docs/src/app.rs",
                "docs/index.md",
                "other/",
                "other/app.rs"
            ])),
        );
        type_text(&mut app, "dcs");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "@docs/");
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("no file menu")
        };
        assert_eq!(
            picker
                .visible()
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            ["docs/src/", "docs/index.md"]
        );
        type_text(&mut app, "apr");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "@docs/src/app.rs ");
        assert!(app.dialog.is_none());
    }

    #[test]
    fn dismissed_mentions_reopen_with_the_current_word() {
        for (marker, kind, expected) in [
            ("@", PickerKind::File, "Files & folders"),
            ("$", PickerKind::Skill, "Skills & agents"),
        ] {
            i18n::with(Lang::En, || {
                let mut app = app();
                type_text(&mut app, marker);
                press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
                assert!(app.dialog.is_none());
                type_text(&mut app, "re");
                let picker = picker_of(&app);
                assert_eq!((picker.kind, picker.filter.as_str()), (kind, "re"));
                press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
                press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
                let picker = picker_of(&app);
                assert_eq!((picker.title, picker.filter.as_str()), (expected, "re"));
                app.dialog = None;
                app.editor.set("user@example.test".into());
                press(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
                assert!(app.dialog.is_none());
                assert_eq!(app.editor.text(), "user@example.test");
            });
        }
    }

    #[test]
    fn parent_mentions_browse_one_directory_and_send_only_the_selected_text() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("workspace/cli");
        let sibling = dir.path().join("harness");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let file = sibling.join("Cargo setup.toml");
        let content = "Text with @other.rs#42 and [Image #1] inside the attached file.";
        std::fs::write(&file, content).unwrap();
        std::fs::write(sibling.join("unselected.txt"), "not selected").unwrap();

        let mut app = app();
        let (tx, rx) = channel();
        app.tx = tx;
        app.settings.folder = folder.clone();
        let listed = |app: &mut App, expected: &str| loop {
            let reply = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let matches =
                matches!(&reply, Msg::Reply(Call::Files(_, prefix), _) if prefix == expected);
            app.update(reply);
            if matches {
                let Some(Dialog::Picker(picker)) = &app.dialog else {
                    panic!("no file menu");
                };
                break picker
                    .visible()
                    .iter()
                    .map(|choice| choice.id.clone())
                    .collect::<Vec<_>>();
            }
        };
        type_text(&mut app, "Read @../");
        assert_eq!(listed(&mut app, "../"), ["../cli/"]);
        app.listed_files(folder.clone(), String::new(), Ok(json!(["late.txt"])));
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("no file menu");
        };
        assert_eq!(picker.choices[0].id, "../cli/");
        type_text(&mut app, "../");
        assert_eq!(
            listed(&mut app, "../../"),
            ["../../harness/", "../../workspace/"]
        );
        type_text(&mut app, "harn");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "Read @../../harness/");
        assert_eq!(
            listed(&mut app, "../../harness/"),
            [
                "../../harness/Cargo setup.toml",
                "../../harness/unselected.txt"
            ]
        );
        type_text(&mut app, "Cargo");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            app.editor.text(),
            "Read @\"../../harness/Cargo setup.toml\" "
        );
        assert!(app.editor.has_files());
        std::fs::write(&file, "changed after selection").unwrap();

        app.busy = true;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.editor.is_empty());
        assert_eq!(app.queued.len(), 1);
        app.restore_queue();
        assert!(app.editor.has_files());
        app.busy = false;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);

        let sent = calls_of(&app, "harness_start");
        assert_eq!(sent.len(), 1);
        let prompt = sent[0]["consigne"].as_str().unwrap();
        assert!(prompt.contains(content), "{prompt}");
        assert!(!prompt.contains("changed after selection") && !prompt.contains("not selected"));
        assert!(calls_of(&app, "harness_read_file").is_empty());
        assert_eq!(sent[0]["attachments"], json!([]));
        assert_eq!(app.settings.folder, folder);
    }

    #[test]
    fn deleting_a_parent_file_reference_removes_its_context() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("cli");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(dir.path().join("note.txt"), "file contents").unwrap();
        let mut app = app();
        app.settings.folder = folder;
        type_text(&mut app, "Read @../note");
        app.listed_files(
            app.settings.folder.clone(),
            "../".into(),
            Ok(json!(["../note.txt"])),
        );
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(app.editor.has_files());
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "Read ");
        assert!(app.outgoing().files.is_empty());
    }

    #[test]
    fn a_parent_file_that_would_exceed_the_prompt_limit_stays_in_the_draft() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("cli");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(dir.path().join("note.txt"), "a".repeat(files::PROMPT_BYTES)).unwrap();
        let mut app = app();
        app.settings.folder = folder;
        type_text(&mut app, "Read @../note");
        app.listed_files(
            app.settings.folder.clone(),
            "../".into(),
            Ok(json!(["../note.txt"])),
        );
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_start").is_empty());
        assert_eq!(app.editor.text(), "Read @../note.txt ");
        assert!(app.editor.has_files());
        assert_eq!(
            app.flash.as_ref().map(|(text, _)| text.as_str()),
            Some("le message et ses fichiers joints dépassent 64 Kio")
        );
    }

    /// A card or a question already waiting when orcli subscribes (a second window,
    /// a reconnection) comes in the snapshot only: it was dropped, and expired unanswered.
    #[test]
    fn cards_and_questions_waiting_at_subscription_are_shown() {
        let mut app = app();
        app.task = Some("desk-a".into());
        app.update(Msg::Reply(
            Call::Subscribe,
            Ok(json!({
                "tasks": [{ "taskId": "desk-a", "state": "running" }],
                "cards": [{ "id": "c1", "name": "command.once" }],
                "questions": [{ "id": "q1", "taskId": "desk-a" }, { "id": "q2", "taskId": "desk-b" }],
            })),
        ));
        assert_eq!(app.cards.len(), 1);
        assert_eq!(app.questions.len(), 1);
        // The same card announced again later is not shown twice.
        pushed(&mut app, json!({ "type": "card", "card": { "id": "c1" } }));
        assert_eq!(app.cards.len(), 1);
    }

    #[test]
    fn a_card_is_answered_from_the_keyboard_and_closed_cards_go_away() {
        let mut app = app();
        pushed(
            &mut app,
            json!({ "type": "card", "card": { "id": "c1", "groupable": true } }),
        );
        pushed(
            &mut app,
            json!({ "type": "card", "card": { "id": "c1", "groupable": true } }),
        );
        pushed(&mut app, json!({ "type": "card", "card": { "id": "c2" } }));
        assert_eq!(app.cards.len(), 2);
        // Typing goes to the card, not to the message.
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(app.editor.is_empty() && app.cards.len() == 2);
        // A shortcut is no answer: Ctrl+O unfolds the steps, `o` being Allow in French.
        let expanded = app.expanded;
        press(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
        // Ctrl+Alt+O, which Windows also gives for AltGr, answers nothing either.
        press(
            &mut app,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        // Nor Enter with Ctrl or Alt held.
        press(&mut app, KeyCode::Enter, KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Enter, KeyModifiers::ALT);
        assert_eq!(app.cards.len(), 2);
        assert_ne!(app.expanded, expanded);
        press(&mut app, KeyCode::Char('T'), KeyModifiers::SHIFT);
        app.acknowledge_card();
        assert_eq!(app.cards.len(), 1);
        pushed(
            &mut app,
            json!({ "type": "cardClosed", "taskId": "t", "cardId": "c2" }),
        );
        assert!(app.cards.is_empty());
    }

    #[test]
    fn letters_typed_across_a_cards_arrival_never_answer_it() {
        let mut app = app();
        app.card_grace = Duration::from_millis(150);
        type_text(&mut app, "ok fais");
        pushed(
            &mut app,
            json!({ "type": "card", "card": { "id": "c1", "summary": "x" } }),
        );
        // The burst goes on over the card that just came: `o` (Allow) answers nothing.
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        std::thread::sleep(Duration::from_millis(200));
        // Still a burst: the key before was too close.
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_answer").is_empty());
        // After a pause, the same key answers at once.
        std::thread::sleep(Duration::from_millis(200));
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_answer")[0]["decision"], "allow");
    }

    #[test]
    fn a_card_whose_answer_failed_stays_answerable() {
        let mut app = app();
        pushed(
            &mut app,
            json!({ "type": "card", "card": { "id": "c1", "summary": "x" } }),
        );
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        assert_eq!(app.cards.len(), 1);
        app.update(Msg::Reply(
            Call::CardAnswer("c1".into()),
            Err("connexion perdue".into()),
        ));
        assert_eq!(app.cards.len(), 1);
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_answer").len(), 2);
        app.acknowledge_card();
        assert!(app.cards.is_empty());
    }

    /// A card takes the input's place and the menu drawn with it: the menu closes, the draft
    /// stays, and Enter answers the card instead of running the command selected unseen.
    #[test]
    fn a_card_closes_the_menu_of_the_message_and_keeps_its_draft() {
        let mut app = app();
        let card = |id: &str| json!({ "type": "card", "card": { "id": id, "summary": "x" } });
        let menu_open =
            |app: &App| matches!(&app.dialog, Some(Dialog::Picker(picker)) if picker.inline);
        // On the welcome screen, as the trust card of the preparation does, then in a session.
        for session in [false, true] {
            if session {
                send_text(&mut app, "bonjour");
            }
            type_text(&mut app, "/mo");
            assert!(menu_open(&app));
            pushed(&mut app, card(if session { "c2" } else { "c1" }));
            assert!(!menu_open(&app));
            assert_eq!(app.editor.text(), "/mo");
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            app.acknowledge_card();
            assert!(app.cards.is_empty() && app.dialog.is_none());
            assert_eq!(app.editor.take(), "/mo");
        }
    }

    #[test]
    fn a_slash_opens_a_menu_that_what_is_typed_in_the_input_filters() {
        let shown = |app: &App| -> Vec<String> {
            let Some(Dialog::Picker(picker)) = &app.dialog else {
                return Vec::new();
            };
            assert!(picker.inline);
            let labels = picker.visible().into_iter().map(|c| c.label.clone());
            labels.collect()
        };
        let mut app = app();
        // The slash and what follows stay in the input; a name typed whole comes first,
        // then the names that start so, then a word of a description.
        type_text(&mut app, "/mo");
        assert_eq!(app.editor.text(), "/mo");
        assert_eq!(shown(&app), ["/model", "/engine", "/connect", "/doctor"]);
        type_text(&mut app, "de");
        assert_eq!(shown(&app).first().map(String::as_str), Some("/model"));
        // Backspace narrows less, and over the slash closes the menu.
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!((app.editor.text(), shown(&app).len()), ("/mo", 4));
        // Tab completes the name selected, to be run by Enter.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert!(matches!(&app.dialog, Some(Dialog::Picker(picker)) if picker.inline));
        assert_eq!(app.editor.text(), "/model ");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(&app.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Model)
        );
        assert!(app.editor.is_empty());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // Esc keeps the text; erasing the slash closes the menu.
        type_text(&mut app, "/ai");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
        assert_eq!(app.editor.text(), "/ai");
        app.editor.take();
        type_text(&mut app, "/");
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        assert!(app.dialog.is_none() && app.editor.is_empty());
        // No command of that name: Enter sends the line as a message.
        type_text(&mut app, "/zzz");
        assert!(shown(&app).is_empty());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.busy);
        assert!(matches!(
            app.transcript.items.first(),
            Some(Item::User(text)) if text == "/zzz"
        ));
        // A name after `$` is filtered by what follows it in the input, and replaces it.
        let mut app = self::app();
        app.catalog = Catalog::Loaded(vec![
            catalog::Entry {
                kind: catalog::Kind::Skill,
                name: "pdf".into(),
                description: "Lire un PDF".into(),
            },
            catalog::Entry {
                kind: catalog::Kind::Skill,
                name: "docx".into(),
                description: "Lire un document".into(),
            },
        ]);
        type_text(&mut app, "lis $do");
        assert_eq!(app.editor.text(), "lis $do");
        assert_eq!(shown(&app), ["docx"]);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "lis $docx ");
    }

    #[test]
    fn the_palette_filters_commands_and_a_pick_changes_the_setting() {
        let mut app = app();
        with_models(&mut app);
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        type_text(&mut app, "changer de modèle");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(&app.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Model)
        );
        type_text(&mut app, "plain");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
        assert_eq!(app.settings.model.as_deref(), Some("plain"));
        assert!(app.editor.is_empty());
    }

    /// `/` opens the palette and what follows filters it: the slash names are found too.
    #[test]
    fn a_slash_name_typed_after_the_palette_opens_runs_its_command() {
        for (typed, opened) in [
            ("nouveau", None),
            ("reprendre", None),
            ("moteur", Some(PickerKind::Engine)),
        ] {
            let mut app = app();
            app.task = Some("desk-t".into());
            press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
            type_text(&mut app, typed);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            let kind = match &app.dialog {
                Some(Dialog::Picker(picker)) => Some(picker.kind),
                _ => None,
            };
            assert_eq!(kind, opened, "{typed}");
            if typed == "nouveau" {
                assert!(app.task.is_some());
                confirm_command(&mut app, "new");
                assert!(app.task.is_none(), "/nouveau closed nothing");
            }
        }
    }

    #[test]
    fn a_file_range_reads_the_prepared_task_before_sending_its_first_turn() {
        let mut app = app();
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "prepareProtocol": 1 })),
        ));
        let task = app.prepared.as_ref().unwrap().task.clone();
        type_text(&mut app, "Read @");
        app.update(Msg::Reply(
            Call::Files(app.settings.folder.clone(), String::new()),
            Ok(json!(["a b.rs"])),
        ));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        type_text(&mut app, "#2-3");
        assert_eq!(app.editor.text(), "Read @\"a b.rs\"#2-3");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!app.busy);
        assert_eq!(app.editor.text(), "Read @\"a b.rs\"#2-3");
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "idle" }),
        );
        {
            let calls = app.sent.borrow();
            let (method, read) = calls.last().unwrap();
            assert_eq!(*method, "harness_read_file");
            assert_eq!(read, &json!({ "taskId": task, "path": "a b.rs" }));
        }
        app.update(Msg::Reply(
            Call::ReadRange(app.range_reads),
            Ok(json!({ "path": "a b.rs", "content": "first\nsecond\nthird\nfourth\n", "binary": false, "truncated": false })),
        ));
        assert!(app.busy && app.editor.is_empty());
        let calls = app.sent.borrow();
        let (method, turn) = calls.last().unwrap();
        assert_eq!(*method, "harness_start");
        assert_eq!(turn["taskId"], task);
        assert_eq!(
            turn["consigne"],
            "Read @\"a b.rs\"#2-3\n\nFichier \"a b.rs\", lignes 2-3\n```\nsecond\nthird\n```"
        );
    }

    #[test]
    fn an_unavailable_file_range_never_sends_or_clears_the_draft() {
        let mut app = app();
        app.task = Some("desk-existing".into());
        for result in [
            Err("missing file".into()),
            Ok(json!({ "binary": true, "content": "" })),
            Ok(json!({ "binary": false, "content": "one\ntwo\n" })),
        ] {
            app.editor.set("Read @file#3".into());
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(app.sent.borrow().last().unwrap().0, "harness_read_file");
            app.update(Msg::Reply(Call::ReadRange(app.range_reads), result));
            assert_eq!(app.editor.text(), "Read @file#3");
            assert!(!app.busy && app.range_send.is_none());
            assert_eq!(app.sent.borrow().last().unwrap().0, "harness_read_file");
        }
    }

    #[test]
    fn review_uses_the_selected_scope_in_plan_mode_and_keeps_the_draft() {
        let mut app = app();
        app.settings.mode = "auto".into();
        app.command("review");
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let read = app.review_reads;
        app.update(Msg::Reply(
            Call::ReviewChoices(read, PickerKind::ReviewBase),
            Ok(json!("main\nrelease\n")),
        ));
        type_text(&mut app, "release");
        app.editor.set("unfinished draft".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let calls = app.sent.borrow();
        let (_, start) = calls
            .iter()
            .find(|(method, _)| *method == "harness_start")
            .unwrap();
        assert_eq!(start["permissionMode"], "plan");
        assert!(start["consigne"]
            .as_str()
            .unwrap()
            .ends_with("Git branch `release` to HEAD."));
        assert!(!app.plan_turn);
        assert_eq!(app.settings.mode, "auto");
        assert_eq!(app.editor.text(), "unfinished draft");
    }

    #[test]
    fn export_uses_the_daemon_transcript_and_requires_force_to_replace_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app();
        app.settings.folder = dir.path().to_owned();
        app.task = Some("desk-export".into());
        let entries = json!([
            { "role": "user", "content": [{ "type": "text", "text": "Question" }] },
            { "role": "assistant", "content": [
                { "type": "tool_use", "id": "step-1", "name": "read", "input": { "title": "Read notes" } },
                { "type": "plan", "text": "Plan text" },
                { "type": "text", "text": "Answer" }
            ] },
            { "role": "tool", "content": [{ "type": "tool_result", "toolUseId": "step-1", "status": "ok" }] }
        ]);
        let export = |app: &mut App, line: &str, args: &str| {
            app.editor.set(line.into());
            press(app, KeyCode::Enter, KeyModifiers::NONE);
            confirm_arguments(app, args);
            assert!(app.editor.is_empty());
            assert_eq!(app.sent.borrow().last().unwrap().0, "harness_transcript");
            let request =
                super::super::export::Export::parse(args, "desk-export", dir.path()).unwrap();
            app.update(Msg::Reply(
                Call::Export(app.exports, request),
                Ok(entries.clone()),
            ));
        };
        export(&mut app, "/exporter", "");
        let path = dir.path().join("desk-export.md");
        let markdown = std::fs::read_to_string(&path).unwrap();
        for text in ["Question", "Answer", "Plan text", "Read notes (terminé)"] {
            assert!(markdown.contains(text), "{text}");
        }
        export(&mut app, "/export", "");
        assert!(
            matches!(&app.dialog, Some(Dialog::Arguments(form)) if form.error.as_deref().is_some_and(|text| text.contains("--force")))
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), markdown);
        export(
            &mut app,
            "/export --json --force desk-export.md",
            "--json --force desk-export.md",
        );
        let exported: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(exported, entries);
    }

    #[test]
    fn init_sends_project_instructions_without_taking_a_palette_draft() {
        let mut app = app();
        app.editor.set("unfinished draft".into());
        app.command("init");
        assert_eq!(app.editor.text(), "unfinished draft");
        let calls = app.sent.borrow();
        let (_, start) = calls
            .iter()
            .find(|(method, _)| *method == "harness_start")
            .unwrap();
        assert_eq!(start["consigne"], INIT_PROMPT);
    }

    #[test]
    fn plugin_prompts_show_their_origin_and_only_selection_adds_skill_context() {
        let scratch = tempfile::tempdir().unwrap();
        let package = scratch.path().join("package");
        let user = scratch.path().join("user");
        std::fs::create_dir_all(package.join("commands")).unwrap();
        std::fs::create_dir_all(package.join("skills/review")).unwrap();
        std::fs::write(package.join("plugin.json"), r#"{"name":"team"}"#).unwrap();
        std::fs::write(package.join("commands/check.md"), "Check $1").unwrap();
        std::fs::write(
            package.join("skills/review/SKILL.md"),
            "Read the fixture tests.",
        )
        .unwrap();
        crate::plugin::add(&user, &package).unwrap();

        let mut app = app();
        app.plugins = crate::plugin::installed(&user).unwrap();
        app.status["sideQuestionProtocol"] = json!(1);
        app.status["goalProtocol"] = json!(1);
        app.open_commands(String::new());
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("missing command palette");
        };
        let row = |id| {
            picker
                .choices
                .iter()
                .position(|choice| choice.id == id)
                .unwrap()
        };
        assert!(row("goal") < row("btw") && row("btw") < row("delete"));
        assert!(row("theme") < row("vim") && row("vim") < row("density"));
        assert!(row("density") < row("custom:team:check"));
        assert!(picker.choices[row("custom:team:check")]
            .hint
            .contains("plugin team"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

        type_text(&mut app, "/team:check one");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_arguments(&mut app, "one");
        assert_eq!(app.editor.text(), "Check one");
        assert!(!app.busy);
        app.editor.take();

        type_text(&mut app, "$team:review");
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("missing skill menu");
        };
        assert_eq!(picker.chosen().unwrap().hint, "compétence · plugin team");
        assert!(app.outgoing().files.is_empty());
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "$team:review ");
        let outgoing = app.outgoing();
        assert_eq!(outgoing.files.len(), 1);
        assert!(outgoing.files[0].block.contains("Read the fixture tests."));
        assert!(!app.busy);
    }

    #[test]
    fn custom_commands_list_origins_and_expand_quoted_arguments_to_a_draft() {
        let user = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let local = user.path().join("commands");
        let shared = project.path().join(".orcli/commands");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(local.join("plan.md"), "Reserved").unwrap();
        std::fs::write(local.join("check.md"), "User copy").unwrap();
        std::fs::write(
            shared.join("check.md"),
            "---\ndescription: Check files\n---\nCheck $1 and $2 ($ARGUMENTS).",
        )
        .unwrap();
        let mut app = app();
        app.settings.user = Some(user.path().to_owned());
        app.settings.folder = project.path().to_owned();
        type_text(&mut app, "/");
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("missing slash menu");
        };
        let choices = &picker.choices;
        assert_eq!(choices[choices.len() - 2].hint, "Check files · projet");
        assert_eq!(
            choices.last().unwrap().hint,
            "Reserved · nom intégré réservé"
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.editor.set("/check \"two words\" src".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_arguments(&mut app, r#""two words" src"#);
        assert_eq!(
            app.editor.text(),
            "Check two words and src (\"two words\" src)."
        );
        assert!(!app.busy);
        assert!(app.run_custom("plan", ""));
        assert_eq!(app.flash_text(), Some("nom intégré réservé"));
        crate::i18n::with(crate::i18n::Lang::En, || {
            app.editor.set(String::new());
            type_text(&mut app, "/");
            let Some(Dialog::Picker(picker)) = &app.dialog else {
                panic!("missing slash menu");
            };
            let choices = &picker.choices;
            assert_eq!(choices[choices.len() - 2].hint, "Check files · project");
            assert_eq!(
                choices.last().unwrap().hint,
                "Reserved · built-in name reserved"
            );
        });
    }

    /// The answer to the latest listing of the prompts of `desk-t`.
    fn prompts_listed(app: &mut App, listed: Value) {
        let reply = Call::McpPrompts("desk-t".into(), app.prompts_asked);
        app.update(Msg::Reply(reply, Ok(listed)));
    }

    fn offered_prompts(app: &App) -> Vec<String> {
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("missing slash menu");
        };
        picker
            .choices
            .iter()
            .filter(|choice| choice.id.starts_with("mcp:"))
            .map(|choice| format!("{} | {}", choice.label, choice.hint))
            .collect()
    }

    /// The MCP panel's server rows as shown: `name | status · n tools · source`.
    fn mcp_rows(app: &mut App) -> Vec<String> {
        let servers = app.mcps.servers.clone().unwrap_or_default();
        let rows = app.mcps.rows(app.task.is_some(), 80);
        rows.iter()
            .filter_map(|row| match row {
                mcp_panel::Row::Server { at, status, .. } => {
                    Some(mcp_panel::row_text(&servers[*at], status))
                }
                _ => None,
            })
            .collect()
    }

    /// The selection on the server `name` of the panel's rows.
    fn select_mcp(app: &mut App, name: &str) {
        let servers = app.mcps.servers.iter().flatten();
        let key = servers
            .clone()
            .find(|server| server.name == name)
            .unwrap()
            .key();
        app.mcps.panel.selected = Some(mcp_panel::Sel::Server(key));
    }

    fn mcp_press(app: &mut App, key: char) {
        press(app, KeyCode::Char(key), KeyModifiers::NONE);
    }

    /// the MCP panel before the task lists what the session's engine would get: of a name both
    /// agents declare, only the engine's row, and never the other agent's; OpenCode's for
    /// every engine. Its sign-in sends the row's source; with a task, none is sent.
    #[test]
    fn mcps_lists_the_engine_rows_and_signs_in_with_their_source() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        let listing = json!({ "servers": [
            { "name": "both", "source": "codex", "status": { "status": "needs_auth" } },
            { "name": "both", "source": "claude", "status": { "status": "needs_auth" } },
            { "name": "only-codex", "source": "codex", "status": { "status": "pending" } },
            { "name": "shared", "source": "opencode", "status": { "status": "pending" } },
        ] });
        app.open_mcps();
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(json!({})),
        ));
        app.update(Msg::Reply(
            Call::McpStatuses(app.mcps.opening),
            Ok(listing.clone()),
        ));
        assert_eq!(
            mcp_rows(&mut app),
            [
                "both | connexion… · claude",
                "shared | connexion… · opencode"
            ]
        );
        assert_eq!(
            calls_of(&app, "harness_mcp_probe"),
            [
                json!({ "name": "both", "source": "claude" }),
                json!({ "name": "shared", "source": "opencode" })
            ]
        );
        let opening = app.mcps.opening;
        let probe = json!({ "name": "both", "source": "claude", "tools": [],
            "status": { "status": "needs_auth" }, "error": "401" });
        app.update(Msg::Reply(
            Call::McpProbe(opening, ("both".into(), Some("claude".into()))),
            Ok(probe),
        ));
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        mcp_press(&mut app, 'i');
        assert_eq!(
            calls_of(&app, "harness_mcp_login"),
            [json!({ "name": "both", "source": "claude" })]
        );
        app.settings.engine = Some("codex".into());
        app.open_mcps();
        app.update(Msg::Reply(Call::McpStatuses(app.mcps.opening), Ok(listing)));
        assert_eq!(
            mcp_rows(&mut app),
            [
                "both | connexion… · codex",
                "only-codex | connexion… · codex",
                "shared | connexion… · opencode"
            ]
        );
        app.task = Some("desk-t".into());
        app.open_mcps();
        let statuses = json!([{ "name": "both", "status": { "status": "needs_auth" } }]);
        app.update(Msg::Reply(
            Call::McpStatuses(app.mcps.opening),
            Ok(statuses),
        ));
        select_mcp(&mut app, "both");
        mcp_press(&mut app, 'i');
        assert_eq!(
            calls_of(&app, "harness_mcp_login")[1],
            json!({ "name": "both", "taskId": "desk-t" })
        );
    }

    /// the MCP panel before the task: a project's declaration shows its file as its source, is
    /// not probed (the harness probes the user's sources only), and its sign-in sends no
    /// `source`, which the harness would refuse.
    #[test]
    fn mcps_project_row_shows_its_source_and_signs_in_without_it() {
        let mut app = app();
        app.open_mcps();
        let trust = json!({ "project": "/projets/demo" });
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(trust),
        ));
        let listing = json!({ "servers": [], "projects": [{ "project": "/projets/demo",
            "servers": [{ "name": "docs", "source": ".mcp.json", "trusted": true,
                          "status": { "status": "needs_auth" } }] }] });
        app.update(Msg::Reply(Call::McpStatuses(app.mcps.opening), Ok(listing)));
        assert_eq!(mcp_rows(&mut app), ["docs | connexion requise · .mcp.json"]);
        assert!(calls_of(&app, "harness_mcp_probe").is_empty());
        select_mcp(&mut app, "docs");
        mcp_press(&mut app, 'i');
        assert_eq!(
            calls_of(&app, "harness_mcp_login"),
            [json!({ "name": "docs" })]
        );
    }

    /// the MCP panel before the task probes each server once per opening, three at a time, never
    /// one turned off; each answer gives its row a real state, kept when the listing is
    /// read again. An answer of an earlier opening is dropped. Unfolded, a failed row
    /// shows its error; `r` probes it again, and does nothing on a row being probed.
    #[test]
    fn mcps_probes_before_the_task_and_shows_what_they_found() {
        let mut app = app();
        let row = |name: &str, status: &str| json!({ "name": name, "source": "user", "status": { "status": status } });
        let listing = json!({ "servers": [row("a", "pending"), row("b", "pending"),
            row("c", "pending"), row("d", "pending"), row("off", "disabled")] });
        app.open_mcps();
        let stale = app.mcps.opening;
        app.open_mcps();
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(json!({})),
        ));
        app.update(Msg::Reply(
            Call::McpStatuses(app.mcps.opening),
            Ok(listing.clone()),
        ));
        let probed = |app: &App| -> Vec<String> {
            calls_of(app, "harness_mcp_probe")
                .iter()
                .map(|params| params["name"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(probed(&app), ["a", "b", "c"]);
        let opening = app.mcps.opening;
        let answer = |name: &str, status: Value, tools: usize, error: Option<&str>| {
            let tools: Vec<Value> = (0..tools)
                .map(|n| json!({ "name": format!("t{n}") }))
                .collect();
            let probe = json!({ "name": name, "source": "user", "tools": tools,
                "status": status, "error": error });
            Msg::Reply(
                Call::McpProbe(opening, (name.into(), Some("user".into()))),
                Ok(probe),
            )
        };
        let late = json!({ "name": "a", "status": { "status": "failed" }, "error": "late" });
        app.update(Msg::Reply(
            Call::McpProbe(stale, ("a".into(), Some("user".into()))),
            Ok(late),
        ));
        app.update(answer("a", json!({ "status": "connected" }), 2, None));
        assert_eq!(probed(&app), ["a", "b", "c", "d"]);
        let failed = json!({ "status": "failed", "error": "spawn npx ENOENT" });
        app.update(answer("b", failed, 0, Some("spawn npx ENOENT")));
        let auth = json!({ "status": "needs_auth", "error": "401" });
        app.update(answer("c", auth, 0, Some("401")));
        app.update(answer("d", json!({ "status": "connected" }), 1, None));
        // The listing read again each second keeps what the probes found.
        app.update(Msg::Reply(Call::McpStatuses(app.mcps.opening), Ok(listing)));
        let rows = [
            "a | prêt · 2 outils · utilisateur",
            "b | échec · utilisateur",
            "c | connexion requise · utilisateur",
            "d | prêt · 1 outil · utilisateur",
            "off | désactivé · utilisateur",
        ];
        assert_eq!(mcp_rows(&mut app), rows);
        assert_eq!(probed(&app).len(), 4);
        // Unfolded, a failed server shows its error; `r` probes it again, once.
        select_mcp(&mut app, "b");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let error = mcp_panel::Row::Note {
            of: 1,
            n: 0,
            text: "spawn npx ENOENT".into(),
            color: theme::RED,
        };
        assert!(app.mcps.rows(false, 80).contains(&error));
        mcp_press(&mut app, 'r');
        assert_eq!(
            calls_of(&app, "harness_mcp_probe")[4],
            json!({ "name": "b", "source": "user" })
        );
        assert_eq!(mcp_rows(&mut app)[1], "b | connexion… · utilisateur");
        mcp_press(&mut app, 'r');
        assert_eq!(probed(&app).len(), 5);
        let english = crate::i18n::with(crate::i18n::Lang::En, || mcp_rows(&mut app));
        assert_eq!(english[0], "a | ready · 2 tools · user");
    }

    /// Reopening the MCP panel for another engine shows none of the rows read for the former,
    /// and no key acts on them until the new listing answers.
    #[test]
    fn mcps_reopened_for_another_engine_drops_the_former_rows() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        app.open_mcps();
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(json!({})),
        ));
        let listing = json!({ "servers": [
            { "name": "both", "source": "claude", "status": { "status": "needs_auth" } },
            { "name": "both", "source": "codex", "status": { "status": "needs_auth" } },
        ] });
        app.update(Msg::Reply(
            Call::McpStatuses(app.mcps.opening),
            Ok(listing.clone()),
        ));
        assert_eq!(mcp_rows(&mut app), ["both | connexion… · claude"]);
        select_mcp(&mut app, "both");
        app.settings.engine = Some("codex".into());
        app.open_mcps();
        assert!(mcp_rows(&mut app).is_empty());
        // A row the former read left, were it still there, is not acted on.
        mcp_press(&mut app, 'i');
        assert!(calls_of(&app, "harness_mcp_login").is_empty());
        app.update(Msg::Reply(Call::McpStatuses(app.mcps.opening), Ok(listing)));
        assert_eq!(mcp_rows(&mut app), ["both | connexion… · codex"]);
        let opening = app.mcps.opening;
        let probe = json!({ "name": "both", "source": "codex", "tools": [],
            "status": { "status": "needs_auth" } });
        let key = ("both".to_owned(), Some("codex".to_owned()));
        app.update(Msg::Reply(Call::McpProbe(opening, key), Ok(probe)));
        select_mcp(&mut app, "both");
        mcp_press(&mut app, 'i');
        assert_eq!(
            calls_of(&app, "harness_mcp_login"),
            [json!({ "name": "both", "source": "codex" })]
        );
    }

    /// `r` on a server waiting for its probe moves it up the queue: the limit of three
    /// probes at once holds and it is probed once.
    #[test]
    fn mcps_enter_on_a_queued_server_keeps_the_limit_and_probes_it_once() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        let row = |name: &str| json!({ "name": name, "source": "user", "status": { "status": "pending" } });
        let listing = json!({ "servers": [row("a"), row("b"), row("c"), row("d"), row("e")] });
        app.open_mcps();
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(json!({})),
        ));
        app.update(Msg::Reply(Call::McpStatuses(app.mcps.opening), Ok(listing)));
        let probed = |app: &App| -> Vec<String> {
            calls_of(app, "harness_mcp_probe")
                .iter()
                .map(|params| params["name"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(probed(&app), ["a", "b", "c"]);
        select_mcp(&mut app, "e");
        mcp_press(&mut app, 'r');
        mcp_press(&mut app, 'r');
        assert_eq!(probed(&app), ["a", "b", "c"]);
        let opening = app.mcps.opening;
        let answer = |name: &str| {
            let probe = json!({ "name": name, "source": "user", "tools": [],
                "status": { "status": "connected" } });
            let key = (name.to_owned(), Some("user".to_owned()));
            Msg::Reply(Call::McpProbe(opening, key), Ok(probe))
        };
        app.update(answer("a"));
        assert_eq!(probed(&app), ["a", "b", "c", "e"]);
        for name in ["b", "c", "e"] {
            app.update(answer(name));
        }
        assert_eq!(probed(&app), ["a", "b", "c", "e", "d"]);
    }

    /// A listing asked before the task answers after it started: dropped, and no probe
    /// starts once a task exists.
    #[test]
    fn mcps_starts_no_probe_once_the_task_exists() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        app.open_mcps();
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(json!({})),
        ));
        let before = app.mcps.opening;
        app.dialog = None;
        app.task = Some("desk-t".into());
        app.open_mcps();
        let listing = json!({ "servers": [
            { "name": "docs", "source": "user", "status": { "status": "pending" } },
        ] });
        app.update(Msg::Reply(Call::McpStatuses(before), Ok(listing.clone())));
        assert!(mcp_rows(&mut app).is_empty());
        // Even a listing answer of this opening starts none with a task.
        app.update(Msg::Reply(Call::McpStatuses(app.mcps.opening), Ok(listing)));
        assert!(calls_of(&app, "harness_mcp_probe").is_empty());
    }

    /// While the engine is not resolved, the MCP panel waits for it rather than list every
    /// agent's servers; a probe's answer reaches the row of its own source only.
    #[test]
    fn mcps_waits_for_the_engine_and_keys_probes_by_source() {
        let mut app = app();
        app.settings.engine = None;
        app.open_mcps();
        assert!(calls_of(&app, "harness_project_trust").is_empty());
        app.settings.engine = Some("claude".into());
        app.read_mcps();
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(json!({})),
        ));
        let listing = json!({ "servers": [
            { "name": "both", "source": "claude", "status": { "status": "pending" } },
        ] });
        app.update(Msg::Reply(Call::McpStatuses(app.mcps.opening), Ok(listing)));
        let other = json!({ "name": "both", "source": "codex", "tools": [],
            "status": { "status": "failed" }, "error": "codex's" });
        let key = ("both".to_owned(), Some("codex".to_owned()));
        app.update(Msg::Reply(Call::McpProbe(app.mcps.opening, key), Ok(other)));
        assert_eq!(mcp_rows(&mut app), ["both | connexion… · claude"]);
    }

    /// `r` on a server of rows kept from the previous opening, before this opening's
    /// listing answers: that server goes first, and the listing still queues every other
    /// one, none twice.
    #[test]
    fn mcps_manual_probe_before_the_listing_leaves_the_others_queued() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        let row = |name: &str| json!({ "name": name, "source": "user", "status": { "status": "pending" } });
        let listing = json!({ "servers": [row("a"), row("b"), row("c"), row("d")] });
        app.open_mcps();
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(json!({})),
        ));
        app.update(Msg::Reply(
            Call::McpStatuses(app.mcps.opening),
            Ok(listing.clone()),
        ));
        let answer = |app: &App, name: &str| {
            let probe = json!({ "name": name, "source": "user", "tools": [],
                "status": { "status": "connected" } });
            let key = (name.to_owned(), Some("user".to_owned()));
            Msg::Reply(Call::McpProbe(app.mcps.opening, key), Ok(probe))
        };
        for name in ["a", "b", "c", "d"] {
            app.update(answer(&app, name));
        }
        app.sent.borrow_mut().clear();
        app.open_mcps();
        select_mcp(&mut app, "b");
        mcp_press(&mut app, 'r');
        app.update(Msg::Reply(Call::McpStatuses(app.mcps.opening), Ok(listing)));
        let probed: Vec<String> = calls_of(&app, "harness_mcp_probe")
            .iter()
            .map(|params| params["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(probed, ["b", "a", "c"]);
        app.update(answer(&app, "b"));
        let probed = calls_of(&app, "harness_mcp_probe");
        assert_eq!(probed.len(), 4);
        assert_eq!(probed[3]["name"], "d");
    }

    /// A listing asked before the task that answers once it started is not taken for the
    /// task's statuses: no row of it shows or takes a key, and the statuses are asked.
    #[test]
    fn mcps_drops_a_listing_asked_before_the_task() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        app.open_mcps();
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(json!({})),
        ));
        let asked = app.mcps.opening;
        app.dialog = None;
        app.task = Some("desk-t".into());
        let listing = json!({ "servers": [
            { "name": "docs", "source": "user", "status": { "status": "needs_auth" } },
        ] });
        app.update(Msg::Reply(Call::McpStatuses(asked), Ok(listing)));
        assert_eq!(app.mcps.servers, None);
        app.open_mcps();
        assert!(mcp_rows(&mut app).is_empty());
        let docs = ("docs".to_owned(), Some("user".to_owned()));
        app.mcps.panel.selected = Some(mcp_panel::Sel::Server(docs));
        mcp_press(&mut app, 'i');
        assert!(calls_of(&app, "harness_mcp_login").is_empty());
        assert_eq!(
            calls_of(&app, "harness_mcp_statuses"),
            [json!({ "taskId": "desk-t" })]
        );
    }

    /// The listing of `rows` answered to an opening of the panel before the task.
    fn mcp_listed(app: &mut App, rows: Value) {
        app.open_mcps();
        let opening = app.mcps.opening;
        app.update(Msg::Reply(
            Call::McpProject(opening, app.settings.folder.clone()),
            Ok(json!({})),
        ));
        let listing = json!({ "servers": rows });
        app.update(Msg::Reply(Call::McpStatuses(opening), Ok(listing)));
    }

    #[test]
    fn mcps_sends_the_id_for_a_masked_label_and_shows_probe_errors() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        let id = "mcp:0000000000000000000000000000000000000001";
        let label = "[secret expurgé]";
        mcp_listed(
            &mut app,
            json!([{
                "id": id, "name": label, "source": "user", "status": { "status": "pending" },
            }]),
        );
        assert_eq!(
            calls_of(&app, "harness_mcp_probe"),
            [json!({"name": id, "source": "user"})]
        );
        app.update(Msg::Reply(
            Call::McpProbe(app.mcps.opening, (id.into(), Some("user".into()))),
            Err("synthetic MCP probe failed".into()),
        ));
        assert_eq!(
            app.mcps.servers.as_ref().unwrap()[0].error.as_deref(),
            Some("synthetic MCP probe failed")
        );
        select_mcp(&mut app, label);
        mcp_press(&mut app, ' ');
        assert_eq!(
            calls_of(&app, "harness_mcp_enable"),
            [json!({"name": id, "enabled": false})]
        );
        app.update(Msg::Reply(
            Call::McpEnable {
                opening: app.mcps.opening,
                scope: app.mcp_scope(),
                name: id.into(),
                enabled: false,
            },
            Ok(Value::Null),
        ));
        mcp_press(&mut app, 'x');
        assert_eq!(app.mcps.panel.removing.as_ref().unwrap().1, label);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_mcp_remove"), [json!({"name": id})]);
    }

    /// Space before the session: a server of the harness's own file is switched in that
    /// file; another file's is turned off for this run, said on its row, and named in the
    /// task's start (`mcpDisabled`) for the harness to leave off. In the session Space
    /// connects it again.
    #[test]
    fn mcps_space_turns_a_server_off_now_or_for_the_session() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        mcp_listed(
            &mut app,
            json!([
                { "name": "notion", "source": "claude", "file": "/home/u/.claude.json",
                  "status": { "status": "pending" } },
                { "name": "own", "source": "user", "status": { "status": "pending" } },
            ]),
        );
        let opening = app.mcps.opening;
        for (name, source) in [("notion", "claude"), ("own", "user")] {
            let probe = json!({ "name": name, "source": source, "tools": [],
                "status": { "status": "connected" } });
            let key = (name.to_owned(), Some(source.to_owned()));
            app.update(Msg::Reply(Call::McpProbe(opening, key), Ok(probe)));
        }
        select_mcp(&mut app, "own");
        mcp_press(&mut app, ' ');
        assert_eq!(
            calls_of(&app, "harness_mcp_enable"),
            [json!({ "name": "own", "enabled": false })]
        );
        let switched = Call::McpEnable {
            opening: app.mcps.opening,
            scope: app.mcp_scope(),
            name: "own".into(),
            enabled: false,
        };
        app.update(Msg::Reply(switched, Ok(Value::Null)));
        select_mcp(&mut app, "notion");
        mcp_press(&mut app, ' ');
        assert_eq!(
            mcp_rows(&mut app),
            [
                "notion | désactivé pour cette session · claude",
                "own | désactivé · utilisateur"
            ]
        );
        assert!(calls_of(&app, "harness_mcp_disconnect").is_empty());
        // Space again on the harness's own server turns it on in its file and probes it.
        select_mcp(&mut app, "own");
        mcp_press(&mut app, ' ');
        let switched = Call::McpEnable {
            opening: app.mcps.opening,
            scope: app.mcp_scope(),
            name: "own".into(),
            enabled: true,
        };
        app.update(Msg::Reply(switched, Ok(Value::Null)));
        assert_eq!(calls_of(&app, "harness_mcp_enable")[1]["enabled"], true);
        assert_eq!(
            calls_of(&app, "harness_mcp_probe").last().unwrap(),
            &json!({ "name": "own", "source": "user" })
        );
        // The first message goes at once, its start naming the server to leave off.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        type_text(&mut app, "bonjour");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0]["mcpDisabled"], json!(["notion"]));
        let task = app.task.clone().unwrap();
        // The harness leaves it off: nothing more is sent at the start's answer.
        app.update(Msg::Reply(Call::Start, Ok(json!({}))));
        assert!(calls_of(&app, "harness_mcp_disconnect").is_empty());
        app.busy = false;
        app.open_mcps();
        let statuses = json!([{ "name": "notion", "status": { "status": "disabled" } }]);
        app.update(Msg::Reply(
            Call::McpStatuses(app.mcps.opening),
            Ok(statuses),
        ));
        assert_eq!(mcp_rows(&mut app), ["notion | désactivé · claude"]);
        select_mcp(&mut app, "notion");
        mcp_press(&mut app, ' ');
        assert_eq!(
            calls_of(&app, "harness_mcp_connect"),
            [json!({ "taskId": task, "name": "notion" })]
        );
        assert!(app.mcps.deferred.is_empty());
    }

    /// `x` removes a server of the harness's own file once confirmed, and names the file
    /// of any other; `i` refuses a local server; `a` takes `mcp add`'s arguments, its
    /// refusals said in its box.
    #[test]
    fn mcps_add_remove_and_refusals() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        mcp_listed(
            &mut app,
            json!([
                { "name": "notion", "source": "claude", "file": "/home/u/.claude.json",
                  "transport": "stdio", "status": { "status": "disabled" } },
                { "name": "own", "source": "user", "status": { "status": "disabled" } },
            ]),
        );
        select_mcp(&mut app, "notion");
        mcp_press(&mut app, 'x');
        assert_eq!(
            app.flash_text(),
            Some("notion est déclaré dans /home/u/.claude.json : retire-le là")
        );
        mcp_press(&mut app, 'i');
        assert_eq!(
            app.flash_text(),
            Some("notion est un serveur local : il n’a pas de connexion")
        );
        mcp_press(&mut app, ' ');
        assert!(app
            .flash_text()
            .unwrap()
            .contains("ne modifie pas ce fichier"));
        select_mcp(&mut app, "own");
        mcp_press(&mut app, 'x');
        assert_eq!(
            app.mcps
                .panel
                .removing
                .as_ref()
                .map(|(_, label)| label.as_str()),
            Some("own")
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_mcp_remove").is_empty());
        mcp_press(&mut app, 'x');
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_mcp_remove"),
            [json!({ "name": "own" })]
        );
        app.update(Msg::Reply(
            Call::McpRemove("own".into(), "own".into()),
            Ok(Value::Null),
        ));
        assert_eq!(mcp_rows(&mut app), ["notion | désactivé · claude"]);
        mcp_press(&mut app, 'a');
        type_text(&mut app, "web --url nowhere");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let Some((_, Some(error))) = &app.mcps.panel.adding else {
            panic!("no refusal");
        };
        assert_eq!(error, "URL invalide : nowhere");
        for _ in 0.."nowhere".len() {
            press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        }
        type_text(
            &mut app,
            "https://h/mcp --header \"Authorization=Bearer x\"",
        );
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.mcps.panel.adding.is_none());
        assert_eq!(
            calls_of(&app, "harness_mcp_add"),
            [
                json!({ "name": "web", "config": { "type": "remote", "url": "https://h/mcp",
                "headers": { "Authorization": "Bearer x" } } })
            ]
        );
        // The panel is still open; Esc closes it.
        assert!(app.mcp_open());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
    }

    /// The arrows and a click move the selection; `/` searches and Esc leaves the search
    /// line before closing; `f` cycles the filter.
    #[test]
    fn mcps_keys_move_search_and_filter() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        let row = |name: &str, status: &str| json!({ "name": name, "source": "user", "status": { "status": status } });
        mcp_listed(
            &mut app,
            json!([row("alpha", "disabled"), row("beta", "disabled")]),
        );
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.mcps.selected(false).unwrap().0.name, "beta");
        press(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(app.mcps.selected(false), None);
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert!(mcp_rows(&mut app).is_empty());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(mcp_rows(&mut app).len(), 2);
        mcp_press(&mut app, '/');
        type_text(&mut app, "et");
        assert_eq!(mcp_rows(&mut app), ["beta | désactivé · utilisateur"]);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.mcp_open());
        mcp_press(&mut app, 'f');
        assert_eq!(app.mcps.panel.filter, mcp_panel::Filter::Ready);
        assert!(mcp_rows(&mut app).is_empty());
        // Closed then opened again, the panel shows every server: no search, no filter.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
        app.command("mcps");
        assert_eq!(app.mcps.panel.search, "");
        assert_eq!(app.mcps.panel.filter, mcp_panel::Filter::All);
        assert_eq!(mcp_rows(&mut app).len(), 2);
        // A click selects the row drawn there.
        let beta = mcp_panel::Sel::Server(("beta".into(), Some("user".into())));
        let area = Area {
            x: 10,
            y: 7,
            width: 40,
            height: 1,
        };
        app.drawn.borrow_mut().mcp_rows = vec![(area, beta.clone())];
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 12,
            row: 7,
            modifiers: KeyModifiers::NONE,
        };
        app.update(Msg::Term(Event::Mouse(click)));
        assert_eq!(app.mcps.panel.selected, Some(beta));
    }

    /// Opened first in a session, the panel resolves the folder's project before the
    /// origins: a trusted `.mcp.json` server shows as the project's, not as the user's
    /// server of the same name, and `x` refuses it instead of removing that namesake.
    #[test]
    fn mcps_in_a_session_takes_the_project_precedence_for_origins() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        app.task = Some("desk-t".into());
        app.open_mcps();
        let opening = app.mcps.opening;
        assert_eq!(
            calls_of(&app, "harness_project_trust"),
            [json!({ "folder": "/projets/demo" })]
        );
        assert!(calls_of(&app, "harness_mcp_servers").is_empty());
        let statuses = json!([{ "name": "docs", "status": { "status": "connected" } }]);
        app.update(Msg::Reply(Call::McpStatuses(opening), Ok(statuses)));
        // The first statuses of the session start its opening: the next read asks again.
        app.read_mcps();
        let opening = app.mcps.opening;
        assert_eq!(calls_of(&app, "harness_project_trust").len(), 2);
        let trust = json!({ "project": "/projets/demo" });
        app.update(Msg::Reply(
            Call::McpProject(opening, app.settings.folder.clone()),
            Ok(trust),
        ));
        assert_eq!(calls_of(&app, "harness_mcp_statuses").len(), 2);
        let listing = json!({
            "servers": [{ "name": "docs", "source": "user", "status": { "status": "pending" } }],
            "projects": [
                { "project": "/projets/demo", "servers": [{ "name": "docs",
                  "source": ".mcp.json", "trusted": true, "status": { "status": "pending" } }] },
                { "project": "/projets/other", "servers": [{ "name": "docs",
                  "source": "other.json", "trusted": true, "status": { "status": "pending" } }] },
            ],
        });
        app.update(Msg::Reply(Call::McpOrigins(opening), Ok(listing)));
        assert_eq!(mcp_rows(&mut app), ["docs | prêt · .mcp.json"]);
        select_mcp(&mut app, "docs");
        mcp_press(&mut app, 'x');
        assert!(app.mcps.panel.removing.is_none());
        assert_eq!(
            app.flash_text(),
            Some("docs est déclaré dans .mcp.json : retire-le là")
        );
    }

    /// A declaration turned off for this run is that declaration only: Claude's `docs`
    /// turned off, then the engine switched to Codex before the first message, Codex's
    /// `docs` stays connected in the task.
    #[test]
    fn mcps_deferred_disable_hits_only_its_own_declaration() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        let rows = json!([
            { "name": "docs", "source": "claude", "status": { "status": "connected" } },
            { "name": "docs", "source": "codex", "status": { "status": "connected" } },
        ]);
        mcp_listed(&mut app, rows.clone());
        let claude = ("docs".to_owned(), Some("claude".to_owned()));
        let probe = json!({ "name": "docs", "source": "claude", "tools": [],
            "status": { "status": "connected" } });
        let answer = Call::McpProbe(app.mcps.opening, claude.clone());
        app.update(Msg::Reply(answer, Ok(probe)));
        select_mcp(&mut app, "docs");
        mcp_press(&mut app, ' ');
        let here = app.settings.folder.clone();
        assert!(app.mcps.deferred.contains(&(here, claude)));
        // Read for Claude, the rows name Claude's declaration for a Claude start only.
        let folder = app.settings.folder.clone();
        assert_eq!(app.mcps.disabled_names("claude", &folder), ["docs"]);
        assert!(app.mcps.disabled_names("codex", &folder).is_empty());
        // Without rows read for that engine, an agent's declaration goes to its own only.
        app.mcps.origins_for = None;
        assert_eq!(app.mcps.disabled_names("claude", &folder), ["docs"]);
        assert!(app.mcps.disabled_names("codex", &folder).is_empty());
        // The engine switched to Codex before the first message: its start leaves
        // nothing off, and its answer disconnects nothing.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.settings.engine = Some("codex".into());
        type_text(&mut app, "bonjour");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let started = calls_of(&app, "harness_start");
        assert_eq!(started.len(), 1);
        assert!(started[0].get("mcpDisabled").is_none(), "{}", started[0]);
        app.update(Msg::Reply(Call::Start, Ok(json!({}))));
        assert!(calls_of(&app, "harness_mcp_disconnect").is_empty());
    }

    /// The start refused in the launch folder goes again in a folder of its own: that
    /// start names the servers to leave off too; with nothing turned off, no start has
    /// the field.
    #[test]
    fn mcps_every_start_leaves_the_deferred_servers_off() {
        let mut app = app();
        let notion = ("notion".into(), Some("codex".into()));
        app.mcps
            .deferred
            .insert((app.settings.folder.clone(), notion));
        type_text(&mut app, "bonjour");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let first = calls_of(&app, "harness_start");
        assert_eq!(first[0]["engine"], "codex");
        assert_eq!(first[0]["mcpDisabled"], json!(["notion"]));
        let refused = app.task.clone().unwrap();
        let own = OwnFolder {
            task: "desk-own".into(),
            path: Some("/tmp/own".into()),
            reason: "pas de projet".into(),
            asked: true,
            used: false,
        };
        app.own_folder = Some(own);
        app.launch(first[0].clone());
        let own_start = calls_of(&app, "harness_start");
        assert_eq!(own_start.len(), 2);
        assert_eq!(own_start[1]["taskId"], "desk-own");
        assert_eq!(own_start[1]["mcpDisabled"], json!(["notion"]));
        assert_ne!(refused, "desk-own");
        // Nothing deferred: no field at all.
        let mut app = super::tests::app();
        type_text(&mut app, "bonjour");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_start")[0]
            .get("mcpDisabled")
            .is_none());
    }

    /// A declaration turned off in one folder belongs to it: in a session of another
    /// folder it is neither shown nor sent, even for a namesake of another source.
    #[test]
    fn mcps_deferred_choice_stays_in_its_folder() {
        let mut app = app();
        app.settings.engine = Some("codex".into());
        let docs = ("docs".to_owned(), Some(".mcp.json".to_owned()));
        app.mcps
            .deferred
            .insert((app.settings.folder.clone(), docs));
        app.settings.folder = PathBuf::from("/projets/b");
        mcp_listed(
            &mut app,
            json!([{ "name": "docs", "source": "opencode", "status": { "status": "pending" } }]),
        );
        let opencode = ("docs".to_owned(), Some("opencode".to_owned()));
        let probe = json!({ "name": "docs", "source": "opencode", "tools": [],
            "status": { "status": "connected" } });
        app.update(Msg::Reply(
            Call::McpProbe(app.mcps.opening, opencode),
            Ok(probe),
        ));
        assert_eq!(mcp_rows(&mut app), ["docs | prêt · 0 outils · opencode"]);
        // Even with no listing read for this folder (a session resumed, `/new`, a message
        // sent without the panel), the start names nothing.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.mcps.origins_for = None;
        type_text(&mut app, "bonjour");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let started = calls_of(&app, "harness_start");
        assert!(started[0].get("mcpDisabled").is_none(), "{}", started[0]);
        // Back in its folder, a start there names it.
        let names = app
            .mcps
            .disabled_names("codex", std::path::Path::new("/projets/demo"));
        assert_eq!(names, ["docs"]);
    }

    /// An answer of `harness_mcp_enable` that comes once a session was resumed meanwhile
    /// connects nothing in that session and changes no row of it.
    #[test]
    fn mcps_late_enable_answer_connects_nothing_in_a_resumed_session() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        mcp_listed(
            &mut app,
            json!([{ "name": "own", "source": "user", "status": { "status": "disabled" } }]),
        );
        select_mcp(&mut app, "own");
        mcp_press(&mut app, ' ');
        let asked = Call::McpEnable {
            opening: app.mcps.opening,
            scope: app.mcp_scope(),
            name: "own".into(),
            enabled: true,
        };
        assert_eq!(calls_of(&app, "harness_mcp_enable").len(), 1);
        app.dialog = None;
        app.task = Some("desk-resumed".into());
        app.update(Msg::Reply(asked, Ok(Value::Null)));
        assert!(calls_of(&app, "harness_mcp_connect").is_empty());
        assert!(calls_of(&app, "harness_mcp_probe").is_empty());
        assert!(app.mcps.busy.is_empty());
    }

    /// In a session opened without a panel before it, an unfolded connected server shows
    /// the tools its journal lists.
    #[test]
    fn mcps_in_a_session_shows_the_journaled_tools() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        app.task = Some("desk-t".into());
        app.mcps.project = Some(None);
        app.open_mcps();
        let statuses = json!([{ "name": "docs", "status": { "status": "connected" } }]);
        app.update(Msg::Reply(
            Call::McpStatuses(app.mcps.opening),
            Ok(statuses),
        ));
        app.read_mcps();
        assert_eq!(
            calls_of(&app, "harness_journal").last().unwrap(),
            &json!({ "taskId": "desk-t", "limit": 2000,
                "kinds": ["mcp.servers", "host.result"] })
        );
        let journal = json!([{ "kind": "host.result", "payload": { "method": "mcp.tools",
            "ok": true, "result": { "docs": [{ "name": "search" }, { "name": "read" }] } } }]);
        app.update(Msg::Reply(Call::McpJournal(app.mcps.opening), Ok(journal)));
        assert_eq!(mcp_rows(&mut app), ["docs | prêt · 2 outils"]);
        select_mcp(&mut app, "docs");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let tools: Vec<String> = app
            .mcps
            .rows(true, 80)
            .iter()
            .filter_map(|row| match row {
                mcp_panel::Row::Tool { tool, .. } => Some(tool.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(tools, ["search", "read"]);
        // A later read whose window no longer holds those events keeps the list.
        app.open_mcps();
        app.update(Msg::Reply(
            Call::McpJournal(app.mcps.opening),
            Ok(json!([])),
        ));
        assert_eq!(app.mcps.journaled["docs"].len(), 2);
    }

    /// A tiny screen keeps a row of the panel in view, its keys going first; one too
    /// small for any row takes no action on the selection it cannot show.
    #[test]
    fn mcps_on_a_tiny_screen_keeps_a_row_or_acts_on_none() {
        let draw = |app: &mut App, columns: u16, rows: u16| -> Vec<String> {
            let backend = ratatui::backend::TestBackend::new(columns, rows);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| super::super::view::draw(frame, app))
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..rows)
                .map(|y| (0..columns).map(|x| buffer[(x, y)].symbol()).collect())
                .collect()
        };
        let mut app = app();
        app.settings.engine = Some("claude".into());
        let row = json!({ "name": "own", "source": "user", "status": { "status": "disabled" } });
        mcp_listed(&mut app, json!([row]));
        let shown = draw(&mut app, 40, 10);
        assert!(
            shown.iter().any(|row| row.contains("v orcli")),
            "{shown:#?}"
        );
        select_mcp(&mut app, "own");
        let shown = draw(&mut app, 40, 10);
        assert!(shown.iter().any(|row| row.contains("› own")), "{shown:#?}");
        let shown = draw(&mut app, 40, 4);
        assert!(!shown.iter().any(|row| row.contains("own")), "{shown:#?}");
        mcp_press(&mut app, ' ');
        assert!(calls_of(&app, "harness_mcp_enable").is_empty());
        draw(&mut app, 40, 10);
        mcp_press(&mut app, ' ');
        assert_eq!(calls_of(&app, "harness_mcp_enable").len(), 1);
        let switched = Call::McpEnable {
            opening: app.mcps.opening,
            scope: app.mcp_scope(),
            name: "own".into(),
            enabled: true,
        };
        app.update(Msg::Reply(switched, Ok(Value::Null)));
        let probe = json!({ "name": "own", "source": "user", "tools": [],
            "status": { "status": "connected" } });
        let key = ("own".to_owned(), Some("user".to_owned()));
        app.update(Msg::Reply(Call::McpProbe(app.mcps.opening, key), Ok(probe)));
        // Nor its confirmation of `x`, nor its line of `a`, while no row shows.
        mcp_press(&mut app, 'x');
        assert_eq!(
            app.mcps
                .panel
                .removing
                .as_ref()
                .map(|(_, label)| label.as_str()),
            Some("own")
        );
        draw(&mut app, 40, 4);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_mcp_remove").is_empty());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.mcp_open());
        mcp_press(&mut app, 'a');
        type_text(&mut app, "cat -- /bin/cat");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_mcp_add").is_empty());
        draw(&mut app, 40, 10);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(calls_of(&app, "harness_mcp_add").len(), 1);
    }

    /// The project read for one folder is not taken for another: a session resumed in
    /// another folder reads its own before the origins of its servers.
    #[test]
    fn mcps_reads_the_project_again_for_another_folder() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        app.task = Some("desk-a".into());
        app.open_mcps();
        let trust = json!({ "project": "/projets/demo" });
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(trust),
        ));
        assert_eq!(calls_of(&app, "harness_mcp_servers").len(), 1);
        app.dialog = None;
        app.task = Some("desk-b".into());
        app.settings.folder = PathBuf::from("/projets/autre");
        app.open_mcps();
        assert_eq!(
            calls_of(&app, "harness_project_trust").last().unwrap(),
            &json!({ "folder": "/projets/autre" })
        );
        assert_eq!(app.mcps.project, None);
        // Read for this folder, it is kept for the next opening there.
        let trust = json!({ "project": "/projets/autre" });
        app.update(Msg::Reply(
            Call::McpProject(app.mcps.opening, app.settings.folder.clone()),
            Ok(trust),
        ));
        app.open_mcps();
        assert_eq!(calls_of(&app, "harness_project_trust").len(), 2);
    }

    /// The project asked for one folder answers once a session of another was resumed:
    /// it is not taken for that folder's, which is asked again.
    #[test]
    fn mcps_drops_a_project_answer_for_a_folder_left_meanwhile() {
        let mut app = app();
        app.settings.engine = Some("claude".into());
        app.open_mcps();
        let asked = Call::McpProject(app.mcps.opening, app.settings.folder.clone());
        app.dialog = None;
        app.task = Some("desk-b".into());
        app.settings.folder = PathBuf::from("/projets/b");
        let trust = json!({ "project": "/projets/demo" });
        app.update(Msg::Reply(asked, Ok(trust)));
        assert_eq!(app.mcps.project, None);
        assert_eq!(app.mcps.project_folder, None);
        app.open_mcps();
        assert_eq!(
            calls_of(&app, "harness_project_trust").last().unwrap(),
            &json!({ "folder": "/projets/b" })
        );
    }

    fn review_prompt() -> Value {
        json!({ "server": "docs", "name": "review code", "command": "docs:review_code",
                "description": "Relit", "arguments": [
                  { "name": "topic", "description": null, "required": true },
                  { "name": "style", "description": null, "required": false }] })
    }

    #[test]
    fn turn_edits_wait_for_slash_prompt_discovery() {
        for (command, method, redo, listed) in [
            ("/undo", "harness_undo_turn", false, Ok(json!([]))),
            (
                "/redo",
                "harness_redo_turn",
                true,
                Err("prompt listing failed".to_owned()),
            ),
        ] {
            let mut app = app();
            let task = "desk-t";
            let expected = [json!({ "taskId": task })];
            app.task = Some(task.into());
            app.update(Msg::Reply(
                Call::Status,
                Ok(json!({ "turnEditProtocol": 1 })),
            ));

            type_text(&mut app, command);
            assert_eq!(calls_of(&app, "harness_mcp_prompts"), expected);
            let listing = app.prompts_asked;
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            if !redo {
                assert!(matches!(app.dialog, Some(Dialog::ConfirmUndo)));
                press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            } else {
                confirm_command(&mut app, "redo");
            }
            assert!(
                calls_of(&app, method).is_empty(),
                "{method} was sent before the prompt listing replied"
            );
            app.update(Msg::Reply(
                Call::McpPrompts(task.into(), listing - 1),
                Ok(json!([])),
            ));
            assert!(calls_of(&app, method).is_empty());

            app.update(Msg::Reply(Call::McpPrompts(task.into(), listing), listed));
            assert_eq!(calls_of(&app, method), expected);
            // Opening the menu again cannot start another read during the edit, even
            // when the listing failed and would otherwise be retried.
            type_text(&mut app, "/");
            assert_eq!(calls_of(&app, "harness_mcp_prompts"), expected);
            let refusal = "turn edit refused by the harness";
            app.update(Msg::Reply(
                Call::TurnEdit(task.into(), redo),
                Err(refusal.into()),
            ));
            assert_eq!(app.flash_text(), Some(refusal));
            assert_eq!(calls_of(&app, method).len(), 1);
        }
    }

    #[test]
    fn leaving_the_session_discards_a_turn_edit_waiting_for_prompts() {
        let mut app = app();
        let old_task = "desk-t";
        app.task = Some(old_task.into());
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "turnEditProtocol": 1 })),
        ));
        type_text(&mut app, "/undo");
        let listing = app.prompts_asked;
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_undo_turn").is_empty());

        type_text(&mut app, "/new");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_command(&mut app, "new");
        assert_eq!(
            calls_of(&app, "harness_close"),
            [json!({ "taskId": old_task })]
        );
        app.task = Some("desk-next".into());
        type_text(&mut app, "/redo");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_command(&mut app, "redo");
        assert_eq!(
            calls_of(&app, "harness_redo_turn"),
            [json!({ "taskId": "desk-next" })]
        );

        app.update(Msg::Reply(
            Call::McpPrompts(old_task.into(), listing),
            Ok(json!([])),
        ));
        assert!(calls_of(&app, "harness_undo_turn").is_empty());
        assert_eq!(calls_of(&app, "harness_redo_turn").len(), 1);
    }

    #[test]
    fn mcp_prompts_are_slash_commands_whose_text_is_sent_as_typed() {
        let project = tempfile::tempdir().unwrap();
        let commands = project.path().join(".orcli/commands");
        std::fs::create_dir_all(&commands).unwrap();
        // Every prompt command holds a `:`, which a Windows file name cannot: a file
        // command takes a prompt's name on Linux and macOS only.
        if !cfg!(windows) {
            std::fs::write(commands.join("docs:mine.md"), "File command").unwrap();
        }
        let mut app = app();
        app.settings.folder = project.path().to_owned();
        // Without a task, the harness is not asked and no prompt is offered.
        type_text(&mut app, "/");
        assert!(calls_of(&app, "harness_mcp_prompts").is_empty());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.editor.take();
        app.task = Some("desk-t".into());
        type_text(&mut app, "/");
        assert_eq!(
            calls_of(&app, "harness_mcp_prompts"),
            [json!({ "taskId": "desk-t" })]
        );
        // A built-in command and a file command of these names win over the prompts.
        let help = json!({ "server": "x", "name": "help", "command": "help", "arguments": [] });
        let mine =
            json!({ "server": "docs", "name": "mine", "command": "docs:mine", "arguments": [] });
        prompts_listed(&mut app, json!([review_prompt(), help, mine]));
        let mut offered = vec!["/docs:review_code | docs · Relit".to_owned()];
        if cfg!(windows) {
            offered.push("/docs:mine | docs".into());
        }
        assert_eq!(offered_prompts(&app), offered);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.editor.set("/help".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.editor.text().is_empty());
        app.dialog = None;
        if !cfg!(windows) {
            app.editor.set("/docs:mine".into());
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            confirm_arguments(&mut app, "");
            assert_eq!(app.editor.text(), "File command");
            app.editor.take();
        }
        assert!(calls_of(&app, "harness_mcp_prompt").is_empty());

        // Positional words, quotes keeping a value together; the usage error is shown and
        // nothing is sent.
        let typed = "/docs:review_code \"error handling\"";
        app.editor.set(typed.into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_arguments(&mut app, r#""error handling""#);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE); // Still waiting, never send twice.
        assert_eq!(
            calls_of(&app, "harness_mcp_prompt"),
            [
                json!({ "taskId": "desk-t", "server": "docs", "name": "review code",
                     "arguments": { "topic": "error handling" } })
            ]
        );
        let call = Call::McpPrompt("desk-t".into(), app.prompts_run);
        let usage = "Usage : /docs:review_code <topic> [style]";
        app.update(Msg::Reply(call, Err(usage.into())));
        let Some(Dialog::Arguments(form)) = &app.dialog else {
            panic!("no prompt input")
        };
        assert_eq!(form.error.as_deref(), Some(usage));
        assert_eq!(form.input.text(), r#""error handling""#);
        assert!(form.waiting.is_none() && app.editor.is_empty());
        // Asked again: the text the harness gives is the message that goes, even a
        // command's name.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let call = Call::McpPrompt("desk-t".into(), app.prompts_run);
        let before = app.sent.borrow().len();
        app.update(Msg::Reply(call, Ok(json!({ "text": "/help" }))));
        let sent = app.sent.borrow()[before..].to_vec();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "harness_send");
        assert_eq!(sent[0].1["consigne"], "/help");
        assert!(app.editor.text().is_empty());
        assert!(app.dialog.is_none());
    }

    #[test]
    fn a_prompt_answers_only_the_draft_it_was_asked_for_with_its_pastes_whole() {
        let mut app = app();
        app.task = Some("desk-t".into());
        type_text(&mut app, "/");
        prompts_listed(&mut app, json!([review_prompt()]));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // A paste long enough to fold in the input goes whole as the argument.
        let pasted = "word ".repeat(300);
        app.editor.set("/docs:review_code \"".into());
        app.update(Msg::Term(Event::Paste(pasted.clone())));
        type_text(&mut app, "\"");
        assert_ne!(app.editor.text(), app.editor.expanded());
        let folded = app.editor.text().to_owned();
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_arguments(&mut app, &format!("\"{pasted}\""));
        let asked = calls_of(&app, "harness_mcp_prompt");
        assert_eq!(asked[0]["arguments"]["topic"], pasted);
        let call = Call::McpPrompt("desk-t".into(), app.prompts_run);
        // The draft cleared and typed again, the same text: the late answer is not for it.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.editor.take();
        app.editor.set(folded.clone());
        let before = app.sent.borrow().len();
        app.update(Msg::Reply(call, Ok(json!({ "text": "Review." }))));
        assert_eq!(app.sent.borrow().len(), before);
        assert_eq!(app.editor.text(), folded);
        assert_eq!(
            app.flash_text(),
            Some("la saisie a changé : le prompt n’est pas parti")
        );
    }

    #[test]
    fn an_edit_undone_before_the_answer_still_drops_the_prompt() {
        let mut app = app();
        app.task = Some("desk-t".into());
        type_text(&mut app, "/");
        prompts_listed(&mut app, json!([review_prompt()]));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.editor.set("/docs:review_code parser".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_arguments(&mut app, "parser");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.editor.set("/docs:review_code parser".into());
        let call = Call::McpPrompt("desk-t".into(), app.prompts_run);
        // The restored draft must still be safe from a late answer after undo.
        type_text(&mut app, "s");
        press(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(app.editor.text(), "/docs:review_code parser");
        let before = app.sent.borrow().len();
        app.update(Msg::Reply(call, Ok(json!({ "text": "Review." }))));
        assert_eq!(app.sent.borrow().len(), before);
        assert_eq!(app.editor.text(), "/docs:review_code parser");
    }

    #[test]
    fn a_turn_ending_with_no_slash_menu_open_asks_for_no_prompts() {
        let mut app = app();
        app.task = Some("desk-t".into());
        type_text(&mut app, "/");
        prompts_listed(&mut app, json!([review_prompt()]));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.editor.take();
        (app.busy, app.ran) = (true, true);
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": "desk-t", "state": "idle" }),
        );
        assert!(!app.busy);
        assert_eq!(calls_of(&app, "harness_mcp_prompts").len(), 1);
    }

    #[test]
    fn a_slash_menu_open_through_a_turn_gets_the_prompts_when_it_ends() {
        let mut app = app();
        app.task = Some("desk-t".into());
        type_text(&mut app, "/");
        let other = json!({ "server": "docs", "name": "a", "command": "docs:a", "arguments": [] });
        prompts_listed(&mut app, json!([other, review_prompt()]));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.editor.take();
        (app.busy, app.ran) = (true, true);
        type_text(&mut app, "/docs");
        assert!(offered_prompts(&app).is_empty());
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": "desk-t", "state": "idle" }),
        );
        assert!(!app.busy);
        assert_eq!(calls_of(&app, "harness_mcp_prompts").len(), 2);
        assert_eq!(offered_prompts(&app).len(), 2);
        let Some(Dialog::Picker(picker)) = &mut app.dialog else {
            panic!("missing slash menu");
        };
        let at = picker
            .visible()
            .iter()
            .position(|choice| choice.id == "mcp:docs:review_code")
            .unwrap();
        picker.selected = at;
        prompts_listed(&mut app, json!([review_prompt()]));
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("missing slash menu");
        };
        assert_eq!(picker.chosen().unwrap().id, "mcp:docs:review_code");
    }

    #[test]
    fn the_prompts_are_listed_once_between_turns_and_never_offered_during_one() {
        let mut app = app();
        app.task = Some("desk-t".into());
        let reopen = |app: &mut App| {
            press(app, KeyCode::Esc, KeyModifiers::NONE);
            app.editor.take();
            type_text(app, "/");
        };
        type_text(&mut app, "/");
        // An opening while the listing runs does not ask again.
        reopen(&mut app);
        assert_eq!(calls_of(&app, "harness_mcp_prompts").len(), 1);
        let older = app.prompts_asked;
        prompts_listed(&mut app, json!([review_prompt()]));
        reopen(&mut app);
        assert_eq!(calls_of(&app, "harness_mcp_prompts").len(), 1);
        assert_eq!(offered_prompts(&app).len(), 1);
        // A turn runs: none offered; once it ended, the next opening asks again.
        app.busy = true;
        reopen(&mut app);
        assert!(offered_prompts(&app).is_empty());
        app.busy = false;
        app.turns += 1;
        reopen(&mut app);
        type_text(&mut app, "docs");
        assert_eq!(calls_of(&app, "harness_mcp_prompts").len(), 2);
        let Some(Dialog::Picker(picker)) = &mut app.dialog else {
            panic!("missing slash menu");
        };
        let at = picker
            .visible()
            .iter()
            .position(|choice| choice.id == "mcp:docs:review_code")
            .unwrap();
        picker.selected = at;
        // An older listing answers last: it is dropped. The new one puts a prompt before
        // the highlighted one, which stays highlighted.
        let late = Call::McpPrompts("desk-t".into(), older);
        app.update(Msg::Reply(late, Ok(json!([]))));
        let before = json!({ "server": "docs", "name": "a", "command": "docs:a", "arguments": [] });
        prompts_listed(&mut app, json!([before, review_prompt()]));
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("missing slash menu");
        };
        assert_eq!(
            picker
                .choices
                .iter()
                .filter(|c| c.id.starts_with("mcp:"))
                .count(),
            2
        );
        assert_eq!(picker.chosen().unwrap().id, "mcp:docs:review_code");
        // A server connected from `/mcps`: its prompts are asked again.
        app.update(Msg::Reply(
            Call::McpSwitch("docs".into()),
            Ok(json!("connected")),
        ));
        reopen(&mut app);
        assert_eq!(calls_of(&app, "harness_mcp_prompts").len(), 3);
    }

    #[test]
    fn an_older_harness_without_prompts_leaves_the_menu_quiet() {
        let mut app = app();
        app.task = Some("desk-t".into());
        type_text(&mut app, "/");
        let refusal = "méthode inconnue : harness_mcp_prompts";
        let reply = Call::McpPrompts("desk-t".into(), app.prompts_asked);
        app.update(Msg::Reply(reply, Err(refusal.into())));
        assert_eq!(app.flash_text(), None);
        assert!(matches!(&app.dialog, Some(Dialog::Picker(_))));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.editor.take();
        app.turns += 1;
        type_text(&mut app, "/");
        assert_eq!(calls_of(&app, "harness_mcp_prompts").len(), 1);
    }

    #[test]
    fn merged_builtin_names_and_aliases_are_reserved_in_the_custom_menu() {
        let project = tempfile::tempdir().unwrap();
        let commands = project.path().join(".orcli/commands");
        std::fs::create_dir_all(&commands).unwrap();
        let reserved = [
            "agents",
            "diff",
            "fork",
            "bifurquer",
            "undo",
            "annuler",
            "redo",
            "retablir",
            "rétablir",
            "compact",
            "compacter",
            "clear",
            "exit",
            "models",
            "rename",
            "renommer",
            "resume",
            "reprendre",
            "sessions",
            "sidebar",
            "panneau",
            "config",
            "réglages",
            "theme",
            "thème",
        ];
        for name in reserved {
            std::fs::write(commands.join(format!("{name}.md")), "Custom prompt").unwrap();
        }
        let mut app = app();
        app.settings.folder = project.path().to_owned();
        type_text(&mut app, "/agents");
        let Some(Dialog::Picker(picker)) = &app.dialog else {
            panic!("missing slash menu");
        };
        assert_eq!(picker.chosen().unwrap().id, "agents");
        for name in reserved {
            let id = format!("custom:{name}");
            assert!(picker.choices.iter().any(|choice| {
                choice.id == id && choice.hint.contains("nom intégré réservé")
            }));
        }
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert!(matches!(&app.dialog, Some(Dialog::Picker(picker))
            if picker.chosen().is_some_and(|choice| choice.id == "custom:agents")));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        dismiss_notice(&mut app, "nom intégré réservé");
        assert!(app.editor.is_empty());

        type_text(&mut app, "/agents");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(&app.dialog, Some(Dialog::Picker(picker))
            if picker.kind == PickerKind::Agents));
    }

    #[test]
    fn turn_commands_keep_their_daemon_gate_even_with_a_matching_custom_file() {
        let project = tempfile::tempdir().unwrap();
        let commands = project.path().join(".orcli/commands");
        std::fs::create_dir_all(&commands).unwrap();
        let mut app = app();
        app.settings.folder = project.path().to_owned();
        app.task = Some("desk-turn".into());
        for (command, name, method) in [
            ("undo", "annuler", "harness_undo_turn"),
            ("redo", "retablir", "harness_redo_turn"),
            ("compact", "compacter", "harness_compact"),
        ] {
            std::fs::write(commands.join(format!("{name}.md")), "Custom prompt").unwrap();
            type_text(&mut app, &format!("/{name}"));
            assert!(matches!(&app.dialog, Some(Dialog::Picker(picker))
                if picker.chosen().is_some_and(|choice| choice.id == format!("custom:{name}"))
                    && picker.choices.iter().all(|choice| choice.id != command)));
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            dismiss_notice(&mut app, "harness est trop ancien");
            assert!(app.editor.is_empty());
            assert!(calls_of(&app, method).is_empty());
        }
        app.update(Msg::Reply(
            Call::McpPrompts("desk-turn".into(), app.prompts_asked),
            Ok(json!([])),
        ));
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "turnEditProtocol": 1, "compactionProtocol": 1 })),
        ));
        type_text(&mut app, "/annuler");
        assert!(matches!(&app.dialog, Some(Dialog::Picker(picker))
            if picker.chosen().is_some_and(|choice| choice.id == "undo")));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.dialog, Some(Dialog::ConfirmUndo)));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_undo_turn"),
            [json!({ "taskId": "desk-turn" })]
        );
    }

    #[test]
    fn slash_values_preselect_the_modal_choice_and_tab_completes_in_the_menu() {
        let mut app = app();
        with_models(&mut app);
        for line in ["/modele gpt-sol", "/effort high"] {
            app.editor.set(line.into());
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            let expected = line.split_once(' ').unwrap().1;
            assert_eq!(picker_of(&app).chosen().unwrap().id, expected);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert!(app.editor.is_empty() && app.dialog.is_none(), "{line}");
        }
        app.editor.set("/engine codex".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.dialog.is_none() && app.editor.is_empty());
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        // Switching engine recalls its settings, so choose the model and effort again.
        app.editor.set("/model GPT-Luna".into());
        with_models(&mut app);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(picker_of(&app).chosen().unwrap().id, "gpt-luna");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.settings.model.as_deref(), Some("gpt-luna"));
        app.editor.set("/effort medium".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(picker_of(&app).chosen().unwrap().id, "medium");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.settings.effort.as_deref(), Some("medium"));

        type_text(&mut app, "/model gpt-lu");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "/model gpt-luna");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(picker_of(&app).chosen().unwrap().id, "gpt-luna");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.settings.model.as_deref(), Some("gpt-luna"));

        type_text(&mut app, "/model missing");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(picker_of(&app).filter, "missing");
        assert!(picker_of(&app).chosen().is_none());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(picker_of(&app).filter, "missing");
        assert_eq!(app.settings.model.as_deref(), Some("gpt-luna"));
        for _ in 0..7 {
            press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        }
        assert!(picker_of(&app)
            .visible()
            .iter()
            .any(|choice| choice.id == "gpt-sol"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

        i18n::with(Lang::En, || {
            app.editor.set("/lang fr".into());
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(i18n::lang(), Lang::En);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(i18n::lang(), Lang::Fr);
        });
    }

    #[test]
    fn a_slash_command_typed_whole_runs_and_newlines_stay_in_the_message() {
        let mut app = app();
        app.editor.set("/quitter".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_command(&mut app, "quit");
        assert!(app.quit);

        let mut app = self::app();
        type_text(&mut app, "a");
        press(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
        type_text(&mut app, "b");
        assert_eq!(app.editor.text(), "a\nb");
        assert!(!app.busy);
    }

    #[test]
    fn ctrl_c_stops_the_turn_then_clears_then_quits() {
        let mut app = app();
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        // The turn stops on screen at once, whatever the harness takes to stop it.
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.busy && !app.quit);
        type_text(&mut app, "brouillon");
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.editor.is_empty() && !app.quit);
        // Quitting takes two in a row: the first says so, and any other key forgets it.
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.quit);
        assert_eq!(
            app.flash_text(),
            Some("ctrl+c encore une fois pour quitter")
        );
        type_text(&mut app, "x");
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.quit);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.quit);
    }

    #[test]
    fn a_list_opened_from_the_palette_goes_back_to_it() {
        let mut app = app();
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        type_text(&mut app, "moteur");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let kind = |app: &App| match &app.dialog {
            Some(Dialog::Picker(picker)) => Some(picker.kind),
            _ => None,
        };
        assert_eq!(kind(&app), Some(PickerKind::Engine));
        // `échap` there is the palette again, on the row left; `échap` again closes it.
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        let Some(Dialog::Picker(palette)) = &app.dialog else {
            panic!("the palette did not come back");
        };
        assert_eq!(palette.kind, PickerKind::Command);
        assert_eq!(
            palette.chosen().map(|choice| choice.id),
            Some("engine".into())
        );
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(kind(&app), Some(PickerKind::Command));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
        // Opened by its own command, a list just closes.
        app.editor.set("/engine".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(kind(&app), Some(PickerKind::Engine));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
    }

    #[test]
    fn leaving_workers_returns_to_its_palette_row() {
        crate::i18n::with(Lang::En, || {
            let mut app = app();
            app.status = json!({ "workersProtocol": 1 });
            let task = "desk-coordinator";
            app.task = Some(task.into());

            press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
            type_text(&mut app, "workers");
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert!(
                matches!(&app.dialog, Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Workers)
            );
            app.update(Msg::Reply(
                Call::Workers(task.into()),
                Ok(json!({ "enabled": true })),
            ));

            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            let Some(Dialog::Picker(palette)) = &app.dialog else {
                panic!("the palette did not come back");
            };
            assert_eq!(palette.kind, PickerKind::Command);
            assert_eq!(
                palette.chosen().map(|choice| choice.id),
                Some("workers".into())
            );
        });
    }

    #[test]
    fn a_sign_in_link_wrapped_as_a_terminal_link_is_read_once() {
        let mut app = app();
        app.dialog = Some(Dialog::SignIn(SignIn::new(
            "claude",
            "Claude Code",
            SignInKind::Browser {
                provider: "claude".into(),
            },
        )));
        let wrapped = "https://claude.ai/oauth?z=1\u{7}https://claude.ai/oauth?z=1\u{1b}]8;;\u{7}";
        app.update(Msg::Reply(Call::LoginUrl(0), Ok(json!(wrapped))));
        assert_eq!(
            sign_in(&app).url.as_deref(),
            Some("https://claude.ai/oauth?z=1")
        );
    }

    #[test]
    fn english_slash_names_run_their_command_and_french_ones_still_do() {
        crate::i18n::with(Lang::En, || {
            for line in ["/quit", "/quitter"] {
                let mut app = app();
                app.editor.set(line.into());
                press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
                assert!(!app.quit);
                confirm_command(&mut app, "quit");
                assert!(app.quit, "{line}");
            }
            // In the palette too: the English hint, and the French name typed after `/`.
            for typed in ["new", "nouveau"] {
                let mut app = app();
                app.task = Some("desk-t".into());
                press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
                let Some(Dialog::Picker(picker)) = &app.dialog else {
                    panic!("no palette");
                };
                assert_eq!(picker.title, "Commands");
                assert!(picker.choices.iter().any(|c| c.label == "/new"));
                type_text(&mut app, typed);
                press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
                assert!(app.task.is_some());
                confirm_command(&mut app, "new");
                assert!(app.task.is_none(), "/{typed} closed nothing");
            }
            let mut app = app();
            app.editor.set("/help".into());
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert!(matches!(app.dialog, Some(Dialog::Help(_))));
        });
    }

    #[test]
    fn the_language_is_a_choice_opened_on_the_current_one() {
        crate::i18n::with(Lang::Fr, || {
            let mut app = app();
            app.editor.set("/langue".into());
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            // Nothing changes before a choice.
            assert_eq!(i18n::lang(), Lang::Fr);
            let Some(Dialog::Picker(picker)) = &app.dialog else {
                panic!("no list of languages");
            };
            assert_eq!(picker.kind, PickerKind::Lang);
            let labels: Vec<&str> = picker.choices.iter().map(|c| c.label.as_str()).collect();
            assert_eq!(labels, ["English", "Français"]);
            assert_eq!(picker.chosen().map(|c| c.id), Some("fr".into()));
            press(&mut app, KeyCode::Up, KeyModifiers::NONE);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(i18n::lang(), Lang::En);
            assert_eq!(app.flash_text(), Some("Language: English"));
            // `/lang`, and the palette's entry, open it on English now; `échap` keeps it.
            app.editor.set("/lang".into());
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert!(matches!(&app.dialog, Some(Dialog::Picker(picker))
                if picker.chosen().map(|c| c.id) == Some("en".into())));
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            assert_eq!(i18n::lang(), Lang::En);
            press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
            type_text(&mut app, "langue");
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            type_text(&mut app, "fran");
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert_eq!(i18n::lang(), Lang::Fr);
            assert_eq!(app.flash_text(), Some("Langue : français"));
        });
    }

    #[test]
    fn legacy_title_file_corruption_is_reported_in_the_dialog_without_replacing_it() {
        for (language, message) in [
            (crate::i18n::Lang::En, "could not save the title"),
            (crate::i18n::Lang::Fr, "impossible d’enregistrer le titre"),
        ] {
            crate::i18n::with(language, || {
                let folder = tempfile::tempdir().unwrap();
                let path = folder.path().join("session-titles.json");
                let corrupt = b"{";
                std::fs::write(&path, corrupt).unwrap();
                let mut app = app();
                app.titles_path = Some(path.clone());
                app.task = Some("desk-test".to_owned());
                app.title = Some("Original title".to_owned());
                app.open_rename("desk-test".to_owned(), "New title".to_owned(), None);
                press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
                assert!(matches!(
                    app.dialog,
                    Some(Dialog::Rename { error: Some(error), saving: false, .. })
                        if error.contains(message)
                ));
                assert_eq!(app.title.as_deref(), Some("Original title"));
                assert_eq!(std::fs::read(path).unwrap(), corrupt);
            });
        }
    }

    #[test]
    fn simulated_plan_choices_only_send_an_explicit_build_decision() {
        use crate::i18n::{with, Lang};
        for (language, text) in [
            (Lang::En, "Carry out the plan."),
            (Lang::Fr, "Exécute le plan."),
        ] {
            with(language, || {
                for (choice, mode) in [(0, Some("auto")), (1, Some("full")), (2, None)] {
                    let mut app = app();
                    app.settings.mode = PLAN.to_owned();
                    let task = running(&mut app);
                    app.event(&json!({"type":"entries", "taskId":task, "entries":[{
                        "role":"assistant", "content":[{"type":"plan", "text":"1. Review changes"}]
                    }]}));
                    idle(&mut app, &task);
                    assert_eq!(app.plan_offer, Some(0));
                    press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
                    assert_eq!(app.plan_offer, Some(2));
                    assert_eq!(app.settings.mode, PLAN);
                    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
                    for _ in 0..choice {
                        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
                    }
                    assert!(calls_of(&app, "harness_send").is_empty());
                    assert_eq!(app.settings.mode, PLAN);
                    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
                    let sent = calls_of(&app, "harness_send");
                    if let Some(mode) = mode {
                        assert_eq!(sent.len(), 1);
                        assert_eq!(sent[0]["permissionMode"], mode);
                        assert_eq!(sent[0]["consigne"], text);
                        assert_eq!(sent[0]["taskId"], task);
                    } else {
                        assert!(sent.is_empty());
                        assert_eq!(app.settings.mode, PLAN);
                        assert!(app.plan_offer.is_none());
                    }
                }
            });
        }
    }

    #[test]
    fn an_identified_plan_approves_the_proposed_id_only_after_idle() {
        let mut app = app();
        app.status["planDecisionProtocol"] = json!(1);
        app.settings.mode = PLAN.to_owned();
        let task = running(&mut app);
        app.event(&json!({"type":"activity", "taskId":task, "seq":41,
            "kind":"plan.proposed", "payload":{
                "planId":"opaque.revision.1", "text":"1. Review changes",
                "engine":"claude", "revision":"checkpoint"
            }
        }));
        assert!(app.plan_offer.is_none());
        idle(&mut app, &task);
        assert_eq!(app.plan_offer, Some(0));
        assert!(app.transcript.items.iter().any(|item| matches!(item,
            Item::Plan(text) if text == "1. Review changes"
        )));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_plan_decide"),
            vec![json!({
                "taskId":task, "planId":"opaque.revision.1", "decision":"approve", "mode":"auto"
            })]
        );
        assert!(calls_of(&app, "harness_send").is_empty());
        assert_eq!(app.settings.mode, PLAN);
        app.update(Msg::Reply(
            Call::PlanDecision(task.clone(), "opaque.revision.1".into(), true),
            Ok(Value::Null),
        ));
        assert_eq!(app.settings.mode, "auto");
        pushed(
            &mut app,
            json!({"type":"status", "taskId":task, "state":"running"}),
        );
        assert!(app.busy);
        idle(&mut app, &task);
        assert!(!app.busy);
        assert!(app.plan_offer.is_none());
    }

    #[test]
    fn an_identified_plan_preserves_optional_feedback_after_a_refusal() {
        use crate::i18n::with;
        for (language, auto, keep) in [
            (Lang::En, "run the plan in auto mode", "keep planning"),
            (
                Lang::Fr,
                "exécuter le plan en mode auto",
                "continuer à planifier",
            ),
        ] {
            with(language, || {
                let mut app = app();
                app.status = json!({"planDecisionProtocol":1});
                app.settings.mode = PLAN.to_owned();
                let task = running(&mut app);
                app.event(&json!({"type":"activity", "taskId":task, "seq":42,
                    "kind":"plan.proposed", "payload":{"planId":"revision.2","text":"Plan"}
                }));
                idle(&mut app, &task);
                let labels = app
                    .plan_choices()
                    .iter()
                    .map(|&(_, label, _)| label)
                    .collect::<Vec<_>>();
                assert_eq!(labels, [auto, keep]);
                press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
                assert_eq!(app.plan_offer, Some(1));
                assert!(calls_of(&app, "harness_plan_decide").is_empty());
                press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
                assert!(matches!(app.dialog, Some(Dialog::PlanNote { .. })));
                press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
                assert_eq!(app.plan_offer, Some(1));
                assert!(calls_of(&app, "harness_plan_decide").is_empty());
                press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
                app.update(Msg::Term(Event::Paste("Ajouter une étape".into())));
                press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
                press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
                assert_eq!(
                    calls_of(&app, "harness_plan_decide"),
                    vec![json!({
                        "taskId":task, "planId":"revision.2", "decision":"keep_planning",
                        "note":"Ajouter une étape"
                    })]
                );
                app.update(Msg::Reply(
                    Call::PlanDecision(task.clone(), "revision.2".into(), false),
                    Err("expired proposal".into()),
                ));
                assert!(
                    matches!(&app.dialog, Some(Dialog::PlanNote { input, error: Some(error) })
                    if input.text() == "Ajouter une étape" && error == "expired proposal")
                );
                assert_eq!(app.settings.mode, PLAN);
                assert!(calls_of(&app, "harness_send").is_empty());
                press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
                press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
                assert!(app.plan_offer.is_none());
                assert_eq!(calls_of(&app, "harness_plan_decide").len(), 1);
            });
        }
    }

    #[test]
    fn a_stale_or_unsupported_identified_plan_cannot_start_a_build() {
        let mut app = app();
        app.settings.mode = PLAN.to_owned();
        let task = running(&mut app);
        let proposal = json!({"type":"activity", "taskId":task, "seq":31,
            "kind":"plan.proposed","payload":{"planId":"stale.proposal","text":"Plan"}
        });
        app.event(&proposal);
        idle(&mut app, &task);
        assert!(app.plan_offer.is_none());
        app.event(
            &json!({"type":"activity", "taskId":task, "seq":32, "kind":"checkpoint.restored"}),
        );
        app.status = json!({"planDecisionProtocol":1});
        app.event(&proposal);
        assert!(app.plan_offer.is_none());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(calls_of(&app, "harness_plan_decide").is_empty());
        assert!(calls_of(&app, "harness_send").is_empty());
    }

    #[test]
    fn a_plan_turn_ends_on_the_choice_to_build_it_or_keep_planning() {
        let idle = |app: &mut App| {
            let task = app.task.clone().unwrap();
            app.event(&json!({ "type": "status", "taskId": task, "state": "running" }));
            app.event(&json!({ "type": "status", "taskId": task, "state": "idle" }));
        };
        let mut app = app();
        let plan = |app: &mut App| {
            let task = app.task.clone().unwrap();
            app.event(&json!({ "type": "entries", "taskId": task, "entries": [
                { "role": "assistant", "content": [{ "type": "plan", "text": "1. Lire" }] }
            ] }));
        };
        // A build turn asks nothing.
        send_text(&mut app, "corrige");
        idle(&mut app);
        assert_eq!(app.plan_offer, None);
        // A plan turn does, the last build mode selected, and never as a dialog over the
        // plan; typing refines, in plan mode.
        app.command("plan");
        send_text(&mut app, "propose");
        plan(&mut app);
        idle(&mut app);
        assert_eq!(app.plan_offer, Some(0));
        assert!(app.dialog.is_none());
        type_text(&mut app, "plus court");
        assert_eq!(app.plan_offer, None);
        assert_eq!(app.editor.text(), "plus court");
        assert_eq!(app.settings.mode, PLAN);
        // The refined plan asks again; yolo builds it, with a message of its own.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        plan(&mut app);
        idle(&mut app);
        assert_eq!(app.plan_offer, Some(0));
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.settings.mode, BYPASS);
        assert!(app.busy && app.plan_offer.is_none());
        assert!(matches!(
            app.transcript.items.iter().rev().find(|item| matches!(item, Item::User(_))),
            Some(Item::User(text)) if text == "Exécute le plan."
        ));
        // The build turn that follows asks nothing; Esc stays in plan.
        idle(&mut app);
        assert_eq!(app.plan_offer, None);
        press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        send_text(&mut app, "encore");
        plan(&mut app);
        idle(&mut app);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.plan_offer.is_none() && !app.busy);
        assert_eq!(app.settings.mode, PLAN);
        // A failed turn returns to idle too, even if a plan arrived before the error.
        send_text(&mut app, "dernière proposition");
        plan(&mut app);
        let task = app.task.clone().unwrap();
        app.event(&json!({ "type": "status", "taskId": task, "state": "running" }));
        app.event(&json!({ "type": "status", "taskId": task, "state": "idle", "error": "failed after plan" }));
        assert!(app.plan_offer.is_none());
    }

    #[test]
    fn bash_sign_in_checks_the_selected_account_and_preserves_the_mode() {
        let mut app = claude_app();
        app.bash_harness = true;
        app.settings.mode = PLAN.to_owned();
        account(&mut app, 1, Ok(json!({"connected": false})));
        account(
            &mut app,
            2,
            Ok(json!({"connected": true, "borrowed": true})),
        );
        assert!(matches!(
            app.read_destination("codex"),
            Destination::Failed(_)
        ));

        type_text(&mut app, "/connect codex");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.dialog.is_none() && app.editor.is_empty());
        assert_eq!(app.external_login.take().as_deref(), Some("codex"));
        app.finished_external_login("codex", Ok(()));
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        assert_eq!(app.settings.mode, PLAN);
        account(
            &mut app,
            1,
            Ok(json!({"connected": true, "borrowed": true})),
        );

        app.pick(PickerKind::Engine, Choice::new("codex", "Codex", ""));
        assert_eq!(app.read_destination("codex"), Destination::Reading);
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        send_text(&mut app, "Keep this in the draft");
        account(&mut app, 1, Ok(json!({"connected": false})));
        assert_eq!(app.settings.engine.as_deref(), Some("claude"));
        assert!(calls_of(&app, "harness_start").is_empty());
        assert_eq!(app.editor.text(), "Keep this in the draft");

        app.pick(PickerKind::Engine, Choice::new("codex", "Codex", ""));
        account(
            &mut app,
            1,
            Ok(json!({"connected": true, "borrowed": true})),
        );
        assert_eq!(app.read_destination("codex"), Destination::Own);
        assert_eq!(app.settings.engine.as_deref(), Some("codex"));
        assert_eq!(app.settings.mode, PLAN);

        app.settings.model = Some("current-model".into());
        app.editor.take();
        type_text(&mut app, "/engine codex");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        account(&mut app, 1, Ok(json!({"connected":true})));
        assert_eq!(app.settings.model.as_deref(), Some("current-model"));
    }

    #[test]
    fn bash_keeps_the_three_mode_choices_and_routes_approval_to_its_task() {
        let mut app = app();
        app.bash_harness = true;
        app.settings.mode = "auto".into();
        let modes: Vec<_> = dialog::modes(app.bash_harness)
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        assert_eq!(modes, ["plan", "auto", "full"]);
        press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(app.settings.mode, BYPASS);
        press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(app.settings.mode, PLAN);
        press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(app.settings.mode, "auto");

        send_text(&mut app, "Connect to the public test host");
        let task = app.task.clone().unwrap();
        let approval = |task: &str| {
            json!({"type": "card", "card": {
                "id": "test-https", "taskId": task, "name": "bash.https", "groupable": false
            }})
        };
        app.event(&approval("another-task"));
        assert!(app.cards.is_empty());
        app.event(&approval(&task));
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        assert_eq!(
            calls_of(&app, "harness_answer"),
            [json!({
                "cardId": "test-https", "decision": "allow", "scope": "once"
            })]
        );
    }

    #[test]
    fn a_plain_reply_does_not_offer_to_build_an_earlier_plan() {
        for (engine, offer_without_plan) in [
            ("claude", false),
            ("codex", false),
            ("acp:opencode", true),
            ("openrouter", true),
        ] {
            let mut app = app();
            send_text(&mut app, "start");
            let task = app.task.clone().unwrap();
            app.settings.engine = Some(engine.into());
            app.settings.mode = PLAN.into();
            let finish = |app: &mut App, block: Value| {
                app.event(&json!({ "type": "status", "taskId": task, "state": "running" }));
                app.event(&json!({ "type": "entries", "taskId": task, "entries": [
                    { "role": "assistant", "content": [block] }
                ] }));
                app.event(&json!({ "type": "status", "taskId": task, "state": "idle" }));
            };
            finish(&mut app, json!({ "type": "plan", "text": "1. Lire" }));
            send_text(&mut app, "why?");
            finish(&mut app, json!({ "type": "text", "text": "To compare." }));
            assert_eq!(app.plan_offer.is_some(), offer_without_plan, "{engine}");
        }
    }

    #[test]
    fn a_question_of_the_model_is_answered_by_an_option_or_by_text() {
        let mut app = app();
        send_text(&mut app, "propose");
        let task = app.task.clone().unwrap();
        let ask = |app: &mut App, id: &str, task: &str| {
            app.event(&json!({ "type": "question", "question": {
                "id": id, "taskId": task, "turn": 1,
                "questions": [
                    { "id": "db", "header": "Base", "question": "Quelle base ?", "multiSelect": false,
                      "options": [{ "label": "PostgreSQL", "description": "recommandé" },
                                  { "label": "SQLite", "description": "plus simple" }] },
                    { "id": "extras", "header": "Options", "question": "Quoi d’autre ?", "multiSelect": true,
                      "options": [{ "label": "Cache", "description": "" },
                                  { "label": "File", "description": "" }] },
                ] } }));
        };
        // Another task's question is not this session's.
        ask(&mut app, "q-0", "desk-autre");
        assert!(app.questions.is_empty());
        ask(&mut app, "q-1", &task);
        ask(&mut app, "q-1", &task);
        assert_eq!(app.questions.len(), 1);
        // The second option, then both boxes of the next question and a free answer.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.asking.at, 1);
        press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        type_text(&mut app, "un CDN");
        assert!(app.editor.is_empty());
        press(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(app.asking.at, 0);
        assert_eq!(app.asking.draft(0).unwrap().selected, Some(1));
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.asking.draft(1).unwrap().other, "un CDN");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.asking.at, 2);
        assert_eq!(app.questions.len(), 1);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.questions.is_empty());
        assert_eq!(app.asking.at, 0);
        assert!(app.asking.draft(0).is_none());
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_answer_question",
                json!({ "questionId": "q-1", "answers": {
                    "db": ["SQLite"], "extras": ["Cache", "File", "un CDN"] } })
            )
        );
        // Typed straight away, the text is the answer; Esc skips; a closed one goes away.
        ask(&mut app, "q-2", &task);
        type_text(&mut app, "MySQL");
        assert_eq!(app.asking.draft(0).unwrap().other, "MySQL");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.questions.is_empty());
        assert_eq!(
            app.sent.borrow().last().unwrap().1,
            json!({ "questionId": "q-2", "answers": {} })
        );
        // The conversation keeps each question with its answer.
        let kept: Vec<&str> = app
            .transcript
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Info(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            kept,
            [
                "Quelle base ? → SQLite",
                "Quoi d’autre ? → Cache, File, un CDN",
                "Quelle base ? → passée",
                "Quoi d’autre ? → passée",
            ]
        );
        ask(&mut app, "q-3", &task);
        app.event(&json!({ "type": "questionClosed", "taskId": task, "questionId": "q-3" }));
        assert!(app.questions.is_empty());
    }

    #[test]
    fn shift_tab_cycles_modes_without_editing_or_sending_the_draft() {
        let back_tab = |app: &mut App| press(app, KeyCode::BackTab, KeyModifiers::SHIFT);
        let mut app = app();
        assert_eq!(app.settings.mode, "auto");
        type_text(&mut app, "regarde");
        back_tab(&mut app);
        assert_eq!(app.settings.mode, BYPASS);
        assert!(app
            .flash_text()
            .unwrap()
            .starts_with("mode construction (yolo)"));
        back_tab(&mut app);
        assert_eq!(app.settings.mode, PLAN);
        assert!(app.flash_text().unwrap().starts_with("mode plan"));
        back_tab(&mut app);
        assert_eq!(app.settings.mode, "auto");
        assert!(app
            .flash_text()
            .unwrap()
            .starts_with("mode construction (auto)"));
        assert_eq!(app.editor.text(), "regarde");
        assert!(!app.busy);
        back_tab(&mut app);
        // /plan can still return directly to the last build mode.
        app.editor.set("/plan".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_command(&mut app, "plan");
        assert_eq!(app.settings.mode, PLAN);
        app.editor.set("/plan".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_command(&mut app, "plan");
        assert_eq!(app.settings.mode, BYPASS);
        let (tx, _) = channel();
        let mut planned = App::new(
            None,
            tx,
            Settings {
                folder: PathBuf::from("/projets/demo"),
                engine: None,
                model: None,
                mode: PLAN.into(),
                placement: None,
                workers: false,
                resume: None,
                effort: None,
                history: None,
                last: None,
                user: None,
                chrome: Default::default(),
            },
        );
        back_tab(&mut planned);
        assert_eq!(planned.settings.mode, "auto");
    }

    fn with_catalog(app: &mut App) {
        app.update(Msg::Reply(
            Call::Catalog(app.catalog_asked),
            Ok(json!({
                "skills": [{ "name": "pdf", "description": "Lire un PDF", "source": "user" }],
                "agents": [{ "name": "codex-review", "description": "Relit les changements",
                             "engine": "codex", "access": "read" }],
            })),
        ));
    }

    fn picker_of(app: &App) -> &Picker {
        match &app.dialog {
            Some(Dialog::Picker(picker)) => picker,
            _ => panic!("no list"),
        }
    }

    #[test]
    fn a_dollar_names_a_skill_or_an_agent() {
        let mut app = app();
        with_catalog(&mut app);
        type_text(&mut app, "lis ");
        press(&mut app, KeyCode::Char('$'), KeyModifiers::NONE);
        let picker = picker_of(&app);
        assert_eq!(
            (picker.kind, picker.title),
            (PickerKind::Skill, "Compétences et agents")
        );
        let shown: Vec<(&str, &str)> = picker
            .choices
            .iter()
            .map(|c| (c.label.as_str(), c.hint.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("pdf", "compétence · Lire un PDF"),
                ("codex-review", "agent · Relit les changements")
            ]
        );
        // Filtered by what is typed; the `$` typed is replaced by the name.
        type_text(&mut app, "review");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "lis $codex-review ");
        // `échap` leaves the `$` as text.
        press(&mut app, KeyCode::Char('$'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.dialog.is_none());
        assert_eq!(app.editor.text(), "lis $codex-review $");
        // Inside a word, a `$` is only a `$`.
        type_text(&mut app, " x$");
        assert!(app.dialog.is_none());
        assert_eq!(app.editor.text(), "lis $codex-review $ x$");
        // From the palette, the name goes at the cursor.
        app.editor.set("/skills".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "$pdf ");
    }

    /// Each catalog call answers on its own thread: the answer to an older request (the
    /// engine left since) may come last, and must not replace the list of the current one.
    #[test]
    fn a_late_catalog_of_an_older_request_is_dropped() {
        let mut app = app();
        let skills = |name: &str| json!({ "skills": [{ "name": name, "description": "", "source": "user" }], "agents": [] });
        app.load_catalog();
        let older = app.catalog_asked;
        app.load_catalog();
        let latest = app.catalog_asked;
        app.update(Msg::Reply(Call::Catalog(latest), Ok(skills("current"))));
        app.update(Msg::Reply(Call::Catalog(older), Ok(skills("left"))));
        let names = |app: &App| match &app.catalog {
            Catalog::Loaded(entries) => entries.iter().map(|entry| entry.name.clone()).collect(),
            _ => Vec::new(),
        };
        assert_eq!(names(&app), ["current"]);
        // Nor does its failure empty the list, or the journal's answer of an older request.
        app.update(Msg::Reply(Call::Catalog(older), Err("refusé".into())));
        app.update(Msg::Reply(Call::CatalogJournal(older), Ok(json!([]))));
        assert_eq!(names(&app), ["current"]);
    }

    #[test]
    fn an_older_harness_gives_the_skills_through_the_journal() {
        let mut app = app();
        app.update(Msg::Reply(
            Call::Catalog(app.catalog_asked),
            Err("méthode inconnue : harness_catalog".into()),
        ));
        assert_eq!(app.catalog, Catalog::Unsupported);
        press(&mut app, KeyCode::Char('$'), KeyModifiers::NONE);
        let picker = picker_of(&app);
        assert!(picker.choices.is_empty());
        assert!(picker.empty.unwrap().contains("premier message"));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        // The first turn ends: the journal of the task has the list.
        app.editor.take();
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let task = app.task.clone().unwrap();
        for state in ["running", "idle"] {
            pushed(
                &mut app,
                json!({ "type": "status", "taskId": task, "state": state }),
            );
        }
        assert_eq!(app.catalog, Catalog::Loading);
        app.update(Msg::Reply(
            Call::CatalogJournal(app.catalog_asked),
            Ok(
                json!([{ "kind": "agents.loaded", "seq": 3, "payload": { "agents": [
                { "name": "codex-review", "description": "Relit", "engine": "codex" }] } }]),
            ),
        ));
        press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('$'), KeyModifiers::NONE);
        assert_eq!(picker_of(&app).choices[0].id, "codex-review");
        // No skill nor agent at all: the list says so.
        app.update(Msg::Reply(
            Call::Catalog(app.catalog_asked),
            Ok(json!({ "skills": [], "agents": [] })),
        ));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('$'), KeyModifiers::NONE);
        assert!(picker_of(&app).empty.unwrap().contains("aucune compétence"));
    }

    /// Session A opened, then B before A's answers came: A's conversation, changes and
    /// activity never reach B's screen.
    #[test]
    fn late_answers_about_a_session_left_stay_out_of_the_one_open() {
        let mut app = app();
        app.task = Some("desk-b".into());
        app.update(Msg::Reply(
            Call::Transcript("desk-a".into()),
            Ok(json!([{ "role": "user", "content": [{ "type": "text", "text": "de A" }] }])),
        ));
        app.update(Msg::Reply(
            Call::Changes("desk-a".into(), None),
            Ok(json!({ "files": [{ "status": "M", "path": "a.rs", "add": 1, "del": 0 }] })),
        ));
        app.update(Msg::Reply(
            Call::Activity("desk-a".into()),
            Ok(json!([{ "kind": "budget.usage", "seq": 1, "payload": { "usd": 9.0 } }])),
        ));
        assert!(app.transcript.items.is_empty());
        assert!(app.changes.is_empty());
        assert_eq!(app.activity, Activity::default());
        // B's own answers are shown.
        app.update(Msg::Reply(
            Call::Changes("desk-b".into(), None),
            Ok(json!({ "files": [{ "status": "A", "path": "b.rs", "add": 2, "del": 0 }] })),
        ));
        assert_eq!(app.changes.len(), 1);
    }

    #[test]
    fn a_grok_cli_instance_may_resolve_after_its_usage_arrives() {
        let mut app = app();
        app.settings.engine = Some("grok-cli".into());
        app.task = Some("desk-context".into());
        app.activity_events = vec![
            json!({"seq":315, "turn":2,"kind":"budget.usage","payload":{
                "engine":"orcharness-grok","added":{"tokens":7038},"models":[{"model":"grok-4.7-build-fast"}]}}),
            json!({"seq":316, "turn":2,"kind":"engine.grok.usage","payload":{"usage":{"totalTokens":7038}}}),
        ];
        app.activity_read();
        assert_eq!(app.activity.window, None);
        app.listing = Some(Ok(()));
        app.instances = vec![json!({"id":"grok-cli","driver":"grok"})];
        app.settle_engine();
        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Ok(json!([
                {"id":"grok-4.7-build-fast","contextWindow":256000}
            ])),
        ));
        assert_eq!(
            (app.activity.tokens, app.activity.window),
            (Some(7038), Some(256000))
        );
    }

    #[test]
    fn resumed_grok_context_waits_for_the_exact_catalog_entry_and_forgets_it_on_switch() {
        let mut app = app();
        app.settings.engine = Some("grok".into());
        app.task = Some("desk-context".into());
        let model = "grok-4.7-build-fast";
        app.settings.model = Some(model.into());
        let journal = json!([
            {"seq":4,"turn":2,"kind":"engine.grok.usage","payload":{"usage":{"totalTokens":7038,"inputTokens":7003}}},
            {"seq":3,"turn":2,"kind":"budget.usage","payload":{"engine":"orcharness-grok","tokens":99999,
                "added":{"tokens":7038},"models":[{"model":model}]}},
            {"seq":2,"kind":"task.engine_changed","payload":{"to":"grok"}},
            {"seq":1,"kind":"engine.codex.usage","payload":{"tokenUsage":{
                "last":{"totalTokens":12547},"modelContextWindow":258400}}}
        ]);
        app.update(Msg::Reply(
            Call::Activity("desk-context".into()),
            Ok(journal),
        ));
        assert_eq!(
            (app.activity.tokens, app.activity.window),
            (Some(7038), None)
        );
        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Ok(json!([
                {"id":"grok-4.7", "contextWindow":500000}
            ])),
        ));
        assert_eq!(app.activity.window, None);
        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Ok(json!([
                {"id":"grok-4.7", "contextWindow":500000},
                {"id":model, "contextWindow":256000}
            ])),
        ));
        assert_eq!(
            (app.activity.window, app.activity.percent()),
            (Some(256000), Some(3))
        );
        app.set_model("grok-4.7".to_owned());
        app.activity_read();
        assert_eq!((app.activity.tokens, app.activity.window), (None, None));
    }

    #[test]
    fn status_context_waits_for_usage_from_the_selected_model() {
        let mut app = app();
        app.task = Some("desk-model".into());
        let usage = |seq: u64| {
            json!({
                "type":"activity", "taskId":"desk-model", "seq":seq, "kind":"engine.codex.usage",
                "payload":{"tokenUsage":{"last":{"totalTokens":50000}, "modelContextWindow":200000}}
            })
        };
        pushed(&mut app, usage(1));
        assert_eq!(app.activity.percent(), Some(25));
        app.set_model("another-model".into());
        assert_eq!(app.activity.percent(), None);
        app.update(Msg::Reply(
            Call::Activity("desk-model".into()),
            Ok(json!([usage(1)])),
        ));
        assert_eq!(app.activity.percent(), None);
        pushed(&mut app, usage(2));
        assert_eq!(app.activity.percent(), Some(25));
        app.set_engine("claude".into());
        assert_eq!(app.activity.percent(), None);
    }

    #[test]
    fn the_activity_is_read_from_the_journal_and_cleared_with_the_session() {
        let mut app = app();
        assert_eq!(app.activity, Activity::default());
        app.task = Some("desk-t".into());
        app.update(Msg::Reply(
            Call::Activity("desk-t".into()),
            Ok(json!([
                { "kind": "budget.usage", "seq": 2, "payload": { "added": { "tokens": 900 }, "usd": 0.5 } },
                { "kind": "tool.requested", "seq": 1, "payload": { "name": "run_code" } },
            ])),
        ));
        assert_eq!(
            (app.activity.tokens, app.activity.usd, app.activity.tools),
            (Some(900), Some(0.5), Some(1))
        );
        app.editor.set("/nouveau".into());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        confirm_command(&mut app, "new");
        assert_eq!(app.activity, Activity::default());
    }

    #[test]
    fn streamed_text_animates_until_it_is_shown_and_never_when_idle() {
        let mut app = app();
        assert!(!app.revealing() && !app.animated());
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let task = app.task.clone().unwrap();
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "running" }),
        );
        pushed(
            &mut app,
            json!({ "type": "delta", "taskId": task, "kind": "text", "text": "Bonjour à toi" }),
        );
        assert!(app.revealing());
        let start = Instant::now();
        let mut frames = 0;
        while app.revealing() {
            frames += 1;
            assert!(app.reveal(start + super::super::transcript::FRAME * frames));
        }
        assert!(frames > 1);
        // All shown: no frame moves anything any more.
        assert!(!app.reveal(start + super::super::transcript::FRAME * (frames + 1)));
        // The end of the turn does not cut the rest short: it is revealed, then the
        // screen rests.
        pushed(
            &mut app,
            json!({ "type": "delta", "taskId": task, "kind": "text", "text": " et au revoir" }),
        );
        assert!(app.revealing());
        pushed(
            &mut app,
            json!({ "type": "status", "taskId": task, "state": "idle" }),
        );
        assert!(app.revealing() && app.animated());
        let later = Instant::now();
        let mut frames = 0;
        while app.revealing() {
            frames += 1;
            app.reveal(later + super::super::transcript::FRAME * frames);
        }
        assert!(!app.animated());
    }

    #[test]
    fn earlier_messages_come_back_with_the_arrows() {
        let mut app = app();
        for text in ["un", "deux"] {
            type_text(&mut app, text);
            press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            app.busy = false;
        }
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "deux");
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.editor.text(), "un");
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert!(app.editor.is_empty());
    }
}
#[test]
fn browser_openers_pass_one_url_argument_without_shell_expansion() {
    let url = "https://example.test/a?x=one&y=%22two%22";
    for (os, app, args) in [
        ("linux", "xdg-open", vec![url]),
        ("macos", "open", vec![url]),
        (
            "windows",
            "rundll32",
            vec!["url.dll,FileProtocolHandler", url],
        ),
    ] {
        let command = browser_command(os, url);
        assert_eq!(command.get_program(), app);
        assert_eq!(command.get_args().collect::<Vec<_>>(), args);
    }
}
