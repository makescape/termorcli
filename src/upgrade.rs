//! `orcli upgrade [<version>]` (alias `update`), as `opencode upgrade`: updates orcli from
//! its own releases, then its harness (`harness update`), so that the two still speak one RPC
//! protocol.
//!
//! Without a version it takes the newest release in the selected channel; an explicit version (`0.1.0-beta.7` or
//! `v…`) installs that release, older included. A orcli already at that version only updates
//! its harness. A orcli built from the sources (`scripts/install.sh`; only
//! `scripts/package-release.sh` sets `ORCLI_RELEASE_BUILD`) is never replaced, as OpenCode
//! never updates a local build: its harness is updated and it says how to update it. A release
//! build replaces only `<home>/bin/orcli`, the program the installer put there.
//!
//! The new orcli is checked against the release's `SHA256SUMS`, then stages its harness
//! itself (`harness update`: the harness of its own protocol). The installed binary and
//! harness pointer are switched together, with rollback on a refused switch.
mod cache;

use crate::update::{self, Channel, Staging};
use serde::Deserialize;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::process::Command;

const LATEST: &str = "https://api.github.com/repos/makescape/orcli/releases/latest";
const RELEASES: &str = "https://api.github.com/repos/makescape/orcli/releases?per_page=30";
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
    fn client_metadata(&self, channel: Channel) -> &str {
        match (channel, self.latest.as_str()) {
            (Channel::Latest, LATEST) => RELEASES,
            _ => &self.latest,
        }
    }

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
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Option<Vec<Asset>>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Releases {
    Single(Release),
    List(Vec<Release>),
}

fn released(
    sources: &Sources,
    target: &str,
    work: &Path,
    channel: Channel,
) -> Result<String, String> {
    let source = sources.client_metadata(channel);
    let path = work.join("orcli-releases.json");
    update::fetch_metadata(source, &path)?;
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let releases = match serde_json::from_slice(&bytes).map_err(|e| e.to_string())? {
        Releases::Single(release) => vec![release],
        Releases::List(releases) => releases,
    };
    let archive = format!("orcli-{target}.tar.gz");
    releases
        .into_iter()
        .filter(|release| {
            !release.draft
                && release.tag_name.starts_with('v')
                && channel.admits(&release.tag_name, release.prerelease)
                && release.assets.as_ref().is_none_or(|assets| {
                    [archive.as_str(), "SHA256SUMS"]
                        .iter()
                        .all(|name| assets.iter().any(|asset| asset.name == *name))
                })
        })
        .max_by(|a, b| update::compare(&a.tag_name, &b.tag_name).unwrap_or(Ordering::Equal))
        .map(|release| release.tag_name[1..].to_owned())
        .ok_or_else(|| {
            let channel = channel.name();
            trf!(
                "no orcli release for {target} on the {channel} channel",
                "aucune release orcli pour {target} sur le canal {channel}"
            )
        })
}

fn own() -> Result<Own<'static>, String> {
    Ok(Own {
        version: env!("CARGO_PKG_VERSION"),
        release_build: option_env!("ORCLI_RELEASE_BUILD").is_some(),
        program: std::env::current_exe().map_err(|e| e.to_string())?,
    })
}

/// Commands in this process take turns when staging an install.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `orcli upgrade [<version>]`: what happened, one line each.
pub fn upgrade(home: &Path, wanted: Option<&str>, channel: Channel) -> Result<Upgraded, String> {
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    upgrade_from(
        home,
        wanted,
        &Sources::from_env(),
        update::target()?,
        &own()?,
        channel,
    )
}

/// Check releases without touching the installation or starting its daemon.
pub fn check(home: &Path, channel: Channel) -> Result<String, String> {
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
    let (found, errors) = discover(&Sources::from_env(), update::target()?, channel);
    let available = match found.notice(home, &own) {
        Some(available) => trf!(
            "Update available: {available}",
            "Mise à jour disponible : {available}"
        ),
        None if !errors.is_empty() => return Err(format!("{current}\n{}", errors.join("\n"))),
        None => tr!("Already up to date.", "Déjà à jour.").to_owned(),
    };
    Ok([current, available]
        .into_iter()
        .chain(errors)
        .collect::<Vec<_>>()
        .join("\n"))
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

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, Deserialize)]
struct Available {
    orcli: Option<String>,
    harness: Option<String>,
}

impl Available {
    fn notice(&self, home: &Path, own: &Own) -> Option<String> {
        let mut newer = Vec::new();
        if let Some(version) = self.orcli.as_deref().filter(|v| later(v, own.version)) {
            if own.release_build {
                newer.push(format!("orcli {version}"));
            } else {
                newer.push(format!("orcli {version} (scripts/install.sh)"));
            }
        }
        if let Some(build) = self
            .harness
            .as_deref()
            .and_then(|build| update::newer(home, build))
        {
            newer.push(format!("harness {build}"));
        }
        (!newer.is_empty()).then(|| newer.join(" · "))
    }
}

fn discover(sources: &Sources, target: &str, channel: Channel) -> (Available, Vec<String>) {
    let work = match tempfile::tempdir() {
        Ok(work) => work,
        Err(error) => return (Available::default(), vec![error.to_string()]),
    };
    let mut errors = Vec::new();
    let mut tried = |result| match result {
        Ok(value) => Some(value),
        Err(error) => {
            errors.push(error);
            None
        }
    };
    let orcli = tried(released(sources, target, work.path(), channel));
    let harness = tried(update::latest(
        &sources.harness,
        target,
        work.path(),
        channel,
    ));
    (Available { orcli, harness }, errors)
}

#[cfg(all(test, unix))]
fn check_from(
    home: &Path,
    sources: &Sources,
    target: &str,
    own: &Own,
) -> Result<Option<String>, String> {
    let (found, errors) = discover(sources, target, Channel::Stable);
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    Ok(found.notice(home, own))
}

fn later(a: &str, b: &str) -> bool {
    update::compare(a, b) == Some(Ordering::Greater)
}

pub(crate) use cache::cached_report;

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

/// Polls the local cache while the TUI is open. The cache coordinates network checks
/// across all processes. Stops when the interface declines a notification.
pub fn watch(policy: Policy, channel: Channel, send: impl Fn(Event) -> bool) {
    let disabled = std::env::var("ORCLI_DISABLE_AUTOUPDATE")
        .is_ok_and(|value| matches!(value.to_lowercase().as_str(), "1" | "true"));
    if policy == Policy::Disable || disabled {
        return;
    }
    let Ok((home, target, own)) =
        crate::install::home().and_then(|home| Ok((home, update::target()?, own()?)))
    else {
        return;
    };
    let sources = Sources::from_env();
    let cache = cache::Cache::new(&home, &sources, target, channel);
    let mut known = None;
    loop {
        let found = cache.refresh(|| discover(&sources, target, channel).0);
        if let Some(what) = found
            .notice(&home, &own)
            .filter(|what| known.as_ref() != Some(what))
        {
            let delivered = match policy {
                Policy::Auto if cache.claim_auto() => {
                    let installed = send(Event::Installing(what.clone()))
                        .then(|| upgrade(&home, None, channel));
                    installed.is_some_and(|result| {
                        if result.is_ok() {
                            known = Some(what);
                        }
                        send(Event::Installed(result))
                    })
                }
                Policy::Auto => true,
                _ => {
                    known = Some(what.clone());
                    send(Event::Available(what))
                }
            };
            if !delivered {
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(60));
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
    channel: Channel,
) -> Result<Upgraded, String> {
    let active = || {
        let current = std::fs::read_to_string(home.join("harness/current")).unwrap_or_default();
        current.trim().to_owned()
    };
    let before = active();
    let (lines, replaced) = steps(home, wanted, sources, target, own, channel)?;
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
    channel: Channel,
) -> Result<(Vec<String>, Option<String>), String> {
    std::fs::create_dir_all(home).map_err(|e| e.to_string())?;
    let work = Staging(home.join(format!(".upgrade.{}", std::process::id())));
    std::fs::create_dir_all(&work.0).map_err(|e| e.to_string())?;
    let version = match wanted {
        Some(version) => {
            let version = version.trim();
            update::Version::parse(version).ok_or_else(|| {
                trf!(
                    "invalid orcli version: {version}",
                    "version orcli invalide : {version}"
                )
            })?;
            version.strip_prefix('v').unwrap_or(version).to_owned()
        }
        None => released(sources, target, &work.0, channel)?,
    };
    let current = own.version;
    if version == current || (wanted.is_none() && !later(&version, current)) {
        let harness = update::update_from(home, &sources.harness, target, channel)?;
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
        let harness = update::update_from(home, &sources.harness, target, channel)?;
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

    let harness = install_pair(
        home,
        &new,
        &sources.harness,
        channel,
        wanted.is_none().then_some(version.as_str()),
    )?;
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
    install_pair(
        home,
        &candidate,
        &Sources::from_env().harness,
        Channel::Stable,
        None,
    )
}

fn install_pair(
    home: &Path,
    new: &Path,
    source: &str,
    channel: Channel,
    automatic_version: Option<&str>,
) -> Result<String, String> {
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
    if let Some(version) = automatic_version {
        // Another process may have replaced the running orcli while it was downloading.
        if let Some(installed) =
            installed_version(&installed).filter(|installed| later(installed, version))
        {
            return Err(trf!(
                "upgrade refused: installed orcli {installed} is newer than {version}",
                "mise à jour refusée : orcli {installed} est déjà installé et plus récent que {version}"
            ));
        }
    }
    let pid = std::process::id();
    let work = Staging(home.join(format!(".install.{pid}")));
    std::fs::create_dir(&work.0).map_err(|e| e.to_string())?;
    let staged_cli = work.0.join(program_name());
    std::fs::copy(new, &staged_cli).map_err(|e| e.to_string())?;

    // Let the candidate select, download and verify the harness using its own RPC protocol.
    // Its temporary home keeps the real harness pointer untouched until both files are ready.
    let new = std::path::absolute(new).map_err(|e| e.to_string())?;
    let candidate = || {
        let mut command = Command::new(&new);
        command
            .current_dir(&work.0)
            .env("ORCLI_HOME", &work.0)
            .env_remove("ORCLI_PROFILE");
        command
    };
    let mut updater = candidate();
    updater
        .args(["harness", "update"])
        .env("ORCLI_HARNESS_RELEASES", source);
    if channel == Channel::Latest {
        updater.args(["--channel", channel.name()]);
    }
    let harness = updater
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
    let current = std::fs::read_to_string(root.join("current")).unwrap_or_default();
    let current = current.trim();
    if automatic_version.is_some() && update::older_build(build, current) {
        let root = std::path::absolute(&root).map_err(|e| e.to_string())?;
        let verified = candidate()
            .arg("check-package")
            .arg(root.join(update::package_name(current)?))
            .output()
            .map_err(|e| e.to_string())?
            .status
            .success();
        if !verified {
            return Err(trf!(
                "upgrade refused: the new orcli cannot use harness {current} and would require a downgrade to {build}",
                "mise à jour refusée : le nouveau orcli ne peut pas utiliser le harness {current} et exigerait un retour à {build}"
            ));
        }
        update::replace(&staged_cli, &installed, &old, || Ok(()))?;
        return Ok(trf!(
            "kept harness {current}, newer than available release {build}",
            "harness {current} conservé, plus récent que la release disponible {build}"
        ));
    }
    update::activate(&root, &work.0, &package, build, |pointer, current| {
        update::replace(&staged_cli, &installed, &old, || {
            std::fs::rename(pointer, current).map_err(|e| e.to_string())
        })
    })?;
    Ok(said(&harness.stdout))
}

fn installed_version(program: &Path) -> Option<String> {
    let output = Command::new(program).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    let version = text.trim().strip_prefix("orcli ")?;
    update::Version::parse(version)?;
    Some(version.to_owned())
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
                Channel::Stable,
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
                    Channel::Stable,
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
            upgrade_from(
                &home,
                None,
                &sources,
                TARGET,
                &source_build,
                Channel::Stable,
            )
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
            upgrade_from(
                &home,
                Some("v0.2.0"),
                &sources,
                TARGET,
                &same,
                Channel::Stable,
            )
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
    fn the_cli_preview_requires_opt_in_and_release_assets_for_this_target() {
        let dir = tempfile::tempdir().unwrap();
        let source = sources(dir.path(), "unused".into());
        let eligible = |tag, draft, prerelease, assets: Vec<&str>| {
            serde_json::json!({
                "tag_name": tag, "draft": draft, "prerelease": prerelease,
                "assets": assets.iter().map(|name| serde_json::json!({"name": name})).collect::<Vec<_>>(),
            })
        };
        let archive = format!("orcli-{TARGET}.tar.gz");
        let assets = vec![archive.as_str(), "SHA256SUMS"];
        let listed = [
            eligible("v4.0.0", false, false, vec!["SHA256SUMS"]),
            eligible("v3.0.0", true, false, assets.clone()),
            eligible("v2.0.0-beta.9", false, true, assets.clone()),
            eligible("v2.0.0-beta.10", false, false, assets.clone()),
            eligible("v1.0.0", false, false, assets),
        ];
        std::fs::write(
            dir.path().join("latest.json"),
            serde_json::to_vec(&listed).unwrap(),
        )
        .unwrap();
        assert_eq!(
            released(&source, TARGET, dir.path(), Channel::Stable).unwrap(),
            "1.0.0"
        );
        assert_eq!(
            released(&source, TARGET, dir.path(), Channel::Latest).unwrap(),
            "2.0.0-beta.10"
        );
    }

    #[test]
    fn an_automatic_pair_update_preserves_a_newer_harness_if_incompatible() {
        let dir = tempfile::tempdir().unwrap();
        release(dir.path(), "0.2.0", Some("older harness"));
        let (home, program) = home(dir.path(), "original orcli");
        let root = home.join("harness");
        std::fs::create_dir(&root).unwrap();
        let pin = "10.0.0-beta.1+0000001\n";
        std::fs::write(root.join("current"), pin).unwrap();
        let own = Own {
            version: "0.1.0",
            release_build: true,
            program: program.clone(),
        };
        let sources = sources(dir.path(), "unused".into());
        let result = i18n::with(i18n::Lang::En, || {
            upgrade_from(&home, None, &sources, TARGET, &own, Channel::Stable)
        });
        let refusal = result.unwrap_err();
        assert!(refusal.contains("would require a downgrade"), "{refusal}");
        assert_eq!(std::fs::read_to_string(root.join("current")).unwrap(), pin);
        assert_eq!(std::fs::read_to_string(&program).unwrap(), "original orcli");

        let explicit = upgrade_from(
            &home,
            Some("0.2.0"),
            &sources,
            TARGET,
            &own,
            Channel::Stable,
        )
        .unwrap();
        assert_eq!(explicit.installed, ["orcli 0.2.0", "harness 9.9.9"]);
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
        watch(Policy::Disable, Channel::Stable, |_| {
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
                Channel::Stable,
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
