//! Past sessions, read from the harness's journal as a desktop window reads them: each
//! `task.created` names a task, its folder and the instance it ran on; its first
//! `turn.started` gives its title. A past task is closed: a message resumes it.
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

/// Events per unfiltered or single-kind journal page (the harness caps each read at 500).
pub const JOURNAL_LIMIT: u32 = 500;

/// Which past session `orcli resume` opens.
#[derive(Debug, Clone, PartialEq)]
pub enum Resume {
    /// A list to pick from: this folder's sessions, or all of them.
    Pick { all: bool },
    /// The most recent one, of this folder or of all.
    Last { all: bool },
    /// The one of this id, wherever it ran.
    Id(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Past {
    pub id: String,
    /// The coordinating task when this is a writing worker.
    pub coordinator: Option<String>,
    pub origin: Option<ForkOrigin>,
    pub repo: PathBuf,
    /// The last engine change, or the engine or instance named at creation.
    pub engine: String,
    /// The journal names the engine itself; otherwise `engine` is the instance's id,
    /// whatever it is (`claude-cli`, or `claude` for a default instance).
    pub engine_named: bool,
    pub instance: Option<String>,
    pub account: Option<String>,
    /// `folder` when the task worked in the folder itself, else `worktree`.
    pub placement: String,
    /// Its last message, else its creation.
    pub at_ms: i64,
    pub created_ms: i64,
    pub title: String,
    pub turns: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ForkOrigin {
    pub task: String,
    pub turn: Option<u64>,
}

pub struct Worktree {
    pub path: PathBuf,
    pub base: String,
    pub branch: Option<String>,
}

impl Worktree {
    pub fn from_journal(events: &Value) -> Option<Self> {
        let payload = &events.as_array()?.first()?["payload"];
        Some(Self {
            path: text(payload, "worktree")?.into(),
            base: text(payload, "base")?.to_owned(),
            branch: text(payload, "branch").map(str::to_owned),
        })
    }
}

/// Visible roots and descendants, preserving the existing sort order within each group.
pub fn tree(sessions: &[Past]) -> Vec<(&Past, usize)> {
    let rows: HashMap<_, _> = sessions
        .iter()
        .map(|past| (past.id.as_str(), past))
        .collect();
    let mut children: HashMap<&str, Vec<&Past>> = HashMap::new();
    let roots = sessions
        .iter()
        .filter(|past| {
            let parent = past.origin.as_ref().map(|origin| origin.task.as_str());
            match parent.filter(|parent| rows.contains_key(parent)) {
                Some(parent) => {
                    children.entry(parent).or_default().push(past);
                    false
                }
                None => true,
            }
        })
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    let mut ordered = Vec::new();
    for root in roots.into_iter().chain(sessions) {
        let mut pending = vec![(root, 0_usize)];
        while let Some((past, depth)) = pending.pop() {
            if seen.insert(past.id.as_str()) {
                ordered.push((past, depth));
                if let Some(children) = children.get(past.id.as_str()) {
                    pending.extend(children.iter().rev().map(|past| (*past, depth + 1)));
                }
            }
        }
    }
    ordered
}

pub struct Page {
    pub sessions: Vec<Past>,
    pub before: Option<i64>,
}

impl Past {
    pub(crate) fn apply_engine_change(&mut self, event: &Value) {
        let payload = &event["payload"];
        if let Some(engine) = text(payload, "to") {
            self.engine = engine.to_owned();
            self.engine_named = true;
            self.account = text(payload, "toAccount").map(str::to_owned);
            self.instance = text(payload, "toInstance").map(str::to_owned);
        }
    }
}

#[derive(Default)]
pub struct Metadata {
    pub title: Option<String>,
    pub archived: bool,
}

impl Metadata {
    pub fn from_listing(row: &Value) -> Self {
        Self {
            title: text(row, "title").map(str::to_owned),
            archived: row["archived"] == true,
        }
    }

    /// An update carries one field. Null fields from the other variant are ignored.
    pub fn update(&mut self, update: &Value) {
        if let Some(title) = text(update, "title") {
            self.title = Some(title.to_owned());
        }
        if let Some(archived) = update["archived"].as_bool() {
            self.archived = archived;
        }
    }
}

pub enum Preview {
    Loading,
    Loaded(Vec<(bool, String)>),
    Error(String),
}

/// Only the unfiltered global journal has a cursor that can reach every task. A task
/// seen through an old session's new turn still needs its own creation and first prompt.
pub fn page(
    before: Option<i64>,
    known: &HashSet<String>,
    mut journal: impl FnMut(Value) -> Result<Value, String>,
) -> Result<Page, String> {
    let rows = journal(json!({ "limit": JOURNAL_LIMIT, "beforeSeq": before }))?;
    let mut seen = HashSet::new();
    let mut sessions = Vec::new();
    for row in rows.as_array().into_iter().flatten() {
        let Some(id) = text(row, "taskId") else {
            continue;
        };
        if matches!(row["kind"].as_str(), Some("task.created" | "turn.started"))
            && !known.contains(id)
            && seen.insert(id)
        {
            sessions.extend(task(id, &mut journal)?.filter(|past| past.coordinator.is_none()));
        }
    }
    let cursor = rows
        .as_array()
        .and_then(|rows| rows.last())
        .and_then(|row| row["seq"].as_i64());
    Ok(Page {
        sessions,
        before: cursor.filter(|seq| Some(*seq) != before),
    })
}

/// Read a session independently of the global cursor. The kinds query gives metadata
/// and prompts in one call for ordinary sessions. The scoped cursor can read older
/// prompts when the result reaches the daemon's limit on that query.
pub fn task(
    id: &str,
    mut journal: impl FnMut(Value) -> Result<Value, String>,
) -> Result<Option<Past>, String> {
    const LIMIT: usize = 2000;
    let rows = journal(json!({
        "taskId": id, "limit": LIMIT, "kinds": ["task.created", "turn.started", "task.engine_changed"]
    }))?;
    let rows = rows.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut created = rows
        .iter()
        .filter(|row| row["kind"] == "task.created")
        .cloned()
        .collect::<Vec<_>>();
    let mut activity = rows
        .iter()
        .filter(|row| row["kind"] != "task.created")
        .cloned()
        .collect::<Vec<_>>();
    if rows.len() == LIMIT {
        if created.is_empty() {
            created = journal(json!({ "taskId": id, "limit": 1, "kind": "task.created" }))?
                .as_array()
                .cloned()
                .unwrap_or_default();
        }
        if !activity
            .iter()
            .any(|row| row["kind"] == "task.engine_changed")
        {
            let change =
                journal(json!({ "taskId": id, "limit": 1, "kind": "task.engine_changed" }))?;
            activity.extend(change.as_array().into_iter().flatten().cloned());
        }
        let mut cursor = rows.last().and_then(|row| row["seq"].as_i64());
        while let Some(before) = cursor {
            let batch = journal(json!({
                "taskId": id, "limit": JOURNAL_LIMIT, "kind": "turn.started", "beforeSeq": before
            }))?;
            let Some(batch) = batch.as_array() else { break };
            cursor = batch
                .last()
                .and_then(|row| row["seq"].as_i64())
                .filter(|seq| *seq < before);
            activity.extend(batch.iter().cloned());
        }
    }
    Ok(read_with_workers(&Value::Array(created), &Value::Array(activity)).pop())
}

pub fn titles(path: &Path) -> io::Result<BTreeMap<String, String>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

pub fn rename(path: &Path, id: &str, title: &str) -> io::Result<()> {
    rename_with_publish(path, id, title, |pending, path| {
        std::fs::rename(pending, path)
    })
}

fn rename_with_publish(
    path: &Path,
    id: &str,
    title: &str,
    publish: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    use std::io::Write;
    super::history::with_lock(&path.with_extension("lock"), || {
        let mut kept = titles(path)?;
        kept.insert(id.to_owned(), title.to_owned());
        let pending = path.with_extension(format!("pending-{}", super::new_task_id()));
        let result = (|| {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&pending)?;
            serde_json::to_writer(&mut file, &kept)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            drop(file);
            publish(&pending, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(pending);
        }
        result
    })
}

/// The first line of the latest user and assistant messages, up to two exchanges.
pub fn preview(entries: &Value) -> Vec<(bool, String)> {
    let mut excerpts = Vec::<(bool, String)>::new();
    for entry in entries.as_array().into_iter().flatten().rev() {
        let user = match entry["role"].as_str() {
            Some("user") => true,
            Some("assistant") => false,
            _ => continue,
        };
        for block in entry["content"].as_array().into_iter().flatten().rev() {
            let Some(said) = text(block, "text").filter(|_| block["type"] == "text") else {
                continue;
            };
            if excerpts.last().is_some_and(|(own, _)| *own == user) {
                continue;
            }
            excerpts.push((user, first_line(said)));
            if excerpts.len() == 4 {
                excerpts.reverse();
                return excerpts;
            }
        }
    }
    excerpts.reverse();
    excerpts
}

/// The first sentence of the last answer of a preview's exchanges, as the picker says it
/// under a session: up to its first `.`, `!` or `?` followed by a space, or the whole
/// excerpt.
pub fn outcome(exchanges: &[(bool, String)]) -> Option<String> {
    let (_, answer) = exchanges.iter().rev().find(|(user, _)| !user)?;
    let answer = answer.trim();
    let end = answer
        .char_indices()
        .find(|(at, ch)| {
            matches!(ch, '.' | '!' | '?') && answer[at + ch.len_utf8()..].starts_with(' ')
        })
        .map_or(answer.len(), |(at, ch)| at + ch.len_utf8());
    Some(answer[..end].to_owned()).filter(|sentence| !sentence.is_empty())
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|text| !text.is_empty())
}

/// A message as its user wrote it, without the list of attached files the harness adds at
/// its end: a line that starts with these words, then one `- path` per file. The same words
/// quoted inside the message are the user's and stay.
pub fn said(message: &str) -> &str {
    const ADDED: &str = "\n\nFiles attached by the user";
    let Some(at) = message.rfind(ADDED) else {
        return message;
    };
    let mut files = message[at + ADDED.len()..].lines().skip(1).peekable();
    match files.peek().is_some() && files.all(|file| file.starts_with("- ")) {
        true => &message[..at],
        false => message,
    }
}

/// The first line of a message, without the list of files the harness adds to it.
pub fn first_line(consigne: &str) -> String {
    let message = said(consigne);
    message.lines().next().unwrap_or_default().trim().to_owned()
}

pub struct ForkPoint {
    pub checkpoint: String,
    pub turn: Option<u64>,
    pub prompt: Option<String>,
}

/// Checkpoints are journaled after a turn. A restore or rebase can move the latest one.
pub fn fork_points(events: &Value) -> Vec<ForkPoint> {
    let rows = events.as_array().map(Vec::as_slice).unwrap_or_default();
    let prompts: std::collections::HashMap<_, _> = rows
        .iter()
        .filter(|event| event["kind"] == "turn.started")
        .filter_map(|event| {
            Some((
                event["turn"].as_u64()?,
                text(&event["payload"], "consigne")?,
            ))
        })
        .collect();
    let mut points = Vec::<ForkPoint>::new();
    for event in rows {
        let payload = &event["payload"];
        let (checkpoint, turn) = match event["kind"].as_str() {
            Some("checkpoint.created") => (text(payload, "commit"), event["turn"].as_u64()),
            Some("checkpoint.restored" | "task.rebased") if points.is_empty() => {
                (text(payload, "commit"), None)
            }
            _ => continue,
        };
        let Some(checkpoint) = checkpoint else {
            continue;
        };
        if points
            .iter()
            .any(|point| point.turn == turn && turn.is_some())
        {
            continue;
        }
        points.push(ForkPoint {
            checkpoint: turn.map_or_else(|| checkpoint.to_owned(), |turn| turn.to_string()),
            turn,
            prompt: turn
                .and_then(|turn| prompts.get(&turn))
                .map(|prompt| said(prompt).to_owned()),
        });
    }
    points
}

/// The transcript carries longer prompts than the journal's event view.
pub fn fill_fork_prompts(points: &mut [ForkPoint], entries: &Value) {
    let prompts: std::collections::HashMap<_, _> = entries
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["role"] == "user")
        .filter_map(|entry| {
            let turn = entry["turn"].as_u64()?;
            let prompt = entry["content"]
                .as_array()?
                .iter()
                .find(|block| block["type"] == "text")
                .and_then(|block| text(block, "text"))?;
            Some((turn, prompt))
        })
        .collect();
    for point in points.iter_mut().filter(|point| point.prompt.is_none()) {
        point.prompt = point
            .turn
            .and_then(|turn| prompts.get(&turn))
            .map(|prompt| said(prompt).to_owned());
    }
}

/// The sessions of the journal, the most recent first. `created`: the `task.created`
/// events; `activity`: `turn.started` and `task.engine_changed`. A worker's task is its coordinator's, not
/// a session of its own.
pub fn read(created: &Value, activity: &Value) -> Vec<Past> {
    read_with_workers(created, activity)
        .into_iter()
        .filter(|past| past.coordinator.is_none())
        .collect()
}

pub(crate) fn read_with_workers(created: &Value, activity: &Value) -> Vec<Past> {
    let activity = activity.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut sessions: Vec<Past> = Vec::new();
    for event in created.as_array().into_iter().flatten() {
        let payload = &event["payload"];
        let (Some(id), Some(repo)) = (text(event, "taskId"), text(payload, "repo")) else {
            continue;
        };
        let coordinator = text(&payload["worker"], "coordinator").map(str::to_owned);
        if (!payload["worker"].is_null() && coordinator.is_none())
            || sessions.iter().any(|past| past.id == id)
        {
            continue;
        }
        let instance = text(payload, "instance");
        let Some(engine) = text(payload, "engine").or(instance) else {
            continue;
        };
        let mine: Vec<&Value> = activity
            .iter()
            .filter(|event| event["taskId"] == id && event["kind"] == "turn.started")
            .collect();
        // The journal answers the newest first: the task's first message is its last here.
        let title = mine
            .iter()
            .filter_map(|turn| text(&turn["payload"], "consigne"))
            .next_back()
            .map(first_line)
            .unwrap_or_default();
        let last_turn = mine.first().and_then(|turn| turn["tsMs"].as_i64());
        let mut past = Past {
            id: id.to_owned(),
            coordinator,
            origin: text(&payload["forkedFrom"], "task").map(|task| ForkOrigin {
                task: task.to_owned(),
                turn: payload["forkedFrom"]["turn"].as_u64(),
            }),
            repo: PathBuf::from(repo),
            engine: engine.to_owned(),
            engine_named: text(payload, "engine").is_some(),
            instance: instance.map(str::to_owned),
            account: text(payload, "account").map(str::to_owned),
            placement: match payload["inPlace"].as_bool() {
                Some(true) => "folder",
                _ => "worktree",
            }
            .to_owned(),
            at_ms: last_turn.or(event["tsMs"].as_i64()).unwrap_or(0),
            created_ms: event["tsMs"].as_i64().unwrap_or(0),
            title,
            turns: mine.len(),
        };
        if let Some(change) = activity
            .iter()
            .find(|event| event["taskId"] == id && event["kind"] == "task.engine_changed")
        {
            past.apply_engine_change(change);
        }
        sessions.push(past);
    }
    sessions.sort_by_key(|past| std::cmp::Reverse(past.at_ms));
    sessions
}

/// The folder's own name, as a list shows it.
pub fn folder_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Whether two folders are the same, as the system compares them.
pub fn same_folder(a: &Path, b: &Path) -> bool {
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let (a, b) = (canonical(a), canonical(b));
    match cfg!(windows) {
        true => a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase(),
        false => a == b,
    }
}

/// How long ago `at_ms` was, from `now_ms`, in a few words.
pub fn ago(at_ms: i64, now_ms: i64) -> String {
    let minutes = (now_ms - at_ms).max(0) / 60_000;
    match minutes {
        0 => tr!("just now", "à l’instant").to_owned(),
        1..=59 => trf!("{minutes} min ago", "il y a {minutes} min"),
        60..=1439 => {
            let hours = minutes / 60;
            trf!("{hours} h ago", "il y a {hours} h")
        }
        _ => {
            let days = minutes / 1440;
            trf!("{days} d ago", "il y a {days} j")
        }
    }
}

/// The time now, in milliseconds since the epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn created(id: &str, repo: &str, ts: i64) -> Value {
        json!({ "kind": "task.created", "taskId": id, "tsMs": ts,
            "payload": { "repo": repo, "instance": "codex", "account": "default", "inPlace": true, "worker": null } })
    }

    fn turn(id: &str, ts: i64, consigne: &str) -> Value {
        json!({ "kind": "turn.started", "taskId": id, "tsMs": ts, "payload": { "consigne": consigne } })
    }

    /// Only the list the harness adds at the end of a message is left out: the same words
    /// quoted by the user, in the middle of what they wrote, are theirs.
    #[test]
    fn only_the_list_the_harness_adds_is_left_out_of_a_message() {
        let added = "\n\nFiles attached by the user, in the task folder:\n- a.png\n- b.png";
        assert_eq!(said(&format!("regarde{added}")), "regarde");
        let quoted = "voir\n\nFiles attached by the user: a.txt\n\net ensuite ?";
        assert_eq!(said(quoted), quoted);
        assert_eq!(said(&format!("{quoted}{added}")), quoted);
        assert_eq!(first_line(&format!("{quoted}{added}")), "voir");
        assert_eq!(said("rien de joint"), "rien de joint");
    }
    #[test]
    fn simultaneous_title_updates_preserve_both_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("titles.json");
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for (id, title) in [("desk-one", "First"), ("desk-two", "Second")] {
                let path = &path;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    rename(path, id, title).unwrap();
                });
            }
        });
        assert_eq!(
            titles(&path).unwrap(),
            BTreeMap::from([
                ("desk-one".into(), "First".into()),
                ("desk-two".into(), "Second".into())
            ])
        );
    }

    #[test]
    fn corrupt_titles_and_failed_publication_leave_the_existing_file_intact() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("titles.json");
        let corrupt = b"{ \"unfinished\": ";
        std::fs::write(&path, corrupt).unwrap();
        assert_eq!(
            rename(&path, "desk-one", "First").unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(std::fs::read(&path).unwrap(), corrupt);
        let original = b"{  \"desk-one\": \"First\" }\n";
        std::fs::write(&path, original).unwrap();
        let error = rename_with_publish(&path, "desk-two", "Second", |pending, destination| {
            assert_eq!(titles(pending).unwrap().len(), 2);
            assert_eq!(destination, path);
            Err(io::Error::other("fixture publication failure"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "fixture publication failure");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn sessions_come_newest_first_titled_by_their_first_message() {
        let created = json!([
            created("b", "/projets/b", 20),
            created("a", "/projets/a", 10),
            { "kind": "task.created", "taskId": "w", "tsMs": 30,
              "payload": { "repo": "/projets/a", "instance": "codex", "worker": { "of": "a" } } },
            { "kind": "task.created", "taskId": "x", "tsMs": 40, "payload": { "instance": "codex" } },
        ]);
        let turns = json!([
            turn("a", 50, "deuxième"),
            turn("b", 25, "salut\nsuite"),
            turn(
                "a",
                15,
                "[Image #1] regarde\n\nFiles attached by the user, in the task folder:\n- x.png"
            ),
        ]);
        let sessions = read(&created, &turns);
        let ids: Vec<&str> = sessions.iter().map(|past| past.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(sessions[0].title, "[Image #1] regarde");
        assert_eq!((sessions[0].turns, sessions[0].at_ms), (2, 50));
        assert_eq!(sessions[1].title, "salut");
        assert_eq!(
            (sessions[1].engine.as_str(), sessions[1].placement.as_str()),
            ("codex", "folder")
        );
    }

    #[test]
    fn global_pages_reach_the_501st_session_and_its_first_prompt() {
        let creations: Vec<_> = (1..=501)
            .rev()
            .map(|seq| {
                let mut row = created(&format!("desk-{seq}"), "/fixture", seq);
                row["seq"] = json!(seq);
                row
            })
            .collect();
        let mut current = None;
        let mut known = HashSet::new();
        loop {
            let batch = page(current, &known, |params| {
                if let Some(id) = params["taskId"].as_str() {
                    let row = creations.iter().find(|row| row["taskId"] == id).unwrap();
                    let mut activity = Vec::new();
                    if id == "desk-1" {
                        activity.push(turn(id, 1_000, "latest"));
                        activity.push(turn(id, 502, "first"));
                    }
                    activity.push(row.clone());
                    return Ok(json!(activity));
                }
                let before = params["beforeSeq"].as_i64().unwrap_or(i64::MAX);
                let limit = params["limit"].as_u64().unwrap() as usize;
                Ok(json!(creations
                    .iter()
                    .filter(|row| row["seq"].as_i64().unwrap() < before)
                    .take(limit)
                    .collect::<Vec<_>>()))
            })
            .unwrap();
            if known.is_empty() {
                assert_eq!(batch.sessions.len(), 500);
            }
            if let Some(oldest) = batch.sessions.iter().find(|past| past.id == "desk-1") {
                assert_eq!(oldest.title, "first");
                assert_eq!(oldest.turns, 2);
            }
            known.extend(batch.sessions.into_iter().map(|past| past.id));
            current = batch.before;
            if current.is_none() {
                break;
            }
        }
        assert_eq!(known.len(), 501);
    }

    #[test]
    fn a_scoped_read_finds_the_first_prompt_beyond_its_page_of_turns() {
        let mut journal: Vec<_> = (2..=2_002)
            .rev()
            .map(|seq| {
                let first = if seq == 2 { "first" } else { "later" };
                let mut row = turn("desk-old", seq, first);
                row["seq"] = json!(seq);
                row
            })
            .collect();
        let mut creation = created("desk-old", "/fixture", 1);
        creation["seq"] = json!(1);
        journal.push(creation);
        let past = task("desk-old", |params| {
            let limit = params["limit"].as_u64().unwrap() as usize;
            let before = params["beforeSeq"].as_i64().unwrap_or(i64::MAX);
            let kind = params["kind"].as_str();
            Ok(json!(journal
                .iter()
                .filter(|row| row["seq"].as_i64().unwrap() < before
                    && kind.is_none_or(|kind| row["kind"] == kind))
                .take(limit)
                .collect::<Vec<_>>()))
        })
        .unwrap()
        .unwrap();
        assert_eq!(past.title, "first");
        assert_eq!(past.turns, 2_001);
    }

    #[test]
    fn a_global_page_uses_only_the_cursor_and_resolves_old_task_metadata_by_id() {
        let mut asked = Vec::new();
        let page = page(Some(700), &HashSet::new(), |params| {
            asked.push(params.clone());
            if params["taskId"] == "old" {
                Ok(json!([
                    turn("old", 600, "suite"),
                    turn("old", 21, "début"),
                    created("old", "/a", 20)
                ]))
            } else {
                Ok(json!([
                    { "seq": 650, "kind": "turn.started", "taskId": "old" },
                    { "seq": 500, "kind": "tool.finished", "taskId": "other" },
                ]))
            }
        })
        .unwrap();
        assert_eq!(asked[0], json!({ "limit": 500, "beforeSeq": 700 }));
        assert_eq!(asked[1]["taskId"], "old");
        assert_eq!(page.before, Some(500));
        assert_eq!(page.sessions[0].title, "début");
        assert_eq!(page.sessions[0].at_ms, 600);
    }

    #[test]
    fn a_past_session_uses_the_last_engine_change_and_keeps_its_turns() {
        let past = task("old", |params| {
            assert!(params["kinds"].as_array().unwrap().contains(&json!("task.engine_changed")));
            Ok(json!([
                { "kind": "task.engine_changed", "taskId": "old", "payload": {
                    "to": "codex", "toAccount": "personal", "toInstance": "codex-2", "reverted": true
                } },
                { "kind": "task.engine_changed", "taskId": "old", "payload": { "to": "claude" } },
                turn("old", 60, "second"),
                turn("old", 21, "first"),
                created("old", "/a", 20),
            ]))
        })
        .unwrap()
        .unwrap();
        assert!(past.engine_named);
        assert_eq!(past.engine, "codex");
        assert_eq!(past.instance.as_deref(), Some("codex-2"));
        assert_eq!(past.account.as_deref(), Some("personal"));
        assert_eq!(
            (past.title.as_str(), past.turns, past.at_ms),
            ("first", 2, 60)
        );
    }

    #[test]
    fn a_session_s_outcome_is_the_first_sentence_of_its_last_answer() {
        let exchanges = vec![
            (true, "Corrige le test".to_owned()),
            (false, "Ancienne réponse.".to_owned()),
            (true, "Et la doc ?".to_owned()),
            (
                false,
                "div(1, 0) lève ValueError. add n'a pas d'erreur.".to_owned(),
            ),
        ];
        assert_eq!(
            outcome(&exchanges).as_deref(),
            Some("div(1, 0) lève ValueError.")
        );
        // A version number is not the end of a sentence; no answer, no outcome.
        let version = vec![(false, "Passé en 1.2.3 sans souci".to_owned())];
        assert_eq!(
            outcome(&version).as_deref(),
            Some("Passé en 1.2.3 sans souci")
        );
        assert_eq!(outcome(&[(true, "Seule question".to_owned())]), None);
    }

    #[test]
    fn time_is_said_in_a_few_words() {
        assert_eq!(ago(0, 30_000), "à l’instant");
        assert_eq!(ago(0, 5 * 60_000), "il y a 5 min");
        assert_eq!(ago(0, 3 * 3_600_000), "il y a 3 h");
        assert_eq!(ago(0, 49 * 3_600_000), "il y a 2 j");
        let english =
            |minutes: i64| crate::i18n::with(crate::i18n::Lang::En, || ago(0, minutes * 60_000));
        assert_eq!(english(0), "just now");
        assert_eq!(english(5), "5 min ago");
        assert_eq!(english(3 * 60), "3 h ago");
        assert_eq!(english(49 * 60), "2 d ago");
    }

    #[test]
    fn a_folder_is_the_same_whatever_its_spelling_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        assert!(same_folder(dir.path(), &dir.path().join(".")));
        if cfg!(windows) {
            let upper = PathBuf::from(dir.path().to_string_lossy().to_uppercase());
            assert!(same_folder(dir.path(), &upper));
        }
        assert!(!same_folder(dir.path(), &dir.path().join("autre")));
    }
}
