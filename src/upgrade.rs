//! `orcli upgrade [<version>]` (alias `update`), as `opencode upgrade`: updates orcli from
//! its own releases, then its harness (`harness update`), so that the two still speak one RPC
//! protocol.
//!
//! Without a version it takes the release GitHub calls latest; a version published as orcli (`0.1.0-beta.7` or
//! `v…`) installs that release, older included. A orcli already at that version only updates
//! its harness. A orcli built from the sources (`scripts/install.sh`; only
//! `scripts/package-release.sh` sets `ORCLI_RELEASE_BUILD`) is never replaced, as OpenCode
//! never updates a local build: its harness is updated and it says how to update it. A release
//! build replaces only `<home>/bin/orcli`, the program the installer put there.
//!
//! The new orcli is checked against the release's `SHA256SUMS`, then stages its harness
//! itself (`harness update`: the harness of its own protocol). The installed binary and
//! harness pointer are switched together, with rollback on a refused switch.
use crate::update::{self, Staging};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;

const LATEST: &str = "https://api.github.com/repos/makescape/orcli/releases/latest";
const DOWNLOAD: &str = "https://github.com/makescape/orcli/releases/download";

/// Where releases are read: GitHub, or what the environment names (tests, mirrors).
pub(crate) struct Sources {
    /// The latest release, as GitHub's API answers it (`tag_name`).
    pub latest: String,
    /// The folder of a release's assets; `{tag}` is replaced by its tag.
    pub assets: String,
    /// The harness release list (`harness update`).
    pub harness: String,
}

impl Sources {
    fn from_env() -> Self {
        let var =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        Sources {
            latest: var("ORCLI_RELEASES_LATEST", LATEST),
            // The same variable install.sh reads: one folder holds the release's files.
            assets: var("ORCLI_RELEASE_URL", &format!("{DOWNLOAD}/{{tag}}")),
            harness: var("ORCLI_HARNESS_RELEASES", update::RELEASES),
        }
    }
}

/// This orcli as the upgrade sees it.
pub(crate) struct Own<'a> {
    pub version: &'a str,
    /// Built by `scripts/package-release.sh`: a release, which may be replaced.
    pub release_build: bool,
    /// Its own program, which must be `<home>/bin/orcli` to be replaced.
    pub program: PathBuf,
}

#[derive(Deserialize)]
struct Latest {
    tag_name: String,
}

fn own() -> Result<Own<'static>, String> {
    Ok(Own {
        version: env!("CARGO_PKG_VERSION"),
        release_build: option_env!("ORCLI_RELEASE_BUILD").is_some(),
        program: std::env::current_exe().map_err(|e| e.to_string())?,
    })
}

/// Checks and installs take turns, as OpenCode's: two installs never overlap in one orcli.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `orcli upgrade [<version>]`: what happened, one line each.
pub fn upgrade(home: &Path, wanted: Option<&str>) -> Result<Upgraded, String> {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    upgrade_from(
        home,
        wanted,
        &Sources::from_env(),
        update::target()?,
        &own()?,
    )
}

/// Check releases without touching the installation or starting its daemon.
pub fn check(home: &Path) -> Result<String, String> {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let own = own()?;
    let version = own.version;
    let installed = std::fs::read_to_string(home.join("harness/current")).unwrap_or_default();
    let installed = match installed.trim() {
        "" => tr!("not installed", "non installé"),
        build => build,
    };
    let current = trf!(
        "Installed: orcli {version}, harness {installed}",
        "Installation actuelle : orcli {version}, harness {installed}"
    );
    let available = match check_from(home, &Sources::from_env(), update::target()?, &own)? {
        Some(available) => trf!(
            "Update available: {available}",
            "Mise à jour disponible : {available}"
        ),
        None => tr!("Already up to date.", "Déjà à jour.").to_owned(),
    };
    Ok(format!("{current}\n{available}"))
}

/// When orcli looks for updates: OpenCode's `update` setting, `notify` by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Policy {
    /// Says an update is there; `/update` installs it.
    #[default]
    Notify,
    /// Installs it in the background; the next start runs it.
    Auto,
    /// Never looks.
    Disable,
}

impl Policy {
    pub const NAMES: [&'static str; 3] = ["notify", "auto", "disable"];

    pub fn of(name: &str) -> Option<Self> {
        match name {
            "notify" => Some(Policy::Notify),
            "auto" => Some(Policy::Auto),
            "disable" => Some(Policy::Disable),
            _ => None,
        }
    }
}

/// What is newer than what runs, as `orcli X · harness Y`; None when both are current.
pub(crate) fn check_from(
    home: &Path,
    sources: &Sources,
    target: &str,
    own: &Own,
) -> Result<Option<String>, String> {
    let mut newer = Vec::new();
    let work = tempfile::tempdir().map_err(|e| e.to_string())?;
    let path = work.path().join("latest.json");
    update::fetch(&sources.latest, &path)?;
    let text = std::fs::read(&path).map_err(|e| e.to_string())?;
    let latest: Latest = serde_json::from_slice(&text).map_err(|e| e.to_string())?;
    let version = latest.tag_name.trim_start_matches('v');
    match own.release_build {
        true if later(version, own.version) => newer.push(format!("orcli {version}")),
        // A source build is never replaced, but hears of a newer release (one built from a
        // `main` ahead of the latest release hears nothing), and how to get it.
        false if later(version, own.version) => {
            newer.push(format!("orcli {version} (scripts/install.sh)"))
        }
        _ => {}
    }
    if let Some(build) = update::newer(home, &sources.harness, target, work.path())? {
        newer.push(format!("harness {build}"));
    }
    Ok((!newer.is_empty()).then(|| newer.join(" · ")))
}

/// Whether version `a` comes after `b` by SemVer: `0.1.0-beta.10` after `0.1.0-beta.9`, a release
/// after its prereleases. A version that does not parse is never later.
fn later(a: &str, b: &str) -> bool {
    type Parsed<'a> = ((u64, u64, u64), Option<Vec<&'a str>>);
    fn parse(version: &str) -> Option<Parsed<'_>> {
        let (core, pre) = match version.split_once('-') {
            Some((core, pre)) => (core, Some(pre.split('.').collect())),
            None => (version, None),
        };
        let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
        let core = (parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some((core, pre))
    }
    let (Some((a_core, a_pre)), Some((b_core, b_pre))) = (parse(a), parse(b)) else {
        return false;
    };
    if a_core != b_core {
        return a_core > b_core;
    }
    match (a_pre, b_pre) {
        (None, Some(_)) => true,
        (_, None) => false,
        (Some(a), Some(b)) => {
            for (x, y) in a.iter().zip(&b) {
                let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    (Ok(_), Err(_)) => std::cmp::Ordering::Less,
                    (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if order != std::cmp::Ordering::Equal {
                    return order == std::cmp::Ordering::Greater;
                }
            }
            a.len() > b.len()
        }
    }
}

/// What the background check says to the interface.
#[derive(Debug, PartialEq)]
pub enum Event {
    /// `notify`: what is newer, for `/update`.
    Available(String),
    /// `auto`: this is being installed.
    Installing(String),
    /// What an install said and installed, or why it failed.
    Installed(Result<Upgraded, String>),
}

/// How often a running orcli looks again, as OpenCode.
const EVERY: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Looks for updates now and every 10 minutes, as OpenCode's TUI does, and installs them under
/// `auto`. Stops when `send` says the interface is gone. A failed check says nothing: the next
/// one tries again (OpenCode logs it). `ORCLI_DISABLE_AUTOUPDATE=1` turns it off, as
/// `OPENCODE_DISABLE_AUTOUPDATE`.
pub fn watch(policy: Policy, send: impl Fn(Event) -> bool) {
    let disabled = std::env::var("ORCLI_DISABLE_AUTOUPDATE")
        .is_ok_and(|value| matches!(value.to_lowercase().as_str(), "1" | "true"));
    if policy == Policy::Disable || disabled {
        return;
    }
    // What was said or installed already: the program that runs keeps its version after an
    // install, so the same finding comes back until the next start (OpenCode keeps it too).
    let mut known = None;
    loop {
        let found = {
            let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            crate::install::home().and_then(|home| {
                check_from(&home, &Sources::from_env(), update::target()?, &own()?)
            })
        };
        if let Some(what) = found
            .ok()
            .flatten()
            .filter(|what| known.as_ref() != Some(what))
        {
            let delivered = match policy {
                Policy::Auto => {
                    let installed = send(Event::Installing(what.clone()))
                        .then(|| crate::install::home().and_then(|home| upgrade(&home, None)));
                    match installed {
                        Some(result) => {
                            if result.is_ok() {
                                known = Some(what);
                            }
                            send(Event::Installed(result))
                        }
                        None => false,
                    }
                }
                _ => {
                    known = Some(what.clone());
                    send(Event::Available(what))
                }
            };
            if !delivered {
                return;
            }
        }
        std::thread::sleep(EVERY);
    }
}

/// What an upgrade said, one line each, and the short names of what it installed (`orcli
/// 0.2.0`, `harness 0.3.1+abc`): what a restart picks up. Empty when nothing changed.
#[derive(Debug, PartialEq)]
pub struct Upgraded {
    pub lines: Vec<String>,
    pub installed: Vec<String>,
}

pub(crate) fn upgrade_from(
    home: &Path,
    wanted: Option<&str>,
    sources: &Sources,
    target: &str,
    own: &Own,
) -> Result<Upgraded, String> {
    let active = || {
        let current = std::fs::read_to_string(home.join("harness/current")).unwrap_or_default();
        current.trim().to_owned()
    };
    let before = active();
    let (lines, replaced) = steps(home, wanted, sources, target, own)?;
    let mut installed: Vec<String> = replaced
        .map(|version| format!("orcli {version}"))
        .into_iter()
        .collect();
    let after = active();
    if after != before && !after.is_empty() {
        installed.push(format!("harness {after}"));
    }
    Ok(Upgraded { lines, installed })
}

/// The steps of [`upgrade_from`]: what they said, and the orcli version put in place.
fn steps(
    home: &Path,
    wanted: Option<&str>,
    sources: &Sources,
    target: &str,
    own: &Own,
) -> Result<(Vec<String>, Option<String>), String> {
    std::fs::create_dir_all(home).map_err(|e| e.to_string())?;
    let work = Staging(home.join(format!(".upgrade.{}", std::process::id())));
    std::fs::create_dir_all(&work.0).map_err(|e| e.to_string())?;
    let version = match wanted {
        Some(version) => version.trim().trim_start_matches('v').to_owned(),
        None => {
            let path = work.0.join("latest.json");
            update::fetch(&sources.latest, &path)?;
            let text = std::fs::read(&path).map_err(|e| e.to_string())?;
            let latest: Latest = serde_json::from_slice(&text).map_err(|e| {
                let source = &sources.latest;
                trf!("{source}: unreadable ({e})", "{source} : illisible ({e})")
            })?;
            latest.tag_name.trim_start_matches('v').to_owned()
        }
    };
    let current = own.version;
    if version == current || (wanted.is_none() && !later(&version, current)) {
        let harness = update::update_from(home, &sources.harness, target)?;
        return Ok((
            vec![
                trf!(
                    "orcli {current} is already installed",
                    "orcli {current} est déjà installé"
                ),
                harness,
            ],
            None,
        ));
    }
    if !own.release_build {
        let harness = update::update_from(home, &sources.harness, target)?;
        return Ok((
            vec![
                trf!(
                    "orcli {current} is built from the sources: update it with scripts/install.sh \
                 of its repository ({version} is published)",
                    "orcli {current} est compilé depuis les sources : mets-le à jour avec \
                 scripts/install.sh de son dépôt ({version} est publiée)"
                ),
                harness,
            ],
            None,
        ));
    }
    let installed = home.join("bin").join(program_name());
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same(&own.program, &installed) {
        let shown = own.program.display();
        let expected = installed.display();
        return Err(trf!(
            "{shown} is not the orcli the installer put in {expected}: update it the way it was \
             installed",
            "{shown} n’est pas le orcli que l’installeur a mis dans {expected} : mets-le à jour \
             comme il a été installé"
        ));
    }

    let tag = format!("v{version}");
    let base = sources.assets.replace("{tag}", &tag);
    let archive_name = format!("orcli-{target}.tar.gz");
    let sums = work.0.join("SHA256SUMS");
    let archive = work.0.join(&archive_name);
    update::fetch(&format!("{base}/SHA256SUMS"), &sums)?;
    update::fetch(&format!("{base}/{archive_name}"), &archive)?;
    let listed = update::listed(
        &std::fs::read_to_string(&sums).map_err(|e| e.to_string())?,
        &archive_name,
    );
    if listed.as_deref() != Some(update::sha256(&archive)?.as_str()) {
        return Err(trf!(
            "{archive_name} does not match SHA256SUMS: nothing was changed",
            "{archive_name} ne correspond pas à SHA256SUMS : rien n’a été changé"
        ));
    }
    let unpacked = work.0.join("app");
    std::fs::create_dir_all(&unpacked).map_err(|e| e.to_string())?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&unpacked)
        .status()
        .map_err(|e| trf!("tar not found ({e})", "tar introuvable ({e})"))?;
    // The archive holds one folder, `orcli-<version>-<target>/`, with the program in it.
    let new = std::fs::read_dir(&unpacked)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|entry| entry.path().join(program_name()))
        .find(|path| path.is_file());
    let Some(new) = new.filter(|_| status.success()) else {
        return Err(trf!(
            "{archive_name}: unexpected content",
            "{archive_name} : contenu inattendu"
        ));
    };

    let harness = install_pair(home, &new, &sources.harness)?;
    Ok((
        vec![
            trf!("orcli {current} → {version}", "orcli {current} → {version}"),
            harness,
        ],
        Some(version),
    ))
}

/// Used by the public installers after verifying the CLI archive checksum.
pub(crate) fn install_release(home: &Path) -> Result<String, String> {
    let candidate = std::env::current_exe().map_err(|e| e.to_string())?;
    install_pair(home, &candidate, &Sources::from_env().harness)
}

fn install_pair(home: &Path, new: &Path, source: &str) -> Result<String, String> {
    let root = home.join("harness");
    let _lock = update::lock(&root)?;
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
    let installed = bin.join(program_name());
    if installed.is_dir() {
        let installed = installed.display();
        return Err(trf!(
            "{installed} is a directory",
            "{installed} est un dossier"
        ));
    }
    let pid = std::process::id();
    let work = Staging(home.join(format!(".install.{pid}")));
    std::fs::create_dir(&work.0).map_err(|e| e.to_string())?;
    let staged_cli = work.0.join(program_name());
    std::fs::copy(new, &staged_cli).map_err(|e| e.to_string())?;

    // Let the candidate select, download and verify the harness using its own RPC protocol.
    // Its temporary home keeps the real harness pointer untouched until both files are ready.
    let harness = Command::new(new)
        .args(["harness", "update"])
        .env("ORCLI_HOME", &work.0)
        .env("ORCLI_HARNESS_RELEASES", source)
        .output()
        .map_err(|e| format!("{}: {e}", new.display()))?;
    let said = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
    // orcli answers an unknown command with its usage and code 2: one older than `harness
    // update` cannot install its harness this way.
    if harness.status.code() == Some(2) {
        return Err(trf!(
            "this orcli has no harness updater: use the installer of its release",
            "ce orcli ne sait pas mettre à jour le harness : utilise l’installateur de sa release"
        ));
    }
    if !harness.status.success() {
        // Its last lines, as OpenCode shortens a failed install's output: an older orcli
        // answers an unknown command with its whole usage.
        let text = said(&harness.stderr);
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        let why = lines[lines.len().saturating_sub(3)..].join("\n");
        return Err(trf!(
            "orcli could not install its harness: {why}",
            "orcli n’a pas pu installer son harness : {why}"
        ));
    }

    let packages = work.0.join("harness");
    let current = std::fs::read_to_string(packages.join("current")).map_err(|e| e.to_string())?;
    let build = current.trim();
    let package = packages.join(update::package_name(build)?);
    let old = bin.join(format!(".orcli.replaced.{pid}"));
    update::activate(&root, &work.0, &package, build, |pointer, current| {
        update::replace(&staged_cli, &installed, &old, || {
            std::fs::rename(pointer, current).map_err(|e| e.to_string())
        })
    })?;
    Ok(said(&harness.stdout))
}

fn program_name() -> &'static str {
    if cfg!(windows) {
        "orcli.exe"
    } else {
        "orcli"
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::i18n;
    use crate::update::tests::{list, publish, TARGET};
    use std::os::unix::fs::PermissionsExt;

    /// A orcli release `version` in `dir/v<version>/`, whose program answers `harness update`
    /// with `said`, or fails when `said` is None.
    fn release(dir: &Path, version: &str, said: Option<&str>) -> PathBuf {
        let folder = dir.join(format!("v{version}"));
        let app = folder.join(format!("app/orcli-{version}-{TARGET}"));
        std::fs::create_dir_all(&app).unwrap();
        let program = app.join("orcli");
        let body = match said {
            Some(said) => format!(
                r#"[ "$1 $2" = "harness update" ] || exit 9
mkdir -p "$ORCLI_HOME/harness/9.9.9"
printf '9.9.9\n' > "$ORCLI_HOME/harness/current"
printf '%s\n' '{{"version":"9.9.9","target":"{TARGET}","files":{{}}}}' > "$ORCLI_HOME/harness/9.9.9/harness.json"
echo '{said}'
"#
            ),
            None => "echo 'no harness' >&2\nexit 1\n".into(),
        };
        std::fs::write(&program, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let archive = format!("orcli-{TARGET}.tar.gz");
        let made = Command::new("tar")
            .arg("-czf")
            .arg(folder.join(&archive))
            .arg("-C")
            .arg(folder.join("app"))
            .arg(format!("orcli-{version}-{TARGET}"))
            .status()
            .unwrap();
        assert!(made.success());
        let digest = update::sha256(&folder.join(&archive)).unwrap();
        std::fs::write(folder.join("SHA256SUMS"), format!("{digest}  {archive}\n")).unwrap();
        std::fs::write(
            dir.join("latest.json"),
            format!(r#"{{"tag_name":"v{version}"}}"#),
        )
        .unwrap();
        folder
    }

    fn sources(dir: &Path, harness: String) -> Sources {
        Sources {
            latest: format!("file://{}", dir.join("latest.json").display()),
            assets: format!("file://{}/{{tag}}", dir.display()),
            harness,
        }
    }

    /// A home whose `bin/orcli` holds `text`, and that program as the running one.
    fn home(dir: &Path, text: &str) -> (PathBuf, PathBuf) {
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("bin")).unwrap();
        let program = home.join("bin/orcli");
        std::fs::write(&program, text).unwrap();
        (home, program)
    }

    fn leftovers(home: &Path) -> Vec<String> {
        std::fs::read_dir(home)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect()
    }

    #[test]
    fn a_newer_release_replaces_orcli_after_it_installed_its_harness() {
        let dir = tempfile::tempdir().unwrap();
        release(dir.path(), "0.2.0", Some("harness 9.9.9 installed"));
        let (home, program) = home(dir.path(), "old orcli");
        let own = Own {
            version: "0.1.0",
            release_build: true,
            program: program.clone(),
        };
        let said = i18n::with(i18n::Lang::En, || {
            upgrade_from(
                &home,
                None,
                &sources(dir.path(), "unused".into()),
                TARGET,
                &own,
            )
        })
        .unwrap();
        assert_eq!(
            said.lines,
            ["orcli 0.1.0 → 0.2.0", "harness 9.9.9 installed"]
        );
        assert_eq!(said.installed, ["orcli 0.2.0", "harness 9.9.9"]);
        assert!(std::fs::read_to_string(&program)
            .unwrap()
            .contains("harness update"));
        assert_eq!(leftovers(&home), Vec::<String>::new());
    }

    #[test]
    fn a_release_that_cannot_install_its_harness_or_does_not_match_its_sums_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let folder = release(dir.path(), "0.2.0", None);
        let (home, program) = home(dir.path(), "old orcli");
        let own = Own {
            version: "0.1.0",
            release_build: true,
            program: program.clone(),
        };
        let run = || {
            i18n::with(i18n::Lang::En, || {
                upgrade_from(
                    &home,
                    None,
                    &sources(dir.path(), "unused".into()),
                    TARGET,
                    &own,
                )
            })
        };
        let error = run().unwrap_err();
        assert!(
            error.contains("could not install its harness") && error.contains("no harness"),
            "{error}"
        );
        std::fs::write(
            folder.join("SHA256SUMS"),
            format!("{}  orcli-{TARGET}.tar.gz\n", "0".repeat(64)),
        )
        .unwrap();
        let error = run().unwrap_err();
        assert!(error.contains("does not match SHA256SUMS"), "{error}");
        assert_eq!(std::fs::read_to_string(&program).unwrap(), "old orcli");
        assert_eq!(leftovers(&home), Vec::<String>::new());
    }

    #[test]
    fn a_source_build_or_the_same_version_only_updates_the_harness() {
        let ours = orcharness_rpc::PROTOCOL_VERSION;
        let dir = tempfile::tempdir().unwrap();
        release(dir.path(), "0.2.0", Some("unused"));
        let harness = list(
            dir.path(),
            &[publish(dir.path(), "v0.3.0", "0.3.0+0000003", ours)],
        );
        let (home, program) = home(dir.path(), "source orcli");
        let sources = sources(dir.path(), harness);
        let source_build = Own {
            version: "0.1.0",
            release_build: false,
            program: program.clone(),
        };
        let said = i18n::with(i18n::Lang::En, || {
            upgrade_from(&home, None, &sources, TARGET, &source_build)
        })
        .unwrap();
        assert!(
            said.lines[0].contains("built from the sources")
                && said.lines[0].contains("0.2.0 is published"),
            "{said:?}"
        );
        assert!(said.lines[1].contains("0.3.0+0000003"), "{said:?}");
        // Only the harness was installed: a source build's orcli is rebuilt by hand.
        assert_eq!(said.installed, ["harness 0.3.0+0000003"]);
        let same = Own {
            version: "0.2.0",
            release_build: true,
            program: program.clone(),
        };
        let said = i18n::with(i18n::Lang::En, || {
            upgrade_from(&home, Some("v0.2.0"), &sources, TARGET, &same)
        })
        .unwrap();
        assert_eq!(said.lines[0], "orcli 0.2.0 is already installed");
        assert!(said.lines[1].contains("already the active one"), "{said:?}");
        assert!(said.installed.is_empty(), "{said:?}");
        assert_eq!(std::fs::read_to_string(&program).unwrap(), "source orcli");
    }

    #[test]
    fn the_check_names_what_is_newer_and_tells_a_source_build_how_to_get_it() {
        let ours = orcharness_rpc::PROTOCOL_VERSION;
        let dir = tempfile::tempdir().unwrap();
        release(dir.path(), "0.2.0", Some("unused"));
        let harness = list(
            dir.path(),
            &[publish(dir.path(), "v0.3.1", "0.3.1+0000004", ours)],
        );
        let (home, program) = home(dir.path(), "orcli");
        let sources = sources(dir.path(), harness);
        let release_build = Own {
            version: "0.1.0",
            release_build: true,
            program: program.clone(),
        };
        let found = check_from(&home, &sources, TARGET, &release_build).unwrap();
        assert_eq!(
            found.as_deref(),
            Some("orcli 0.2.0 · harness 0.3.1+0000004")
        );
        let source_build = Own {
            version: "0.1.0",
            release_build: false,
            program: program.clone(),
        };
        let found = check_from(&home, &sources, TARGET, &source_build).unwrap();
        assert_eq!(
            found.as_deref(),
            Some("orcli 0.2.0 (scripts/install.sh) · harness 0.3.1+0000004")
        );
        // A source build ahead of the latest release hears only of its harness.
        let ahead = Own {
            version: "0.3.0-beta.1",
            release_build: false,
            program: program.clone(),
        };
        let found = check_from(&home, &sources, TARGET, &ahead).unwrap();
        assert_eq!(found.as_deref(), Some("harness 0.3.1+0000004"));
        std::fs::create_dir_all(home.join("harness")).unwrap();
        std::fs::write(home.join("harness/current"), "0.3.1+0000004\n").unwrap();
        let current = Own {
            version: "0.2.0",
            release_build: true,
            program,
        };
        assert_eq!(check_from(&home, &sources, TARGET, &current).unwrap(), None);
        assert_eq!(leftovers(&home), Vec::<String>::new());
    }

    #[test]
    fn later_follows_semver_prereleases() {
        assert!(later("0.1.0-beta.10", "0.1.0-beta.9"));
        assert!(later("0.1.0", "0.1.0-beta.9"));
        assert!(later("0.2.0-beta.1", "0.1.9"));
        assert!(!later("0.1.0-beta.5", "0.1.0-beta.5"));
        assert!(!later("0.1.0-beta.5", "0.1.0"));
        assert!(!later("next", "0.1.0"));
    }

    #[test]
    fn a_disabled_policy_never_looks() {
        watch(Policy::Disable, |_| {
            panic!("a disabled watch said something")
        });
    }

    #[test]
    fn a_orcli_outside_its_home_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        release(dir.path(), "0.2.0", Some("unused"));
        let (home, _) = home(dir.path(), "installed orcli");
        let elsewhere = dir.path().join("orcli");
        std::fs::write(&elsewhere, "cargo-installed").unwrap();
        let own = Own {
            version: "0.1.0",
            release_build: true,
            program: elsewhere.clone(),
        };
        let error = i18n::with(i18n::Lang::En, || {
            upgrade_from(
                &home,
                None,
                &sources(dir.path(), "unused".into()),
                TARGET,
                &own,
            )
        })
        .unwrap_err();
        assert!(
            error.contains("is not the orcli the installer put"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(&elsewhere).unwrap(),
            "cargo-installed"
        );
    }
}
