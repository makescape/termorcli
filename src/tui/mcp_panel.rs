//! The MCP servers panel (`/mcp`, `/mcps`), as Grok Build's "MCP Servers": one large frame
//! over the screen, the session engine's servers grouped by origin under a header that
//! folds, one row per server with its status in brackets and its origin against the right
//! edge, a selection bar, a search line, a filter, and a key per action in its last rows.
//! What it knows of the harness, its probes and its sign-in is [`Mcps`]; the app sends the
//! calls and reads their answers.
use super::editor::Editor;
use super::modal::{self, Hint};
use super::theme::{self, CANVAS, FAINT, GREEN, HINT, RED, SELECTED_BG, STRONG, TEXT, YELLOW};
use super::wrap::{truncate, width, wrap};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use serde_json::Value;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// A server before the task: its management reference and its source. A name may be declared by a source
/// the rows no longer show (another engine's), so a probe and its answer go by both.
pub type McpKey = (String, Option<String>);

/// How many probes run at once: each starts a server or opens a connection.
pub const MCP_PROBES: usize = 3;

/// A tool a probe found: its name and the first line of its description.
#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
}

/// One server of the panel: its name, as the harness names it, and its status. Before the
/// task, the `source` of its listing row: a sign-in and a probe name the row's declaration
/// when it is one of the harness's four sources (`claude`, `codex`, `opencode`, `user`),
/// never a project's file. In a session, the source the listing gave that name. The rows
/// are those of the session's engine only, one per name.
#[derive(Debug, Clone, PartialEq)]
pub struct Server {
    pub name: String,
    id: Option<String>,
    pub source: Option<String>,
    pub status: String,
    pub error: Option<String>,
    /// What a probe found (`harness_mcp_probe`), before the task.
    pub tools: Option<Vec<Tool>>,
    /// The file that declares it, as the listing names it; a project's is its source.
    pub file: Option<String>,
    /// Reached over HTTP or SSE: it may sign in.
    pub remote: bool,
}

impl Server {
    pub fn key(&self) -> McpKey {
        (self.reference().to_owned(), self.source.clone())
    }

    pub fn reference(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.name)
    }

    /// The source a probe or a sign-in outside a task names: one of the harness's four.
    pub fn user_source(&self) -> Option<&str> {
        self.source
            .as_deref()
            .filter(|source| crate::mcp::SOURCES.contains(source))
    }

    /// A row of the listing (`harness_mcp_servers`) or of the task's statuses.
    pub fn read(row: &Value) -> Option<Self> {
        let (status, error) = crate::mcp::status_of(row);
        let source = row["source"].as_str().filter(|source| !source.is_empty());
        Some(Self {
            name: row["name"].as_str()?.to_owned(),
            id: row["id"].as_str().map(str::to_owned),
            source: source.map(str::to_owned),
            status: status.to_owned(),
            error: error.map(str::to_owned),
            tools: None,
            file: row["file"].as_str().or(source).map(str::to_owned),
            remote: matches!(row["transport"].as_str(), Some("http" | "sse")),
        })
    }

    /// The file named when orcli does not edit it: the listing's, else its source.
    fn file_label(&self) -> &str {
        self.file
            .as_deref()
            .or(self.source.as_deref())
            .unwrap_or("?")
    }
}

/// The tools of a probe's answer, each with the first line of its description.
pub fn tools_of(probe: &Value) -> Option<Vec<Tool>> {
    tool_list(&probe["tools"])
}

/// A list of tools, each a name or an object with its name and description.
fn tool_list(tools: &Value) -> Option<Vec<Tool>> {
    let tools = tools.as_array()?;
    Some(
        tools
            .iter()
            .filter_map(|tool| {
                let name = tool.as_str().or_else(|| tool["name"].as_str())?;
                let description = tool["description"].as_str().unwrap_or_default();
                Some(Tool {
                    name: name.to_owned(),
                    description: description.lines().next().unwrap_or_default().to_owned(),
                })
            })
            .collect(),
    )
}

/// The tools a session's journal lists for each server (newest first, as the journal
/// reads): the result of its `mcp.tools` calls, else the tools of its `mcp.servers`
/// listing. The harness has no other list in a session.
pub fn journal_tools(events: &Value) -> HashMap<String, Vec<Tool>> {
    let events = || events.as_array().into_iter().flatten();
    let mut found = HashMap::new();
    // The newest `mcp.tools` result of each server first, wherever it sits...
    for event in events() {
        let payload = &event["payload"];
        if event["kind"] == "host.result"
            && payload["method"] == "mcp.tools"
            && payload["ok"] == true
        {
            for (name, tools) in payload["result"].as_object().into_iter().flatten() {
                if let Some(tools) = tool_list(tools) {
                    found.entry(name.clone()).or_insert(tools);
                }
            }
        }
    }
    // ...then, for a server with none, the newest listing that has its tools.
    for event in events().filter(|event| event["kind"] == "mcp.servers") {
        for server in event["payload"]["servers"].as_array().into_iter().flatten() {
            let Some(reference) = crate::mcp::reference_of(server) else {
                continue;
            };
            // Ordinary names may still key a tool result. Give its ID that same result
            // ahead of any tools from the settings event.
            let by_name = server["name"]
                .as_str()
                .and_then(|name| found.get(name))
                .cloned();
            if let Some(tools) =
                by_name.or_else(|| tool_list(&server["tools"]).filter(|tools| !tools.is_empty()))
            {
                found.entry(reference.to_owned()).or_insert(tools);
            }
        }
    }
    found
}

/// Where the start of an MCP sign-in (`harness_mcp_login`) stands, shared with the thread
/// that asked it: the harness answers it only once its discovery is over, and orcli
/// may be leaving by then.
#[derive(Debug)]
pub enum McpStart {
    Asked,
    /// Its answer went to the interface, with the login it gave.
    Answered(Option<u64>),
    /// orcli is leaving: the thread cancels the login the answer gives.
    Abandoned,
}

/// What the panel knows and has under way.
#[derive(Default)]
pub struct Mcps {
    /// The servers, as the harness last gave them; `None` until it has.
    pub servers: Option<Vec<Server>>,
    /// Servers with a connect, a disconnect or a switch of their file in flight.
    pub busy: HashSet<String>,
    /// A read of the statuses is out: no other goes before it answers.
    pub asked: bool,
    /// The project of the session's folder once read (`Some(None)`: none), for the
    /// declarations it adds before the task.
    pub project: Option<Option<String>>,
    /// The folder `project` was read for: another folder (a session resumed elsewhere)
    /// reads its own.
    pub project_folder: Option<std::path::PathBuf>,
    /// The OAuth sign-in waiting, `(login, server)`: cancelled by Esc or on leaving.
    pub login: Option<(u64, String)>,
    /// Logins cancelled before their answer reached the interface: that answer is dropped.
    pub cancelled: HashSet<u64>,
    /// The start of the latest sign-in: its attempt, where it stands, and a signal once its
    /// thread is over.
    pub start: Option<(
        u32,
        Arc<std::sync::Mutex<McpStart>>,
        std::sync::mpsc::Receiver<()>,
    )>,
    /// A read of where that sign-in stands is out.
    pub login_asked: bool,
    /// The opening the reads and probes belong to: an answer of an earlier one is dropped.
    pub opening: u32,
    /// The engine and the task `servers` were read for: rows read for others are neither
    /// shown nor acted on.
    pub scope: (Option<String>, Option<String>),
    /// The engine and the task the read out was sent for: an answer for others is dropped.
    pub asked_for: (Option<String>, Option<String>),
    /// The servers waiting for their probe; the next is last.
    pub queue: Vec<McpKey>,
    /// This opening's servers were all queued once (a manual probe queues only its own).
    pub queued: bool,
    /// Servers with a probe out.
    pub probing: HashSet<McpKey>,
    /// What the probes of this opening found: laid over the listing read again each second.
    pub probed: HashMap<McpKey, Server>,
    /// The tools each probe of this run found, shown in a session too, where the harness
    /// gives no list.
    pub found: HashMap<McpKey, Vec<Tool>>,
    /// The tools the session's journal lists, by server reference ([`journal_tools`]).
    pub journaled: HashMap<String, Vec<Tool>>,
    /// The listing's rows of the engine by name, for the origin of a session's servers.
    pub origins: HashMap<String, Server>,
    /// The opening whose session read the listing for the origins.
    pub origins_asked: Option<u32>,
    /// Declarations of a file the harness does not edit (the folder they were turned off
    /// in, name and source), turned off before the session for this run of orcli: a
    /// task created in that folder leaves each one it holds off from its start
    /// (`mcpDisabled`), never another declaration of the name; elsewhere none is shown
    /// or sent.
    pub deferred: BTreeSet<(std::path::PathBuf, McpKey)>,
    /// The session's folder the panel last read for: the one its choices belong to.
    pub folder: std::path::PathBuf,
    /// The engine and the folder `origins` were read for.
    pub origins_for: Option<(Option<String>, std::path::PathBuf)>,
    pub panel: Panel,
}

impl Mcps {
    /// The status a row shows: `connecting` while orcli connects or probes it,
    /// `deferred` before the session for one turned off for this run.
    pub fn shown<'a>(&'a self, server: &'a Server, session: bool) -> &'a str {
        if self.busy.contains(server.reference()) || self.probing.contains(&server.key()) {
            "connecting"
        } else if !session && self.is_deferred(&server.key()) {
            "deferred"
        } else {
            &server.status
        }
    }

    /// That declaration was turned off for this run in the panel's folder.
    pub fn is_deferred(&self, key: &McpKey) -> bool {
        self.deferred
            .iter()
            .any(|(folder, deferred)| *folder == self.folder && deferred == key)
    }

    /// A session's server with what the listing and the probes said of its name.
    pub fn with_origin(&self, mut server: Server) -> Server {
        if let Some(origin) = self.origins.get(server.reference()) {
            server.source.clone_from(&origin.source);
            server.file.clone_from(&origin.file);
            server.remote = origin.remote;
        }
        // What the session listed first, else what a probe of this run found.
        let journaled = self
            .journaled
            .get(server.reference())
            .or_else(|| self.journaled.get(&server.name));
        server.tools = journaled.or_else(|| self.found.get(&server.key())).cloned();
        server
    }

    /// The names the task a start of `engine` in the session's `folder` creates holds of
    /// the declarations turned off for this run in that folder: by the rows read for that engine and folder, each name
    /// the declaration of its source; without them, an agent's declaration for its own
    /// engine only, any other for every engine (a name the task lacks is ignored).
    pub fn disabled_names(&self, engine: &str, folder: &std::path::Path) -> Vec<String> {
        let read = self
            .origins_for
            .as_ref()
            .is_some_and(|(read, at)| read.as_deref() == Some(engine) && at.as_path() == folder);
        self.deferred
            .iter()
            .filter(|(at, _)| at.as_path() == folder)
            .map(|(_, key)| key)
            .filter(|(name, source)| match read {
                true => self
                    .origins
                    .get(name)
                    .is_some_and(|origin| origin.source == *source),
                false => match source.as_deref() {
                    Some(agent @ ("claude" | "codex")) => agent == engine,
                    _ => true,
                },
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The rows the panel shows, in order: a header per origin with its counts, then its
    /// servers the search and the filter keep, each followed, when unfolded, by its error
    /// and its tools cut to `room` columns.
    pub fn rows(&self, session: bool, room: usize) -> Vec<Row> {
        let Some(servers) = &self.servers else {
            return Vec::new();
        };
        let panel = &self.panel;
        let mut groups = BTreeMap::<Group, Vec<usize>>::new();
        for (at, server) in servers.iter().enumerate() {
            let group = Group::of(server.source.as_deref());
            groups.entry(group).or_default().push(at);
        }
        let wanted = panel.search.to_lowercase();
        let narrowed = panel.filter != Filter::All || !wanted.is_empty();
        let mut rows = Vec::new();
        for (group, members) in groups {
            let status = |at: &usize| self.shown(&servers[*at], session);
            let ready = members
                .iter()
                .filter(|at| status(at) == "connected")
                .count();
            let kept: Vec<usize> = members
                .iter()
                .copied()
                .filter(|at| panel.filter.keeps(status(at)))
                .filter(|at| servers[*at].name.to_lowercase().contains(&wanted))
                .collect();
            if narrowed && kept.is_empty() {
                continue;
            }
            let open = !panel.folded.contains(&group);
            rows.push(Row::Group {
                group,
                ready,
                total: members.len(),
                open,
            });
            if !open {
                continue;
            }
            for at in kept {
                let server = &servers[at];
                let open = panel.open.contains(&server.key());
                rows.push(Row::Server {
                    at,
                    status: status(&at).to_owned(),
                    open,
                });
                if open {
                    rows.extend(details(at, server, session, room));
                }
            }
        }
        rows
    }

    /// The index in `rows` of the selected row, else of the first one.
    fn at(&self, rows: &[Row]) -> Option<usize> {
        let first = (!rows.is_empty()).then_some(0);
        let Some(selected) = &self.panel.selected else {
            return first;
        };
        rows.iter()
            .position(|row| row.sel(self).as_ref() == Some(selected))
            .or(first)
    }

    /// The rows as the last frame cut them: a detail row is selected by its place among
    /// its server's, which the width changes.
    fn drawn_rows(&self, session: bool) -> Vec<Row> {
        self.rows(session, self.panel.room.get().unwrap_or(usize::MAX))
    }

    /// The server of the selected row (a server or one of its detail rows), with the
    /// status it shows.
    pub fn selected(&self, session: bool) -> Option<(Server, String)> {
        let rows = self.drawn_rows(session);
        let at = self.at(&rows)?;
        let server = match &rows[at] {
            Row::Server { at, .. } | Row::Tool { of: at, .. } | Row::Note { of: at, .. } => {
                self.servers.as_ref()?.get(*at)?
            }
            Row::Group { .. } => return None,
        };
        Some((server.clone(), self.shown(server, session).to_owned()))
    }

    /// The selection moved by `by` rows (headers, servers and the lines of an unfolded
    /// server, so that the end of a long one is reached), stopping at the ends.
    pub fn step(&mut self, session: bool, by: isize) {
        let rows = self.drawn_rows(session);
        let chosen: Vec<usize> = (0..rows.len())
            .filter(|at| rows[*at].sel(self).is_some())
            .collect();
        let Some(last) = chosen.len().checked_sub(1) else {
            return;
        };
        let now = self
            .at(&rows)
            .and_then(|at| chosen.iter().position(|row| *row == at))
            .unwrap_or(0);
        let next = now.saturating_add_signed(by).min(last);
        self.panel.selected = rows[chosen[next]].sel(self);
    }

    /// Folds (`Some(false)`), unfolds (`Some(true)`) or turns over (`None`) the selected
    /// header or server; on a line of an unfolded server, folds that server and selects it.
    pub fn fold(&mut self, session: bool, open: Option<bool>) {
        let rows = self.drawn_rows(session);
        let Some(sel) = self.at(&rows).and_then(|at| rows[at].sel(self)) else {
            return;
        };
        let panel = &mut self.panel;
        match sel {
            Sel::Group(group) => {
                let open = open.unwrap_or_else(|| panel.folded.contains(&group));
                match open {
                    true => panel.folded.remove(&group),
                    false => panel.folded.insert(group),
                };
            }
            Sel::Server(key) => {
                let open = open.unwrap_or_else(|| !panel.open.contains(&key));
                match open {
                    true => panel.open.insert(key),
                    false => panel.open.remove(&key),
                };
            }
            Sel::Detail(_, _) if open == Some(true) => {}
            Sel::Detail(key, _) => {
                panel.open.remove(&key);
                panel.selected = Some(Sel::Server(key));
            }
        }
    }
}

/// What an unfolded server (at `of` in `Mcps::servers`) shows under it: its error, then
/// its tools, each line numbered among them.
fn details(of: usize, server: &Server, session: bool, room: usize) -> Vec<Row> {
    let mut lines: Vec<Result<Tool, (String, Color)>> = Vec::new();
    let room = room.saturating_sub(DETAIL).max(1);
    if let Some(error) = &server.error {
        for line in wrap(&plain(error), room) {
            lines.push(Err((line, RED)));
        }
    }
    let note = match &server.tools {
        Some(tools) if !tools.is_empty() => {
            lines.extend(tools.iter().cloned().map(Ok));
            None
        }
        // A failed probe lists nothing: its error says why.
        Some(_) if server.error.is_some() => None,
        Some(_) => Some(tr!("no tools", "aucun outil")),
        None if session => Some(tr!(
            "no tool list yet: the session has not listed this server's tools",
            "pas encore de liste d’outils : la session n’a pas listé les outils de ce serveur"
        )),
        None if server.error.is_some() => None,
        None => Some(tr!(
            "tools not known yet: r probes it again",
            "outils pas encore connus : r le sonde à nouveau"
        )),
    };
    lines.extend(note.map(|note| Err((note.to_owned(), HINT))));
    lines
        .into_iter()
        .enumerate()
        .map(|(n, line)| match line {
            Ok(tool) => Row::Tool { of, n, tool },
            Err((text, color)) => Row::Note { of, n, text, color },
        })
        .collect()
}

/// A server's text (a name, a description, an error) as it can be shown: its control
/// characters (a line break, an escape sequence) as spaces, as the diagnosis shows the
/// harness's reasons.
fn plain(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// Columns before a detail row's text: under the server's name.
const DETAIL: usize = 6;

/// The origin a server's row goes under, in the panel's order.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Group {
    /// An agent's own file (`claude`, `codex`).
    Agent(String),
    OpenCode,
    /// The harness's own file, the one `orcli mcp add` writes.
    Harness,
    /// A project's declaration.
    Project,
    /// A session's server the listing did not name.
    Session,
}

impl Group {
    pub fn of(source: Option<&str>) -> Self {
        match source {
            Some(agent @ ("claude" | "codex")) => Self::Agent(agent.to_owned()),
            Some("opencode") => Self::OpenCode,
            Some("user") => Self::Harness,
            Some(_) => Self::Project,
            None => Self::Session,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Agent(agent) if agent == "codex" => "Codex",
            Self::Agent(_) => "Claude",
            Self::OpenCode => "OpenCode",
            Self::Harness => "orcli",
            Self::Project => tr!("Project", "Projet"),
            Self::Session => tr!("This session", "Cette session"),
        }
    }
}

/// What `f` shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Ready,
    SignIn,
    Failed,
    Disabled,
}

impl Filter {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Ready,
            Self::Ready => Self::SignIn,
            Self::SignIn => Self::Failed,
            Self::Failed => Self::Disabled,
            Self::Disabled => Self::All,
        }
    }

    pub fn keeps(self, status: &str) -> bool {
        match self {
            Self::All => true,
            Self::Ready => status == "connected",
            Self::SignIn => status == "needs_auth",
            Self::Failed => status == "failed",
            Self::Disabled => matches!(status, "disabled" | "deferred"),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => tr!("All", "Tous"),
            Self::Ready => tr!("Ready", "Prêts"),
            Self::SignIn => tr!("Needs sign-in", "Connexion requise"),
            Self::Failed => tr!("Failed", "En échec"),
            Self::Disabled => tr!("Disabled", "Désactivés"),
        }
    }
}

/// A row the selection can rest on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sel {
    Group(Group),
    Server(McpKey),
    /// A line under that unfolded server: its place among them.
    Detail(McpKey, usize),
}

/// A row of the panel.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Group {
        group: Group,
        ready: usize,
        total: usize,
        open: bool,
    },
    /// The server at that index of `Mcps::servers`, with the status it shows.
    Server {
        at: usize,
        status: String,
        open: bool,
    },
    /// A tool of the unfolded server at `of`, the `n`-th of its lines.
    Tool { of: usize, n: usize, tool: Tool },
    /// A line under the unfolded server at `of`: its error, or what is known of its tools.
    Note {
        of: usize,
        n: usize,
        text: String,
        color: Color,
    },
}

impl Row {
    fn sel(&self, mcps: &Mcps) -> Option<Sel> {
        match self {
            Row::Group { group, .. } => Some(Sel::Group(group.clone())),
            Row::Server { at, .. } => Some(Sel::Server(mcps.servers.as_ref()?.get(*at)?.key())),
            Row::Tool { of, n, .. } | Row::Note { of, n, .. } => {
                Some(Sel::Detail(mcps.servers.as_ref()?.get(*of)?.key(), *n))
            }
        }
    }
}

/// Where the panel stands: the selection, what is folded, the search, the filter, and
/// the line of `a` or the confirmation of `x` when one is open.
#[derive(Default)]
pub struct Panel {
    pub selected: Option<Sel>,
    pub folded: HashSet<Group>,
    pub open: HashSet<McpKey>,
    pub search: String,
    /// `/` gave the keys to the search line.
    pub searching: bool,
    pub filter: Filter,
    /// The line of `a` and why it was refused.
    pub adding: Option<(Editor, Option<String>)>,
    /// The server `x` asks to remove, waiting for its confirmation.
    pub removing: Option<(String, String)>,
    /// The first row in view, kept from one frame to the next.
    first: Cell<usize>,
    /// The columns the last frame cut the detail lines to.
    room: Cell<Option<usize>>,
    /// The last frame had no room for a row: nothing acts on a selection not shown.
    pub hidden: Cell<bool>,
}

/// What a key does on a server, by its status and its origin.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    /// It connects or is probed: nothing until that ends.
    Nothing,
    /// `harness_mcp_connect` (a session).
    Connect,
    /// `harness_mcp_disconnect` (a session).
    Disconnect,
    /// `harness_mcp_enable`: the harness's own file, before a session.
    Enable(bool),
    /// Another file's server, before a session: turned off (`true`) or on again for the
    /// sessions of this run.
    Defer(bool),
    /// The OAuth sign-in (`harness_mcp_login`).
    SignIn,
    /// `harness_mcp_remove`, once confirmed.
    Remove,
    /// Said in the footer, nothing sent.
    Refuse(String),
}

fn untrusted(name: &str) -> Act {
    Act::Refuse(trf!(
        "{name}: this folder's declaration is not trusted, the harness does not start it",
        "{name} : la déclaration de ce dossier n’est pas approuvée, le harness ne le lance pas"
    ))
}

/// Space: in a session, disconnects a server or connects a disabled one; before it, turns
/// a server of the harness's own file off or on in that file, and another file's for the
/// sessions of this run.
pub fn space(server: &Server, status: &str, session: bool) -> Act {
    let name = &server.name;
    match status {
        "connecting" => Act::Nothing,
        "untrusted" => untrusted(name),
        "disabled" if session => Act::Connect,
        _ if session => Act::Disconnect,
        status if server.source.as_deref() == Some("user") => Act::Enable(status == "disabled"),
        "deferred" => Act::Defer(false),
        "disabled" => {
            let file = server.file_label();
            Act::Refuse(trf!(
                "{name} is turned off in {file}: orcli does not edit that file",
                "{name} est désactivé dans {file} : orcli ne modifie pas ce fichier"
            ))
        }
        _ => Act::Defer(true),
    }
}

/// `i`: the sign-in of a server that needs it, or of any remote one.
pub fn auth(server: &Server, status: &str) -> Act {
    let name = &server.name;
    match status {
        "connecting" => Act::Nothing,
        "untrusted" => untrusted(name),
        "needs_auth" => Act::SignIn,
        _ if server.remote => Act::SignIn,
        _ => Act::Refuse(trf!(
            "{name} is a local server: it has no sign-in",
            "{name} est un serveur local : il n’a pas de connexion"
        )),
    }
}

/// `x`: a server of the harness's own file, after a confirmation; another file's is
/// removed there.
pub fn remove(server: &Server, status: &str) -> Act {
    let name = &server.name;
    match status {
        "connecting" => Act::Nothing,
        _ if server.source.as_deref() == Some("user") => Act::Remove,
        _ => {
            let file = server.file_label();
            Act::Refuse(trf!(
                "{name} is declared in {file}: remove it there",
                "{name} est déclaré dans {file} : retire-le là"
            ))
        }
    }
}

/// The status in brackets and its colour.
pub fn badge(status: &str) -> (&'static str, Color) {
    match status {
        "connected" => (tr!("ready", "prêt"), GREEN),
        "connecting" => (tr!("connecting…", "connexion…"), HINT),
        "pending" => (tr!("not connected yet", "pas encore connecté"), HINT),
        "needs_auth" => (tr!("needs sign-in", "connexion requise"), YELLOW),
        "failed" => (tr!("failed", "échec"), RED),
        "untrusted" => (tr!("not trusted", "non approuvé"), YELLOW),
        "deferred" => (
            tr!("disabled for this session", "désactivé pour cette session"),
            HINT,
        ),
        _ => (tr!("disabled", "désactivé"), HINT),
    }
}

/// `· 12 tools` after a ready server's status, once a probe counted them.
fn tool_count(tools: &Option<Vec<Tool>>, status: &str) -> String {
    match tools
        .as_ref()
        .map(Vec::len)
        .filter(|_| status == "connected")
    {
        None => String::new(),
        Some(1) => tr!(" · 1 tool", " · 1 outil").to_owned(),
        Some(count) => trf!(" · {count} tools", " · {count} outils"),
    }
}

/// A server's row as text, for a test: `name | status · n tools · source`.
#[cfg(test)]
pub fn row_text(server: &Server, status: &str) -> String {
    let mut text = format!(
        "{} | {}{}",
        server.name,
        badge(status).0,
        tool_count(&server.tools, status)
    );
    if let Some(source) = &server.source {
        text = format!("{text} · {}", crate::mcp::source_label(source));
    }
    text
}

/// Columns kept on each side of a full-width panel, as the screen's bands keep.
const MARGIN: u16 = 2;
/// The panel's narrowest width, unless the screen is narrower.
const MIN_WIDTH: u16 = 96;
/// Fewer rows than this between the first row and the composer: the panel takes the
/// screen's whole height.
const MIN_HEIGHT: u16 = 10;

/// The panel's place, as Grok's: from the row under the first row of `main` down to the
/// row above the composer (`slot`), two thirds of the screen's width (at least
/// [`MIN_WIDTH`], the whole width less the margins on a narrower screen), centred.
pub fn place(screen: Rect, main: Rect, slot: Option<Rect>) -> Rect {
    let wide = (screen.width / 3 * 2).max(MIN_WIDTH);
    let width = wide.min(screen.width.saturating_sub(2 * MARGIN)).max(1);
    let top = main.y + main.height.min(1);
    let bottom = slot.map_or(main.bottom(), |slot| slot.y).max(top);
    let x = screen.x + (screen.width - width) / 2;
    match bottom - top >= MIN_HEIGHT {
        true => Rect::new(x, top, width, bottom - top),
        false => Rect::new(x, screen.y, width, screen.height),
    }
}

/// The keys in the panel's last rows, as Grok's.
fn hints(close: Option<String>) -> Vec<Hint> {
    let mut hints = vec![
        ("/".to_owned(), tr!("search", "chercher").to_owned()),
        ("f".to_owned(), tr!("filter", "filtrer").to_owned()),
        ("r".to_owned(), tr!("refresh", "actualiser").to_owned()),
        ("a".to_owned(), tr!("add", "ajouter").to_owned()),
        ("i".to_owned(), tr!("auth", "connexion").to_owned()),
        (
            tr!("Space", "Espace").to_owned(),
            tr!("enable/disable", "activer/désactiver").to_owned(),
        ),
        ("x".to_owned(), tr!("remove", "retirer").to_owned()),
    ];
    if let Some(close) = close {
        hints.push((modal::hint_key(&close), tr!("close", "fermer").to_owned()));
    }
    hints
}

/// The keys left-aligned, `key what | key what`, wrapped under the first separator.
fn hint_lines(hints: &[Hint], room: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    let indent = hints
        .first()
        .map_or(0, |(key, what)| width(key) + width(what) + 1);
    for (key, what) in hints {
        let more = width(key) + 1 + width(what);
        if !spans.is_empty() && used + 3 + more > room {
            lines.push(Line::from(std::mem::take(&mut spans)));
            spans.push(Span::styled(" ".repeat(indent), theme::on_canvas(FAINT)));
            used = indent;
        }
        if used > 0 {
            spans.push(Span::styled(" | ", theme::on_canvas(FAINT)));
            used += 3;
        }
        spans.push(Span::styled(
            key.clone(),
            theme::on_canvas(TEXT).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {what}"), theme::on_canvas(HINT)));
        used += more;
    }
    lines.push(Line::from(spans));
    lines
}

/// A row across the panel: `left` from its second column, `right` against its edge less
/// two columns, on the selection's background when `selected`.
fn spread(
    left: Vec<Span<'static>>,
    right: Option<Span<'static>>,
    room: usize,
    selected: bool,
) -> Line<'static> {
    let bg = theme::color(match selected {
        true => SELECTED_BG,
        false => CANVAS,
    });
    // Two columns before the frame, as the origin keeps.
    let right_width = right.as_ref().map_or(0, |span| width(&span.content)) + 2;
    let mut spans = vec![Span::styled(" ", Style::new().bg(bg))];
    let mut used = 1;
    for span in left {
        let rest = room.saturating_sub(used + right_width);
        if rest == 0 {
            break;
        }
        let text = truncate(&span.content, rest);
        used += width(&text);
        spans.push(Span::styled(text, span.style.bg(bg)));
    }
    let gap = room.saturating_sub(used + right_width);
    spans.push(Span::styled(" ".repeat(gap), Style::new().bg(bg)));
    if let Some(right) = right.filter(|_| used + right_width <= room) {
        spans.push(Span::styled(right.content.into_owned(), right.style.bg(bg)));
    }
    spans.push(Span::styled("  ", Style::new().bg(bg)));
    Line::from(spans)
}

/// The panel over the screen (see [`place`]), and where a click selects each row.
pub fn draw(
    frame: &mut Frame,
    screen: Rect,
    main: Rect,
    slot: Option<Rect>,
    app: &super::app::App,
) -> Vec<(Rect, Sel)> {
    let mcps = &app.mcps;
    let panel = &mcps.panel;
    let session = app.task.is_some();
    let rect = place(screen, main, slot);
    let modal = modal::open_over(frame, rect, tr!("MCP servers", "Serveurs MCP"));
    let inner = modal.inner;
    let room = usize::from(inner.width);
    // Too small for a row: the keys that act on the selection wait until one shows.
    panel.hidden.set(inner.height < 3 || room < 12);
    if panel.hidden.get() {
        return Vec::new();
    }
    // The search line and the filter, then a rule.
    let (search, typed) = match (&panel.adding, panel.searching || !panel.search.is_empty()) {
        (Some(_), _) => (
            tr!(
                "a  name [--url URL] [--header k=v] [--env k=v] [-- command…]",
                "a  nom [--url URL] [--header k=v] [--env k=v] [-- commande…]"
            )
            .to_owned(),
            false,
        ),
        (None, true) => (format!("/ {}", panel.search), true),
        (None, false) => (tr!("/ to search", "/ pour chercher").to_owned(), false),
    };
    let filter = Span::styled(
        trf!("f filter: {}", "f filtre : {}", panel.filter.label()),
        theme::on_canvas(HINT),
    );
    let search_style = theme::on_canvas(if typed { TEXT } else { HINT });
    let top = Rect { height: 1, ..inner };
    frame.render_widget(
        Paragraph::new(spread(
            vec![Span::styled(search.clone(), search_style)],
            Some(filter),
            room,
            false,
        )),
        top,
    );
    if panel.searching && panel.adding.is_none() {
        let at = (1 + width(&search)).min(room.saturating_sub(1)) as u16;
        frame.set_cursor_position(Position::new(inner.x + at, inner.y));
    }
    modal::rule(frame, &modal, inner.y + 1);
    // The keys at the bottom, a blank row above them; on a low screen the blank row goes
    // first, then the keys, so that a row of the list always shows.
    let close = app.keys.label(super::keymap::Action::Cancel);
    let mut keys = hint_lines(&hints(close), room.saturating_sub(2));
    let below = inner.height - 2;
    let blank = u16::from(below >= keys.len() as u16 + 2);
    if below < keys.len() as u16 + 1 {
        keys.clear();
    }
    let keys_height = keys.len() as u16;
    frame.render_widget(
        Paragraph::new(
            keys.into_iter()
                .map(|mut line| {
                    line.spans
                        .insert(0, Span::styled(" ", theme::on_canvas(FAINT)));
                    line
                })
                .collect::<Vec<_>>(),
        ),
        Rect {
            y: inner.bottom().saturating_sub(keys_height),
            height: keys_height.min(inner.height),
            ..inner
        },
    );
    let list = Rect {
        y: inner.y + 2,
        height: below - keys_height - blank,
        ..inner
    };
    let height = usize::from(list.height);
    let rows = mcps.rows(session, room.saturating_sub(2));
    panel.room.set(Some(room.saturating_sub(2)));
    if rows.is_empty() {
        let empty = match &mcps.servers {
            None => tr!("the list is loading…", "la liste se charge…"),
            Some(servers) if servers.is_empty() => tr!(
                "no MCP server: a adds one",
                "aucun serveur MCP : a en ajoute un"
            ),
            Some(_) => tr!("no result", "aucun résultat"),
        };
        let line = spread(
            vec![Span::styled(empty, theme::on_canvas(FAINT))],
            None,
            room,
            false,
        );
        frame.render_widget(Paragraph::new(line), Rect { height: 1, ..list });
        return Vec::new();
    }
    // From the first row in view before, moved as little as keeps the selected one in view.
    let selected = mcps.at(&rows).unwrap_or(0);
    let mut first = panel.first.get().min(rows.len().saturating_sub(height));
    if selected < first {
        first = selected;
    } else if selected >= first + height {
        first = selected + 1 - height;
    }
    panel.first.set(first);
    let servers = mcps.servers.as_deref().unwrap_or_default();
    let mut lines = Vec::new();
    let mut clicks = Vec::new();
    for (at, row) in rows.iter().enumerate().skip(first).take(height) {
        let chosen = at == selected;
        let line = match row {
            Row::Group {
                group,
                ready,
                total,
                open,
            } => {
                let chevron = if *open { "v" } else { ">" };
                let counts = match ready {
                    0 | 1 => trf!(
                        "({ready} ready, {total} total)",
                        "({ready} prêt, {total} au total)"
                    ),
                    _ => trf!(
                        "({ready} ready, {total} total)",
                        "({ready} prêts, {total} au total)"
                    ),
                };
                let style = match chosen {
                    true => theme::selected(),
                    false => theme::on_canvas(STRONG).add_modifier(Modifier::BOLD),
                };
                let text = format!("{chevron} {} {counts}", group.label());
                spread(vec![Span::styled(text, style)], None, room, chosen)
            }
            Row::Server { at, status, open } => {
                let server = &servers[*at];
                let (label, color) = badge(status);
                let chevron = if *open { "⌄" } else { "›" };
                let name = match chosen {
                    true => theme::selected(),
                    false => theme::on_canvas(STRONG),
                };
                let origin = server.source.as_deref().map(|source| {
                    Span::styled(
                        format!("({})", plain(crate::mcp::source_label(source))),
                        theme::on_canvas(FAINT),
                    )
                });
                spread(
                    vec![
                        Span::styled(format!("  {chevron} "), theme::on_canvas(FAINT)),
                        Span::styled(plain(&server.name), name),
                        Span::styled(format!(" [{label}]"), theme::on_canvas(color)),
                        Span::styled(tool_count(&server.tools, status), theme::on_canvas(HINT)),
                    ],
                    origin,
                    room,
                    chosen,
                )
            }
            Row::Tool { tool, .. } => spread(
                vec![
                    Span::styled(" ".repeat(DETAIL - 1), theme::on_canvas(TEXT)),
                    Span::styled(plain(&tool.name), theme::on_canvas(TEXT)),
                    Span::styled(
                        format!("  {}", plain(&tool.description)),
                        theme::on_canvas(HINT),
                    ),
                ],
                None,
                room,
                chosen,
            ),
            Row::Note { text, color, .. } => spread(
                vec![
                    Span::styled(" ".repeat(DETAIL - 1), theme::on_canvas(TEXT)),
                    Span::styled(text.clone(), theme::on_canvas(*color)),
                ],
                None,
                room,
                chosen,
            ),
        };
        if let Some(sel) = row.sel(mcps) {
            let y = list.y + (at - first) as u16;
            clicks.push((Rect::new(inner.x, y, inner.width, 1), sel));
        }
        lines.push(line);
    }
    frame.render_widget(Paragraph::new(lines), list);
    clicks
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn server(name: &str, source: &str, status: &str) -> Server {
        Server::read(&json!({ "name": name, "source": source, "status": { "status": status } }))
            .unwrap()
    }

    fn mcps(servers: Vec<Server>) -> Mcps {
        Mcps {
            servers: Some(servers),
            ..Default::default()
        }
    }

    /// The rows as text: `v Group (counts)`, `› name [status]`, details indented.
    fn shown(mcps: &Mcps, session: bool) -> Vec<String> {
        let servers = mcps.servers.as_deref().unwrap_or_default();
        mcps.rows(session, 80)
            .iter()
            .map(|row| match row {
                Row::Group {
                    group,
                    ready,
                    total,
                    open,
                } => format!(
                    "{} {} ({ready}, {total})",
                    if *open { "v" } else { ">" },
                    group.label()
                ),
                Row::Server { at, status, .. } => {
                    format!("  {} [{}]", servers[*at].name, badge(status).0)
                }
                Row::Tool { tool, .. } => format!("    {}", tool.name),
                Row::Note { text, .. } => format!("    {text}"),
            })
            .collect()
    }

    fn sample() -> Mcps {
        let mut project = server("docs", ".mcp.json", "pending");
        project.status = "untrusted".into();
        mcps(vec![
            server("encephalon", "claude", "connected"),
            server("notion", "claude", "needs_auth"),
            server("logic", "user", "failed"),
            server("off", "user", "disabled"),
            server("opentrack", "opencode", "connected"),
            project,
        ])
    }

    /// Each origin is a header with its ready and total counts, in the panel's order: the
    /// engine's agent, OpenCode, orcli, the project.
    #[test]
    fn servers_are_grouped_by_origin_with_their_counts() {
        let mcps = sample();
        assert_eq!(
            shown(&mcps, false),
            [
                "v Claude (1, 2)",
                "  encephalon [prêt]",
                "  notion [connexion requise]",
                "v OpenCode (1, 1)",
                "  opentrack [prêt]",
                "v orcli (0, 2)",
                "  logic [échec]",
                "  off [désactivé]",
                "v Projet (0, 1)",
                "  docs [non approuvé]",
            ]
        );
        let english = crate::i18n::with(crate::i18n::Lang::En, || shown(&mcps, false));
        assert_eq!(english[0], "v Claude (1, 2)");
        assert_eq!(english[2], "  notion [needs sign-in]");
        assert_eq!(english[8], "v Project (0, 1)");
    }

    /// The filter keeps the servers of its status, the search those whose name holds what
    /// is typed; a header left without a server goes, the counts stay the group's.
    #[test]
    fn filter_and_search_narrow_the_rows() {
        let mut mcps = sample();
        let encephalon = ("encephalon".into(), Some("claude".into()));
        mcps.deferred.insert((mcps.folder.clone(), encephalon));
        mcps.panel.filter = Filter::Ready;
        assert_eq!(
            shown(&mcps, false),
            ["v OpenCode (1, 1)", "  opentrack [prêt]"]
        );
        mcps.panel.filter = mcps.panel.filter.next();
        assert_eq!(
            shown(&mcps, false),
            ["v Claude (0, 2)", "  notion [connexion requise]"]
        );
        mcps.panel.filter = mcps.panel.filter.next();
        assert_eq!(shown(&mcps, false)[1], "  logic [échec]");
        mcps.panel.filter = mcps.panel.filter.next();
        assert_eq!(
            shown(&mcps, false),
            [
                "v Claude (0, 2)",
                "  encephalon [désactivé pour cette session]",
                "v orcli (0, 2)",
                "  off [désactivé]",
            ]
        );
        mcps.panel.filter = mcps.panel.filter.next();
        assert_eq!(mcps.panel.filter, Filter::All);
        mcps.panel.search = "OP".into();
        assert_eq!(
            shown(&mcps, false),
            ["v OpenCode (1, 1)", "  opentrack [prêt]"]
        );
        mcps.panel.search = "nothing".into();
        assert!(shown(&mcps, false).is_empty());
    }

    /// The arrows go over headers and servers only, stopping at the ends; a header folds
    /// its servers away, a server unfolds to its error and its tools.
    #[test]
    fn the_selection_folds_groups_and_unfolds_servers() {
        let mut mcps = sample();
        let servers = mcps.servers.as_mut().unwrap();
        servers[0].tools = Some(vec![Tool {
            name: "recall".into(),
            description: "Finds".into(),
        }]);
        servers[2].error = Some("spawn npx ENOENT\nmore".into());
        mcps.step(false, -1);
        assert_eq!(
            mcps.panel.selected,
            Some(Sel::Group(Group::Agent("claude".into())))
        );
        mcps.fold(false, None);
        assert_eq!(
            shown(&mcps, false)[..2],
            ["> Claude (1, 2)", "v OpenCode (1, 1)"]
        );
        mcps.fold(false, Some(true));
        mcps.step(false, 1);
        mcps.fold(false, Some(true));
        assert_eq!(
            shown(&mcps, false)[1..4],
            [
                "  encephalon [prêt]",
                "    recall",
                "  notion [connexion requise]"
            ]
        );
        // The arrows go through the lines of an unfolded server too.
        mcps.step(false, 1);
        assert_eq!(
            mcps.panel.selected,
            Some(Sel::Detail(("encephalon".into(), Some("claude".into())), 0))
        );
        assert_eq!(mcps.selected(false).unwrap().0.name, "encephalon");
        mcps.step(false, 5);
        assert_eq!(mcps.selected(false).unwrap().0.name, "logic");
        mcps.fold(false, None);
        let rows = shown(&mcps, false);
        assert_eq!(
            rows[8..10],
            ["    spawn npx ENOENT more", "  off [désactivé]"]
        );
        mcps.step(false, 100);
        assert_eq!(mcps.selected(false).unwrap().0.name, "docs");
        // A server no probe reached says how to probe it; in a session, where the harness
        // lists no tools, it says so.
        mcps.step(false, -2);
        mcps.fold(false, Some(true));
        let note = "    outils pas encore connus : r le sonde à nouveau";
        assert!(shown(&mcps, false).iter().any(|row| row == note));
        assert!(shown(&mcps, true)
            .iter()
            .any(|row| row.contains("la session n’a pas listé les outils")));
        // The last server unfolded, its lines taller than any panel: the arrows reach its
        // last one, and Left from there folds it and selects it.
        let docs = ("docs".to_owned(), Some(".mcp.json".to_owned()));
        let tools = (0..40)
            .map(|n| Tool {
                name: format!("t{n}"),
                description: String::new(),
            })
            .collect();
        mcps.servers.as_mut().unwrap()[5].tools = Some(tools);
        mcps.panel.open.insert(docs.clone());
        mcps.step(false, 1000);
        assert_eq!(mcps.panel.selected, Some(Sel::Detail(docs.clone(), 39)));
        assert_eq!(mcps.selected(false).unwrap().0.name, "docs");
        mcps.fold(false, Some(false));
        assert_eq!(mcps.panel.selected, Some(Sel::Server(docs)));
    }

    /// Each key acts by the row's status and origin: Space connects and disconnects in a
    /// session, switches the harness's own file before it, and turns another file's server
    /// off for this run; `i` signs in a server that needs it or any remote one; `x`
    /// removes from the harness's own file only.
    #[test]
    fn keys_act_by_status_and_origin() {
        let own = server("docs", "user", "connected");
        let claude = server("notion", "claude", "connected");
        assert_eq!(space(&own, "connected", true), Act::Disconnect);
        assert_eq!(space(&own, "disabled", true), Act::Connect);
        assert_eq!(space(&claude, "failed", true), Act::Disconnect);
        assert_eq!(space(&own, "connecting", true), Act::Nothing);
        assert_eq!(space(&own, "connected", false), Act::Enable(false));
        assert_eq!(space(&own, "disabled", false), Act::Enable(true));
        assert_eq!(space(&claude, "connected", false), Act::Defer(true));
        assert_eq!(space(&claude, "deferred", false), Act::Defer(false));
        let mut off = server("off", "codex", "disabled");
        off.file = Some("/home/u/.codex/config.toml".into());
        let Act::Refuse(said) = space(&off, "disabled", false) else {
            panic!("no refusal");
        };
        assert!(said.contains("/home/u/.codex/config.toml"), "{said}");
        let project = server("db", ".mcp.json", "pending");
        assert!(matches!(
            space(&project, "untrusted", false),
            Act::Refuse(_)
        ));
        assert_eq!(space(&project, "pending", false), Act::Defer(true));

        assert_eq!(auth(&claude, "needs_auth"), Act::SignIn);
        assert!(matches!(auth(&claude, "connected"), Act::Refuse(_)));
        let remote = Server::read(&json!({ "name": "web", "source": "user",
            "transport": "http", "status": { "status": "connected" } }))
        .unwrap();
        assert_eq!(auth(&remote, "connected"), Act::SignIn);
        assert_eq!(auth(&remote, "connecting"), Act::Nothing);

        assert_eq!(remove(&own, "connected"), Act::Remove);
        let Act::Refuse(said) = remove(&project, "pending") else {
            panic!("no refusal");
        };
        assert_eq!(said, "db est déclaré dans .mcp.json : retire-le là");
    }

    /// Grok's place: under the first row down to the composer, two thirds of a wide screen,
    /// the whole width less the margins on a narrow one; too low a room, the whole height.
    #[test]
    fn the_panel_is_placed_between_the_first_row_and_the_composer() {
        let screen = Rect::new(0, 0, 196, 82);
        let main = Rect::new(0, 1, 196, 78);
        let composer = Rect::new(2, 74, 192, 3);
        assert_eq!(
            place(screen, main, Some(composer)),
            Rect::new(33, 2, 130, 72)
        );
        let screen = Rect::new(0, 0, 100, 30);
        let main = Rect::new(0, 1, 100, 26);
        let composer = Rect::new(2, 24, 96, 3);
        assert_eq!(place(screen, main, Some(composer)), Rect::new(2, 2, 96, 22));
        let low = Rect::new(2, 8, 96, 3);
        assert_eq!(place(screen, main, Some(low)), Rect::new(2, 0, 96, 30));
    }

    #[test]
    fn masked_server_rows_keep_distinct_ids_and_find_their_journaled_tools() {
        let a = "mcp:0000000000000000000000000000000000000001";
        let b = "mcp:0000000000000000000000000000000000000002";
        let row = |id| json!({ "id": id, "name": "[secret expurgé]" });
        let (first, second) = (
            Server::read(&row(a)).unwrap(),
            Server::read(&row(b)).unwrap(),
        );
        assert_ne!(first.key(), second.key());
        let journal = json!([
            { "kind": "host.result", "payload": { "method": "mcp.tools", "ok": true,
                "result": { (a): [{ "name": "search" }] } } },
            { "kind": "mcp.servers", "payload": { "servers": [
                { "id": b, "name": "[secret expurgé]", "tools": ["fetch"] },
            ] } },
        ]);
        let mut mcps = mcps(Vec::new());
        mcps.journaled = journal_tools(&journal);
        assert_eq!(mcps.with_origin(first).tools.unwrap()[0].name, "search");
        assert_eq!(mcps.with_origin(second).tools.unwrap()[0].name, "fetch");
    }

    /// In a session, the tools come from its journal: the newest `mcp.tools` result of a
    /// server, even one older than a listing, else the tools of the newest `mcp.servers`
    /// listing that has some.
    #[test]
    fn a_session_s_tools_are_read_from_its_journal() {
        let journal = json!([
            { "kind": "mcp.servers", "payload": { "servers": [
                { "name": "docs", "tools": [{ "name": "listed" }] },
            ] } },
            { "kind": "host.result", "payload": { "method": "mcp.tools", "ok": true,
                "result": { "docs": [{ "name": "search", "description": "Finds\npages",
                    "inputSchema": "omitted" }] } } },
            { "kind": "host.result", "payload": { "method": "mcp.tools", "ok": false,
                "result": { "web": [{ "name": "failed" }] } } },
            { "kind": "mcp.servers", "payload": { "servers": [
                { "name": "docs", "tools": [{ "name": "older" }] },
                { "name": "web", "tools": ["fetch"] },
                { "name": "empty", "tools": [] },
            ] } },
        ]);
        let found = journal_tools(&journal);
        let names = |name: &str| -> Vec<String> {
            found[name].iter().map(|tool| tool.name.clone()).collect()
        };
        assert_eq!(names("docs"), ["search"]);
        assert_eq!(found["docs"][0].description, "Finds");
        assert_eq!(names("web"), ["fetch"]);
        assert!(!found.contains_key("empty"));
        let mut mcps = mcps(Vec::new());
        mcps.journaled = found;
        let session = mcps.with_origin(server("docs", "user", "connected"));
        assert_eq!(session.tools.unwrap()[0].name, "search");
    }
}
