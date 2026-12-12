use super::{Available, Channel, Sources};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const CHECK_INTERVAL_SECS: u64 = 3600;

#[derive(Default, Deserialize, Serialize)]
struct Entry {
    attempted_at: Option<u64>,
    checked_at: Option<u64>,
    #[serde(default)]
    auto_attempted_at: Option<u64>,
    available: Available,
}

struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // On Unix a child may briefly inherit the descriptor between fork and exec.
        let _ = self.0.unlock();
    }
}

pub(super) struct Cache {
    path: PathBuf,
}

impl Cache {
    pub(super) fn new(home: &Path, sources: &Sources, target: &str, channel: Channel) -> Self {
        // Keep fixtures, mirrors and protocol revisions from sharing cached results.
        let sources = Sha256::digest(format!(
            "{}\0{}\0{}\0{}",
            sources.client_metadata(channel),
            sources.assets,
            sources.harness,
            orcharness_rpc::PROTOCOL_VERSION
        ));
        let path = home.join("updates").join(format!(
            "{target}-{}-{}.json",
            channel.name(),
            crate::update::hex(&sources)
        ));
        Self { path }
    }

    fn read(&self) -> Entry {
        fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn write(&self, parent: &Path, entry: &Entry) -> io::Result<()> {
        let mut staging = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(staging.as_file_mut(), entry)?;
        staging.persist(&self.path)?;
        Ok(())
    }

    fn try_lock(&self) -> Option<Lock> {
        fs::create_dir_all(self.parent()).ok()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path.with_extension("lock"))
            .ok()?;
        lock.try_lock().ok()?;
        Some(Lock(lock))
    }

    fn parent(&self) -> &Path {
        self.path.parent().expect("update cache folder")
    }

    pub(super) fn refresh(&self, fetch: impl FnOnce() -> Available) -> Available {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.refresh_at(now, fetch)
    }

    fn refresh_at(&self, now: u64, fetch: impl FnOnce() -> Available) -> Available {
        let due = |entry: &Entry| {
            entry
                .attempted_at
                .is_none_or(|last| now.abs_diff(last) >= CHECK_INTERVAL_SECS)
        };
        let entry = self.read();
        if !due(&entry) {
            return entry.available;
        }
        let Some(_lock) = self.try_lock() else {
            return entry.available;
        };
        // A different session may have refreshed while this one was opening the lock.
        let mut entry = self.read();
        if !due(&entry) {
            return entry.available;
        }
        // Count offline failures and interrupted attempts toward the same hourly limit.
        entry.attempted_at = Some(now);
        if self.write(self.parent(), &entry).is_err() {
            return entry.available;
        }
        let fresh = fetch();
        if fresh.orcli.is_some() || fresh.harness.is_some() {
            entry.checked_at = Some(now);
            entry.available.orcli = fresh.orcli.or(entry.available.orcli);
            entry.available.harness = fresh.harness.or(entry.available.harness);
            let _ = self.write(self.parent(), &entry);
        }
        entry.available
    }

    // Only one session may trigger an automatic install after a successful check.
    pub(super) fn claim_auto(&self) -> bool {
        let Some(_lock) = self.try_lock() else {
            return false;
        };
        let mut entry = self.read();
        if entry.checked_at != entry.attempted_at || entry.auto_attempted_at == entry.checked_at {
            return false;
        }
        entry.auto_attempted_at = entry.checked_at;
        self.write(self.parent(), &entry).is_ok()
    }
}

/// Update metadata is always scoped to the local managed installation, including over SSH.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Report {
    channel: Channel,
    orcli_installed: &'static str,
    harness_installed: Option<String>,
    orcli_available: Option<String>,
    harness_available: Option<String>,
    checked_at: Option<u64>,
}

impl Report {
    pub(crate) fn rows(&self) -> [(String, String); 3] {
        let missing = tr!("not installed", "non installé");
        let unknown = tr!("unknown", "inconnue");
        let pair = |installed: &str, available: Option<&str>| {
            let available = available.unwrap_or(unknown);
            trf!(
                "installed {installed}, available {available}",
                "installation {installed}, version disponible {available}"
            )
        };
        [
            (
                tr!("update channel", "canal de mise à jour").into(),
                self.channel.name().into(),
            ),
            (
                tr!("orcli updates", "mises à jour orcli").into(),
                pair(self.orcli_installed, self.orcli_available.as_deref()),
            ),
            (
                tr!("local harness updates", "mises à jour du harness local").into(),
                pair(
                    self.harness_installed.as_deref().unwrap_or(missing),
                    self.harness_available.as_deref(),
                ),
            ),
        ]
    }
}

pub(crate) fn cached_report(home: Option<&Path>, channel: Channel) -> Report {
    let entry = home
        .zip(crate::update::target().ok())
        .map(|(home, target)| Cache::new(home, &Sources::from_env(), target, channel).read())
        .unwrap_or_default();
    let harness_installed = home
        .and_then(|home| fs::read_to_string(home.join("harness/current")).ok())
        .map(|version| version.trim().to_owned())
        .filter(|version| !version.is_empty());
    Report {
        channel,
        orcli_installed: env!("CARGO_PKG_VERSION"),
        harness_installed,
        orcli_available: entry.available.orcli,
        harness_available: entry.available.harness,
        checked_at: entry.checked_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn cache(home: &Path, channel: Channel) -> Cache {
        Cache::new(
            home,
            &Sources {
                latest: "cli".into(),
                assets: "assets".into(),
                harness: "harness".into(),
            },
            "test-target",
            channel,
        )
    }

    fn preview() -> Available {
        Available {
            orcli: Some("2.0.0-beta.1".into()),
            harness: Some("3.0.0-beta.2+1234567".into()),
        }
    }

    #[test]
    fn concurrent_sessions_share_one_check_while_diagnostics_can_read() {
        let home = tempfile::tempdir().unwrap();
        let other = cache(home.path(), Channel::Latest);
        let session = cache(home.path(), Channel::Latest);
        let (entered, waiting) = mpsc::channel();
        let (finish, release) = mpsc::channel();
        let first = std::thread::spawn(move || {
            session.refresh_at(100, || {
                entered.send(()).unwrap();
                release.recv().unwrap();
                preview()
            })
        });
        waiting.recv().unwrap();
        assert_eq!(other.read().available, Available::default());
        assert_eq!(
            other.refresh_at(101, || panic!("duplicate simultaneous metadata lookup")),
            Available::default()
        );
        assert!(!other.claim_auto());
        finish.send(()).unwrap();
        assert_eq!(first.join().unwrap(), preview());
        assert_eq!(
            other.refresh_at(3699, || panic!("duplicate metadata lookup within the hour")),
            preview()
        );
        assert!(other.claim_auto());
        assert!(!cache(home.path(), Channel::Latest).claim_auto());
        assert_eq!(
            cache(home.path(), Channel::Stable).read().available,
            Available::default()
        );
    }

    #[test]
    fn a_failed_hourly_check_keeps_cached_metadata_without_retrying() {
        let home = tempfile::tempdir().unwrap();
        let session = cache(home.path(), Channel::Latest);
        assert_eq!(session.refresh_at(100, preview), preview());
        assert_eq!(session.refresh_at(3700, Available::default), preview());
        assert_eq!(session.read().checked_at, Some(100));
        assert_eq!(
            session.refresh_at(7299, || panic!("offline startup retried too soon")),
            preview()
        );
        assert!(!session.claim_auto());
        let next = Available {
            orcli: Some("2.0.0".into()),
            ..preview()
        };
        assert_eq!(session.refresh_at(7300, || next.clone()), next);
        assert_eq!(session.read().checked_at, Some(7300));
        assert!(session.claim_auto());
    }
}
