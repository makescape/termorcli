//! The messages sent, kept across sessions for the up and down arrows, as Codex keeps
//! `~/.codex/history.jsonl`: one JSON line a message (`ts`, `folder`, `text`), appended,
//! readable by its owner only. The last [`KEPT`] come back at start; a file grown past
//! [`TRIM_BYTES`] is cut back to them.
//!
//! Several sessions may write at once: an append and a cut both hold `history.jsonl.lock`
//! (a file created exclusively, taken back from a session that died holding it), so a cut
//! never drops what another session just appended. A line left half written by a crash is
//! skipped, and ended before the next one is appended.
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Messages read back at start, and kept by a cut.
pub const KEPT: usize = 1000;
/// Size from which the file is cut back to its last [`KEPT`] messages.
const TRIM_BYTES: u64 = 1024 * 1024;
/// How long a lock is waited for, and from what age it is a dead session's.
const LOCK_WAIT: Duration = Duration::from_millis(500);
const LOCK_STALE: Duration = Duration::from_secs(10);

/// The messages of earlier sessions and of this one, the oldest first.
#[derive(Debug, Default)]
pub struct History {
    pub entries: Vec<String>,
    /// `None`: nothing is written (a test, or no orcli folder).
    path: Option<PathBuf>,
}

/// The messages of the history file's bytes, in order: a line that is not one (half
/// written, or not JSON) is skipped; bytes that are not UTF-8 lose only their own line.
fn messages(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter_map(|entry| entry["text"].as_str().map(str::to_owned))
        .collect()
}

impl History {
    /// What `path` holds, its last [`KEPT`] messages; a missing or unreadable file is an
    /// empty history. A file grown too big is cut back.
    pub fn open(path: Option<PathBuf>) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        let bytes = read_private(&path).unwrap_or_default();
        if bytes.len() as u64 > TRIM_BYTES {
            let _ = with_lock(&path.with_extension("jsonl.lock"), || trim(&path));
        }
        let entries = messages(&bytes);
        let skip = entries.len().saturating_sub(KEPT);
        Self {
            entries: entries.into_iter().skip(skip).collect(),
            path: Some(path),
        }
    }

    /// `text` sent from `folder`: kept, and written at the end of the file, unless it is
    /// the file's last message already (sent twice in a row, from any session).
    pub fn push(&mut self, text: &str, folder: &Path) {
        if self.entries.last().map(String::as_str) != Some(text) {
            self.entries.push(text.to_owned());
        }
        let Some(path) = self.path.clone() else {
            return;
        };
        let ts = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let line = json!({ "ts": ts, "folder": folder, "text": text }).to_string();
        let _ = with_lock(&path.with_extension("jsonl.lock"), || {
            let size = append(&path, text, &line)?;
            if size > TRIM_BYTES {
                trim(&path)?;
            }
            Ok(())
        });
    }
}

/// `work` while this session holds the file's lock. A lock older than [`LOCK_STALE`] is a
/// dead session's and is taken back; one still held after [`LOCK_WAIT`] gives up.
pub(super) fn with_lock(
    lock: &Path,
    work: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Some(parent) = lock.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let started = std::time::Instant::now();
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock)
        {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let age = std::fs::metadata(lock)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok());
                if age.is_some_and(|age| age > LOCK_STALE) {
                    let _ = std::fs::remove_file(lock);
                    continue;
                }
                if started.elapsed() > LOCK_WAIT {
                    return Err(error);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
    let result = work();
    let _ = std::fs::remove_file(lock);
    result
}

/// The file opened to read and append, created readable by its owner only; a link is
/// refused, and on Unix an existing file is made its owner's only again.
fn open_private(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    refuse_symlink(path)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        let file = options.open(path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(not(unix))]
    options.open(path)
}

fn refuse_symlink(path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(std::io::Error::other("history.jsonl is a link"));
    }
    Ok(())
}

fn read_private(path: &Path) -> std::io::Result<Vec<u8>> {
    refuse_symlink(path)?;
    std::fs::read(path)
}

/// `line` at the end of the file, unless the file's last message is `text`; a line left
/// half written is ended first. Returns the file's size after.
fn append(path: &Path, text: &str, line: &str) -> std::io::Result<u64> {
    let mut file = open_private(path)?;
    let size = file.metadata()?.len();
    // The end of the file: its last message, and whether its last line is ended.
    let tail_start = size.saturating_sub(64 * 1024);
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    if messages(&tail).last().map(String::as_str) == Some(text) {
        return Ok(size);
    }
    let ended = tail.last().is_none_or(|byte| *byte == b'\n');
    let record = match ended {
        true => format!("{line}\n"),
        false => format!("\n{line}\n"),
    };
    file.write_all(record.as_bytes())?;
    Ok(size + record.len() as u64)
}

/// The file cut back to its last [`KEPT`] messages, through a file of this cut's own
/// renamed over it. Called with the lock held.
fn trim(path: &Path) -> std::io::Result<()> {
    let bytes = read_private(path)?;
    let lines: Vec<&[u8]> = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| {
            serde_json::from_slice::<Value>(line).is_ok_and(|entry| entry["text"].is_string())
        })
        .collect();
    let kept = &lines[lines.len().saturating_sub(KEPT)..];
    let unique = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let fresh = path.with_extension(format!("jsonl.{}.{unique}", std::process::id()));
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&fresh)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        for line in kept {
            file.write_all(line)?;
            file.write_all(b"\n")?;
        }
    }
    std::fs::rename(&fresh, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&fresh);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_appends_store_every_unique_record_as_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let path = path.clone();
                let barrier = &barrier;
                let folder = dir.path();
                scope.spawn(move || {
                    let mut history = History::open(Some(path));
                    barrier.wait();
                    for message in 0..16 {
                        history.push(&format!("{worker}:{message}"), folder);
                    }
                });
            }
        });
        let contents = std::fs::read_to_string(&path).unwrap();
        let values: std::collections::BTreeSet<_> = contents
            .lines()
            .map(|line| {
                let value: Value = serde_json::from_str(line).unwrap();
                value["text"].as_str().unwrap().to_owned()
            })
            .collect();
        let expected = (0..4)
            .flat_map(|worker| (0..16).map(move |message| format!("{worker}:{message}")))
            .collect();
        assert_eq!(values, expected);
        assert_eq!(contents.lines().count(), 64);
    }

    #[test]
    fn a_live_lock_times_out_and_keeps_the_existing_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let lock = path.with_extension("jsonl.lock");
        let original = b"{\"text\":\"saved\"}\n";
        std::fs::write(&path, original).unwrap();
        let held = std::fs::File::create_new(&lock).unwrap();
        let before = std::time::Instant::now();
        let error = with_lock(&lock, || panic!("a live lock must prevent writing")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(before.elapsed() >= LOCK_WAIT && before.elapsed() < Duration::from_secs(5));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(lock.exists());
        drop(held);
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_neither_loaded_nor_modified() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let target = dir.path().join("target");
        let original = b"{\"text\":\"private fixture\"}\n";
        std::fs::write(&target, original).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let mut history = History::open(Some(path.clone()));
        assert!(history.entries.is_empty());
        history.push("new entry", dir.path());
        assert_eq!(std::fs::read(&target).unwrap(), original);
        assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
    }

    #[test]
    fn messages_come_back_in_a_later_session_and_a_repeat_is_kept_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orcli").join("history.jsonl");
        let mut history = History::open(Some(path.clone()));
        assert!(history.entries.is_empty());
        for text in ["un", "deux", "deux", "trois\nsur deux lignes"] {
            history.push(text, dir.path());
        }
        let later = History::open(Some(path.clone()));
        assert_eq!(later.entries, ["un", "deux", "trois\nsur deux lignes"]);
        assert!(!path.with_extension("jsonl.lock").exists());
    }

    #[test]
    fn a_repeat_is_judged_on_the_file_shared_by_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut first = History::open(Some(path.clone()));
        let mut second = History::open(Some(path.clone()));
        first.push("x", dir.path());
        second.push("y", dir.path());
        // The first session's last message is `x`, but the file's is `y`.
        first.push("x", dir.path());
        assert_eq!(History::open(Some(path)).entries, ["x", "y", "x"]);
    }

    #[test]
    fn a_broken_line_loses_only_itself_and_is_ended_before_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut bytes = b"{\"text\":\"un\"}\n\xff\xfe pas du json\n".to_vec();
        // A line left half written by a crash, without its end.
        bytes.extend_from_slice(b"{\"text\":\"coup");
        std::fs::write(&path, bytes).unwrap();
        let mut history = History::open(Some(path.clone()));
        assert_eq!(history.entries, ["un"]);
        history.push("deux", dir.path());
        assert_eq!(History::open(Some(path)).entries, ["un", "deux"]);
    }

    #[test]
    fn a_big_file_is_cut_back_to_its_last_messages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let filler = "x".repeat(600);
        let lines: String = (0..2000)
            .map(|at| format!("{{\"text\":\"m{at} {filler}\"}}\nnot json\n"))
            .collect();
        std::fs::write(&path, lines).unwrap();
        let history = History::open(Some(path.clone()));
        assert_eq!(history.entries.len(), KEPT);
        let on_disk = History::open(Some(path.clone()));
        assert_eq!(on_disk.entries.len(), KEPT);
        assert!(on_disk.entries[KEPT - 1].starts_with("m1999 "));
        // Only valid messages are kept, and nothing is left beside the file.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().lines().count(),
            KEPT
        );
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn a_dead_session_s_lock_is_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let lock = path.with_extension("jsonl.lock");
        std::fs::write(&lock, b"").unwrap();
        let old = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(old)
            .unwrap();
        History::open(Some(path.clone())).push("après", dir.path());
        assert_eq!(History::open(Some(path)).entries, ["après"]);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_its_owner_s_only_even_when_it_was_not() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        History::open(Some(path.clone())).push("secret", dir.path());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
