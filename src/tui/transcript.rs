//! The conversation as the screen shows it: what the daemon pushes (text as it is written,
//! then the journal's entries) reduced to items, and those items drawn as lines, as Grok
//! draws them: the user's messages on a raised block, each turn of the model under a header
//! that names its engine, its reasoning in one row, its tool calls as `◆` steps (grouped
//! under one `◈` row when several succeed in a row), and a footer that says how the turn
//! ended. A message carries the time it was written, when the journal gives it.
//!
//! Everything is read from the JSON as the daemon wrote it: an unknown block or field is
//! skipped, so a newer harness never breaks the display.
//!
//! Text being written is revealed at a steady pace rather than in the jumps its deltas
//! come in: a live item keeps all the text received and shows a part of it that grows each
//! frame (see [`Transcript::advance`]). Each item's lines are kept until it changes, so a
//! frame wraps only the text that moved.
use super::chrome::Density;
use super::find::{Cells, Hit, Matcher};
use super::markdown::{self, Button, Link, MEASURE};
use super::theme::{
    self, Family, BLUE, FAINT, GREEN, HINT, LINK, MUTED, ORANGE, PLAN, RED, STRONG, TEXT, VIOLET,
    YELLOW,
};
use super::wrap::{truncate, width as text_width, wrap};
use crate::i18n::{self, Lang};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::time::{Duration, Instant};

/// Lines of a reasoning shown below its row while the model reasons.
const THINKING_LINES: usize = 3;
/// Lines of a tool's input, error or reasoning shown once expanded: a transcript stays
/// scrollable whatever a tool printed.
const EXPANDED: usize = 200;
/// Lines of a long output shown at its start and at its end, around `… +N lines`, as Grok
/// shows them.
const OUTPUT_HEAD: usize = 2;
const OUTPUT_TAIL: usize = 3;
/// Rows of an edit's diff shown under its step until it is opened.
const DIFF_ROWS: usize = 12;
/// Rows of a failed command shown under its step until it is opened.
const COMMAND_ROWS: usize = 4;
/// Rows of what a web step brought back shown once expanded: a page is long, and the
/// answer says what was read in it.
const WEB_ROWS: usize = 12;
/// Grok's spinner: the six-dot braille wheel of its status line.
pub const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

/// A step of a sub-agent, as the harness journals it (`agent.started`, `.cell`, `.output`,
/// `.message`, `.finished`).
#[derive(Debug, Clone, PartialEq)]
pub struct AgentStep {
    /// The sub-agent's id: the steps of one agent share it.
    pub id: String,
    pub step: String,
    pub turn: Option<u64>,
    /// Its title, or the declared agent's name.
    pub name: String,
    pub engine: String,
    /// What the step says, as the harness projected it.
    pub text: String,
    /// `Some(false)`: a finished agent that failed.
    pub ok: Option<bool>,
}

/// One task of the list an engine keeps for itself (Claude Code's `TodoWrite`).
#[derive(Debug, Clone, PartialEq)]
pub struct Todo {
    pub text: String,
    /// What it says while the task is under way (`Running the tests`).
    pub doing: String,
    pub state: TodoState,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TodoState {
    Pending,
    Doing,
    Done,
}

/// Claude Code's call that sets its task list.
const TODO_WRITE: &str = "TodoWrite";
pub(crate) const USER_SHELL: &str = "user_shell";
/// The harness's tool that runs a cell of its Python kernel.
pub(crate) const RUN_CODE: &str = "run_code";

/// The task list a `TodoWrite` call sets, empty for any other call.
fn todos_of(name: &str, input: &Value) -> Vec<Todo> {
    if name != TODO_WRITE {
        return Vec::new();
    }
    let text = |todo: &Value, key: &str| todo[key].as_str().unwrap_or_default().to_owned();
    input["todos"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|todo| Todo {
            text: text(todo, "content"),
            doing: text(todo, "activeForm"),
            state: match todo["status"].as_str() {
                Some("completed") => TodoState::Done,
                Some("in_progress") => TodoState::Doing,
                _ => TodoState::Pending,
            },
        })
        .filter(|todo| !todo.text.is_empty())
        .collect()
}

#[derive(Debug, PartialEq)]
pub struct Tool {
    pub id: String,
    pub name: String,
    /// Its code when it has one, else its input as compact JSON.
    pub input: String,
    /// The language its input is highlighted in once expanded; empty: plain.
    pub language: &'static str,
    /// What it acts on, in one line: the first line of its code, or its main argument.
    pub target: String,
    /// `None` while it runs.
    pub status: Option<String>,
    pub output: String,
    pub error: Option<String>,
    /// When the call appeared, and how long it took to its result (the client's clock).
    pub started: Option<Instant>,
    pub took: Option<Duration>,
    /// The sub-agents it delegated to, their steps in order.
    pub agents: Vec<AgentStep>,
    /// Drawn in blue: a web step of an engine that searches the web (Grok).
    pub web: bool,
    /// The task list it sets (`TodoWrite`), drawn as a list rather than as its input.
    pub todos: Vec<Todo>,
}

/// The header of a turn of the model: what it runs on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Head {
    pub family: Family,
    pub engine: String,
    pub model: String,
    pub effort: Option<String>,
}

/// What the model wrote before it answered.
#[derive(Debug, PartialEq)]
pub struct Reasoning {
    pub text: String,
    /// Still being written: its text comes from deltas.
    pub live: bool,
    pub family: Family,
    /// The first delta, and the time to the first item after it: the model is thinking
    /// while the first is known and not the second.
    pub since: Option<Instant>,
    pub took: Option<Duration>,
}

impl Reasoning {
    pub fn thinking(&self) -> bool {
        self.since.is_some() && self.took.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outcome {
    Done,
    Stopped,
    Failed,
}

/// The end of a turn: how it ended, how long it ran, the tools it called, and what the
/// activity says of the context and of the cost of the turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Footer {
    pub outcome: Outcome,
    pub took: Duration,
    pub tools: usize,
    pub tokens: Option<u64>,
    pub usd: Option<f64>,
}

#[derive(Debug, PartialEq)]
pub enum Item {
    User(String),
    Head(Head),
    /// `live`: still being written, its text comes from deltas.
    Assistant {
        text: String,
        live: bool,
    },
    Reasoning(Reasoning),
    /// The plan a turn proposes, as the harness sets it apart from the model's other text.
    Plan(String),
    Tool(Tool),
    /// Steps of sub-agents that no `delegate` call of the turn holds.
    Agents(Vec<AgentStep>),
    /// Something the harness says about the turn (refusal, limit, failed turn).
    Notice(String),
    Compacted {
        seq: Option<i64>,
        summary: String,
        before: Option<u64>,
        after: Option<u64>,
    },
    /// A call orcli made that the harness refused.
    Error(String),
    Info(String),
    Footer(Footer),
}

impl Item {
    /// A step: two of them in a row follow each other without a blank row.
    fn is_step(&self) -> bool {
        matches!(self, Item::Tool(_) | Item::Agents(_))
    }
}

fn separated(previous: Option<&Item>, item: &Item) -> bool {
    match previous {
        None | Some(Item::Head(_)) => false,
        Some(before) => !(before.is_step() && item.is_step()),
    }
}

/// The pace of the frames while text is being revealed (about 60 a second).
pub const FRAME: Duration = Duration::from_millis(16);
/// Text received is shown within this time, however it came: also the window over which
/// the pace of what came is measured ([`MOST_RATE`]).
const MOST_LAG: Duration = Duration::from_secs(1);
/// The text waiting is revealed as a share of it each frame: a steady stream shows about
/// this many seconds after it arrived.
const SMOOTHING: f64 = 0.15;
/// Characters a second revealed at least, so that the end of a message never crawls.
const LEAST_RATE: f64 = 80.0;
/// Characters a second revealed at most, unless more came over the last [`MOST_LAG`]: a
/// whole answer that comes in one burst (Claude Code sends the answer after a tool result
/// so) types out instead of appearing at once, and a stream faster than this keeps up.
const MOST_RATE: f64 = 400.0;

/// An item's text being revealed, shown up to `shown` (a byte index on a character
/// boundary).
#[derive(Debug)]
struct Reveal {
    at: usize,
    shown: usize,
    /// Where each delta ended in the text, and when it came: what came [`MOST_LAG`] ago
    /// is shown by then.
    marks: VecDeque<(usize, Instant)>,
    /// When each delta of the last [`MOST_LAG`] came, and its characters: the pace of the
    /// stream, which the reveal never falls behind.
    came: VecDeque<(Instant, usize)>,
}

/// What an item's lines were drawn from: the same key, the same lines.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Key {
    width: usize,
    open: bool,
    full_output: bool,
    search_revision: usize,
    english: bool,
    palette: theme::Palette,
    shown: Option<usize>,
    len: u64,
    more: u64,
    flags: u64,
    /// What moves with time: the spinner's frame, the seconds of a reasoning.
    clock: u64,
    /// When the message was written (milliseconds since the epoch), and whether times show.
    stamp: Option<i64>,
}

/// An item's lines, what in them leads to a page, and what they were drawn from.
struct Drawn {
    key: Key,
    lines: Vec<Line<'static>>,
    links: Vec<Link>,
    buttons: Vec<Button>,
    more_output: Option<usize>,
    hits: Vec<Hit>,
}

/// What the keyboard can focus in the conversation: an item (a message, an answer, a
/// plan, a reasoning, a step), or the `◈` row of the steps grouped from the item at its
/// index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Item(usize),
    Group(usize),
}

impl Target {
    pub fn item(self) -> usize {
        match self {
            Target::Item(at) | Target::Group(at) => at,
        }
    }
}

/// A target of the focus and the rows it takes in the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub target: Target,
    pub rows: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Item(usize),
    Output(usize),
    Exploration(usize),
}

#[derive(Default)]
pub struct Window {
    pub lines: Vec<Line<'static>>,
    pub actions: Vec<Option<Action>>,
    pub links: Vec<Link>,
    /// The buttons of the blocks' footers on screen (`[Copy]`).
    pub buttons: Vec<Button>,
    /// The last visible opened step whose output can still expand.
    pub more_output: Option<usize>,
}

/// A row within an item, including the blank row that may precede it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    item: usize,
    row: usize,
}

#[derive(Debug, Default)]
pub struct Rows {
    items: Vec<ItemRows>,
    pub total: usize,
}

#[derive(Debug)]
struct ItemRows {
    range: Range<usize>,
    blank: bool,
    exploration: Option<Group>,
    hidden_by: Option<usize>,
}

impl Rows {
    pub fn anchor(&self, row: usize) -> Option<Anchor> {
        let item = self.items.partition_point(|item| item.range.end <= row);
        Some(Anchor {
            item,
            row: row - self.items.get(item)?.range.start,
        })
    }

    /// The first row of the item at `item`, past the blank row before it: where the
    /// conversation starts to show it.
    pub fn top_of(&self, item: usize) -> Option<Anchor> {
        let rows = self.items.get(item)?;
        Some(Anchor {
            item,
            row: usize::from(rows.blank),
        })
    }

    pub fn row(&self, anchor: Anchor) -> Option<usize> {
        let item = self.items.get(anchor.item)?;
        if let Some(group) = item.hidden_by {
            let head = &self.items[group];
            return Some(head.range.start + usize::from(head.blank));
        }
        let range = &item.range;
        Some(range.start + anchor.row.min(range.len().saturating_sub(1)))
    }
}

#[derive(Default)]
pub struct Transcript {
    pub items: Vec<Item>,
    reveals: Vec<Reveal>,
    /// The last frame that revealed text.
    stepped: Option<Instant>,
    /// Each item's lines, as last drawn.
    cache: RefCell<Vec<Option<Drawn>>>,
    /// Content revisions, independent of wrapping, expansion and spinner frames.
    revisions: Vec<usize>,
    pub revision: usize,
    search_revision: usize,
    needle: String,
    /// The skills and agents a `$name` of a message names, drawn in blue.
    mentions: Vec<String>,
    /// The header of the turn that started, drawn before its first item.
    head: Option<Head>,
    /// The engine of the turn: the word of its reasoning, its web steps.
    family: Family,
    /// Where the turn running started in `items`.
    turn_from: usize,
    /// The first user entry of the active turn repeats the prompt the composer shows.
    pub live_user_turn: Option<u64>,
    /// The items clicked open, or closed when all are expanded.
    toggled: HashSet<usize>,
    exploration_toggled: HashSet<usize>,
    full_output: HashSet<usize>,
    /// The spinner's frame of the next drawing.
    tick: Cell<usize>,
    /// The task list the engine last set (`TodoWrite`), for the sidebar.
    pub todos: Vec<Todo>,
    codex_checklist_seq: Option<u64>,
    /// The last rate limit the engine reported (`seven_day: allowed_warning`): the sidebar
    /// says it, not the conversation.
    pub limit: Option<String>,
    /// When each message was written, by its item, as the journal says it (`tsMs`): a time
    /// is shown only when it is known.
    stamps: HashMap<usize, i64>,
    /// `"timestamps": false`: no message shows its time.
    hide_times: bool,
    /// The lines each edit added and removed, by its item, once read.
    edit_counts: RefCell<HashMap<usize, (usize, usize)>>,
    /// How many steps show on their own row (`/density`).
    density: Density,
}

/// `12:26 PM` (`12:26` in French): the local time of `ms`, milliseconds since the epoch.
pub(super) fn clock(ms: i64) -> Option<String> {
    use chrono::{Local, TimeZone, Timelike};
    let at = Local.timestamp_millis_opt(ms).single()?;
    Some(clock_text(at.hour(), at.minute()))
}

fn clock_text(hour: u32, minute: u32) -> String {
    match i18n::lang() {
        Lang::Fr => format!("{hour:02}:{minute:02}"),
        Lang::En => {
            let half = match hour % 12 {
                0 => 12,
                half => half,
            };
            let noon = if hour >= 12 { "PM" } else { "AM" };
            format!("{half}:{minute:02} {noon}")
        }
    }
}

/// The code of a tool call when it has one, else its input as compact JSON.
fn input_text(input: &Value) -> String {
    match input.get("code").and_then(Value::as_str) {
        Some(code) => code.to_owned(),
        None if input.is_null() => String::new(),
        None => input.to_string(),
    }
}

/// The language a call's input is read in: `run_code` runs Python, a shell its command.
fn input_language(name: &str, input: &Value) -> &'static str {
    let name = name.to_ascii_lowercase();
    if input.get("code").and_then(Value::as_str).is_some() {
        return match name.as_str() {
            "shell" | "bash" | "powershell" => "sh",
            _ => "python",
        };
    }
    match input {
        Value::Null => "",
        _ => "json",
    }
}

/// What a call acts on, in one line: the first line of its code, else its main argument.
pub(crate) fn target_of(input: &Value) -> String {
    let first_line = |text: &str| {
        text.lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .to_owned()
    };
    let flat = |value: &Value| match value {
        Value::String(text) => Some(first_line(text)),
        Value::Array(parts) if parts.iter().all(Value::is_string) => Some(
            parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    };
    const KEYS: [&str; 12] = [
        "code",
        "command",
        "cmd",
        "file_path",
        "filePath",
        "path",
        "pattern",
        "query",
        "url",
        "description",
        "title",
        "prompt",
    ];
    for key in KEYS {
        if let Some(found) = input
            .get(key)
            .and_then(flat)
            .filter(|text| !text.is_empty())
        {
            return found;
        }
    }
    // A delegation: the title of its first agent.
    if let Some(title) = input["agents"][0]["title"].as_str() {
        return first_line(title);
    }
    match input {
        Value::Object(fields) => fields
            .values()
            .find_map(|value| flat(value).filter(|text| !text.is_empty()))
            .unwrap_or_default(),
        Value::Null => String::new(),
        other => first_line(&other.to_string()),
    }
}

/// The Python string that starts `text`, its escapes read, when it is closed.
fn literal(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let quote = chars.next().filter(|ch| matches!(ch, '\'' | '"'))?;
    let mut value = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next()? {
                'n' | 't' | 'r' => value.push(' '),
                other => value.push(other),
            },
            ch if ch == quote => return Some(value),
            ch => value.push(ch),
        }
    }
    None
}

/// Every value of the field `key` in `text`, a result printed by Python (`'key': '…'`) or
/// written as JSON (`"key": "…"`), in the order they come.
fn field_values(text: &str, key: &str) -> Vec<String> {
    let mut found: Vec<(usize, String)> = Vec::new();
    for quote in ['\'', '"'] {
        let named = format!("{quote}{key}{quote}:");
        for (at, _) in text.match_indices(&named) {
            let value = text[at + named.len()..].trim_start();
            if let Some(value) = literal(value) {
                found.push((at, value));
            }
        }
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, value)| value).collect()
}

/// The results of a web search, as `(title, address)`, read from what it printed; none
/// when they do not pair.
fn search_results(output: &str) -> Vec<(String, String)> {
    let titles = field_values(output, "title");
    let urls = field_values(output, "url");
    match titles.len() == urls.len() {
        true => titles.into_iter().zip(urls).collect(),
        false => Vec::new(),
    }
}

/// The host of an address, without `www.`.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let end = rest
        .find(['/', '\'', '"', ')', ',', ' ', '?', '#'])
        .unwrap_or(rest.len());
    rest[..end].trim_start_matches("www.")
}

/// The addresses written in `code`.
fn addresses(code: &str) -> Vec<&str> {
    code.match_indices("http")
        .map(|(at, _)| &code[at..])
        .filter(|rest| rest.starts_with("http://") || rest.starts_with("https://"))
        .collect()
}

/// What a call that runs code does on the web, read from its code: a search
/// (`web_search`) and what it looks for, or the pages it fetches (`fetch`) and their
/// hosts. The step is then named for it rather than `run_code` and its first line.
fn web_call(code: &str) -> Option<(&'static str, String)> {
    if let Some((_, after)) = code.split_once("web_search(") {
        return literal(after.trim_start()).map(|query| ("web_search", query));
    }
    if !code.contains(".fetch(") {
        return None;
    }
    let mut hosts: Vec<&str> = Vec::new();
    for host in addresses(code).into_iter().map(host_of) {
        if !host.is_empty() && !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    (!hosts.is_empty()).then(|| ("fetch", hosts.join(", ")))
}

/// An engine as orcli names it outside its lists: the provider the harness gives it
/// (`providerName` of `harness_engines`), from its id in a journal.
fn engine_label(id: &str) -> &str {
    match id {
        "claude" => "Claude",
        "codex" => "ChatGPT",
        "openrouter" => "OpenRouter",
        "opencode" => "OpenCode",
        id => id,
    }
}

/// `task.engine_changed` (`claude:cli>codex:default`, or `claude>codex` on default
/// accounts) in orcli's words.
fn engine_change_line(said: &str) -> Option<String> {
    let (from, to) = said.split_once('>')?;
    let engine = |side: &str| -> Option<String> {
        let id = side.split(':').next().filter(|id| !id.is_empty())?;
        Some(engine_label(id).to_owned())
    };
    let (from, to) = (engine(from)?, engine(to)?);
    Some(trf!(
        "engine changed: {from} → {to}",
        "moteur changé : {from} → {to}"
    ))
}

/// `skills.loaded` in one line: how many skills the engine got, then each one left out
/// and why, by its folder's name. A skill left out for a homonym that is loaded is not
/// missing: it is not said. `None` when the harness's text does not parse.
fn skills_line(said: &str) -> Option<String> {
    let mut lines = said.lines();
    let list = lines.next()?.strip_prefix("skills: ")?;
    let list = match list.find(" (cut at ") {
        Some(cut) => &list[..cut],
        None => list,
    };
    let count = match list {
        "none" => 0,
        list => list.split(", ").count(),
    };
    let mut ignored: Vec<String> = Vec::new();
    for line in lines {
        let (path, reason) = line.strip_prefix("warning: ")?.split_once(": ")?;
        if reason.starts_with("même nom que") {
            continue;
        }
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let shown = format!("{name} ({reason})");
        if !ignored.contains(&shown) {
            ignored.push(shown);
        }
    }
    let loaded = trf!("skills: {count} loaded", "skills : {count} chargés");
    Some(match ignored.is_empty() {
        true => loaded,
        false => {
            let ignored = ignored.join(", ");
            trf!(
                "{loaded} · left out: {ignored}",
                "{loaded} · écartés : {ignored}"
            )
        }
    })
}

/// A change of permission mode in orcli's words; `restarted`: it also says that the
/// kernel restarted and where.
fn mode_line(mode: &str, restarted: bool) -> String {
    match (restarted, mode) {
        (false, _) => trf!("mode {mode}", "mode {mode}"),
        (true, "yolo") => trf!(
            "mode {mode}: the Python kernel restarted outside the sandbox, its variables are gone",
            "mode {mode} : le noyau Python a redémarré hors sandbox, ses variables sont perdues"
        ),
        (true, _) => trf!(
            "mode {mode}: the Python kernel restarted in the sandbox, its variables are gone",
            "mode {mode} : le noyau Python a redémarré dans le sandbox, ses variables sont perdues"
        ),
    }
}

/// The harness's notice of a missed prompt cache (`Prompt cache missed: 12 616 tokens sent
/// again without the cache (start of the context changed)`) in the language of the interface.
/// `None`: a text that no longer reads so, shown as received.
fn cache_miss(said: &str) -> Option<String> {
    let rest = said.strip_prefix("Prompt cache missed: ")?;
    let (tokens, rest) = rest.split_once(" tokens sent again without the cache (")?;
    let cause = rest.strip_suffix(')')?;
    let digits: String = tokens.chars().filter(char::is_ascii_digit).collect();
    let tokens = super::activity::count(digits.parse().ok()?);
    let cause = match (cause, cause.strip_suffix(" min without a request")) {
        ("model changed", _) => tr!("the model changed", "changement de modèle").to_owned(),
        ("start of the context changed", _) => tr!(
            "the start of the context changed",
            "début du contexte modifié"
        )
        .to_owned(),
        (_, Some(minutes)) => trf!(
            "{minutes} min without a request",
            "{minutes} min sans requête"
        ),
        _ => return None,
    };
    Some(trf!(
        "Prompt cache missed: {tokens} tokens sent again without the cache ({cause})",
        "Cache du prompt manqué : {tokens} jetons renvoyés sans cache ({cause})"
    ))
}

/// What a call that runs code is for, when its code calls a helper of the harness that
/// says it: the web ([`web_call`]), a skill loaded, a file written, a search of the files.
/// The step is named for it, with what it acts on.
fn code_call(code: &str) -> Option<(&'static str, String)> {
    if let Some(web) = web_call(code) {
        return Some(web);
    }
    let helpers = [
        ("orcharness.write_file(", "write_file"),
        ("orcharness.skill(", "skill"),
        ("orcharness.grep(", "grep"),
    ];
    helpers.into_iter().find_map(|(call, name)| {
        let (_, after) = code.split_once(call)?;
        literal(after.trim_start()).map(|argument| (name, argument))
    })
}

/// The line that says most of what a cell does: the comment it opens with, else its first
/// statement, past its imports, its empty starts and the text of a long string. A command it runs is
/// shown as typed in a shell.
fn code_line(code: &str) -> String {
    let mut first = None;
    // The quotes that close the long string being skipped.
    let mut text: Option<&str> = None;
    for line in code.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(closing) = text {
            if line.contains(closing) {
                text = None;
            }
            continue;
        }
        if let Some(comment) = line.strip_prefix('#') {
            match comment.trim() {
                "" => continue,
                comment => return comment.to_owned(),
            }
        }
        first.get_or_insert(line);
        if line.starts_with("import ") || line.starts_with("from ") {
            continue;
        }
        // An empty start (`c = []`, `n = 0`) says nothing of what the cell does.
        let empty = line.split_once('=').is_some_and(|(names, value)| {
            !names.trim().is_empty()
                && names
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | ',' | ' '))
                && matches!(
                    value.trim(),
                    "[]" | "{}"
                        | "()"
                        | "0"
                        | "\"\""
                        | "''"
                        | "None"
                        | "set()"
                        | "dict()"
                        | "list()"
                )
        });
        if empty {
            continue;
        }
        text = ["\"\"\"", "'''"]
            .into_iter()
            .find(|quotes| line.matches(quotes).count() == 1);
        if text.is_none() {
            return command(line).unwrap_or_else(|| line.to_owned());
        }
    }
    first.unwrap_or_default().to_owned()
}

/// `$ git log -3` for a line that runs a command given as words or as one text.
fn command(line: &str) -> Option<String> {
    let calls = [
        "subprocess.run(",
        "subprocess.check_output(",
        "subprocess.check_call(",
        "os.system(",
    ];
    let (_, after) = calls.into_iter().find_map(|call| line.split_once(call))?;
    let after = after.trim_start();
    let words = match after.strip_prefix('[') {
        None => literal(after)?,
        // A word that is not a text (a variable) is shown as written.
        Some(list) => list
            .split(']')
            .next()?
            .split(',')
            .map(str::trim)
            .filter(|word| !word.is_empty())
            .map(|word| literal(word).unwrap_or_else(|| word.to_owned()))
            .collect::<Vec<_>>()
            .join(" "),
    };
    (!words.is_empty()).then(|| format!("$ {words}"))
}

/// What a web step brought back, in a few words beside its time: `6 results`, `2 pages`.
fn web_note(tool: &Tool) -> String {
    let count = |n: usize, one: &str, many: &str| match n {
        0 => String::new(),
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    };
    match (tool.status.as_deref(), tool.name.as_str()) {
        (Some("ok"), "web_search") => count(
            search_results(&tool.output).len(),
            tr!("result", "résultat"),
            tr!("results", "résultats"),
        ),
        (Some("ok"), "fetch") => count(addresses(&tool.input).len(), "page", "pages"),
        _ => String::new(),
    }
}

/// The kind of a tool, read from its name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Delegate,
    Web,
    Search,
    Write,
    Read,
    List,
    Run,
    Other,
}

impl Kind {
    pub fn of(name: &str) -> Self {
        let name = name.to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| name.contains(word));
        if has(&["delegate", "agent", "task", "spawn"]) {
            Self::Delegate
        } else if has(&["web", "fetch", "browse", "url", "http"]) {
            Self::Web
        } else if has(&["search", "grep", "glob", "find"]) {
            Self::Search
        } else if has(&["write", "edit", "patch", "create", "replace", "apply"]) {
            Self::Write
        } else if has(&["list"]) {
            Self::List
        } else if has(&["read", "view", "open", "cat"]) {
            Self::Read
        } else if has(&[
            "run", "exec", "shell", "bash", "command", "code", "python", "terminal",
        ]) {
            Self::Run
        } else {
            Self::Other
        }
    }
}

/// Steps that succeeded in a row, read, searched, listed, edited or ran, shown on one row
/// as Grok's default density does: `◈ Edited 2 files, explored 1 directory, 1 file, ran 1
/// command +16`.
#[derive(Debug, Default)]
struct Group {
    reads: usize,
    searches: usize,
    listings: usize,
    edits: usize,
    runs: usize,
    /// Steps of any other kind (a web step, a delegation…), which only the compact
    /// density folds.
    others: usize,
    added: usize,
    removed: usize,
    open: bool,
    /// One of its steps still runs: its `◈` is violet.
    running: bool,
}

impl Group {
    /// Whether `item` joins the run; an edit adds the lines it added and removed, given by
    /// `changed` (read once from its input, then kept). `any`: a step of any kind that
    /// succeeded joins (the compact density), not only one that read, searched, listed,
    /// edited or ran.
    fn count(&mut self, item: &Item, any: bool, changed: impl FnOnce() -> (usize, usize)) -> bool {
        let Item::Tool(tool) = item else {
            return false;
        };
        // A step that runs joins, so that the run never folds once it is drawn (#169).
        let running = tool.status.is_none();
        if !(running || tool.status.as_deref() == Some("ok"))
            || tool.name == USER_SHELL
            || tool.name == TODO_WRITE
        {
            return false;
        }
        if tool.web || !tool.agents.is_empty() {
            if any && !running {
                self.others += 1;
            }
            return any && !running;
        }
        match Kind::of(&tool.name) {
            Kind::Read => self.reads += 1,
            Kind::Search => self.searches += 1,
            Kind::List => self.listings += 1,
            Kind::Write => {
                self.edits += 1;
                let (added, removed) = changed();
                self.added += added;
                self.removed += removed;
            }
            Kind::Run => self.runs += 1,
            _ if any && !running => self.others += 1,
            _ => return false,
        }
        self.running |= running;
        true
    }

    fn line(&self, width: usize) -> Line<'static> {
        let count = |count: usize, one: &str, many: &str| match count {
            0 => None,
            1 => Some(format!("1 {one}")),
            count => Some(format!("{count} {many}")),
        };
        let explored: Vec<String> = [
            count(
                self.listings,
                tr!("directory", "dossier"),
                tr!("directories", "dossiers"),
            ),
            count(self.reads, tr!("file", "fichier"), tr!("files", "fichiers")),
            count(
                self.searches,
                tr!("search", "recherche"),
                tr!("searches", "recherches"),
            ),
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut parts: Vec<(&str, String)> = Vec::new();
        if let Some(edited) = count(self.edits, tr!("file", "fichier"), tr!("files", "fichiers")) {
            parts.push((tr!("edited", "modifié"), edited));
        }
        if !explored.is_empty() {
            parts.push((tr!("explored", "exploré"), explored.join(", ")));
        }
        if let Some(ran) = count(
            self.runs,
            tr!("command", "commande"),
            tr!("commands", "commandes"),
        ) {
            parts.push((tr!("ran", "lancé"), ran));
        }
        if let Some(used) = count(self.others, tr!("tool", "outil"), tr!("tools", "outils")) {
            parts.push((tr!("used", "utilisé"), used));
        }
        let mark = if self.running { VIOLET } else { HINT };
        let mut spans = vec![Span::styled("   ◈ ", theme::fg(mark))];
        for (at, (verb, what)) in parts.into_iter().enumerate() {
            let verb = match at {
                0 => capitalized(verb),
                _ => {
                    spans.push(Span::styled(", ", theme::fg(MUTED)));
                    verb.to_owned()
                }
            };
            spans.push(Span::styled(verb, theme::bold(MUTED)));
            spans.push(Span::styled(format!(" {what}"), theme::fg(MUTED)));
        }
        if self.added > 0 {
            spans.push(Span::styled(format!(" +{}", self.added), theme::fg(GREEN)));
        }
        if self.removed > 0 {
            spans.push(Span::styled(format!(" -{}", self.removed), theme::fg(RED)));
        }
        let arrow = if self.open { " ▾" } else { " ›" };
        spans.push(Span::styled(arrow, theme::fg(FAINT)));
        fit(spans, width)
    }
}

/// `word` with its first letter in capital.
fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// `spans` cut to `width` columns, the last piece that does not fit ending with `…`.
fn fit(spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let mut used = 0;
    let mut out = Vec::new();
    for span in spans {
        let span_width = span.width();
        if used + span_width <= width {
            used += span_width;
            out.push(span);
            continue;
        }
        let room = width.saturating_sub(used);
        if room > 0 {
            out.push(Span::styled(truncate(&span.content, room), span.style));
        }
        break;
    }
    Line::from(out)
}

/// What a step that edits files changed, read from its input.
fn edits(tool: &Tool) -> Vec<super::diff::Edit> {
    match Kind::of(&tool.name) {
        Kind::Write => serde_json::from_str::<Value>(&tool.input)
            .map(|input| super::diff::edits_of(&input))
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// `12s` (`12 s` in French); under ten seconds with its tenth when `tenths`; then
/// `1m 04s` (`1 min 04 s`).
pub fn duration(took: Duration, tenths: bool) -> String {
    let french = i18n::lang() == Lang::Fr;
    let seconds = took.as_secs();
    if seconds >= 60 {
        let (minutes, rest) = (seconds / 60, seconds % 60);
        return match french {
            true => format!("{minutes} min {rest:02} s"),
            false => format!("{minutes}m {rest:02}s"),
        };
    }
    let text = match tenths && seconds < 10 {
        true => format!("{:.1}", took.as_secs_f64()),
        false => seconds.to_string(),
    };
    match french {
        true => format!("{} s", text.replace('.', ",")),
        false => format!("{text}s"),
    }
}

/// `11.2k` (`11,2 k` in French), `950`, `1.3M`.
fn compact(value: u64) -> String {
    let french = i18n::lang() == Lang::Fr;
    let (number, unit) = match value {
        0..=999 => return value.to_string(),
        1_000..=999_999 => (value as f64 / 1_000.0, "k"),
        _ => (value as f64 / 1_000_000.0, "M"),
    };
    let text = format!("{number:.1}");
    match french {
        true => format!("{} {unit}", text.replace('.', ",")),
        false => format!("{text}{unit}"),
    }
}

impl Transcript {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The last reply from a completed turn, or an answer already in the session history.
    pub fn last_answer(&self, running: bool) -> Option<&str> {
        let end = if running {
            self.turn_from
        } else {
            self.items.len()
        };
        let mut finished = true;
        for item in self.items[..end].iter().rev() {
            match item {
                Item::Footer(footer) => finished = footer.outcome == Outcome::Done,
                Item::User(_) => finished = true,
                Item::Assistant { text, live: false } if finished && !text.trim().is_empty() => {
                    return Some(text);
                }
                _ => {}
            }
        }
        None
    }

    pub fn push(&mut self, item: Item) {
        self.add(item, Instant::now());
    }

    /// `item` at the end: an item after a reasoning ends its time, and the first item of
    /// what the model does in a turn comes after the turn's header.
    fn add(&mut self, item: Item, now: Instant) {
        if !matches!(item, Item::Reasoning(_)) {
            self.close_thinking(now);
        }
        let content = matches!(
            item,
            Item::Assistant { .. }
                | Item::Reasoning(_)
                | Item::Plan(_)
                | Item::Tool(_)
                | Item::Agents(_)
        );
        if content {
            if let Some(head) = self.head.take() {
                self.items.push(Item::Head(head));
            }
        }
        self.items.push(item);
        self.mark_activity(self.items.len() - 1);
    }

    /// A reasoning still timed ends now: something else came after it.
    fn close_thinking(&mut self, now: Instant) {
        let from = self.turn_from.min(self.items.len());
        let mut closed = Vec::new();
        for (at, item) in self.items.iter_mut().enumerate().skip(from) {
            if let Item::Reasoning(reasoning) = item {
                if let (Some(since), None) = (reasoning.since, reasoning.took) {
                    reasoning.took = Some(now.saturating_duration_since(since));
                    closed.push(at);
                }
            }
        }
        for at in closed {
            self.forget_lines(at);
        }
    }

    /// `later` after this conversation: a message sent while a past one was being read,
    /// its turn still running.
    pub fn append(&mut self, later: Transcript) {
        let from = self.items.len();
        self.items.extend(later.items);
        self.stamps
            .extend(later.stamps.into_iter().map(|(at, ms)| (from + at, ms)));
        for at in from..self.items.len() {
            self.mark_activity(at);
        }
        self.turn_from = from + later.turn_from;
        (self.head, self.family) = (later.head, later.family);
        self.live_user_turn = later.live_user_turn;
    }

    /// A turn starts: its header comes before what the model does first.
    pub fn begin_turn(&mut self, head: Head) {
        self.family = head.family;
        self.head = Some(head);
        self.turn_from = self.items.len();
        self.live_user_turn = None;
    }

    pub fn update_turn_model(&mut self, model: String) {
        if let Some(head) = &mut self.head {
            head.model = model;
        } else if let Some((at, Item::Head(head))) = self
            .items
            .iter_mut()
            .enumerate()
            .skip(self.turn_from)
            .find(|(_, item)| matches!(item, Item::Head(head) if head.model != model))
        {
            head.model = model;
            self.changed(at);
        }
    }

    /// The current turn already shows `item` (its failure, said by the journal).
    pub fn turn_shows(&self, item: &Item) -> bool {
        self.items[self.turn_from.min(self.items.len())..].contains(item)
    }

    pub fn turn_has_plan(&self) -> bool {
        self.items[self.turn_from..]
            .iter()
            .any(|item| matches!(item, Item::Plan(text) if !text.trim().is_empty()))
    }

    pub fn show_proposed_plan(&mut self, text: &str) {
        if let Some(at) = self.items[self.turn_from..]
            .iter()
            .rposition(|item| matches!(item, Item::Plan(_)))
            .map(|at| self.turn_from + at)
        {
            self.items[at] = Item::Plan(text.to_owned());
            self.changed(at);
        } else {
            self.push(Item::Plan(text.to_owned()));
        }
    }

    /// The turn ended: nothing is being written any more, and its footer says how.
    pub fn end_turn(
        &mut self,
        outcome: Outcome,
        took: Duration,
        tokens: Option<u64>,
        usd: Option<f64>,
    ) {
        self.settle();
        let tools = self.items[self.turn_from.min(self.items.len())..]
            .iter()
            .filter(|item| matches!(item, Item::Tool(_)))
            .count();
        self.items.push(Item::Footer(Footer {
            outcome,
            took,
            tools,
            tokens,
            usd,
        }));
        self.mark_activity(self.items.len() - 1);
        self.turn_from = self.items.len();
    }

    /// The activity read after the last turn ended: its footer says it.
    pub fn update_footer(&mut self, tokens: Option<u64>, usd: Option<f64>) {
        let footer = |item: &Item| matches!(item, Item::Footer(_));
        let Some(at) = self.items.iter().rposition(footer) else {
            return;
        };
        if let Item::Footer(footer) = &mut self.items[at] {
            if footer.outcome != Outcome::Done {
                return;
            }
            (footer.tokens, footer.usd) = (tokens.or(footer.tokens), usd.or(footer.usd));
        }
        self.forget_lines(at);
    }

    /// Whether the item at `at` shows all it holds: clicked open, or all expanded and
    /// not clicked closed.
    fn open(&self, at: usize, expanded: bool) -> bool {
        let shell = matches!(self.items.get(at), Some(Item::Tool(tool)) if tool.name == USER_SHELL);
        // The detailed density shows every step opened: an edit's diff, a command's output.
        let detailed =
            self.density == Density::Detailed && self.items.get(at).is_some_and(Item::is_step);
        (expanded || shell || detailed) != self.toggled.contains(&at)
    }

    /// How many steps show on their own row. A new density draws the conversation again
    /// from its default: the steps clicked open or closed, and the groups, are forgotten.
    pub fn set_density(&mut self, density: Density) {
        if self.density == density {
            return;
        }
        self.density = density;
        let items = &self.items;
        self.toggled
            .retain(|at| !items.get(*at).is_some_and(Item::is_step));
        self.exploration_toggled.clear();
    }

    /// A click on the row of a reasoning or of a step: it opens, or closes.
    pub fn toggle(&mut self, at: usize) {
        if !self.toggled.remove(&at) {
            self.toggled.insert(at);
        }
    }

    pub fn act(&mut self, action: Action) {
        match action {
            Action::Item(at) => self.toggle(at),
            Action::Output(at) => {
                self.full_output.insert(at);
            }
            Action::Exploration(at) => {
                if !self.exploration_toggled.remove(&at) {
                    self.exploration_toggled.insert(at);
                }
            }
        }
    }

    /// The spinner's frame the next drawing shows.
    pub fn set_tick(&self, tick: usize) {
        self.tick.set(tick);
    }

    /// The lines the edit at `at` added and removed, read from its input the first time:
    /// the rows of the conversation are counted at each frame.
    fn changed_lines(&self, at: usize) -> (usize, usize) {
        if let Some(counts) = self.edit_counts.borrow().get(&at) {
            return *counts;
        }
        let counts = match self.items.get(at) {
            Some(Item::Tool(tool)) => edits(tool).iter().fold((0, 0), |(added, removed), edit| {
                (added + edit.added(), removed + edit.removed())
            }),
            _ => (0, 0),
        };
        self.edit_counts.borrow_mut().insert(at, counts);
        counts
    }

    /// Whether the messages show the time they were written (`"timestamps"`).
    pub fn show_times(&mut self, shown: bool) {
        self.hide_times = !shown;
    }

    /// The item at `at` was written at `ms` (the journal's `tsMs`), unless a time is
    /// already known for it.
    fn stamp(&mut self, at: usize, ms: Option<i64>) {
        if let Some(ms) = ms {
            if let std::collections::hash_map::Entry::Vacant(slot) = self.stamps.entry(at) {
                slot.insert(ms);
                self.forget_lines(at);
            }
        }
    }

    #[cfg(test)]
    pub fn tools(&self) -> usize {
        let is_tool = |item: &&Item| matches!(item, Item::Tool(_));
        self.items.iter().filter(is_tool).count()
    }

    /// Text as the model writes it: appended to the message being written, revealed
    /// from where it was.
    pub fn delta(&mut self, kind: &str, text: &str) {
        self.delta_at(kind, text, Instant::now());
    }

    pub fn delta_at(&mut self, kind: &str, text: &str, now: Instant) {
        let reasoning = kind == "reasoning";
        let live = match self.items.last() {
            Some(Item::Reasoning(Reasoning { live: true, .. })) => reasoning,
            Some(Item::Assistant { live: true, .. }) => !reasoning,
            _ => false,
        };
        if !live {
            let text = String::new();
            let item = match reasoning {
                true => Item::Reasoning(Reasoning {
                    text,
                    live: true,
                    family: self.family,
                    since: Some(now),
                    took: None,
                }),
                false => Item::Assistant { text, live: true },
            };
            self.add(item, now);
        }
        let at = self.items.len() - 1;
        let end = match &mut self.items[at] {
            Item::Reasoning(Reasoning { text: so_far, .. })
            | Item::Assistant { text: so_far, .. } => {
                so_far.push_str(text);
                so_far.len()
            }
            _ => return,
        };
        let found = self.reveals.iter().position(|reveal| reveal.at == at);
        let found = found.unwrap_or_else(|| {
            self.reveals.push(Reveal {
                at,
                shown: 0,
                marks: VecDeque::new(),
                came: VecDeque::new(),
            });
            self.reveals.len() - 1
        });
        let reveal = &mut self.reveals[found];
        reveal.marks.push_back((end, now));
        reveal.came.push_back((now, text.chars().count()));
    }

    /// The text of the item at `at`, if it is a message or a reasoning.
    fn live_text(&self, at: usize) -> Option<&str> {
        match self.items.get(at)? {
            Item::Assistant { text, .. } | Item::Reasoning(Reasoning { text, .. }) => Some(text),
            _ => None,
        }
    }

    /// Text received and not shown yet: frames follow each other until it is.
    pub fn pending(&self) -> bool {
        self.reveals.iter().any(|reveal| {
            self.live_text(reveal.at)
                .is_some_and(|text| reveal.shown < text.len())
        })
    }

    pub fn show_pending(&mut self) {
        for reveal in std::mem::take(&mut self.reveals) {
            self.mark_activity(reveal.at);
        }
        self.stepped = None;
    }

    /// One frame of the reveal at `now`. Each item being revealed shows a share of what
    /// waits (so that a steady stream shows [`SMOOTHING`] seconds after it came), at least
    /// [`LEAST_RATE`] characters a second, at most [`MOST_RATE`] or as many as came over
    /// the last [`MOST_LAG`], and fast enough that no text is shown more than [`MOST_LAG`]
    /// after it came. Whether anything more is shown.
    pub fn advance(&mut self, now: Instant) -> bool {
        let elapsed = self
            .stepped
            .map_or(FRAME, |before| now.saturating_duration_since(before))
            .as_secs_f64();
        let mut moved = false;
        let mut reveals = std::mem::take(&mut self.reveals);
        for reveal in &mut reveals {
            let Some(text) = self.live_text(reveal.at) else {
                continue;
            };
            let rest = &text[reveal.shown..];
            let waiting = rest.chars().count();
            if waiting == 0 {
                continue;
            }
            while reveal
                .marks
                .front()
                .is_some_and(|(end, _)| *end <= reveal.shown)
            {
                reveal.marks.pop_front();
            }
            while reveal
                .came
                .front()
                .is_some_and(|(came, _)| now.saturating_duration_since(*came) > MOST_LAG)
            {
                reveal.came.pop_front();
            }
            let pace = reveal.came.iter().map(|(_, count)| *count).sum::<usize>() as f64
                / MOST_LAG.as_secs_f64();
            let share = waiting as f64 * (elapsed / SMOOTHING).min(1.0);
            let least = LEAST_RATE * elapsed;
            let most = MOST_RATE.max(pace) * elapsed;
            // The oldest text waiting is shown by the time it is MOST_LAG old: faster as
            // that time nears, so that it never comes in one jump.
            let due = reveal.marks.front().map_or(0.0, |&(end, came)| {
                let left = MOST_LAG.saturating_sub(now.saturating_duration_since(came));
                let before = text[reveal.shown..end.min(text.len())].chars().count() as f64;
                match left.as_secs_f64() {
                    left if left <= elapsed => before,
                    left => before * elapsed / left,
                }
            });
            let step = (share.min(most).max(least).max(due).ceil() as usize).clamp(1, waiting);
            let shown = rest
                .char_indices()
                .nth(step)
                .map_or(text.len(), |(at, _)| reveal.shown + at);
            moved |= shown != reveal.shown;
            reveal.shown = shown;
            self.mark_activity(reveal.at);
        }
        self.reveals = reveals;
        self.stepped = self.pending().then_some(now);
        moved
    }

    /// How much of the item at `at` is shown, when it is being revealed.
    fn shown(&self, at: usize) -> Option<usize> {
        self.reveals
            .iter()
            .find(|reveal| reveal.at == at)
            .map(|reveal| reveal.shown)
    }

    /// The lines of the item at `at` are drawn again.
    fn forget_lines(&mut self, at: usize) {
        if let Some(slot) = self.cache.get_mut().get_mut(at) {
            *slot = None;
        }
        self.edit_counts.get_mut().remove(&at);
        self.mark_activity(at);
    }

    fn mark_activity(&mut self, at: usize) {
        self.revision += 1;
        self.revisions.resize(self.items.len(), 0);
        self.revisions[at] = self.revision;
    }

    pub fn activity_below(&self, rows: &Rows, bottom: usize, since: usize) -> bool {
        let first = rows.items.partition_point(|item| item.range.end <= bottom);
        self.revisions
            .iter()
            .skip(first)
            .any(|&revision| revision > since)
    }

    pub fn set_search(&mut self, query: &str) {
        let needle = if query.trim().is_empty() {
            String::new()
        } else {
            query.to_uppercase()
        };
        if self.needle != needle {
            self.needle = needle;
            self.search_revision += 1;
        }
    }

    pub fn hits(&self, rows: &Rows) -> Vec<Hit> {
        let cache = self.cache.borrow();
        let mut hits = Vec::new();
        for (item, drawn) in rows.items.iter().zip(cache.iter()) {
            let Some(drawn) = drawn else { continue };
            let start = item.range.start + usize::from(item.blank);
            hits.extend(drawn.hits.iter().map(|hit| {
                hit.iter()
                    .map(|part| Cells {
                        row: start + part.row,
                        columns: part.columns.clone(),
                    })
                    .collect()
            }));
        }
        hits
    }

    /// The item at `at` changed in place: its text shows whole, its lines are drawn again.
    fn changed(&mut self, at: usize) {
        self.reveals.retain(|reveal| reveal.at != at);
        self.forget_lines(at);
    }

    /// Entries the journal committed: a message replaces the text streamed for it, a
    /// tool result completes its call.
    #[cfg(test)]
    pub fn entries(&mut self, entries: &Value) {
        self.live_entries(entries, false, true, None);
    }

    pub fn live_entries(
        &mut self,
        entries: &Value,
        steering: bool,
        codex_checklist: bool,
        sequence: Option<u64>,
    ) {
        let now = Instant::now();
        let fresh_checklist = codex_checklist
            && sequence
                .zip(self.codex_checklist_seq)
                .is_none_or(|(new, last)| new > last);
        let mut saw_checklist = false;
        for entry in entries.as_array().into_iter().flatten() {
            if steering {
                self.live_user_entry(entry, now);
            }
            let role = entry["role"].as_str().unwrap_or_default();
            for block in entry["content"].as_array().into_iter().flatten() {
                let id = match block["type"].as_str() {
                    Some("tool_use") if block["name"] == TODO_WRITE => block["id"].as_str(),
                    Some("tool_result") => block["toolUseId"].as_str(),
                    _ => None,
                };
                if id.is_some_and(|id| id.starts_with("codex-todo-")) {
                    if !fresh_checklist {
                        continue;
                    }
                    saw_checklist = true;
                }
                self.block(role, block, entry, now);
            }
        }
        if saw_checklist && sequence.is_some() {
            self.codex_checklist_seq = sequence;
        }
    }

    pub fn live_user_entry(&mut self, entry: &Value, now: Instant) {
        if entry["role"] != "user" {
            return;
        }
        let Some(turn) = entry["turn"].as_u64() else {
            return;
        };
        for block in entry["content"].as_array().into_iter().flatten() {
            if let Some(text) = block["text"].as_str().filter(|_| block["type"] == "text") {
                if self.live_user_turn.replace(turn) == Some(turn) {
                    self.add(Item::User(text.trim_end().to_owned()), now);
                }
            }
        }
    }

    /// The conversation of a past session as `harness_transcript` gives it: the user's
    /// messages too, which a live session shows from the moment they are sent. Each turn
    /// is headed by `head`, when it is known.
    pub fn history(&mut self, entries: &Value, head: Option<Head>) {
        let now = Instant::now();
        let mut last_turn = None;
        for entry in entries.as_array().into_iter().flatten() {
            let role = entry["role"].as_str().unwrap_or_default();
            for block in entry["content"].as_array().into_iter().flatten() {
                match (role, block["type"].as_str(), block["text"].as_str()) {
                    ("user", Some("text"), Some(text)) => {
                        // The list of attached files is the harness's, not the user's words.
                        let said = super::sessions::said(text);
                        self.push(Item::User(said.trim_end().to_owned()));
                        self.stamp(self.items.len() - 1, entry["tsMs"].as_i64());
                        let turn = entry["turn"].as_u64();
                        if turn.is_none() || turn != last_turn {
                            if let Some(head) = &head {
                                self.begin_turn(head.clone());
                            }
                        }
                        last_turn = turn;
                    }
                    _ => self.block(role, block, entry, now),
                }
            }
        }
        self.settle();
    }

    fn block(&mut self, role: &str, block: &Value, entry: &Value, now: Instant) {
        let text = |key: &str| block[key].as_str().unwrap_or_default().to_owned();
        match (block["type"].as_str().unwrap_or_default(), role) {
            // The user's own message is on the screen since they sent it: the journal
            // gives it its time.
            ("text", "user") => {
                if let Some(at) = self
                    .items
                    .iter()
                    .rposition(|item| matches!(item, Item::User(_)))
                {
                    self.stamp(at, entry["tsMs"].as_i64());
                }
            }
            ("text", "system") => self.add(Item::Notice(text("text")), now),
            ("text", _) => {
                let live = |item: &Item| matches!(item, Item::Assistant { live: true, .. });
                let at = match self.items.iter().rposition(live) {
                    Some(at) => {
                        let committed = text("text");
                        // A burst comes just before its message: when the message continues the
                        // text received, its reveal goes on where it was, its new end due like
                        // a delta's. Otherwise it is shown whole.
                        let so_far = self.live_text(at).unwrap_or_default();
                        let (received, continues) =
                            (so_far.len(), committed.starts_with(so_far));
                        let reveal = self.reveals.iter_mut().find(|reveal| reveal.at == at);
                        match reveal {
                            Some(reveal) if continues => {
                                if committed.len() > received {
                                    reveal.marks.push_back((committed.len(), now));
                                    let count = committed[received..].chars().count();
                                    reveal.came.push_back((now, count));
                                }
                                self.forget_lines(at);
                            }
                            _ => self.changed(at),
                        }
                        self.items[at] = Item::Assistant {
                            text: committed,
                            live: false,
                        };
                        at
                    }
                    None => {
                        self.add(
                            Item::Assistant {
                                text: text("text"),
                                live: false,
                            },
                            now,
                        );
                        self.items.len() - 1
                    }
                };
                self.stamp(at, entry["tsMs"].as_i64());
            }
            // The plan was previewed as the text being written: it takes its place.
            ("plan", _) => {
                let live = |item: &Item| matches!(item, Item::Assistant { live: true, .. });
                match self.items.iter().rposition(live) {
                    Some(at) => {
                        self.items[at] = Item::Plan(text("text"));
                        self.changed(at);
                    }
                    None => self.add(Item::Plan(text("text")), now),
                }
            }
            ("reasoning", _) => {
                let live =
                    |item: &Item| matches!(item, Item::Reasoning(Reasoning { live: true, .. }));
                match self.items.iter().rposition(live) {
                    Some(at) => {
                        if let Item::Reasoning(reasoning) = &mut self.items[at] {
                            reasoning.text = text("text");
                            reasoning.live = false;
                        }
                        self.changed(at);
                    }
                    // Committed without deltas: nothing says how long it took.
                    None => self.add(
                        Item::Reasoning(Reasoning {
                            text: text("text"),
                            live: false,
                            family: self.family,
                            since: None,
                            took: None,
                        }),
                        now,
                    ),
                }
            }
            ("tool_use", _) => {
                let name = text("name");
                let input = &block["input"];
                let command = input["command"].as_str().filter(|_| name == USER_SHELL);
                let web = self.family == Family::Grok && Kind::of(&name) == Kind::Web;
                let language = if command.is_some() {
                    "sh"
                } else {
                    input_language(&name, input)
                };
                // Code that searches the web, fetches pages or calls one helper of the
                // harness is a step named for it; any other code says its telling line.
                let code = input["code"].as_str();
                // What the model says the cell does comes before what its code lets guess;
                // a web step keeps its name, which its count of results goes with.
                let title = input["title"].as_str().map(str::trim).unwrap_or_default();
                let (name, target) = match (code.and_then(code_call), title) {
                    (Some((web @ ("web_search" | "fetch"), target)), _) => (web.to_owned(), target),
                    (Some((name, target)), "") => (name.to_owned(), target),
                    (None, "") => (name, code.map_or_else(|| target_of(input), code_line)),
                    (_, title) => (name, title.to_owned()),
                };
                let todos = todos_of(&name, input);
                self.add(
                    Item::Tool(Tool {
                        id: text("id"),
                        language,
                        target,
                        input: command.map_or_else(|| input_text(input), str::to_owned),
                        name,
                        status: None,
                        output: String::new(),
                        error: None,
                        started: Some(now),
                        took: None,
                        agents: Vec::new(),
                        web,
                        todos,
                    }),
                    now,
                );
            }
            ("tool_result", _) => {
                let id = text("toolUseId");
                let call = |item: &Item| matches!(item, Item::Tool(tool) if tool.id == id);
                let at = match self.items.iter().rposition(call) {
                    Some(at) => at,
                    None => {
                        self.add(
                            Item::Tool(Tool {
                                id: id.clone(),
                                name: tr!("tool", "outil").to_owned(),
                                input: String::new(),
                                language: "",
                                target: String::new(),
                                status: None,
                                output: String::new(),
                                error: None,
                                started: None,
                                took: None,
                                agents: Vec::new(),
                                web: false,
                                todos: Vec::new(),
                            }),
                            now,
                        );
                        self.items.len() - 1
                    }
                };
                if let Item::Tool(tool) = &mut self.items[at] {
                    // A task list the engine set, and only once it took it: a refused one,
                    // an empty one included, is no list of the session.
                    if tool.name == TODO_WRITE && text("status") == "ok" {
                        self.todos = tool.todos.clone();
                    }
                    tool.status = Some(text("status"));
                    tool.output = text("output");
                    tool.error = block["error"].as_str().map(str::to_owned);
                    tool.took = tool
                        .started
                        .map(|started| now.saturating_duration_since(started));
                }
                self.changed(at);
            }
            ("notice", _) if text("kind").ends_with(".rate_limit") => {
                let said = text("text");
                self.limit = Some(said.strip_prefix("rate limit ").unwrap_or(&said).to_owned());
            }
            // The harness names the mode by its id (`permission mode: full, kernel
            // restarted`): said here in orcli's words, `full` being `yolo`.
            ("notice", _) if text("kind") == "task.mode_changed" => {
                let said = text("text");
                let rest = said.strip_prefix("permission mode: ").unwrap_or(&said);
                let (mode, restarted) = match rest.strip_suffix(", kernel restarted") {
                    Some(mode) => (mode, true),
                    None => (rest, false),
                };
                let mode = match mode {
                    "full" => "yolo",
                    mode => mode,
                };
                // Why the kernel restarted is for a diagnosis (`--debug`), not for every session.
                let debug = crate::trace::active().is_some();
                let line = mode_line(mode, restarted && debug);
                self.add(Item::Info(line), now);
            }
            // A change of engine, a reopened task and the skills loaded, said in
            // orcli's words, short: the harness's raw text when it does not parse.
            ("notice", _) if text("kind") == "task.engine_changed" => {
                let said = text("text");
                self.add(Item::Info(engine_change_line(&said).unwrap_or(said)), now);
            }
            ("notice", _) if text("kind") == "task.reopened" => self.add(
                Item::Info(
                    tr!(
                        "session resumed: new Python kernel, the engine starts from a summary of the earlier turns",
                        "session reprise : nouveau noyau Python, le moteur repart d’un résumé des tours précédents"
                    )
                    .to_owned(),
                ),
                now,
            ),
            ("notice", _) if text("kind") == "skills.loaded" => {
                let said = text("text");
                match skills_line(&said) {
                    Some(line) => self.add(Item::Info(line), now),
                    None => self.add(Item::Notice(said), now),
                }
            }
            // The harness says it in French: said here in the language of the interface.
            ("notice", _) if text("kind") == "cache.miss" => {
                let said = text("text");
                self.add(Item::Notice(cache_miss(&said).unwrap_or(said)), now);
            }
            ("notice", _)
                if matches!(
                    block["kind"].as_str(),
                    Some(
                        "runtime.compacted" | "engine.claude.compacted" | "engine.codex.compacted"
                    )
                ) =>
            {
                let summary = if block["kind"] == "runtime.compacted" {
                    String::new()
                } else {
                    text("text")
                };
                self.add(
                    Item::Compacted {
                        seq: entry["seq"].as_i64(),
                        summary,
                        before: None,
                        after: None,
                    },
                    now,
                );
            }
            ("notice", _) if block["kind"] == "runtime.compaction_started" => {}
            // A failed turn is a failure: red, the harness's text as received.
            ("notice", _) if block["kind"] == "turn.failed" => {
                self.add(Item::Error(text("text")), now)
            }
            ("notice", _) => self.add(Item::Notice(text("text")), now),
            ("agent", _) => {
                let what = [text("title"), text("text")]
                    .into_iter()
                    .find(|part| !part.is_empty())
                    .unwrap_or_default();
                let name = [text("title"), text("agent"), text("engine")]
                    .into_iter()
                    .find(|part| !part.is_empty())
                    .unwrap_or_else(|| tr!("agent", "agent").to_owned());
                let said = match text("text") {
                    said if said.trim().is_empty() => what,
                    said => said,
                };
                let step = AgentStep {
                    id: text("agentId"),
                    step: text("step"),
                    turn: entry["turn"].as_u64(),
                    name,
                    engine: text("engine"),
                    text: said.trim().to_owned(),
                    ok: block["ok"].as_bool(),
                };
                self.agent(step, now);
            }
            _ => {}
        }
    }

    pub fn update_compactions(&mut self, events: &Value) {
        let payloads: std::collections::HashMap<_, _> = events
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|event| Some((event["seq"].as_i64()?, &event["payload"])))
            .collect();
        let mut changed = Vec::new();
        for (index, item) in self.items.iter_mut().enumerate() {
            let Item::Compacted {
                seq: Some(seq),
                summary,
                before,
                after,
            } = item
            else {
                continue;
            };
            let Some(payload) = payloads.get(seq) else {
                continue;
            };
            if let Some(text) = payload["summary"].as_str() {
                *summary = text.to_owned();
            }
            *before = payload["preTokens"].as_u64();
            *after = payload["postTokens"].as_u64();
            changed.push(index);
        }
        for index in changed {
            self.forget_lines(index);
        }
    }

    /// A step of a sub-agent: under the `delegate` call of the turn that started it, else
    /// with the steps before it.
    fn agent(&mut self, step: AgentStep, now: Instant) {
        let turn = self
            .items
            .iter()
            .rposition(|item| matches!(item, Item::User(_)))
            .map_or(0, |at| at + 1);
        let delegate = |item: &Item| matches!(item, Item::Tool(tool) if Kind::of(&tool.name) == Kind::Delegate);
        if let Some(at) = self.items[turn..].iter().rposition(delegate) {
            let at = turn + at;
            if let Item::Tool(tool) = &mut self.items[at] {
                tool.agents.push(step);
            }
            return self.forget_lines(at);
        }
        let last = self.items.len().checked_sub(1);
        if let Some(Item::Agents(steps)) = self.items.last_mut() {
            steps.push(step);
            if let Some(at) = last {
                self.forget_lines(at);
            }
            return;
        }
        self.add(Item::Agents(vec![step]), now);
    }

    pub fn agent_steps(&self) -> impl Iterator<Item = &AgentStep> {
        self.items.iter().flat_map(|item| {
            match item {
                Item::Tool(tool) => tool.agents.as_slice(),
                Item::Agents(steps) => steps.as_slice(),
                _ => &[],
            }
            .iter()
        })
    }

    /// The names a `$` mention may take; the messages are drawn again when they change.
    pub fn set_mentions(&mut self, names: Vec<String>) {
        if self.mentions != names {
            self.mentions = names;
            self.cache.get_mut().clear();
        }
    }

    /// The turn ended: nothing is being written any more, a reasoning's time ends, and a
    /// tool without a result did not return. What was written goes on being revealed at
    /// its pace: a burst that came just before the end does not appear at once.
    pub fn settle(&mut self) {
        self.close_thinking(Instant::now());
        self.head = None;
        self.cache.get_mut().clear();
        for item in &mut self.items {
            match item {
                Item::Assistant { live, .. } | Item::Reasoning(Reasoning { live, .. }) => {
                    *live = false
                }
                Item::Tool(tool) if tool.status.is_none() => {
                    tool.status = Some("no_result".to_owned())
                }
                _ => {}
            }
        }
    }

    /// What the lines of the item at `at` are drawn from.
    fn key(&self, at: usize, width: usize, expanded: bool) -> Key {
        let tick = self.tick.get() as u64;
        let millis = |took: Option<Duration>| took.map_or(0, |took| took.as_millis() as u64 + 1);
        let steps_len = |steps: &[AgentStep]| {
            steps
                .iter()
                .map(|step| (step.text.len() + step.step.len() + 1) as u64)
                .sum::<u64>()
        };
        let (len, more, flags, clock) = match &self.items[at] {
            Item::User(text)
            | Item::Notice(text)
            | Item::Error(text)
            | Item::Info(text)
            | Item::Plan(text) => (text.len() as u64, 0, 0, 0),
            Item::Compacted {
                summary,
                before,
                after,
                ..
            } => (
                summary.len() as u64,
                before.unwrap_or(0),
                after.unwrap_or(0),
                0,
            ),
            Item::Head(head) => (
                (head.engine.len() + head.model.len()) as u64,
                head.effort
                    .as_ref()
                    .map_or(0, |effort| effort.len() as u64 + 1),
                0,
                0,
            ),
            Item::Assistant { text, live } => (text.len() as u64, 0, u64::from(*live), 0),
            Item::Reasoning(reasoning) => {
                let thinking = reasoning.thinking();
                let clock = match reasoning.since.filter(|_| thinking) {
                    Some(since) => (tick << 20) | since.elapsed().as_secs(),
                    None => 0,
                };
                (
                    reasoning.text.len() as u64,
                    millis(reasoning.took),
                    u64::from(reasoning.live) | (u64::from(thinking) << 1),
                    clock,
                )
            }
            Item::Tool(tool) => {
                let running = tool.status.is_none() || agents_running(&tool.agents);
                (
                    (tool.input.len() + tool.name.len()) as u64,
                    (tool.output.len() + tool.error.as_ref().map_or(0, |error| error.len() + 1))
                        as u64
                        + (steps_len(&tool.agents) << 24),
                    match tool.status.as_deref() {
                        None => 0,
                        Some("ok") => 1,
                        Some(_) => 2,
                    } | (millis(tool.took) << 2),
                    // Nothing of a step moves while it runs: the status line spins.
                    u64::from(running),
                )
            }
            Item::Agents(steps) => (
                steps.len() as u64,
                steps_len(steps),
                0,
                u64::from(agents_running(steps)),
            ),
            Item::Footer(footer) => (
                footer.tokens.map_or(0, |tokens| tokens + 1),
                footer.usd.map_or(0, |usd| usd.to_bits()),
                footer.outcome as u64 | ((footer.tools as u64) << 2),
                footer.took.as_secs(),
            ),
        };
        Key {
            width,
            open: self.open(at, expanded),
            full_output: self.full_output.contains(&at),
            search_revision: match self.items[at] {
                Item::User(_) | Item::Assistant { .. } => self.search_revision,
                _ => 0,
            },
            english: i18n::lang() == Lang::En,
            palette: theme::current(),
            shown: self.shown(at),
            len,
            more,
            flags,
            clock,
            stamp: self.stamps.get(&at).copied().filter(|_| !self.hide_times),
        }
    }

    /// Each item's lines, drawn again only where they changed.
    fn draw_items(&self, width: usize, expanded: bool) {
        let mut cache = self.cache.borrow_mut();
        cache.resize_with(self.items.len(), || None);
        let tick = self.tick.get();
        for (at, slot) in cache.iter_mut().enumerate() {
            let key = self.key(at, width, expanded);
            if slot.as_ref().is_some_and(|drawn| drawn.key == key) {
                continue;
            }
            let mut lines = Vec::new();
            let look = Look {
                width: width.max(8),
                open: key.open,
                full_output: key.full_output,
                tick,
                mentions: &self.mentions,
                time: key.stamp.and_then(clock),
            };
            let mut links = Vec::new();
            let mut buttons = Vec::new();
            let mut search = Matcher {
                needle: &self.needle,
                hits: Vec::new(),
            };
            let matcher = (!search.needle.is_empty()).then_some(&mut search);
            let more_output = item_lines(
                &self.items[at],
                key.shown,
                &look,
                &mut lines,
                (&mut links, &mut buttons),
                matcher,
            );
            *slot = Some(Drawn {
                key,
                lines,
                links,
                buttons,
                more_output,
                hits: search.hits,
            });
        }
    }

    /// Each item's extent, including its leading blank and any exploration summary.
    pub fn rows(&self, width: usize, expanded: bool) -> Rows {
        self.draw_items(width, expanded);
        let mut rows = Rows::default();
        let cache = self.cache.borrow();
        let mut group_end = 0;
        let mut collapsed = None;
        let waiting = self.pending();
        for (at, item) in self.items.iter().enumerate() {
            let start = rows.total;
            let previous = at.checked_sub(1).map(|before| &self.items[before]);
            // Steps in a row follow each other, unless one of them shows more than its row.
            let tall = |at: usize| {
                cache[at]
                    .as_ref()
                    .is_some_and(|drawn| drawn.lines.len() > 1)
            };
            let blank = separated(previous, item)
                || (item.is_step()
                    && previous.is_some_and(Item::is_step)
                    && (tall(at) || tall(at - 1)));
            let mut exploration = None;
            let mut hidden_by = collapsed;
            if at >= group_end {
                collapsed = None;
                hidden_by = None;
                let mut run = Group::default();
                // Detailed: no group; grouped: two steps that read, searched, listed,
                // edited or ran; compact: two steps of any kind.
                let (any, least) = match self.density {
                    Density::Detailed => (false, usize::MAX),
                    Density::Grouped => (false, 2),
                    Density::Compact => (true, 2),
                };
                let len = self.items[at..]
                    .iter()
                    .enumerate()
                    .take_while(|(offset, item)| {
                        least != usize::MAX
                            && run.count(item, any, || self.changed_lines(at + offset))
                    })
                    .count();
                if len >= least {
                    group_end = at + len;
                    run.open = expanded != self.exploration_toggled.contains(&at);
                    collapsed = (!run.open).then_some(at);
                    exploration = Some(run);
                }
            }
            // The footer waits for the answer above it to be revealed whole (#175).
            let held = waiting && matches!(item, Item::Footer(_));
            if hidden_by.is_none() && !held {
                rows.total += usize::from(blank) + usize::from(exploration.is_some());
                if collapsed.is_none() {
                    rows.total += cache[at].as_ref().map_or(0, |drawn| drawn.lines.len());
                }
            }
            rows.items.push(ItemRows {
                range: start..rows.total,
                blank,
                exploration,
                hidden_by,
            });
        }
        rows
    }

    /// The visible rows with their click actions, links and the buttons of their blocks.
    pub fn window(&self, rows: &Rows, first: usize, take: usize) -> Window {
        let mut window = Window::default();
        let cache = self.cache.borrow();
        let start = rows.items.partition_point(|item| item.range.end <= first);
        let end = first.saturating_add(take);
        for (at, item) in rows.items.iter().enumerate().skip(start) {
            if item.range.start >= end {
                break;
            }
            if item.range.is_empty() {
                continue;
            }
            let Some(drawn) = &cache[at] else {
                continue;
            };
            let mut body = item.range.start;
            if item.blank {
                if body >= first {
                    window.lines.push(Line::default());
                    window.actions.push(None);
                }
                body += 1;
            }
            if let Some(group) = &item.exploration {
                if (first..end).contains(&body) {
                    window.lines.push(group.line(drawn.key.width));
                    window.actions.push(Some(Action::Exploration(at)));
                }
                body += 1;
                if !group.open {
                    continue;
                }
            }
            let step = self.items[at].is_step();
            let opens = step
                || matches!(&self.items[at], Item::Reasoning(r) if !r.thinking())
                || matches!(&self.items[at], Item::Compacted { .. });
            let from = first.saturating_sub(body);
            let to = end.saturating_sub(body).min(drawn.lines.len());
            if from < to && drawn.more_output.is_some() {
                window.more_output = Some(at);
            }
            for (row, line) in drawn.lines.iter().enumerate().take(to).skip(from) {
                let action = if opens && row == 0 {
                    Some(Action::Item(at))
                } else if drawn.more_output == Some(row) {
                    Some(Action::Output(at))
                } else {
                    None
                };
                let here = drawn.links.iter().filter(|link| link.row == row);
                window.links.extend(here.map(|link| Link {
                    row: body + row - first,
                    ..link.clone()
                }));
                let here = drawn.buttons.iter().filter(|button| button.row == row);
                window.buttons.extend(here.map(|button| Button {
                    row: body + row - first,
                    ..button.clone()
                }));
                window.lines.push(line.clone());
                window.actions.push(action);
            }
        }
        window
    }

    /// What the keyboard can focus, in the order of the conversation, with the rows each
    /// takes (its blank row before it left out): the messages, answers, plans, reasonings
    /// and steps on screen, and the `◈` row of a group. A step a closed group hides is not
    /// one; an open group's steps are, under its row.
    pub fn units(&self, rows: &Rows) -> Vec<Unit> {
        let mut units = Vec::new();
        for (at, item_rows) in rows.items.iter().enumerate() {
            if item_rows.hidden_by.is_some() {
                continue;
            }
            let mut body = item_rows.range.start + usize::from(item_rows.blank);
            if let Some(group) = &item_rows.exploration {
                units.push(Unit {
                    target: Target::Group(at),
                    rows: body..body + 1,
                });
                body += 1;
                if !group.open {
                    continue;
                }
            }
            let focusable = match &self.items[at] {
                Item::User(_)
                | Item::Plan(_)
                | Item::Reasoning(_)
                | Item::Tool(_)
                | Item::Agents(_)
                | Item::Compacted { .. } => true,
                Item::Assistant { text, .. } => !text.trim().is_empty(),
                _ => false,
            };
            if focusable && body < item_rows.range.end {
                units.push(Unit {
                    target: Target::Item(at),
                    rows: body..item_rows.range.end,
                });
            }
        }
        units
    }

    /// What Enter on `target` does when it is not a message: a step, a reasoning or a
    /// summary opens or closes as a click on its row does; a group shows or hides its steps.
    pub fn toggle_target(&mut self, target: Target) {
        match target {
            Target::Group(at) => self.act(Action::Exploration(at)),
            Target::Item(at) => self.act(Action::Item(at)),
        }
    }

    /// The text `target` quotes: a message, an answer or a plan as written, a reasoning's
    /// text, a step's name and what it acted on, a group's row.
    pub fn quoted(&self, target: Target, rows: &Rows) -> Option<String> {
        let text = match (target, self.items.get(target.item())?) {
            (Target::Group(_), _) => {
                let group = rows.items.get(target.item())?.exploration.as_ref()?;
                let line = group.line(usize::MAX);
                let text: String = line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                text.trim().trim_end_matches(['›', '▾']).trim().to_owned()
            }
            (_, Item::User(text) | Item::Plan(text)) => text.clone(),
            (_, Item::Assistant { text, .. }) => text.clone(),
            (_, Item::Reasoning(reasoning)) => reasoning.text.clone(),
            (_, Item::Tool(tool)) => match tool.target.is_empty() {
                true => tool.name.clone(),
                false => format!("{} {}", tool.name, tool.target),
            },
            (_, Item::Compacted { summary, .. }) => summary.clone(),
            _ => return None,
        };
        Some(text).filter(|text| !text.trim().is_empty())
    }

    /// Every item as lines `width` columns wide.
    #[cfg(test)]
    pub fn lines(&self, width: usize, expanded: bool) -> Vec<Line<'static>> {
        self.window(&self.rows(width, expanded), 0, usize::MAX)
            .lines
    }
}

/// The columns of the thinking orb.
const ORB_COLUMNS: usize = 4;

/// Whether one of the sub-agents of `steps` has not finished.
fn agents_running(steps: &[AgentStep]) -> bool {
    let mut ids: Vec<&str> = steps.iter().map(|step| step.id.as_str()).collect();
    ids.dedup();
    ids.iter().any(|id| {
        !steps
            .iter()
            .any(|step| step.id == *id && step.step == "finished")
    })
}

/// How an item is drawn: its width, whether it shows all it holds, the spinner's frame,
/// the names a `$` mention takes.
struct Look<'a> {
    width: usize,
    open: bool,
    full_output: bool,
    tick: usize,
    mentions: &'a [String],
    /// When the message was written, as it reads (`12:26 PM`), when it is known and shown.
    time: Option<String>,
}

/// `text` wrapped, each line after `prefix`; at most `limit` lines, then the count left out.
fn excerpt(
    text: &str,
    prefix: &str,
    width: usize,
    limit: usize,
    style: Style,
    lines: &mut Vec<Line<'static>>,
) {
    let text = text.trim_end();
    if text.is_empty() {
        return;
    }
    let wrapped = wrap(text, width.saturating_sub(text_width(prefix)));
    for line in wrapped.iter().take(limit) {
        lines.push(Line::from(vec![
            Span::styled(prefix.to_owned(), theme::fg(FAINT)),
            Span::styled(line.clone(), style),
        ]));
    }
    if wrapped.len() > limit {
        lines.push(Line::from(vec![
            Span::styled(prefix.to_owned(), theme::fg(FAINT)),
            Span::styled(
                {
                    let left = wrapped.len() - limit;
                    trf!(
                        "… {left} more line(s) (ctrl+o)",
                        "… {left} ligne(s) de plus (ctrl+o)"
                    )
                },
                theme::fg(FAINT),
            ),
        ]));
    }
}

/// Columns before the text of a user's message: the block's margin, then `❯ `.
const PROMPT: usize = 5;
/// Columns before a step's `◆` and the other rows of the conversation, as Grok's: under the
/// `❯` of a message, the answer's prose starting there too.
const STEP: usize = 3;
/// A live or failed block's bar and the columns after it: `┃  `, its content under the
/// steps'.
const BAR: usize = 3;

/// The time of a message at the right of its first row: two columns before the edge, as
/// Grok's, when the row leaves room for it.
fn with_time(line: &mut Line<'static>, time: &str, width: usize, style: Style) {
    let used = line.width();
    let end = used + 2 + text_width(time) + 2;
    if end > width {
        return;
    }
    line.spans
        .push(Span::styled(" ".repeat(width - end + 2), style));
    line.spans
        .push(Span::styled(time.to_owned(), style.fg(theme::color(HINT))));
    line.spans.push(Span::styled("  ", style));
}

/// The user's message, as Grok shows it: a raised block across the conversation, a blank
/// row above and below it, `❯ ` then the text in `STRONG` (its placeholders and mentions in
/// blue) within the reading column, and the time it was sent at the right of its first row.
fn bubble(
    text: &str,
    look: &Look,
    lines: &mut Vec<Line<'static>>,
    mut search: Option<&mut Matcher<'_>>,
) {
    let width = look.width;
    let surface = theme::on_surface(STRONG);
    let time = look.time.as_deref().unwrap_or_default();
    let tail = match time.is_empty() {
        true => 0,
        false => text_width(time) + 4,
    };
    let room = width.saturating_sub(PROMPT + tail).clamp(1, MEASURE);
    let filled = |mut line: Line<'static>| {
        let free = width.saturating_sub(line.width());
        line.spans.push(Span::styled(" ".repeat(free), surface));
        line
    };
    lines.push(filled(Line::default()));
    let mut first = true;
    for raw in text.split('\n') {
        let wrapped = wrap(raw, room);
        if let Some(search) = search.as_deref_mut() {
            let start = lines.len();
            search.record(
                &raw.trim_end_matches('\r').replace('\t', "    "),
                wrapped.iter().enumerate().map(|(row, part)| {
                    let body = part.trim_start_matches(' ');
                    (start + row, PROMPT + part.len() - body.len(), body)
                }),
            );
        }
        for row in wrapped {
            let lead = if first { "   ❯ " } else { "     " };
            let mut spans = vec![Span::styled(lead, theme::on_surface(TEXT))];
            spans.extend(super::paste::spans(
                &row,
                surface,
                theme::on_surface(BLUE),
                look.mentions,
            ));
            let mut line = Line::from(spans);
            if first && !time.is_empty() {
                with_time(&mut line, time, width, surface);
            }
            lines.push(filled(line));
            first = false;
        }
    }
    lines.push(filled(Line::default()));
}

/// `◆ GPT-6.2-Sol · high`: the mark and the model in the engine's colour, the effort after
/// it. A past turn, whose model is not journaled, and one sent before the model list was
/// read (`…`) name the engine instead.
fn head_line(head: &Head, width: usize) -> Line<'static> {
    let color = head.family.color();
    let lead = match head.model.as_str() {
        "" | "…" => &head.engine,
        model => model,
    };
    let rest = match head.effort.as_deref() {
        Some(effort) if !effort.is_empty() => format!(" · {effort}"),
        _ => String::new(),
    };
    let lead = truncate(lead, width.saturating_sub(5));
    let room = width.saturating_sub(5 + text_width(&lead));
    Line::from(vec![
        Span::styled("   ◆ ", theme::fg(color)),
        Span::styled(lead, theme::bold(color)),
        Span::styled(truncate(&rest, room), theme::fg(MUTED)),
    ])
}

/// The word of a reasoning and what follows it: Codex reasons, the others think;
/// `Thought` then ` for 2.5s` once it is done.
fn reasoning_label(reasoning: &Reasoning) -> (String, String) {
    let codex = reasoning.family == Family::Codex;
    if reasoning.thinking() {
        let word = match codex {
            true => tr!("Reasoning…", "Raisonnement…"),
            false => tr!("Thinking…", "Réflexion…"),
        };
        return (word.to_owned(), String::new());
    }
    let word = match codex {
        true => tr!("Reasoned", "Raisonnement"),
        false => tr!("Thought", "Réflexion"),
    };
    let rest = match reasoning.took.map(|took| duration(took, true)) {
        Some(took) => trf!(" for {took}", " : {took}"),
        None => String::new(),
    };
    (word.to_owned(), rest)
}

/// While the model reasons, as Grok's live block: behind a `┃` bar, the orb then `◆
/// Thinking… 4s`, then the last lines of what it thinks (`…` before them when earlier
/// ones are left out); then one row, `◆ Thought for 2.5s`, that opens on its text.
fn reasoning_lines(reasoning: &Reasoning, text: &str, look: &Look, lines: &mut Vec<Line<'static>>) {
    let (word, rest) = reasoning_label(reasoning);
    if reasoning.thinking() {
        let seconds = reasoning
            .since
            .map_or(Duration::ZERO, |since| since.elapsed());
        // The orb turns at the left of the label and of the first line of what it thinks;
        // the other lines keep its indent.
        let orb = super::orb::rows(look.tick, ORB_COLUMNS, 2);
        let color = theme::fg(reasoning.family.color());
        let bar = || Span::styled("┃  ", theme::fg(FAINT));
        let beside = |at: usize| match orb.get(at) {
            Some(row) => Span::styled(format!("{row}  "), color),
            None => Span::raw(" ".repeat(ORB_COLUMNS + 2)),
        };
        lines.push(Line::from(vec![
            bar(),
            beside(0),
            Span::styled("◆ ", theme::fg(HINT)),
            Span::styled(word, theme::bold(HINT)),
            Span::styled(format!(" {}", duration(seconds, false)), theme::fg(HINT)),
        ]));
        let room = look.width.saturating_sub(ORB_COLUMNS + 5);
        let wrapped = wrap(text.trim_end(), room);
        let wrapped: Vec<&String> = wrapped.iter().filter(|line| !line.is_empty()).collect();
        let from = wrapped.len().saturating_sub(THINKING_LINES);
        let mut rows: Vec<Span<'static>> = Vec::new();
        if from > 0 {
            rows.push(Span::styled("…", theme::fg(HINT)));
        }
        rows.extend(
            wrapped[from..]
                .iter()
                .map(|line| Span::styled((*line).clone(), theme::fg(MUTED))),
        );
        if rows.is_empty() {
            rows.push(Span::raw(""));
        }
        for (at, row) in rows.into_iter().enumerate() {
            lines.push(Line::from(vec![bar(), beside(at + 1), row]));
        }
        return;
    }
    let arrow = if look.open { " ▾" } else { " ›" };
    lines.push(Line::from(vec![
        Span::styled("   ◆ ", theme::fg(HINT)),
        Span::styled(word, theme::bold(HINT)),
        Span::styled(rest, theme::fg(HINT)),
        Span::styled(arrow, theme::fg(FAINT)),
    ]));
    if look.open {
        let style = theme::fg(MUTED).add_modifier(Modifier::ITALIC);
        excerpt(text, "     │ ", look.width, EXPANDED, style, lines);
    }
}

/// The colour of a step's `◆`: `VIOLET` while it runs (Grok's live colour), `RED` once it
/// failed, `GREEN` for a command that succeeded (Grok's `Ran`), `TEXT` for an edit, `HINT`
/// for any other step that did.
fn mark_color(running: bool, ok: bool, kind: Kind) -> ratatui::style::Color {
    match (running, ok, kind) {
        (true, _, _) => VIOLET,
        (false, false, _) => RED,
        (false, true, Kind::Run) => GREEN,
        (false, true, Kind::Write) => TEXT,
        (false, true, _) => HINT,
    }
}

/// One step, as Grok's: `◆ name target` with the duration at the right edge, the target
/// cut to what fits; the same row while it runs, only its mark's colour differs.
fn step_row(
    indent: usize,
    mark: ratatui::style::Color,
    name: (&str, Style),
    target: (&str, Style),
    tail: &str,
    width: usize,
) -> Line<'static> {
    let mut spans = vec![
        Span::raw(" ".repeat(indent)),
        Span::styled("◆ ", theme::fg(mark)),
    ];
    let mut used = indent + 2;
    let tail_width = match tail.is_empty() {
        true => 0,
        false => text_width(tail) + 2,
    };
    // A name alone (a cell named by what it does) leaves the tail its room.
    let beside = match target.0.is_empty() {
        true => tail_width,
        false => 0,
    };
    let name_text = truncate(name.0, width.saturating_sub(used + 1 + beside));
    used += text_width(&name_text);
    spans.push(Span::styled(name_text, name.1));
    let room = width.saturating_sub(used + 1 + tail_width);
    if !target.0.is_empty() && room >= 4 {
        let shown = truncate(target.0, room);
        used += 1 + text_width(&shown);
        spans.push(Span::styled(format!(" {shown}"), target.1));
    }
    if !tail.is_empty() && used + tail_width <= width {
        let gap = width - used - text_width(tail);
        spans.push(Span::styled(
            format!("{}{tail}", " ".repeat(gap)),
            theme::fg(FAINT),
        ));
    }
    Line::from(spans)
}

/// What a step says at the right edge: what it brought back, then its time
/// (`6 results · 20s`).
fn step_tail(note: &str, took: Option<Duration>) -> String {
    let took = took.map(|took| duration(took, true)).unwrap_or_default();
    match (note.is_empty(), took.is_empty()) {
        (false, false) => format!("{note} · {took}"),
        _ => format!("{note}{took}"),
    }
}

/// The sub-agents of `steps`, one row each under their step (`indent` columns in), their
/// every step below them when `open`.
fn agent_rows(steps: &[AgentStep], indent: usize, look: &Look, lines: &mut Vec<Line<'static>>) {
    let mut ids: Vec<&str> = Vec::new();
    for step in steps {
        if !ids.contains(&step.id.as_str()) {
            ids.push(&step.id);
        }
    }
    for id in ids {
        let own: Vec<&AgentStep> = steps.iter().filter(|step| step.id == id).collect();
        let finished = own.iter().find(|step| step.step == "finished");
        let mark = mark_color(
            finished.is_none(),
            finished.is_none_or(|step| step.ok != Some(false)),
            Kind::Delegate,
        );
        let last = own.last().map(|step| step_said(step)).unwrap_or_default();
        let name = own
            .first()
            .map(|step| step.name.as_str())
            .unwrap_or_default();
        lines.push(step_row(
            indent,
            mark,
            (name, theme::fg(TEXT)),
            (&last, theme::fg(MUTED)),
            "",
            look.width,
        ));
        if look.open {
            for step in &own {
                lines.push(Line::from(vec![
                    Span::raw(" ".repeat(indent + 2)),
                    Span::styled("· ", theme::fg(FAINT)),
                    Span::styled(
                        truncate(&step_said(step), look.width.saturating_sub(indent + 4)),
                        theme::fg(MUTED),
                    ),
                ]));
            }
        }
    }
}

/// `cell: print(1)`: a step of a sub-agent and what it says, in the interface's language.
pub fn agent_step_label(step: &AgentStep) -> &str {
    match step.step.as_str() {
        "started" => tr!("started", "démarré"),
        "cell" => tr!("cell", "cellule"),
        "output" => tr!("output", "sortie"),
        "message" => tr!("message", "message"),
        "finished" => tr!("finished", "terminé"),
        other => other,
    }
}

pub fn step_said(step: &AgentStep) -> String {
    let what = agent_step_label(step);
    match step.text.lines().next() {
        None => what.to_owned(),
        Some(text) => format!("{what}: {}", text.trim()),
    }
}

pub fn agent_state(finished: Option<&AgentStep>) -> &'static str {
    match finished.map(|step| step.ok) {
        Some(Some(false)) => tr!("failed", "en échec"),
        Some(_) => tr!("done", "terminé"),
        None => tr!("running", "en cours"),
    }
}

/// The results of a web search under its step: each one's rank, title and host.
fn result_rows(
    found: &[(String, String)],
    from: usize,
    width: usize,
    lines: &mut Vec<Line<'static>>,
    links: &mut Vec<Link>,
) {
    for (at, (title, url)) in found.iter().enumerate() {
        let host = host_of(url);
        let rank = format!("       {:>2} ", from + at + 1);
        let room = width.saturating_sub(text_width(&rank) + text_width(host) + 2);
        let row = Line::from(vec![
            Span::styled(rank.clone(), theme::fg(FAINT)),
            Span::styled(truncate(title.trim(), room.max(8)), theme::fg(TEXT)),
            Span::styled(format!("  {host}"), theme::fg(LINK)),
        ]);
        // Its title and its host lead to the page.
        if url.starts_with("http://") || url.starts_with("https://") {
            links.push(Link {
                row: lines.len(),
                from: text_width(&rank),
                to: row.width(),
                url: url.clone(),
            });
        }
        lines.push(row);
    }
}

/// `text` on a labelled panel `indent` columns in, at most [`EXPANDED`] of its lines.
fn tool_panel(
    label: &str,
    language: &str,
    text: &str,
    plain: ratatui::style::Color,
    width: usize,
    indent: usize,
    lines: &mut Vec<Line<'static>>,
) {
    let limit = EXPANDED;
    let text = text.trim_end();
    if text.is_empty() {
        return;
    }
    let rows: Vec<&str> = text
        .split('\n')
        .map(|row| row.trim_end_matches('\r'))
        .collect();
    let shown = &rows[..rows.len().min(limit)];
    super::code::panel(label, language, shown, width, indent, plain, lines);
    if rows.len() > shown.len() {
        lines.push(gap_row(rows.len() - shown.len(), width, indent, None));
    }
}

/// `… +12 lines`, `indent` columns in, in `HINT` (on `background` across the rest of the
/// row when there is one).
fn gap_row(
    hidden: usize,
    width: usize,
    indent: usize,
    background: Option<ratatui::style::Color>,
) -> Line<'static> {
    let label = match hidden {
        1 => tr!("… +1 line", "… +1 ligne").to_owned(),
        _ => trf!("… +{hidden} lines", "… +{hidden} lignes"),
    };
    let room = width.saturating_sub(indent);
    let label = truncate(&label, room);
    let style = match background {
        Some(background) => theme::fg(HINT).bg(theme::color(background)),
        None => theme::fg(HINT),
    };
    let label = match background {
        Some(_) => super::wrap::pad(&label, room),
        None => label,
    };
    Line::from(vec![
        Span::raw(" ".repeat(indent)),
        Span::styled(label, style),
    ])
}

/// A step's output on the code panel from `indent` on, across the rest of the row, in
/// `STRONG`: when it is long and not `full`, its first `head` and last `tail` lines around
/// `… +N lines`, whose row comes back (a click on it shows the whole output).
fn output_rows(
    rows: &[&str],
    width: usize,
    indent: usize,
    full: bool,
    (head, tail): (usize, usize),
    lines: &mut Vec<Line<'static>>,
) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    let room = width.saturating_sub(indent).max(1);
    let draw = |part: &[&str], lines: &mut Vec<Line<'static>>| {
        for rows in super::code::line_rows(part, "", STRONG, room, Some(theme::PANEL)) {
            for row in rows {
                let used: usize = row.iter().map(Span::width).sum();
                let mut spans = vec![Span::raw(" ".repeat(indent))];
                spans.extend(row);
                spans.push(Span::styled(
                    " ".repeat(room.saturating_sub(used)),
                    theme::on_panel(STRONG),
                ));
                lines.push(Line::from(spans));
            }
        }
    };
    if full || rows.len() <= head + tail + 1 {
        draw(rows, lines);
        return None;
    }
    draw(&rows[..head], lines);
    let gap = lines.len();
    lines.push(gap_row(
        rows.len() - head - tail,
        width,
        indent,
        Some(theme::PANEL),
    ));
    draw(&rows[rows.len() - tail..], lines);
    Some(gap)
}

/// The exit code a failed command reports in its error or its output (`exit code 1`,
/// `Exit status 2`, `exited with code 3`).
fn exit_code(tool: &Tool) -> Option<i64> {
    let texts = [
        tool.error.as_deref().unwrap_or_default(),
        tool.output.as_str(),
    ];
    texts.iter().flat_map(|text| text.lines()).find_map(|line| {
        let line = line.to_ascii_lowercase();
        [
            "exit code ",
            "exit status ",
            "exited with code ",
            "exit code: ",
        ]
        .iter()
        .find_map(|mark| {
            let rest = &line[line.find(mark)? + mark.len()..];
            let digits: String = rest
                .chars()
                .take_while(|ch| ch.is_ascii_digit() || *ch == '-')
                .collect();
            digits.parse().ok()
        })
    })
}

/// Why a step failed, in words, when it says nothing itself.
fn failure(status: &str) -> String {
    match status {
        "denied" => tr!("refused", "refusé").to_owned(),
        "timed_out" => tr!("timed out", "délai dépassé").to_owned(),
        "interrupted" => tr!("interrupted", "interrompu").to_owned(),
        "no_result" => tr!("no result", "sans résultat").to_owned(),
        "memory_limit" => tr!("memory limit", "limite de mémoire").to_owned(),
        "cpu_limit" => tr!("CPU limit", "limite de CPU").to_owned(),
        "crashed" => tr!("crashed", "plantage").to_owned(),
        "error" => tr!("failed", "échec").to_owned(),
        other => other.to_owned(),
    }
}

/// What a command shows behind its bar, `width` columns wide: `$ command` (or its code,
/// highlighted), its output on the panel and, once it failed, its exit code or why in
/// `RED`. The row of the gap in its output, when there is one.
fn command_rows(
    tool: &Tool,
    kind: Kind,
    ok: bool,
    look: &Look,
    width: usize,
    lines: &mut Vec<Line<'static>>,
) -> Option<usize> {
    // An engine's own shell call gives its command in its input (`{"command": …}`).
    let command = match tool.language {
        "json" => serde_json::from_str::<Value>(&tool.input)
            .ok()
            .and_then(|input| match &input["command"] {
                Value::String(command) => Some(command.clone()),
                Value::Array(words) => Some(
                    words
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => None,
            }),
        _ => None,
    };
    let shell = tool.language == "sh" || command.is_some();
    let language = if shell { "sh" } else { tool.language };
    let input = command
        .as_deref()
        .unwrap_or(&tool.input)
        .trim_start_matches(['\n', '\r'])
        .trim_end();
    if !input.is_empty() && (shell || look.open) {
        if kind == Kind::Run {
            let code: Vec<&str> = input.lines().collect();
            let limit = if look.open { EXPANDED } else { COMMAND_ROWS };
            let shown = &code[..code.len().min(limit)];
            let room = width.saturating_sub(2).max(1);
            let rows = super::code::line_rows(shown, language, TEXT, room, None);
            for (at, row) in rows.into_iter().flatten().enumerate() {
                let lead = match (shell, at) {
                    (true, 0) => Span::styled("$ ", theme::fg(FAINT)),
                    _ => Span::raw("  "),
                };
                let mut spans = vec![lead];
                spans.extend(row);
                lines.push(Line::from(spans));
            }
            if code.len() > shown.len() {
                lines.push(gap_row(code.len() - shown.len(), width, 2, None));
            }
        } else {
            let label = match tool.language {
                "" | "json" => tr!("input", "entrée"),
                language => language,
            };
            tool_panel(label, tool.language, input, TEXT, width, 0, lines);
        }
    }
    let output: Vec<&str> = tool.output.trim_end().lines().collect();
    let mut more = None;
    if !output.is_empty() {
        lines.push(Line::default());
        more = output_rows(
            &output,
            width,
            0,
            look.full_output,
            (OUTPUT_HEAD, OUTPUT_TAIL),
            lines,
        );
    }
    if !ok {
        let red = |line: String| Line::styled(line, theme::fg(RED));
        let why: Vec<Line<'static>> = match exit_code(tool) {
            Some(code) => vec![red(trf!("exit code {code}", "code de sortie {code}"))],
            None => {
                let error = tool.error.as_deref().unwrap_or_default().trim();
                match error.is_empty() {
                    true => vec![red(failure(tool.status.as_deref().unwrap_or_default()))],
                    false => {
                        // An error says why at its end (a traceback's exception): a long one
                        // loses its middle, never a row of its last line, even past the limit.
                        let limit = if look.open { EXPANDED } else { COMMAND_ROWS };
                        let rows = wrap(error, width);
                        let last = wrap(error.lines().last().unwrap_or_default(), width).len();
                        let tail = last.max(limit / 2).min(rows.len());
                        let head = limit.saturating_sub(tail + 1).max(1);
                        // A gap row standing for one row or none hides nothing worth it.
                        match rows.len() > (head + tail + 1).max(limit) {
                            false => rows.into_iter().map(red).collect(),
                            true => {
                                let hidden = rows.len() - head - tail;
                                let mut why: Vec<_> =
                                    rows[..head].iter().cloned().map(red).collect();
                                why.push(gap_row(hidden, width, 0, None));
                                why.extend(rows[rows.len() - tail..].iter().cloned().map(red));
                                why
                            }
                        }
                    }
                }
            }
        };
        lines.push(Line::default());
        lines.extend(why);
    }
    more
}

fn tool_lines(
    tool: &Tool,
    look: &Look,
    lines: &mut Vec<Line<'static>>,
    links: &mut Vec<Link>,
) -> Option<usize> {
    // A task list: `tasks 1/3`, named in the language of the moment.
    let todo_list = tool.name == TODO_WRITE;
    let cell = tool.name == RUN_CODE;
    let kind = match todo_list {
        true => Kind::Other,
        false => Kind::of(&tool.name),
    };
    let (name, target) = match todo_list {
        true => {
            let done = tool
                .todos
                .iter()
                .filter(|todo| todo.state == TodoState::Done);
            let count = format!("{}/{}", done.count(), tool.todos.len());
            (tr!("tasks", "tâches"), count)
        }
        false if tool.name == USER_SHELL => (tr!("Shell", "Shell"), tool.target.clone()),
        // A cell is named by what it does; its tool's name says nothing to the reader
        // (#193). One with no code yet says its language.
        false if cell && !tool.target.is_empty() => (tool.target.as_str(), String::new()),
        false if cell => ("python", String::new()),
        false => (tool.name.as_str(), tool.target.clone()),
    };
    let running = tool.status.is_none();
    let ok = matches!(tool.status.as_deref(), None | Some("ok"));
    // A command opened, and any step that failed, stand behind a bar, as Grok's: red once
    // failed, green once it succeeded, violet while an opened one runs. A command that runs
    // keeps the row it will have once done: one shape, no flash as it ends (#167).
    let barred = !todo_list && (!ok || (kind == Kind::Run && look.open));
    // A step done that shows nothing under its row (no command, no edit, nothing open)
    // is all `HINT`, as Grok's `◆ Read calc.py`.
    let quiet = ok
        && !running
        && !look.open
        && !todo_list
        && tool.agents.is_empty()
        && !matches!(kind, Kind::Run | Kind::Write);
    let name_style = match (tool.web, quiet) {
        (true, _) => theme::bold(BLUE),
        (false, true) => theme::bold(HINT),
        (false, false) => theme::bold(STRONG),
    };
    // In a block, what the command does in `STRONG`, as Grok's `Running`/`Ran <title>`.
    let target_style = match kind {
        Kind::Write => theme::fg(ORANGE),
        _ if barred => theme::fg(STRONG),
        _ if quiet => theme::fg(HINT),
        _ => theme::fg(MUTED),
    };
    let mark = mark_color(running, ok, kind);
    // A cell named by what it does says `python` before its time.
    let note = match cell && !tool.target.is_empty() {
        true => "python".to_owned(),
        false => web_note(tool),
    };
    let tail = step_tail(&note, tool.took);
    let width = look.width;
    if barred {
        let inner = width.saturating_sub(BAR).max(8);
        let start = lines.len();
        let mut block = vec![step_row(
            0,
            mark,
            (name, name_style),
            (&target, target_style),
            &tail,
            inner,
        )];
        let narrower = Look {
            width: inner,
            open: look.open,
            full_output: look.full_output,
            tick: look.tick,
            mentions: look.mentions,
            time: None,
        };
        agent_rows(&tool.agents, 2, &narrower, &mut block);
        let more = command_rows(tool, kind, ok, &narrower, inner, &mut block);
        let bar = match (ok, running) {
            (false, _) => RED,
            (true, true) => VIOLET,
            (true, false) => GREEN,
        };
        lines.extend(block.into_iter().map(|line| {
            let mut spans = vec![Span::styled("┃  ", theme::fg(bar))];
            spans.extend(line.spans);
            Line::from(spans).style(line.style)
        }));
        return more.map(|row| start + row);
    }
    lines.push(step_row(
        STEP,
        mark,
        (name, name_style),
        (&target, target_style),
        &tail,
        width,
    ));
    agent_rows(&tool.agents, STEP + 2, look, lines);
    // A task list is shown as such, open or not: its input says nothing more.
    if todo_list {
        lines.extend(
            tool.todos
                .iter()
                .map(|todo| todo_row(todo, STEP + 2, width)),
        );
        // A refused one still says why below its tasks.
        let why = tool.error.as_deref().unwrap_or(&tool.output);
        if let Some(first) = why.lines().map(str::trim).find(|line| !line.is_empty()) {
            lines.push(Line::styled(
                truncate(&format!("{}{first}", " ".repeat(STEP + 2)), width),
                theme::fg(RED),
            ));
        }
        return None;
    }
    // What an edit changed, under its step, as Grok shows it.
    let edits = edits(tool);
    let mut more = None;
    if !edits.is_empty() {
        let mut left = match look.open || look.full_output {
            true => usize::MAX,
            false => DIFF_ROWS,
        };
        let mut hidden = 0;
        lines.push(Line::default());
        for edit in &edits {
            if edits.len() > 1 && left > 0 {
                lines.push(Line::styled(
                    truncate(&format!("{}{}", " ".repeat(STEP + 2), edit.path), width),
                    theme::fg(ORANGE),
                ));
            }
            let before = lines.len();
            hidden += super::diff::edit_lines(edit, width, STEP + 2, left, lines);
            left = left.saturating_sub(lines.len() - before);
        }
        if hidden > 0 {
            more = Some(lines.len());
            lines.push(gap_row(hidden, width, STEP + 2, None));
        }
    }
    if look.open {
        let error = |lines: &mut Vec<Line<'static>>| {
            if let Some(error) = &tool.error {
                tool_panel(
                    tr!("error", "erreur"),
                    "",
                    error,
                    RED,
                    width,
                    STEP + 2,
                    lines,
                );
            }
        };
        // A web search keeps the clickable results, with the printed output available
        // when it is too long to show in full.
        let found = match tool.name.as_str() {
            "web_search" => search_results(&tool.output),
            _ => Vec::new(),
        };
        if !found.is_empty() && !look.full_output {
            let more = if found.len() > WEB_ROWS {
                let half = WEB_ROWS / 2;
                let tail = found.len() - half;
                result_rows(&found[..half], 0, width, lines, links);
                let gap = lines.len();
                lines.push(gap_row(found.len() - WEB_ROWS, width, STEP + 2, None));
                result_rows(&found[tail..], tail, width, lines, links);
                Some(gap)
            } else {
                result_rows(&found, 0, width, lines, links);
                let output: Vec<_> = tool.output.lines().collect();
                let column = width.min(MEASURE + 6);
                output_rows(
                    &output,
                    column,
                    STEP + 2,
                    false,
                    (OUTPUT_HEAD, OUTPUT_TAIL),
                    lines,
                )
            };
            error(lines);
            return more;
        }
        if edits.is_empty() {
            let label = match tool.language {
                "" | "json" => tr!("input", "entrée"),
                language => language,
            };
            tool_panel(
                label,
                tool.language,
                &tool.input,
                TEXT,
                width,
                STEP + 2,
                lines,
            );
        }
        let output_more = match kind {
            Kind::Web if !look.full_output && !tool.output.trim().is_empty() => {
                let column = width.min(MEASURE + 6);
                let wrapped = wrap(tool.output.trim_end(), column.saturating_sub(6).max(1));
                let rows: Vec<_> = wrapped.iter().map(String::as_str).collect();
                output_rows(
                    &rows,
                    column,
                    STEP + 2,
                    false,
                    (WEB_ROWS / 2, WEB_ROWS / 2),
                    lines,
                )
            }
            _ => {
                let column = if kind == Kind::Web {
                    width.min(MEASURE + 6)
                } else {
                    width
                };
                let rows: Vec<_> = tool.output.trim_end().lines().collect();
                output_rows(
                    &rows,
                    column,
                    STEP + 2,
                    look.full_output,
                    (OUTPUT_HEAD, OUTPUT_TAIL),
                    lines,
                )
            }
        };
        if !found.is_empty() {
            result_rows(&found, 0, width, lines, links);
        }
        error(lines);
        return more.or(output_more);
    }
    more
}

/// A task of a list, `indent` columns in: `✓` done in `GREEN` and its text `FAINT` crossed
/// out, `▸` under way in `STRONG` with what it says while running in bold, `○` to do in
/// `MUTED`.
pub fn todo_row(todo: &Todo, indent: usize, width: usize) -> Line<'static> {
    let room = width.saturating_sub(indent + 2);
    let (mark, mark_style, text, style) = match todo.state {
        TodoState::Done => (
            "✓",
            theme::fg(GREEN),
            &todo.text,
            theme::fg(FAINT).add_modifier(Modifier::CROSSED_OUT),
        ),
        TodoState::Doing => (
            "▸",
            theme::fg(STRONG),
            match todo.doing.is_empty() {
                true => &todo.text,
                false => &todo.doing,
            },
            theme::bold(TEXT),
        ),
        TodoState::Pending => ("○", theme::fg(MUTED), &todo.text, theme::fg(MUTED)),
    };
    Line::from(vec![
        Span::raw(" ".repeat(indent)),
        Span::styled(format!("{mark} "), mark_style),
        Span::styled(truncate(text, room), style),
    ])
}

/// The end of a turn, as Grok says it: `Worked for 12s` then what the turn called and
/// cost, `Turn cancelled by user in 5.0s.`, or its failure in `RED`.
fn footer_line(footer: &Footer) -> Line<'static> {
    let (text, color) = match footer.outcome {
        Outcome::Stopped => {
            let took = duration(footer.took, true);
            (
                trf!(
                    "Turn cancelled by user in {took}.",
                    "Tour annulé par l’utilisateur en {took}."
                ),
                HINT,
            )
        }
        Outcome::Failed => {
            let took = duration(footer.took, false);
            (
                trf!("Turn failed after {took}.", "Échec du tour après {took}."),
                RED,
            )
        }
        Outcome::Done => {
            let took = duration(footer.took, false);
            let mut parts = vec![trf!("Worked for {took}", "A travaillé {took}")];
            match footer.tools {
                0 => {}
                1 => parts.push(tr!("1 tool", "1 outil").to_owned()),
                count => parts.push(trf!("{count} tools", "{count} outils")),
            }
            if let Some(tokens) = footer.tokens.filter(|tokens| *tokens > 0) {
                let tokens = compact(tokens);
                parts.push(trf!("{tokens} tokens", "{tokens} jetons"));
            }
            if let Some(usd) = footer.usd.filter(|usd| *usd > 0.0) {
                parts.push(super::activity::dollars(usd));
            }
            (parts.join(" · "), HINT)
        }
    };
    Line::styled(format!("{}{text}", " ".repeat(STEP)), theme::fg(color))
}

/// The lines of `item`; of a text being revealed, its first `shown` bytes only.
/// Where `text`, the part of an answer revealed so far, may end so that no inline marker
/// still open on its last line (`` ` ``, `**`) is drawn raw for a frame (orcli #171):
/// before that marker, unless the last line is in a fenced code block.
fn closed_end(text: &str) -> usize {
    let start = text.rfind('\n').map_or(0, |at| at + 1);
    let fences = text[..start]
        .lines()
        .filter(|line| line.trim_start().starts_with("```"))
        .count();
    let last = &text[start..];
    if fences % 2 == 1 || last.trim_start().starts_with("```") {
        return text.len();
    }
    let mut end = text.len();
    if last.matches('`').count() % 2 == 1 {
        end = end.min(start + last.rfind('`').expect("an odd count"));
    }
    let bold = &text[start..end];
    if bold.matches("**").count() % 2 == 1 {
        end = start + bold.rfind("**").expect("an odd count");
    }
    end
}

fn item_lines(
    item: &Item,
    shown: Option<usize>,
    look: &Look,
    lines: &mut Vec<Line<'static>>,
    (links, buttons): (&mut Vec<Link>, &mut Vec<Button>),
    search: Option<&mut Matcher<'_>>,
) -> Option<usize> {
    let width = look.width;
    let part = |text: &str| -> String {
        let end = shown.unwrap_or(text.len()).min(text.len());
        text[..end].to_owned()
    };
    match item {
        Item::User(text) => bubble(text, look, lines, search),
        Item::Head(head) => lines.push(head_line(head, width)),
        Item::Assistant { text, live } => {
            let start = lines.len();
            let mut shown_text = part(text);
            // Only while more may come: a finished answer is drawn whole (#173).
            if *live || shown.is_some_and(|shown| shown < text.len()) {
                shown_text.truncate(closed_end(&shown_text));
            }
            let body_width = look.time.as_deref().map_or(width, |time| {
                width.saturating_sub(text_width(time) + 4).max(8)
            });
            links.extend(markdown::answer_with_find(
                &shown_text,
                body_width,
                lines,
                search,
                buttons,
            ));
            if let (Some(time), Some(first)) = (&look.time, lines.get_mut(start)) {
                with_time(first, time, width, Style::new());
            }
        }
        Item::Reasoning(reasoning) => {
            reasoning_lines(reasoning, &part(&reasoning.text), look, lines)
        }
        Item::Plan(text) => {
            let title = tr!("Plan", "Plan");
            let rule = |text: &str| {
                let rest = width.saturating_sub(text.chars().count() + STEP);
                format!("{}{text}{}", " ".repeat(STEP), "─".repeat(rest))
            };
            lines.push(Line::styled(rule(&format!("{title} ")), theme::bold(PLAN)));
            let start = lines.len();
            let first = buttons.len();
            links.extend(
                markdown::answer_with_find(text, width, lines, None, buttons)
                    .into_iter()
                    .map(|link| Link {
                        row: link.row + start,
                        ..link
                    }),
            );
            for button in &mut buttons[first..] {
                button.row += start;
            }
            lines.push(Line::styled(rule(""), theme::fg(FAINT)));
        }
        Item::Tool(tool) => return tool_lines(tool, look, lines, links),
        Item::Agents(steps) => {
            let running = agents_running(steps);
            let ok = !steps
                .iter()
                .any(|step| step.step == "finished" && step.ok == Some(false));
            let mut names: Vec<&str> = Vec::new();
            for step in steps {
                if !names.contains(&step.name.as_str()) {
                    names.push(&step.name);
                }
            }
            lines.push(step_row(
                STEP,
                mark_color(running, ok, Kind::Delegate),
                (tr!("sub-agents", "sous-agents"), theme::bold(STRONG)),
                (&names.join(", "), theme::fg(MUTED)),
                "",
                width,
            ));
            agent_rows(steps, STEP + 2, look, lines);
        }
        Item::Notice(text) => excerpt(text, "   ! ", width, EXPANDED, theme::fg(YELLOW), lines),
        Item::Compacted {
            summary,
            before,
            after,
            ..
        } => {
            let mark = if look.open { '▾' } else { '▸' };
            let title = tr!("context compacted", "contexte compacté");
            let counts = match (before, after) {
                (Some(before), Some(after)) => trf!(
                    " · {before} → {after} tokens",
                    " · {before} → {after} jetons"
                ),
                (Some(before), None) => {
                    trf!(" · {before} tokens before", " · {before} jetons avant")
                }
                (None, Some(after)) => trf!(" · {after} tokens after", " · {after} jetons après"),
                (None, None) => String::new(),
            };
            lines.push(Line::styled(
                truncate(&format!("   {mark} {title}{counts}"), width),
                theme::fg(MUTED),
            ));
            if look.open {
                let text = if summary.is_empty() {
                    tr!("summary unavailable", "résumé indisponible")
                } else {
                    summary
                };
                excerpt(text, "     ", width, usize::MAX, theme::fg(MUTED), lines);
            }
        }
        Item::Error(text) => excerpt(text, "   ✗ ", width, EXPANDED, theme::fg(RED), lines),
        Item::Info(text) => excerpt(text, "   · ", width, EXPANDED, theme::fg(MUTED), lines),
        Item::Footer(footer) => lines.push(footer_line(footer)),
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::with;
    use serde_json::json;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    /// The rows as text, their trailing spaces off.
    fn rows(transcript: &Transcript, width: usize, expanded: bool) -> Vec<String> {
        plain(&transcript.lines(width, expanded))
            .into_iter()
            .map(|row| row.trim_end().to_owned())
            .collect()
    }

    /// The colour of the first span of `line` that holds `text`.
    fn colour_of(line: &Line, text: &str) -> Option<ratatui::style::Color> {
        line.spans
            .iter()
            .find(|span| span.content.contains(text))
            .and_then(|span| span.style.fg.or(line.style.fg))
    }

    fn head(family: Family, engine: &str) -> Head {
        Head {
            family,
            engine: engine.into(),
            model: "GPT-6.2-Sol".into(),
            effort: Some("high".into()),
        }
    }

    #[test]
    fn the_committed_message_replaces_the_text_streamed_for_it() {
        let mut transcript = Transcript::default();
        transcript.delta("text", "Bon");
        transcript.delta("text", "jou");
        assert_eq!(
            transcript.items,
            [Item::Assistant {
                text: "Bonjou".into(),
                live: true
            }]
        );
        transcript.entries(&json!([
            { "role": "user", "content": [{ "type": "text", "text": "salut" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "Bonjour !" }] },
        ]));
        assert_eq!(
            transcript.items,
            [Item::Assistant {
                text: "Bonjour !".into(),
                live: false
            }]
        );
    }

    /// The text of the item at `at` as the screen shows it now.
    fn shown_text(transcript: &Transcript, at: usize) -> String {
        let text = transcript.live_text(at).unwrap_or_default();
        text[..transcript.shown(at).unwrap_or(text.len())].to_owned()
    }

    #[test]
    fn streamed_text_is_revealed_at_a_steady_pace_and_catches_up() {
        let start = Instant::now();
        let mut transcript = Transcript::default();
        // A burst of 400 characters, with a multi-byte one in it.
        let burst = "é".repeat(10) + &"a".repeat(390);
        transcript.delta_at("text", &burst, start);
        assert!(transcript.pending());
        assert_eq!(shown_text(&transcript, 0), "");
        let mut previous = 0;
        let mut frames = 0;
        let mut at = start;
        while transcript.pending() {
            at += FRAME;
            frames += 1;
            assert!(
                transcript.advance(at),
                "a frame with text waiting shows more"
            );
            let shown = shown_text(&transcript, 0).chars().count();
            assert!(shown > previous, "the reveal never stalls");
            // A share at a time, never a jump of more than a sixth of the burst.
            assert!(shown - previous < 70, "{} at once", shown - previous);
            previous = shown;
        }
        // Typed out, not in a few jumps, and never later than the longest lag.
        assert!(frames > 3, "{frames} frames");
        assert!(at - start >= Duration::from_millis(500), "{:?}", at - start);
        assert!(at - start <= MOST_LAG + FRAME, "{:?}", at - start);
        // Nothing waits: nothing moves, and no frame is asked for.
        assert!(!transcript.advance(at + FRAME));
        // A later delta is revealed from where the text was.
        transcript.delta_at("text", " suite", at + FRAME);
        assert!(transcript.pending());
        assert_eq!(shown_text(&transcript, 0).chars().count(), 400);
        transcript.advance(at + FRAME * 2);
        assert!(shown_text(&transcript, 0).chars().count() > 400);
    }

    /// An inline marker open at the end of what is revealed waits for its pair, instead of
    /// showing raw for a frame (orcli #171).
    #[test]
    fn an_open_inline_marker_waits_for_its_pair_while_revealed() {
        assert_eq!(closed_end("ils ont affiché `1"), "ils ont affiché ".len());
        assert_eq!(closed_end("affiché `1`, puis"), "affiché `1`, puis".len());
        assert_eq!(closed_end("un **gras"), "un ".len());
        assert_eq!(closed_end("a\n`b` et `c"), "a\n`b` et ".len());
        assert_eq!(closed_end("```\nlet a = `b"), "```\nlet a = `b".len());
        let start = Instant::now();
        let mut transcript = Transcript::default();
        transcript.delta_at("text", "ils ont affiché `1", start);
        while transcript.advance(start + Duration::from_secs(2)) {}
        let shown = rows(&transcript, 60, false);
        assert!(shown.iter().all(|row| !row.contains('`')), "{shown:#?}");
        assert!(shown.iter().any(|row| row.contains("ils ont affiché")));
        transcript.delta_at("text", "`, puis 45.", start + Duration::from_secs(2));
        while transcript.advance(start + Duration::from_secs(4)) {}
        let shown = rows(&transcript, 60, false);
        assert!(
            shown.iter().any(|row| row.contains("affiché 1, puis 45.")),
            "{shown:#?}"
        );
        // A finished answer is drawn whole, an unpaired backtick included, through its
        // message and the end of the turn (orcli #173).
        let mut done = Transcript::default();
        done.delta_at("text", "un `reste", start);
        done.entries(&json!([
            { "role": "assistant", "content": [{ "type": "text", "text": "un `reste" }] },
        ]));
        done.settle();
        while done.advance(start + Duration::from_secs(2)) {}
        let shown = rows(&done, 60, false);
        assert!(
            shown.iter().any(|row| row.contains("un `reste")),
            "{shown:#?}"
        );
    }

    #[test]
    fn a_steady_stream_is_shown_a_little_after_it_comes() {
        let start = Instant::now();
        let mut transcript = Transcript::default();
        // Ten characters every 50 ms, a frame every 16 ms, for two seconds.
        let mut received = 0;
        for frame in 1..=125u32 {
            let now = start + FRAME * frame;
            if frame % 3 == 0 {
                transcript.delta_at("text", "abcdefghij", now);
                received += 10;
            }
            transcript.advance(now);
            let lag = received - shown_text(&transcript, 0).len();
            // 250 ms of a stream of 200 characters a second.
            assert!(lag <= 50, "frame {frame}: {lag} characters behind");
        }
    }

    #[test]
    fn a_committed_message_other_than_the_text_received_shows_whole_at_once() {
        let start = Instant::now();
        let mut transcript = Transcript::default();
        transcript.delta_at("reasoning", "je réfléchis", start);
        transcript.delta_at("text", "Bonjour, voici", start + Duration::from_secs(3));
        transcript.advance(start + FRAME);
        assert!(shown_text(&transcript, 1).len() < "Bonjour, voici".len());
        transcript.entries(&json!([
            { "role": "assistant", "content": [{ "type": "text", "text": "Bonjour, voilà tout." }] },
        ]));
        assert_eq!(shown_text(&transcript, 1), "Bonjour, voilà tout.");
        // The reasoning ended when the text began: one row that says how long it took.
        assert_eq!(
            rows(&transcript, 40, false),
            ["   ◆ Réflexion : 3,0 s ›", "", "   Bonjour, voilà tout."]
        );
        // The reasoning goes on being revealed, the end of the turn included.
        assert!(transcript.pending());
        transcript.settle();
        while transcript.advance(start + Duration::from_secs(5)) {}
        assert!(!transcript.pending());
        assert_eq!(shown_text(&transcript, 0), "je réfléchis");
    }

    /// The footer of a turn waits for its answer to be revealed whole (orcli #175).
    #[test]
    fn the_footer_waits_for_the_answer_to_be_revealed() {
        let start = Instant::now();
        let mut transcript = Transcript::default();
        transcript.delta_at("text", &"Une réponse arrivée d'un bloc. ".repeat(10), start);
        transcript.end_turn(Outcome::Done, Duration::from_secs(8), None, None);
        let footer = |transcript: &Transcript| {
            rows(transcript, 80, false)
                .iter()
                .any(|row| row.contains("A travaillé 8 s"))
        };
        assert!(transcript.pending());
        assert!(!footer(&transcript));
        let mut at = start;
        while transcript.pending() {
            at += FRAME;
            transcript.advance(at);
        }
        assert!(footer(&transcript), "{:#?}", rows(&transcript, 80, false));
    }

    /// Claude Code sends the answer that follows a tool result in one burst, its message
    /// and the end of the turn a few milliseconds later (orcli #161).
    #[test]
    fn a_burst_types_out_through_its_message_and_the_end_of_the_turn() {
        let start = Instant::now();
        let mut transcript = Transcript::default();
        let burst = "Le résultat vaut 4. ".repeat(15);
        transcript.delta_at("text", &burst, start);
        transcript.advance(start + FRAME);
        let message = format!("{burst}Fin.");
        transcript.entries(&json!([
            { "role": "assistant", "content": [{ "type": "text", "text": message }] },
        ]));
        transcript.settle();
        assert_eq!(transcript.items.len(), 1);
        assert!(transcript.pending());
        assert!(shown_text(&transcript, 0).chars().count() < 20);
        let mut at = start + FRAME;
        while transcript.pending() {
            at += FRAME;
            transcript.advance(at);
        }
        assert_eq!(shown_text(&transcript, 0), message);
        assert!(at - start >= Duration::from_millis(500), "{:?}", at - start);
        assert!(at - start <= MOST_LAG + FRAME * 2, "{:?}", at - start);
    }

    #[test]
    fn only_the_lines_asked_for_are_given_and_they_follow_changes() {
        let mut transcript = Transcript::default();
        for n in 0..50 {
            transcript.push(Item::Info(format!("ligne {n}")));
        }
        assert_eq!(transcript.rows(40, false).total, 99);
        assert_eq!(
            plain(&transcript.window(&transcript.rows(40, false), 96, 10).lines),
            ["   · ligne 48", "", "   · ligne 49"]
        );
        // A tool's result changes its lines, kept until then.
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "t1", "name": "run_code", "input": null },
        ] }]));
        assert_eq!(
            plain(&transcript.window(&transcript.rows(40, false), 100, 5).lines),
            ["   ◆ python"]
        );
        // Nothing of a running step moves: the ticks leave its lines as they are.
        let before = transcript.rows(40, false);
        transcript.set_tick(1);
        assert_eq!(transcript.rows(40, false).total, before.total);
        transcript.entries(&json!([{ "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "t1", "status": "ok", "output": "" },
        ] }]));
        let done = plain(&transcript.window(&transcript.rows(40, false), 100, 5).lines);
        assert!(done[0].starts_with("   ◆ python "), "{done:?}");
        // Its duration at the right edge.
        assert!(
            done[0].ends_with(" s") && done[0].chars().count() == 40,
            "{done:?}"
        );
    }

    /// A cell's title too long for its row is cut before `python` and its time (#193).
    #[test]
    fn a_long_cell_title_is_cut_before_its_language_and_time() {
        let mut transcript = Transcript::default();
        transcript.entries(&json!([
            { "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "run_code",
              "input": { "code": "1", "title": "Recherche web et lecture de l'architecture du harness" } }] },
            { "role": "tool", "content": [
                { "type": "tool_result", "toolUseId": "t1", "status": "ok", "output": "" }] }
        ]));
        let row = &rows(&transcript, 40, false)[0];
        assert!(row.starts_with("   ◆ Recherche web"), "{row:?}");
        assert!(row.contains("… ") && row.contains(" python · "), "{row:?}");
    }

    #[test]
    fn a_tool_result_completes_its_call_and_a_click_opens_it() {
        let mut transcript = Transcript::default();
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "t1", "name": "run_code", "input": { "code": "\nprint(1)\nprint(2)" } },
        ] }]));
        assert_eq!(transcript.tools(), 1);
        transcript.entries(&json!([{ "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "t1", "status": "ok", "output": "1\n2\n" },
            { "type": "hologram" },
        ] }]));
        let Item::Tool(tool) = &transcript.items[0] else {
            panic!("{:?}", transcript.items);
        };
        assert_eq!(
            (
                tool.name.as_str(),
                tool.input.as_str(),
                tool.output.as_str()
            ),
            ("run_code", "\nprint(1)\nprint(2)", "1\n2\n")
        );
        assert_eq!(
            (tool.status.as_deref(), tool.language),
            (Some("ok"), "python")
        );
        // The first line of its code is its target; it took the time to its result.
        assert_eq!(tool.target, "print(1)");
        assert!(tool.took.is_some());
        let collapsed = rows(&transcript, 40, false);
        assert_eq!(collapsed.len(), 1);
        // A cell is named by what it does, `python` before its time at the right (#193).
        assert!(collapsed[0].starts_with("   ◆ print(1) "), "{collapsed:?}");
        assert!(collapsed[0].contains(" python · "), "{collapsed:?}");
        assert!(!collapsed[0].contains("run_code"), "{collapsed:?}");
        let lines = transcript.lines(40, false);
        // A command that succeeded: its mark green, what it does bold `STRONG`.
        assert_eq!(colour_of(&lines[0], "◆"), Some(GREEN));
        assert_eq!(colour_of(&lines[0], "print(1)"), Some(STRONG));
        assert!(lines[0]
            .spans
            .iter()
            .any(|span| span.content.contains("print(1)")
                && span.style.add_modifier.contains(Modifier::BOLD)));
        assert_eq!(colour_of(&lines[0], "python"), Some(FAINT));
        // A click on its row opens it, as Grok shows a command: behind a green bar, its
        // code highlighted as Python, then its output on the panel.
        let window = transcript.window(&transcript.rows(40, false), 0, 10);
        assert_eq!(window.actions, [Some(Action::Item(0))]);
        transcript.toggle(0);
        let open = rows(&transcript, 40, false);
        assert!(open[0].starts_with("┃  ◆ print(1) "), "{open:#?}");
        assert_eq!(open[1..4], ["┃    print(1)", "┃    print(2)", "┃"]);
        assert_eq!(open[4].trim_end(), "┃  1");
        assert_eq!(open[5].trim_end(), "┃  2");
        let lines = transcript.lines(40, false);
        assert_eq!(colour_of(&lines[0], "┃"), Some(GREEN));
        let print = lines[1].spans.iter().find(|span| span.content == "print");
        assert!(print.is_some_and(|span| span.style.fg != Some(TEXT)));
        let output = lines[4]
            .spans
            .iter()
            .find(|span| span.content == "1")
            .unwrap();
        assert_eq!(output.style.bg, Some(theme::PANEL));
        assert_eq!(output.style.fg, Some(STRONG));
        // ctrl+o expands all, and the one clicked open closes then.
        assert_eq!(rows(&transcript, 40, true).len(), 1);
        transcript.toggle(0);
        assert_eq!(rows(&transcript, 40, true).len(), 6);
    }

    #[test]
    fn a_failed_step_says_why_and_steps_in_a_row_are_joined() {
        let mut transcript = Transcript::default();
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "a", "name": "Read", "input": { "file_path": "src/main.rs" } },
            { "type": "tool_use", "id": "b", "name": "Grep", "input": { "pattern": "fn main" } },
            { "type": "tool_use", "id": "c", "name": "WebFetch", "input": { "url": "https://x.dev" } },
            { "type": "tool_use", "id": "d", "name": "apply_patch", "input": { "changes": {} } },
            { "type": "tool_use", "id": "e", "name": "mystery", "input": null },
        ] }, { "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "a", "status": "ok", "output": "" },
            { "type": "tool_result", "toolUseId": "b", "status": "error", "output": "",
              "error": "motif invalide\ndétails" },
        ] }]));
        let lines = transcript.lines(60, false);
        let shown = rows(&transcript, 60, false);
        // Each step a `◆` row; a failed one stands behind a red bar that says why, apart
        // from the others; steps of one row follow each other.
        assert!(shown[0].starts_with("   ◆ Read src/main.rs"), "{shown:#?}");
        assert_eq!(shown[1], "");
        assert!(shown[2].starts_with("┃  ◆ Grep fn main"), "{shown:#?}");
        assert_eq!(shown[3..6], ["┃", "┃  motif invalide", "┃  détails"]);
        assert_eq!(shown[6], "");
        assert_eq!(shown[7], "   ◆ WebFetch https://x.dev");
        assert_eq!(shown[8], "   ◆ apply_patch");
        assert_eq!(shown[9], "   ◆ mystery");
        // A step done that shows nothing more is all HINT, as Grok's.
        assert_eq!(colour_of(&lines[0], "◆"), Some(HINT));
        assert_eq!(colour_of(&lines[0], "Read"), Some(HINT));
        assert_eq!(colour_of(&lines[0], "src/main.rs"), Some(HINT));
        assert_eq!(colour_of(&lines[2], "┃"), Some(RED));
        assert_eq!(colour_of(&lines[2], "◆"), Some(RED));
        assert_eq!(colour_of(&lines[4], "motif"), Some(RED));
        // Running: the row it will have once done, its mark the live violet.
        assert_eq!(colour_of(&lines[7], "◆"), Some(VIOLET));
        transcript.push(Item::Assistant {
            text: "Voilà.".into(),
            live: false,
        });
        let shown = rows(&transcript, 60, false);
        assert_eq!(shown[9..], ["   ◆ mystery", "", "   Voilà."]);
    }

    #[test]
    fn a_failed_cell_s_long_traceback_loses_its_middle_never_its_exception() {
        let mut transcript = Transcript::default();
        let error = "Traceback (most recent call last):\n  File \"<cellule>\", line 2, in <module>\n  File \"<cellule>\", line 1, in <lambda>\n  File \"kernel.py\", line 548, in mcp\n  File \"kernel.py\", line 90, in call\nHostError: MCP server ghostchrome: pas de réponse en 60 s";
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "a", "name": "run_code", "input": { "code": "go()" } },
        ] }, { "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "a", "status": "error", "output": "",
              "error": error },
        ] }]));
        // Closed: its first row, what was cut, and its last rows with the exception.
        let shown = rows(&transcript, 80, false);
        assert_eq!(
            shown[shown.len() - 4..],
            [
                "┃  Traceback (most recent call last):",
                "┃  … +3 lignes",
                "┃    File \"kernel.py\", line 90, in call",
                "┃  HostError: MCP server ghostchrome: pas de réponse en 60 s",
            ],
            "{shown:#?}"
        );
        // Opened, all of it.
        transcript.toggle(0);
        let shown = rows(&transcript, 80, false);
        assert!(shown.contains(&"┃    File \"<cellule>\", line 1, in <lambda>".to_owned()));
        assert!(!shown.iter().any(|row| row.contains('+')));
        // An exception longer than the rows a closed step shows, after one context line,
        // and a single long line: each keeps its last line whole, with no gap row.
        let long = (1..=60).map(|n| format!("mot{n}")).collect::<Vec<_>>();
        let long = long.join(" ");
        for error in [format!("Traceback\nHostError: {long}"), long.clone()] {
            let mut transcript = Transcript::default();
            transcript.entries(&json!([{ "role": "assistant", "content": [
                { "type": "tool_use", "id": "a", "name": "run_code", "input": { "code": "go()" } },
            ] }, { "role": "tool", "content": [
                { "type": "tool_result", "toolUseId": "a", "status": "error", "output": "",
                  "error": error },
            ] }]));
            let shown = rows(&transcript, 80, false);
            let text = shown
                .iter()
                .map(|row| row.trim_start_matches('┃').trim())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(text.contains(&long), "{shown:#?}");
            assert!(!shown.iter().any(|row| row.contains('+')), "{shown:#?}");
        }
    }

    #[test]
    fn a_tool_s_kind_and_target_are_read_from_its_name_and_input() {
        let kinds = [
            ("run_code", Kind::Run),
            ("shell", Kind::Run),
            ("Bash", Kind::Run),
            ("read_file", Kind::Read),
            ("Write", Kind::Write),
            ("apply_patch", Kind::Write),
            ("Glob", Kind::Search),
            ("web_search", Kind::Web),
            ("WebFetch", Kind::Web),
            ("delegate", Kind::Delegate),
            ("Task", Kind::Delegate),
            ("todo", Kind::Other),
        ];
        for (name, kind) in kinds {
            assert_eq!(Kind::of(name), kind, "{name}");
        }
        assert_eq!(
            target_of(&json!({ "command": ["git", "status"] })),
            "git status"
        );
        assert_eq!(
            target_of(&json!({ "agents": [{ "title": "Revue", "prompt": "P" }] })),
            "Revue"
        );
        assert_eq!(target_of(&json!({ "other": "valeur" })), "valeur");
        // A cell says what it does: its comment, else its first statement past the imports
        // and a long text, a command as in a shell; a helper of the harness names the step.
        let lines = [
            (
                "import os, subprocess\nprint(os.listdir('.'))",
                "print(os.listdir('.'))",
            ),
            ("# Lire la config\nimport os\nprint(1)", "Lire la config"),
            ("d = r\"\"\"\n.--.\n'--'\n\"\"\"\ncheck(d)", "check(d)"),
            (
                "import subprocess\nr = subprocess.run(['git', 'log', '--oneline', n], text=True)",
                "$ git log --oneline n",
            ),
            ("os.system('cargo test')", "$ cargo test"),
            (
                "import os,glob\nc=[]\nseen = set()\nfor base in ['~/lab','~']:\n    c.append(base)",
                "for base in ['~/lab','~']:",
            ),
            ("a == []\nb = 1", "a == []"),
            ("a != []", "a != []"),
            ("x = [1]", "x = [1]"),
            ("c = []", "c = []"),
            ("import os", "import os"),
            ("", ""),
        ];
        for (code, line) in lines {
            assert_eq!(code_line(code), line, "{code}");
        }
        let calls = [
            (
                "s = orcharness.skill(\"operator-diagrams\"); print(s)",
                "skill",
                "operator-diagrams",
            ),
            (
                "orcharness.write_file('src/main.rs', text)",
                "write_file",
                "src/main.rs",
            ),
            (
                "print(orcharness.grep('fn main', 'src'))",
                "grep",
                "fn main",
            ),
            (
                "orcharness.web_search('rust tui')",
                "web_search",
                "rust tui",
            ),
        ];
        for (code, name, target) in calls {
            assert_eq!(code_call(code), Some((name, target.to_owned())), "{code}");
        }
        assert_eq!(code_call("orcharness.skill(name)"), None);
        // The title the model gives a cell is what its row says; a web step keeps its name.
        let mut transcript = Transcript::default();
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "a", "name": "run_code",
              "input": { "title": "Lire la config", "code": "import os\nprint(1)" } },
            { "type": "tool_use", "id": "b", "name": "run_code",
              "input": { "title": "Chercher", "code": "orcharness.web_search('rust tui')" } },
            { "type": "tool_use", "id": "c", "name": "run_code",
              "input": { "title": " ", "code": "orcharness.skill('x')" } },
        ] }]));
        let said: Vec<(&str, &str)> = transcript
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Tool(tool) => Some((tool.name.as_str(), tool.target.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            said,
            [
                ("run_code", "Lire la config"),
                ("web_search", "rust tui"),
                ("skill", "x")
            ]
        );
        assert_eq!(input_language("shell", &json!({ "code": "ls" })), "sh");
        assert_eq!(input_language("Read", &json!({ "file_path": "a" })), "json");
    }

    /// Claude Code's `TodoWrite` is its task list: a step that shows the list itself, each
    /// task by its state, and the last list is kept for the sidebar.
    /// The harness says a change of mode by the mode's id; orcli says `yolo` for
    /// `full`, and why the kernel restarted, as information rather than a warning.
    #[test]
    fn a_change_of_mode_says_yolo_and_why_the_kernel_restarted() {
        let mut transcript = Transcript::default();
        transcript.entries(&json!([{ "role": "system", "content": [
            { "type": "notice", "kind": "task.mode_changed",
              "text": "permission mode: full, kernel restarted" },
            { "type": "notice", "kind": "task.mode_changed", "text": "permission mode: plan" },
        ] }]));
        assert_eq!(
            transcript.items,
            [
                // Without `--debug`, the restart of the kernel is not said.
                Item::Info("mode yolo".into()),
                Item::Info("mode plan".into()),
            ]
        );
        assert_eq!(
            mode_line("yolo", true),
            "mode yolo : le noyau Python a redémarré hors sandbox, ses variables sont perdues"
        );
        assert!(mode_line("plan", true).ends_with("dans le sandbox, ses variables sont perdues"));
        // A missed cache is said in the language of the interface; an unknown text stays.
        let missed = "Prompt cache missed: 12\u{202f}616 tokens sent again without the cache (start of the context changed)";
        let idle = "Prompt cache missed: 900 tokens sent again without the cache (7 min without a request)";
        let model = "Prompt cache missed: 3 tokens sent again without the cache (model changed)";
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(
                cache_miss(missed).unwrap(),
                "Prompt cache missed: 12,616 tokens sent again without the cache (the start of the context changed)"
            );
            assert!(cache_miss(idle)
                .unwrap()
                .ends_with("(7 min without a request)"));
        });
        assert!(cache_miss(idle).unwrap().ends_with("(7 min sans requête)"));
        assert!(cache_miss(model)
            .unwrap()
            .ends_with("(changement de modèle)"));
        assert_eq!(cache_miss("Prompt cache missed: something else"), None);
        transcript.entries(&json!([{ "role": "system", "content": [
            { "type": "notice", "kind": "cache.miss", "text": "autre chose" },
            { "type": "notice", "kind": "cache.miss", "text": idle },
        ] }]));
        assert_eq!(
            transcript.items[2..],
            [
                Item::Notice("autre chose".into()),
                Item::Notice(
                    "Cache du prompt manqué : 900 jetons renvoyés sans cache (7 min sans requête)"
                        .into()
                ),
            ]
        );
    }

    /// A change of engine showed `! claude:cli>codex:default`, the reopening in English,
    /// then the skills and 25 `warning:` rows: now three short rows in orcli's words,
    /// and the raw text when it does not parse.
    #[test]
    fn the_engine_change_the_reopening_and_the_skills_are_short_rows() {
        let skills = "skills: shuttle-bay (user), frontend-design (user), audit (user) (cut at 8192 bytes)\n\
            warning: /home/user/.codex/skills/audit: lien hors des dossiers de skills de l'utilisateur, non suivi\n\
            warning: /home/user/.agents/skills/audit: lien hors des dossiers de skills de l'utilisateur, non suivi\n\
            warning: /home/user/.codex/skills/shuttle-bay: même nom que /home/user/.agents/skills/shuttle-bay, qui prévaut";
        let mut transcript = Transcript::default();
        transcript.entries(&json!([{ "role": "system", "content": [
            { "type": "notice", "kind": "task.engine_changed", "text": "claude:cli>codex:default" },
            { "type": "notice", "kind": "task.reopened", "text": "task reopened: new kernel" },
            { "type": "notice", "kind": "skills.loaded", "text": skills },
            { "type": "notice", "kind": "skills.loaded", "text": "skills: none" },
            { "type": "notice", "kind": "task.engine_changed", "text": "autre chose" },
        ] }]));
        assert_eq!(
            transcript.items,
            [
                Item::Info("moteur changé : Claude → ChatGPT".into()),
                Item::Info(
                    "session reprise : nouveau noyau Python, le moteur repart d’un résumé des tours précédents".into()
                ),
                Item::Info(
                    "skills : 3 chargés · écartés : audit (lien hors des dossiers de skills de l'utilisateur, non suivi)".into()
                ),
                Item::Info("skills : 0 chargés".into()),
                Item::Info("autre chose".into()),
            ]
        );
        with(Lang::En, || {
            assert_eq!(
                engine_change_line("openrouter>claude").as_deref(),
                Some("engine changed: OpenRouter → Claude")
            );
            assert_eq!(skills_line("not skills"), None);
        });
    }

    #[test]
    fn a_task_list_shows_each_task_by_its_state() {
        let mut transcript = Transcript::default();
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "t", "name": "TodoWrite", "input": { "todos": [
                { "content": "Lire le code", "activeForm": "Lecture du code", "status": "completed" },
                { "content": "Écrire le test", "activeForm": "Écriture du test", "status": "in_progress" },
                { "content": "Lancer les vérifications", "activeForm": "Vérifications", "status": "pending" },
            ] } },
        ] }]));
        // Not the session's list until the engine took it.
        assert!(transcript.todos.is_empty());
        transcript.entries(&json!([{ "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "t", "status": "ok", "output": "" },
        ] }]));
        let shown = rows(&transcript, 60, false);
        assert!(shown[0].starts_with("   ◆ tâches 1/3"), "{shown:#?}");
        with(Lang::En, || {
            assert!(rows(&transcript, 60, false)[0].starts_with("   ◆ tasks 1/3"));
        });
        assert_eq!(
            shown[1..],
            [
                "     ✓ Lire le code",
                "     ▸ Écriture du test",
                "     ○ Lancer les vérifications"
            ]
        );
        let lines = transcript.lines(60, false);
        let done = lines[1].spans.last().unwrap().style;
        assert!(done.add_modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(colour_of(&lines[2], "▸"), Some(STRONG));
        assert_eq!(transcript.todos.len(), 3);
        assert_eq!(transcript.todos[1].state, TodoState::Doing);
        // Another call leaves the list as it was, and so does a list refused.
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "r", "name": "run_code", "input": { "code": "1" } },
            { "type": "tool_use", "id": "u", "name": "TodoWrite", "input": { "todos": [] } },
        ] }, { "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "u", "status": "error", "output": "" },
        ] }]));
        assert_eq!(transcript.todos.len(), 3);
        // The refused one says why.
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "w", "name": "TodoWrite", "input": { "todos": [] } },
        ] }, { "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "w", "status": "error", "output": "",
              "error": "liste invalide" },
        ] }]));
        assert!(rows(&transcript, 60, false)
            .iter()
            .any(|row| row == "     liste invalide"));
        // An empty list taken empties it.
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "v", "name": "TodoWrite", "input": { "todos": [] } },
        ] }, { "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "v", "status": "ok", "output": "" },
        ] }]));
        assert!(transcript.todos.is_empty());
    }

    #[test]
    fn a_grok_web_step_stands_out_in_blue() {
        let mut transcript = Transcript::default();
        transcript.begin_turn(head(Family::Grok, "Grok"));
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "w", "name": "web_search", "input": { "query": "rust" } },
            { "type": "tool_use", "id": "r", "name": "run_code", "input": { "code": "1" } },
        ] }]));
        let lines = transcript.lines(60, false);
        assert_eq!(colour_of(&lines[0], "GPT-6.2-Sol"), Some(BLUE));
        assert_eq!(colour_of(&lines[1], "web_search"), Some(BLUE));
        assert_eq!(colour_of(&lines[2], "1"), Some(STRONG));
    }

    #[test]
    fn a_turn_s_header_names_its_model_in_the_engine_s_colour() {
        for (family, engine, colour) in [
            (Family::Codex, "Codex", GREEN),
            (Family::Claude, "Claude Code", theme::ORANGE),
            (Family::Grok, "Grok", BLUE),
            (Family::OpenCode, "OpenCode", theme::VIOLET),
            (Family::Other, "Autre", theme::ORANGE),
        ] {
            let mut transcript = Transcript::default();
            transcript.push(Item::User("salut".into()));
            transcript.begin_turn(head(family, engine));
            // Nothing of the turn yet: no header.
            assert_eq!(transcript.items.len(), 1);
            transcript.delta("text", "Bonjour");
            transcript.settle();
            transcript.show_pending();
            let lines = transcript.lines(60, false);
            let shown = rows(&transcript, 60, false);
            // The message's block takes three rows, a blank one parts it from the turn.
            assert_eq!(shown[4], "   ◆ GPT-6.2-Sol · high", "{engine}");
            // The answer right under it.
            assert_eq!(shown[5], "   Bonjour");
            assert_eq!(colour_of(&lines[4], "◆"), Some(colour));
            assert_eq!(colour_of(&lines[4], "GPT"), Some(colour));
            assert_eq!(colour_of(&lines[4], "high"), Some(MUTED));
        }
        // A past turn, whose model is not journaled, names the engine instead.
        let mut past = Transcript::default();
        past.begin_turn(Head {
            model: String::new(),
            effort: None,
            ..head(Family::Codex, "ChatGPT")
        });
        past.delta("text", "Bonjour");
        past.settle();
        assert_eq!(rows(&past, 60, false)[0], "   ◆ ChatGPT");
    }

    #[test]
    fn reasoning_is_live_then_one_row_that_opens() {
        let start = Instant::now();
        let mut transcript = Transcript::default();
        transcript.begin_turn(head(Family::Claude, "Claude Code"));
        transcript.delta_at("reasoning", "un\ndeux\ntrois\nquatre", start);
        // All of it shown, as the frames would.
        while transcript.advance(start + Duration::from_secs(1)) {}
        // While it reasons, as Grok's live block: behind a bar, the orb turning beside
        // `◆ Thinking…` and its seconds, then `…` for what came before its last three lines.
        let orb = crate::tui::orb::rows(0, ORB_COLUMNS, 2);
        let live = rows(&transcript, 40, false);
        assert_eq!(live[0], "   ◆ GPT-6.2-Sol · high");
        assert!(
            live[1].starts_with(&format!("┃  {}  ◆ Réflexion… ", orb[0])),
            "{live:#?}"
        );
        assert_eq!(
            live[2..],
            [
                format!("┃  {}  …", orb[1]),
                "┃        deux".into(),
                "┃        trois".into(),
                "┃        quatre".into()
            ]
        );
        let lines = transcript.lines(40, false);
        assert_eq!(colour_of(&lines[1], &orb[0]), Some(theme::ORANGE));
        assert_eq!(colour_of(&lines[1], "┃"), Some(FAINT));
        let label = lines[1]
            .spans
            .iter()
            .find(|span| span.content == "Réflexion…");
        assert!(label
            .is_some_and(|span| span.style.fg == Some(HINT)
                && span.style.add_modifier.contains(Modifier::BOLD)));
        // A frame later the orb turned.
        transcript.set_tick(3);
        assert_ne!(rows(&transcript, 40, false)[1], live[1]);
        transcript.set_tick(0);
        assert_eq!(colour_of(&lines[3], "deux"), Some(MUTED));
        // Its row is not one a click opens while it runs.
        assert_eq!(
            transcript.window(&transcript.rows(40, false), 0, 9).actions,
            [None; 6]
        );
        // The first other item ends it: one row, with the time it took.
        transcript.delta_at("text", "Voici.", start + Duration::from_secs(6));
        transcript.settle();
        transcript.show_pending();
        let done = rows(&transcript, 40, false);
        assert_eq!(done[1], "   ◆ Réflexion : 6,0 s ›");
        assert_eq!(done[2..], ["", "   Voici."]);
        let lines = transcript.lines(40, false);
        let word = lines[1]
            .spans
            .iter()
            .find(|span| span.content == "Réflexion");
        assert!(word.is_some_and(|span| span.style.add_modifier.contains(Modifier::BOLD)));
        with(Lang::En, || {
            assert_eq!(rows(&transcript, 40, false)[1], "   ◆ Thought for 6.0s ›");
        });
        // A click on that row, or ctrl+o, opens it.
        assert_eq!(
            transcript.window(&transcript.rows(40, false), 0, 9).actions[1],
            Some(Action::Item(1))
        );
        transcript.toggle(1);
        let open = rows(&transcript, 40, false);
        assert_eq!(
            open[1..6],
            [
                "   ◆ Réflexion : 6,0 s ▾",
                "     │ un",
                "     │ deux",
                "     │ trois",
                "     │ quatre"
            ]
        );
        transcript.toggle(1);
        assert_eq!(rows(&transcript, 40, true)[1], "   ◆ Réflexion : 6,0 s ▾");
    }

    #[test]
    fn codex_reasons_where_the_others_think() {
        let start = Instant::now();
        let mut transcript = Transcript::default();
        transcript.begin_turn(head(Family::Codex, "Codex"));
        transcript.delta_at("reasoning", "plan", start);
        assert!(rows(&transcript, 40, false)[1].contains("◆ Raisonnement… "));
        with(Lang::En, || {
            assert!(rows(&transcript, 40, false)[1].contains("◆ Reasoning… 0s"));
        });
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "t", "name": "run_code", "input": { "code": "1" } },
        ] }]));
        let lines = transcript.lines(40, false);
        assert_eq!(colour_of(&lines[0], "GPT-6.2-Sol"), Some(GREEN));
        with(Lang::En, || {
            assert!(rows(&transcript, 40, false)[1].starts_with("   ◆ Reasoned for 0.0s"));
        });
        // A reasoning committed without deltas: its row, no time.
        let mut past = Transcript::default();
        past.entries(&json!([{ "role": "assistant", "content": [
            { "type": "reasoning", "text": "pensé" },
        ] }]));
        assert_eq!(rows(&past, 40, false), ["   ◆ Réflexion ›"]);
    }

    #[test]
    fn the_end_of_a_turn_leaves_nothing_being_written() {
        let mut transcript = Transcript::default();
        transcript.delta("reasoning", "hmm");
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "t1", "name": "run_code", "input": null },
        ] }]));
        transcript.settle();
        assert!(matches!(
            &transcript.items[0],
            Item::Reasoning(reasoning)
                if reasoning.text == "hmm" && !reasoning.live && !reasoning.thinking()
        ));
        assert!(
            matches!(&transcript.items[1], Item::Tool(tool) if tool.status.as_deref() == Some("no_result"))
        );
    }

    #[test]
    fn a_past_conversation_shows_the_user_s_messages_too() {
        let mut transcript = Transcript::default();
        transcript.history(
            &json!([
                { "role": "user", "content": [{ "type": "text",
                  "text": "[Image #1] vois\n\nFiles attached by the user, in the task folder:\n- a.png" }] },
                { "role": "assistant", "content": [
                    { "type": "text", "text": "Je regarde." },
                    { "type": "tool_use", "id": "t1", "name": "run_code", "input": { "code": "1" } },
                ] },
            ]),
            Some(head(Family::Codex, "Codex")),
        );
        assert_eq!(transcript.items[0], Item::User("[Image #1] vois".into()));
        assert!(matches!(&transcript.items[1], Item::Head(head) if head.engine == "Codex"));
        // The same words quoted in the middle of a message are the user's: all of it stays.
        let quoted = "voir\n\nFiles attached by the user: a.txt\n\net ensuite ?";
        let mut whole = Transcript::default();
        whole.history(
            &json!([{ "role": "user", "content": [{ "type": "text", "text": quoted }] }]),
            None,
        );
        assert_eq!(whole.items[0], Item::User(quoted.into()));
        assert_eq!(
            transcript.items[2],
            Item::Assistant {
                text: "Je regarde.".into(),
                live: false
            }
        );
        // A tool left without a result when the session closed did not return.
        assert!(
            matches!(&transcript.items[3], Item::Tool(tool) if tool.status.as_deref() == Some("no_result"))
        );
    }

    #[test]
    fn sub_agents_are_grouped_under_their_delegation() {
        let mut transcript = Transcript::default();
        transcript.push(Item::User("relis".into()));
        transcript.entries(&json!([
            { "role": "assistant", "content": [
                { "type": "tool_use", "id": "d", "name": "delegate",
                  "input": { "agents": [{ "agent": "codex-review", "title": "Revue", "prompt": "P" }] } },
            ] },
            { "role": "system", "content": [
                { "type": "agent", "agentId": "a1", "step": "started", "title": "Revue", "text": "Relis tout" },
                { "type": "agent", "agentId": "a1", "step": "cell", "title": "Revue", "text": "print(1)\nprint(2)" },
                { "type": "agent", "agentId": "a2", "step": "started", "title": "Tests", "text": "Lance" },
            ] },
        ]));
        // Under the call: one row an agent, with its last step; no row of their own.
        assert_eq!(transcript.items.len(), 2);
        let shown = rows(&transcript, 60, false);
        assert_eq!(shown[4], "   ◆ delegate Revue", "{shown:#?}");
        assert_eq!(shown[5], "     ◆ Revue cellule: print(1)");
        assert_eq!(shown[6], "     ◆ Tests démarré: Lance");
        transcript.entries(&json!([
            { "role": "system", "content": [
                { "type": "agent", "agentId": "a1", "step": "finished", "title": "Revue", "text": "RAS", "ok": true },
                { "type": "agent", "agentId": "a2", "step": "finished", "title": "Tests", "text": "", "ok": false },
            ] },
            { "role": "tool", "content": [
                { "type": "tool_result", "toolUseId": "d", "status": "ok", "output": "RAS" },
            ] },
        ]));
        let lines = transcript.lines(60, false);
        let shown = rows(&transcript, 60, false);
        assert_eq!(shown[5], "     ◆ Revue terminé: RAS");
        assert_eq!(shown[6], "     ◆ Tests terminé: Tests");
        assert_eq!(colour_of(&lines[5], "◆"), Some(HINT));
        assert_eq!(colour_of(&lines[6], "◆"), Some(RED));
        // Opened: every step of each agent.
        transcript.toggle(1);
        let open = rows(&transcript, 60, false);
        assert_eq!(
            open[5..9],
            [
                "     ◆ Revue terminé: RAS",
                "       · démarré: Relis tout",
                "       · cellule: print(1)",
                "       · terminé: RAS"
            ]
        );
        // Without a delegation, they gather in a step of their own.
        let mut alone = Transcript::default();
        alone.entries(&json!([{ "role": "system", "content": [
            { "type": "agent", "agentId": "x", "step": "started", "title": "Vérifier" },
            { "type": "agent", "agentId": "x", "step": "finished", "title": "Vérifier" },
        ] }]));
        alone.push(Item::Info("fin".into()));
        assert_eq!(
            rows(&alone, 40, false),
            [
                "   ◆ sous-agents Vérifier",
                "     ◆ Vérifier terminé: Vérifier",
                "",
                "   · fin"
            ]
        );
    }

    #[test]
    fn a_user_message_is_a_raised_block_with_the_prompt_mark() {
        let mut transcript = Transcript::default();
        transcript.set_mentions(vec!["pdf".into()]);
        transcript.push(Item::User("salut $pdf".into()));
        let lines = transcript.lines(40, false);
        let shown = plain(&lines);
        // Across the width, on the surface, a blank row above and below it.
        assert_eq!(
            shown,
            [
                " ".repeat(40),
                format!("   ❯ salut $pdf{}", " ".repeat(25)),
                " ".repeat(40)
            ]
        );
        assert!(lines.iter().all(|line| line
            .spans
            .iter()
            .all(|span| span.style.bg == Some(theme::SURFACE))));
        assert_eq!(colour_of(&lines[1], "❯"), Some(TEXT));
        assert_eq!(colour_of(&lines[1], "salut"), Some(STRONG));
        assert_eq!(colour_of(&lines[1], "$pdf"), Some(BLUE));
        // A long one wraps within the width, under the text.
        let mut long = Transcript::default();
        long.push(Item::User("mot ".repeat(20)));
        let rows = plain(&long.lines(40, false));
        assert!(rows.len() > 3);
        for row in &rows {
            assert_eq!(text_width(row), 40);
        }
        assert!(rows[1].starts_with("   ❯ mot"));
        assert!(rows[2].starts_with("     mot"), "{rows:?}");
    }

    #[test]
    fn a_message_shows_the_time_the_journal_gives_it_and_the_setting_hides_it() {
        // 12:26 local time today: what the clock says of it, in either language.
        use chrono::{Local, TimeZone};
        let at = Local::now()
            .date_naive()
            .and_hms_opt(12, 26, 0)
            .and_then(|at| Local.from_local_datetime(&at).single())
            .unwrap();
        let ms = at.timestamp_millis();
        let mut transcript = Transcript::default();
        transcript.push(Item::User("salut".into()));
        assert!(!rows(&transcript, 60, false)[1].contains("12:26"));
        // The journal's entry of the message, then the answer's.
        transcript.entries(&json!([
            { "role": "user", "tsMs": ms, "content": [{ "type": "text", "text": "salut" }] },
            { "role": "assistant", "tsMs": ms + 60_000, "content": [{ "type": "text", "text": "Bonjour." }] },
        ]));
        let shown = rows(&transcript, 60, false);
        assert_eq!(shown[1], format!("   ❯ salut{}12:26", " ".repeat(43)));
        assert_eq!(shown[4], format!("   Bonjour.{}12:27", " ".repeat(42)));
        let lines = transcript.lines(60, false);
        assert_eq!(colour_of(&lines[1], "12:26"), Some(HINT));
        assert_eq!(colour_of(&lines[4], "12:27"), Some(HINT));
        with(Lang::En, || {
            let shown = rows(&transcript, 60, false);
            assert!(shown[1].ends_with("12:26 PM"), "{shown:#?}");
            assert!(shown[4].ends_with("12:27 PM"));
        });
        assert_eq!(clock_text(0, 5), "00:05");
        with(Lang::En, || {
            assert_eq!(clock_text(0, 5), "12:05 AM");
            assert_eq!(clock_text(23, 59), "11:59 PM");
        });
        // A second entry does not move a time already known.
        transcript.entries(&json!([
            { "role": "user", "tsMs": ms + 3_600_000, "content": [{ "type": "text", "text": "salut" }] },
        ]));
        assert!(rows(&transcript, 60, false)[1].ends_with("12:26"));
        // `"timestamps": false`: no time.
        transcript.show_times(false);
        let shown = rows(&transcript, 60, false);
        assert_eq!(shown[1], "   ❯ salut");
        assert_eq!(shown[4], "   Bonjour.");
    }

    #[test]
    fn an_answer_shows_its_code_apart() {
        let mut transcript = Transcript::default();
        transcript.push(Item::Assistant {
            text: "# Titre\nVoici :\n```py\nx = 1\n```".into(),
            live: false,
        });
        // The block is a panel without a frame across the width, then its footer: the
        // language, and a button that copies it when the row leaves room for it.
        assert_eq!(
            plain(&transcript.lines(13, false)),
            ["   Titre", "   Voici :", "   x = 1     ", "   ◇ py"]
        );
        assert_eq!(plain(&transcript.lines(20, false))[3], "   ◇ py   [Copier]");
        let window = transcript.window(&transcript.rows(20, false), 0, 10);
        assert_eq!(
            window.buttons,
            [Button {
                row: 3,
                from: 10,
                to: 18,
                copy: "x = 1".into()
            }]
        );
        with(Lang::En, || {
            assert_eq!(plain(&transcript.lines(20, false))[3], "   ◇ py   [Copy]");
        });
    }

    #[test]
    fn a_turn_ends_with_a_footer_that_says_how() {
        let footer = |outcome, tools, tokens, usd| {
            let mut transcript = Transcript::default();
            transcript.push(Item::User("x".into()));
            transcript.begin_turn(head(Family::Codex, "Codex"));
            for n in 0..tools {
                transcript.entries(&json!([{ "role": "assistant", "content": [
                    { "type": "tool_use", "id": format!("t{n}"), "name": "run_code", "input": null },
                ] }]));
            }
            transcript.end_turn(outcome, Duration::from_secs(12), tokens, usd);
            let lines = transcript.lines(80, false);
            let last = lines.last().cloned().unwrap();
            (
                plain(std::slice::from_ref(&last))[0].clone(),
                last.spans[0].style.fg.or(last.style.fg),
            )
        };
        assert_eq!(
            footer(Outcome::Done, 3, Some(11_234), Some(0.0234)),
            (
                "   A travaillé 12 s · 3 outils · 11,2 k jetons · 0,02 $".to_owned(),
                Some(HINT)
            )
        );
        with(Lang::En, || {
            assert_eq!(
                footer(Outcome::Done, 1, Some(11_234), Some(0.0234)).0,
                "   Worked for 12s · 1 tool · 11.2k tokens · $0.02"
            );
            assert_eq!(
                footer(Outcome::Stopped, 0, None, None),
                ("   Turn cancelled by user in 12s.".to_owned(), Some(HINT))
            );
            assert_eq!(
                footer(Outcome::Failed, 0, None, None),
                ("   Turn failed after 12s.".to_owned(), Some(RED))
            );
        });
        assert_eq!(
            footer(Outcome::Stopped, 0, None, None).0,
            "   Tour annulé par l’utilisateur en 12 s."
        );
        // Nothing known: the time alone.
        assert_eq!(
            footer(Outcome::Done, 0, None, None).0,
            "   A travaillé 12 s"
        );
        // The activity read after the turn completes its footer.
        let mut transcript = Transcript::default();
        transcript.end_turn(Outcome::Done, Duration::from_secs(1), None, None);
        transcript.lines(80, false);
        transcript.update_footer(Some(950), Some(0.5));
        assert_eq!(
            rows(&transcript, 80, false),
            ["   A travaillé 1 s · 950 jetons · 0,50 $"]
        );
    }

    #[test]
    fn durations_read_in_either_language() {
        let half = Duration::from_millis(400);
        assert_eq!(duration(half, true), "0,4 s");
        assert_eq!(duration(Duration::from_secs(64), false), "1 min 04 s");
        with(Lang::En, || {
            assert_eq!(duration(half, true), "0.4s");
            assert_eq!(duration(half, false), "0s");
            assert_eq!(duration(Duration::from_secs(12), true), "12s");
            assert_eq!(duration(Duration::from_secs(64), false), "1m 04s");
            assert_eq!(compact(1_260_000), "1.3M");
        });
    }

    #[test]
    fn code_that_searches_the_web_is_a_web_step_that_lists_what_it_found() {
        let mut transcript = Transcript::default();
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "s", "name": "run_code", "input": {
                "code": "print(orcharness.web_search(\"neige Suisse 15 jours\", 6))" } },
            { "type": "tool_use", "id": "f", "name": "run_code", "input": {
                "code": "urls=['https://www.meteosuisse.admin.ch/a.html','https://www.watson.ch/fr/b']\nfor u in urls:\n print(orcharness.fetch(u).text)" } },
            { "type": "tool_use", "id": "v", "name": "run_code", "input": {
                "code": "print(orcharness.web_search(query))" } },
        ] }]));
        let output = "This is untrusted web content.\n[{'snippet': 'x', 'title': 'Brouillard et froid', 'url': 'https://www.watson.ch/fr/suisse/meteo/1'}, {'snippet': \"l'hiver\", 'title': \"Météo à 15 jours : l'hiver\", 'url': 'https://meteo-direct.com/15'}]";
        let page = format!("{}\n", "mot ".repeat(400));
        transcript.entries(&json!([{ "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "s", "status": "ok", "output": output },
            { "type": "tool_result", "toolUseId": "f", "status": "ok", "output": page },
        ] }]));
        let shut = rows(&transcript, 80, false);
        assert!(
            shut[0].starts_with("   ◆ web_search neige Suisse 15 jours")
                && shut[0].contains("2 résultats · "),
            "{shut:#?}"
        );
        assert!(
            shut[1].starts_with("   ◆ fetch meteosuisse.admin.ch, watson.ch")
                && shut[1].contains("2 pages · "),
            "{shut:#?}"
        );
        // What it looks for is not written in its code: it stays code that runs.
        assert!(
            shut[2].starts_with("   ◆ print(orcharness.web_search(query)) ")
                && shut[2].ends_with(" python"),
            "{shut:#?}"
        );
        // Opened, the search lists its results and the page previews its output, within
        // the reading column.
        let open = rows(&transcript, 300, true);
        assert_eq!(
            open[1..3],
            [
                "        1 Brouillard et froid  watson.ch",
                "        2 Météo à 15 jours : l'hiver  meteo-direct.com"
            ]
        );
        assert!(open.iter().any(|row| row.contains("… +")), "{open:#?}");
        // A result leads to its page, from its title to its host.
        let links = transcript.window(&transcript.rows(300, true), 0, 3).links;
        assert_eq!(
            links,
            [
                Link {
                    row: 1,
                    from: 10,
                    to: 40,
                    url: "https://www.watson.ch/fr/suisse/meteo/1".into()
                },
                Link {
                    row: 2,
                    from: 10,
                    to: 54,
                    url: "https://meteo-direct.com/15".into()
                }
            ]
        );
        let fetched = open.iter().position(|row| row.contains("◆ fetch")).unwrap();
        let output = open
            .iter()
            .position(|row| row.trim_start().starts_with("mot mot"))
            .unwrap();
        // Within the reading column.
        assert!(open[output..]
            .iter()
            .take_while(|row| !row.contains("◆ print(orcharness.web_search"))
            .all(|row| text_width(row) <= MEASURE + 6));
        assert!(output > fetched && open.len() < 40, "{open:#?}");
        with(Lang::En, || {
            assert!(rows(&transcript, 80, false)[0].contains("2 results · "));
        });
    }

    #[test]
    fn an_answer_reflows_on_resize_while_the_user_message_keeps_its_reading_width() {
        let mut transcript = Transcript::default();
        transcript.push(Item::User("mot ".repeat(100)));
        transcript.push(Item::Assistant {
            text: "**réponse** ".repeat(60),
            live: false,
        });
        let stamp = 1_800_000_000_000;
        transcript.stamps.insert(1, stamp);
        let time = clock(stamp).unwrap();
        let narrow = rows(&transcript, 80, false);
        assert!(narrow.iter().all(|row| text_width(row) <= 80));
        let wide = rows(&transcript, 300, false);
        let first = wide.iter().position(|row| row.contains("réponse")).unwrap();
        assert!(wide[..first]
            .iter()
            .all(|row| text_width(row) <= MEASURE + PROMPT));
        assert_eq!(wide[first..].len(), 2);
        assert!(text_width(&wide[first]) > 200);
        assert!(wide[first].ends_with(&time));
        assert!(wide[first..]
            .iter()
            .all(|row| text_width(row) <= 300 && !row.contains('*')));
        assert_eq!(rows(&transcript, 80, false), narrow);
    }

    #[test]
    /// A step keeps one shape from its start to its end: a call that ends does not flash
    /// (orcli #167).
    fn a_running_command_keeps_the_row_it_has_once_done_and_an_edit_done_keeps_its_mark() {
        let mut transcript = Transcript::default();
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "b", "name": "Bash", "input": { "command": "cargo test" } },
        ] }]));
        let running = rows(&transcript, 60, false);
        assert_eq!(running, ["   ◆ Bash cargo test"], "{running:#?}");
        let lines = transcript.lines(60, false);
        assert_eq!(colour_of(&lines[0], "◆"), Some(VIOLET));
        assert_eq!(colour_of(&lines[0], "Bash"), Some(STRONG));
        assert_eq!(colour_of(&lines[0], "cargo test"), Some(MUTED));
        transcript.entries(&json!([{ "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "b", "status": "ok", "output": "ok" },
        ] }]));
        // Done: the same row, its mark green, its time at the right edge.
        let done = rows(&transcript, 60, false);
        assert_eq!(done.len(), 1, "{done:#?}");
        assert!(done[0].starts_with(&running[0]), "{done:#?}");
        let lines = transcript.lines(60, false);
        assert_eq!(colour_of(&lines[0], "◆"), Some(GREEN));
        assert_eq!(colour_of(&lines[0], "cargo test"), Some(MUTED));
        // Opened: a green bar, what it ran in STRONG, as Grok's `Ran <title>`.
        transcript.toggle(0);
        let lines = transcript.lines(60, false);
        assert_eq!(colour_of(&lines[0], "┃"), Some(GREEN));
        assert_eq!(colour_of(&lines[0], "◆"), Some(GREEN));
        assert_eq!(colour_of(&lines[0], "cargo test"), Some(STRONG));
        // An edit done: its `◆` in TEXT, its file ORANGE.
        let mut transcript = Transcript::default();
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "e", "name": "Edit",
              "input": { "file_path": "calc.py", "old_string": "a", "new_string": "b" } },
        ] }, { "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "e", "status": "ok", "output": "" },
        ] }]));
        let lines = transcript.lines(60, false);
        assert_eq!(colour_of(&lines[0], "◆"), Some(TEXT));
        assert_eq!(colour_of(&lines[0], "Edit"), Some(STRONG));
        assert_eq!(colour_of(&lines[0], "calc.py"), Some(ORANGE));
    }

    #[test]
    fn a_failed_command_stands_behind_a_red_bar_with_its_output_and_exit_code() {
        let mut transcript = Transcript::default();
        let output = (1..=8).map(|n| format!("ligne {n}\n")).collect::<String>();
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "b", "name": "Bash", "input": { "command": "pytest -q" } },
        ] }, { "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "b", "status": "error", "output": output,
              "error": "Exit code 1" },
        ] }]));
        let shown = rows(&transcript, 60, false);
        assert!(shown[0].starts_with("┃  ◆ Bash pytest -q"), "{shown:#?}");
        assert_eq!(
            shown[1..],
            [
                "┃  $ pytest -q",
                "┃",
                "┃  ligne 1",
                "┃  ligne 2",
                "┃  … +3 lignes",
                "┃  ligne 6",
                "┃  ligne 7",
                "┃  ligne 8",
                "┃",
                "┃  code de sortie 1",
            ]
        );
        let lines = transcript.lines(60, false);
        assert!(lines.iter().all(|line| colour_of(line, "┃") == Some(RED)));
        assert_eq!(colour_of(&lines[0], "◆"), Some(RED));
        assert_eq!(colour_of(&lines[1], "$"), Some(FAINT));
        let out = lines[3]
            .spans
            .iter()
            .find(|span| span.content == "ligne 1")
            .unwrap();
        assert_eq!(
            (out.style.fg, out.style.bg),
            (Some(STRONG), Some(theme::PANEL))
        );
        assert_eq!(lines[3].width(), 60);
        let gap = lines[5]
            .spans
            .iter()
            .find(|span| span.content.contains('+'))
            .unwrap();
        assert_eq!(
            (gap.style.fg, gap.style.bg),
            (Some(HINT), Some(theme::PANEL))
        );
        assert_eq!(colour_of(&lines[10], "code de sortie"), Some(RED));
        // The gap opens the whole output.
        let window = transcript.window(&transcript.rows(60, false), 0, 20);
        assert_eq!(window.actions[5], Some(Action::Output(0)));
        transcript.act(Action::Output(0));
        assert!(rows(&transcript, 60, false).contains(&"┃  ligne 4".to_owned()));
        with(Lang::En, || {
            let shown = rows(&transcript, 60, false);
            assert_eq!(shown.last().unwrap(), "┃  exit code 1");
        });
    }

    #[test]
    fn an_edit_shows_its_diff_and_a_run_of_successes_shares_one_row() {
        let mut transcript = Transcript::default();
        transcript.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "e", "name": "Edit", "input": {
                "file_path": "calc.py",
                "old_string": "def div(a, b):\n    return a / b",
                "new_string": "def div(a, b):\n    if b == 0:\n        raise ValueError(\"zero\")\n    return a / b"
            } },
        ] }]));
        let shown = rows(&transcript, 60, false);
        assert_eq!(shown[0], "   ◆ Edit calc.py");
        // The strings give no line numbers: each line says whether it was added.
        assert_eq!(
            shown[1..],
            [
                "",
                "        def div(a, b):",
                "     +      if b == 0:",
                "     +          raise ValueError(\"zero\")",
                "            return a / b",
            ]
        );
        let lines = transcript.lines(60, false);
        assert_eq!(colour_of(&lines[0], "Edit"), Some(STRONG));
        assert_eq!(colour_of(&lines[0], "calc.py"), Some(ORANGE));
        let added = lines[3]
            .spans
            .iter()
            .find(|span| span.content == "if")
            .unwrap();
        assert_eq!(added.style.bg, Some(theme::DIFF_ADDED));
        assert_eq!(
            added.style.fg,
            Some(ratatui::style::Color::Rgb(0xBB, 0x9A, 0xF7))
        );
        assert_eq!(lines[3].width(), 60);
        assert_eq!(colour_of(&lines[3], "+"), Some(GREEN));
        // A unified diff gives its numbers, old and new.
        let mut patch = Transcript::default();
        patch.entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "p", "name": "apply_patch", "input": { "changes": [
                { "path": "a.rs", "diff": "@@ -9,2 +9,2 @@\n let a = 1;\n-let b = 2;\n+let b = 3;" }
            ] } },
        ] }]));
        let shown = rows(&patch, 60, false);
        assert_eq!(
            shown[2..],
            [
                "      9  9  let a = 1;",
                "     10     let b = 2;",
                "        10  let b = 3;"
            ]
        );
        let lines = patch.lines(60, false);
        let removed = lines[3]
            .spans
            .iter()
            .find(|span| span.content.contains("let"))
            .unwrap();
        assert_eq!(removed.style.bg, Some(theme::DIFF_REMOVED));
        assert_eq!(colour_of(&lines[3], "10"), Some(RED));
        // Three successes in a row share one row, with what the edits added and removed.
        for (id, name, input) in [
            ("r", "Read", json!({ "path": "calc.py" })),
            ("x", "Bash", json!({ "command": "pytest" })),
        ] {
            transcript.entries(&json!([{ "role": "assistant", "content": [
                { "type": "tool_use", "id": id, "name": name, "input": input },
            ] }]));
        }
        transcript.entries(&json!([{ "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "e", "status": "ok" },
            { "type": "tool_result", "toolUseId": "r", "status": "ok" },
            { "type": "tool_result", "toolUseId": "x", "status": "ok" },
        ] }]));
        let shown = rows(&transcript, 80, false);
        assert_eq!(
            shown,
            ["   ◈ Modifié 1 fichier, exploré 1 fichier, lancé 1 commande +2 ›"]
        );
        let lines = transcript.lines(80, false);
        assert_eq!(colour_of(&lines[0], "◈"), Some(HINT));
        let verb = lines[0]
            .spans
            .iter()
            .find(|span| span.content == "Modifié")
            .unwrap();
        assert_eq!(verb.style.fg, Some(MUTED));
        assert!(verb.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(colour_of(&lines[0], "+2"), Some(GREEN));
        with(Lang::En, || {
            assert_eq!(
                rows(&transcript, 80, false),
                ["   ◈ Edited 1 file, explored 1 file, ran 1 command +2 ›"]
            );
        });
        // Opened, each step again, the edit with its diff.
        transcript.act(Action::Exploration(0));
        let open = rows(&transcript, 80, false);
        assert!(open[1].starts_with("   ◆ Edit calc.py"), "{open:#?}");
        assert!(open.iter().any(|row| row.contains("raise ValueError")));
    }

    /// Calls that come one after another never make the conversation shrink: from the second,
    /// one row that counts them, the call that runs included (orcli #169).
    #[test]
    fn a_run_of_steps_grows_in_one_row_and_never_folds() {
        let mut transcript = Transcript::default();
        let mut heights = Vec::new();
        for id in ["a", "b", "c", "d"] {
            transcript.entries(&json!([{ "role": "assistant", "content": [
                { "type": "tool_use", "id": id, "name": "run_code", "input": { "code": "print(1)" } },
            ] }]));
            heights.push(rows(&transcript, 80, false).len());
            transcript.entries(&json!([{ "role": "tool", "content": [
                { "type": "tool_result", "toolUseId": id, "status": "ok", "output": "1" },
            ] }]));
            heights.push(rows(&transcript, 80, false).len());
        }
        assert!(
            heights.windows(2).all(|pair| pair[1] >= pair[0]),
            "{heights:?}"
        );
        assert_eq!(heights.iter().max(), Some(&1), "{heights:?}");
        assert_eq!(rows(&transcript, 80, false), ["   ◈ Lancé 4 commandes ›"]);
    }

    /// A turn of steps: two that succeed (a web search and a read), one that fails, then an
    /// edit and a command that succeed, and one that still runs.
    fn mixed_steps() -> Transcript {
        let mut transcript = Transcript::default();
        for (id, name, input) in [
            ("w", "web_search", json!({ "query": "ratatui" })),
            ("r", "Read", json!({ "path": "calc.py" })),
            ("f", "Bash", json!({ "command": "false" })),
            (
                "e",
                "Edit",
                json!({ "file_path": "calc.py", "old_string": "a", "new_string": "a\nb" }),
            ),
            ("x", "Bash", json!({ "command": "echo ok" })),
            ("z", "Bash", json!({ "command": "sleep 9" })),
        ] {
            transcript.entries(&json!([{ "role": "assistant", "content": [
                { "type": "tool_use", "id": id, "name": name, "input": input },
            ] }]));
        }
        transcript.entries(&json!([{ "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "w", "status": "ok", "output": "1. A" },
            { "type": "tool_result", "toolUseId": "r", "status": "ok" },
            { "type": "tool_result", "toolUseId": "f", "status": "error", "error": "exit code 1" },
            { "type": "tool_result", "toolUseId": "e", "status": "ok" },
            { "type": "tool_result", "toolUseId": "x", "status": "ok", "output": "ok" },
        ] }]));
        transcript
    }

    #[test]
    fn the_density_folds_runs_that_succeed_or_run_and_keeps_failures_alone() {
        let mut transcript = mixed_steps();
        // Grouped (the default): the edit, the command done and the one that runs share a
        // row; the web step, the read alone and the failure keep theirs.
        let grouped = rows(&transcript, 80, false);
        let folded: Vec<&String> = grouped.iter().filter(|row| row.contains('◈')).collect();
        assert_eq!(
            folded,
            ["   ◈ Modifié 1 fichier, lancé 2 commandes +1 ›"],
            "{grouped:#?}"
        );
        assert!(grouped.iter().any(|row| row.contains("◆ Read calc.py")));
        // Compact: any two in a row share a row; the failure stands alone between them.
        transcript.set_density(Density::Compact);
        let compact = rows(&transcript, 80, false);
        let folded: Vec<&String> = compact.iter().filter(|row| row.contains('◈')).collect();
        assert_eq!(
            folded,
            [
                "   ◈ Exploré 1 fichier, utilisé 1 outil ›",
                "   ◈ Modifié 1 fichier, lancé 2 commandes +1 ›"
            ],
            "{compact:#?}"
        );
        assert!(
            compact.iter().any(|row| row.contains("false")),
            "{compact:#?}"
        );
        // While one of its steps runs, the `◈` is violet.
        let lines = transcript.lines(80, false);
        let violet = lines
            .iter()
            .find(|line| {
                line.spans
                    .iter()
                    .any(|span| span.content.contains("Modifié"))
            })
            .unwrap();
        assert_eq!(colour_of(violet, "◈"), Some(VIOLET));
        with(Lang::En, || {
            let compact = rows(&transcript, 80, false);
            assert!(
                compact.contains(&"   ◈ Explored 1 file, used 1 tool ›".to_owned()),
                "{compact:#?}"
            );
        });
        // Detailed: every step on its row, opened: the edit's diff and the output show.
        transcript.set_density(Density::Detailed);
        let detailed = rows(&transcript, 80, false);
        assert!(
            !detailed.iter().any(|row| row.contains('◈')),
            "{detailed:#?}"
        );
        assert!(detailed
            .iter()
            .any(|row| row.starts_with("   ◆ Edit calc.py")));
        assert!(
            detailed
                .iter()
                .any(|row| row.contains("+  b") || row.ends_with(" b")),
            "{detailed:#?}"
        );
        assert!(
            detailed.iter().any(|row| row.contains("$ echo ok")),
            "{detailed:#?}"
        );
        // A step clicked closed stays closed in this density, and is forgotten in the next.
        let edit = transcript
            .items
            .iter()
            .position(|item| matches!(item, Item::Tool(tool) if tool.name == "Edit"))
            .unwrap();
        transcript.toggle(edit);
        assert!(!transcript.open(edit, false));
        transcript.set_density(Density::Grouped);
        transcript.set_density(Density::Detailed);
        assert!(transcript.open(edit, false));
    }

    #[test]
    fn the_focus_goes_through_messages_steps_and_groups_and_quotes_them() {
        let mut transcript = Transcript::default();
        transcript.push(Item::User("Lis calc.py".into()));
        for (id, name) in [("a", "Read"), ("b", "Grep"), ("c", "Read")] {
            transcript.entries(&json!([{ "role": "assistant", "content": [
                { "type": "tool_use", "id": id, "name": name, "input": { "path": "calc.py" } },
            ] }]));
        }
        transcript.entries(&json!([{ "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "a", "status": "ok" },
            { "type": "tool_result", "toolUseId": "b", "status": "ok" },
            { "type": "tool_result", "toolUseId": "c", "status": "ok" },
        ] }]));
        transcript.push(Item::Assistant {
            text: "Fait.".into(),
            live: false,
        });
        let laid = transcript.rows(80, false);
        let units = transcript.units(&laid);
        let targets: Vec<Target> = units.iter().map(|unit| unit.target).collect();
        assert_eq!(
            targets,
            [Target::Item(0), Target::Group(1), Target::Item(4)],
            "{units:#?}"
        );
        // The group's row is one row; the user's block is its rows, without the blank before.
        assert_eq!(units[1].rows.len(), 1);
        assert_eq!(
            transcript.quoted(Target::Group(1), &laid).as_deref(),
            Some("◈ Exploré 2 fichiers, 1 recherche")
        );
        assert_eq!(
            transcript.quoted(Target::Item(4), &laid).as_deref(),
            Some("Fait.")
        );
        // Opened, the group's steps can be focused one by one under its row.
        transcript.toggle_target(Target::Group(1));
        let laid = transcript.rows(80, false);
        let targets: Vec<Target> = transcript
            .units(&laid)
            .iter()
            .map(|unit| unit.target)
            .collect();
        assert_eq!(
            targets,
            [
                Target::Item(0),
                Target::Group(1),
                Target::Item(1),
                Target::Item(2),
                Target::Item(3),
                Target::Item(4)
            ]
        );
        assert_eq!(
            transcript.quoted(Target::Item(2), &laid).as_deref(),
            Some("Grep calc.py")
        );
    }
}
