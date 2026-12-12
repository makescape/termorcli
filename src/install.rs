//! Where orcli lives on the machine and which `orcharness-kerneld` it starts: a program given
//! on the command line, or the active package of `<home>/harness`.
//!
//! A package is checked against its manifest when it is installed (not written yet); here
//! the manifest is only read, and a package of another RPC protocol is refused.
use serde::Deserialize;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// The harness to start and the build its package announces.
#[derive(Clone, Debug, PartialEq)]
pub struct Harness {
    pub program: PathBuf,
    pub version: Option<String>,
    pub kind: HarnessKind,
}

impl Harness {
    pub fn bash_login(&self, engine: &str, device: bool) -> Result<(), String> {
        if self.kind != HarnessKind::Bash {
            return Err(tr!(
                "Use --harness bash for this login command",
                "Utilise --harness bash pour cette commande de connexion"
            )
            .to_owned());
        }
        let mut login = std::process::Command::new(&self.program);
        login.args(["login", engine]);
        if device {
            login.arg("device");
        }
        #[cfg(target_os = "linux")]
        let status = crate::interrupt::with_foreground_child(|| login.status());
        #[cfg(not(target_os = "linux"))]
        let status = login.status();
        let status = status.map_err(|error| {
            trf!(
                "Cannot open sign-in: {error}",
                "Impossible d’ouvrir la connexion : {error}"
            )
        })?;
        if status.success() {
            Ok(())
        } else {
            Err(tr!(
                "Sign-in did not finish. Check /doctor for the current status.",
                "Connexion interrompue. Vérifie l’état actuel dans /doctor."
            )
            .to_owned())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessKind {
    Kernel,
    Bash,
}

pub(crate) const BASH_PROGRAM: &str = "orcharness-bash";

impl HarnessKind {
    pub fn data_folder(self) -> &'static str {
        match self {
            Self::Kernel => "data",
            Self::Bash => "bash-data",
        }
    }
}

/// Resolve the CLI override without changing how arbitrary RPC binary paths are launched.
pub fn selected(program: PathBuf) -> Result<Harness, String> {
    let alias = program == Path::new("bash") || program == Path::new(BASH_PROGRAM);
    let named_bash = |path: &Path| path.file_name() == Some(OsStr::new(BASH_PROGRAM));
    let has_bash_name =
        alias || named_bash(&program) || program.canonicalize().is_ok_and(|path| named_bash(&path));
    // An explicit binary can be copied under another name. Probe it without
    // a usable data directory before picking that directory for the session.
    #[cfg(target_os = "linux")]
    let has_bash_name = has_bash_name
        || crate::daemon::check_bash_program(&program, crate::daemon::PROTOCOL_WAIT).is_ok();
    let kind = if has_bash_name {
        HarnessKind::Bash
    } else {
        HarnessKind::Kernel
    };
    let program = match (kind, alias) {
        (HarnessKind::Bash, _) if !cfg!(target_os = "linux") => {
            return Err(tr!(
                "the Bash harness requires Linux and Bubblewrap",
                "le harness Bash nécessite Linux et Bubblewrap"
            )
            .to_owned());
        }
        (HarnessKind::Bash, true) => {
            let explicit = std::env::var_os("ORCLI_BASH_HARNESS").filter(|path| !path.is_empty());
            let installed = explicit
                .is_none()
                .then(|| home().ok().and_then(|home| installed_bash(&home)))
                .flatten();
            installed.map_or_else(
                || bash_program(explicit.as_deref(), std::env::var_os("PATH").as_deref()),
                Ok,
            )?
        }
        (HarnessKind::Bash, false) => {
            let absolute = std::path::absolute(&program).map_err(|error| {
                trf!(
                    "Bash harness path: {error}",
                    "chemin du harness Bash : {error}"
                )
            })?;
            executable_bash(absolute, "--harness")?
        }
        (HarnessKind::Kernel, _) => program,
    };
    Ok(Harness {
        program,
        version: None,
        kind,
    })
}

fn installed_bash(home: &Path) -> Option<PathBuf> {
    let executable = |path: &PathBuf| path.is_absolute() && is_executable(path);
    let packaged = installed(home).ok().and_then(|package| {
        let binary = package.program.parent()?.join(BASH_PROGRAM);
        Some(binary).filter(executable)
    });
    packaged.or_else(|| Some(home.join("bin").join(BASH_PROGRAM)).filter(executable))
}

fn bash_program(explicit: Option<&OsStr>, path: Option<&OsStr>) -> Result<PathBuf, String> {
    if let Some(explicit) = explicit.filter(|path| !path.is_empty()) {
        return executable_bash(explicit.into(), "ORCLI_BASH_HARNESS");
    }
    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter_map(|directory| std::path::absolute(directory.join(BASH_PROGRAM)).ok())
        .find(|candidate| is_executable(candidate))
        .ok_or_else(|| {
            tr!(
                "orcharness-bash is missing from PATH. Set ORCLI_BASH_HARNESS to its absolute path",
                "orcharness-bash est absent du PATH. Donne son chemin absolu dans ORCLI_BASH_HARNESS"
            )
            .to_owned()
        })
}

fn executable_bash(program: PathBuf, option: &str) -> Result<PathBuf, String> {
    if program.is_absolute() && is_executable(&program) {
        return Ok(program);
    }
    let shown = program.display();
    Err(trf!(
        "{option} expects the absolute path to an executable Bash harness ({shown})",
        "{option} attend le chemin absolu d’un harness Bash exécutable ({shown})"
    ))
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    version: String,
    /// Read as it is: an older package has none, and is refused saying so.
    #[serde(default)]
    rpc_protocol: serde_json::Value,
    launch: Launch,
}

#[derive(Deserialize)]
struct Launch {
    program: String,
}

/// What the user edits by hand (`config.json`, `commands/`): `~/.orcli` on every system, as
/// Claude Code has `~/.claude` and Codex `~/.codex`. `ORCLI_HOME` replaces it too, so that
/// one variable moves a whole installation.
pub fn user() -> Result<PathBuf, String> {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(home) = var("ORCLI_HOME") {
        return Ok(home.into());
    }
    var(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(|home| PathBuf::from(home).join(".orcli"))
        .ok_or_else(|| {
            tr!(
                "orcli folder not found: set ORCLI_HOME",
                "dossier de orcli introuvable : définis ORCLI_HOME"
            )
            .to_owned()
        })
}

/// orcli's own folder: `ORCLI_HOME`, else the user's application data.
pub fn home() -> Result<PathBuf, String> {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(home) = var("ORCLI_HOME") {
        return Ok(home.into());
    }
    let base = if cfg!(windows) {
        var("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
    } else {
        var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".local/share")))
    };
    base.map(|base| base.join("orcli")).ok_or_else(|| {
        tr!(
            "orcli folder not found: set ORCLI_HOME",
            "dossier de orcli introuvable : définis ORCLI_HOME"
        )
        .to_owned()
    })
}

/// A single plain name or a relative path that stays inside its folder.
pub(crate) fn stays_inside(path: &Path) -> bool {
    path.components().next().is_some()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

/// Why orcli refuses `harness`, which speaks RPC protocol `theirs` (`Err`: it did not
/// say, and why): both versions, and which side to update. The package manifest, the
/// installer and the running daemon say it the same way.
pub fn protocol_refused(harness: &str, theirs: Result<u64, String>) -> String {
    let ours = orcharness_rpc::PROTOCOL_VERSION;
    let cli = env!("CARGO_PKG_VERSION");
    match theirs {
        Ok(theirs) if theirs > u64::from(ours) => trf!(
            "{harness} speaks RPC protocol {theirs}, this orcli ({cli}) speaks {ours}: \
             update orcli to a version of protocol {theirs}",
            "{harness} parle le protocole RPC {theirs}, ce orcli ({cli}) le {ours} : \
             mets orcli à jour vers une version du protocole {theirs}"
        ),
        Ok(theirs) => trf!(
            "{harness} speaks RPC protocol {theirs}, this orcli ({cli}) speaks {ours}: \
             install a harness package of protocol {ours}",
            "{harness} parle le protocole RPC {theirs}, ce orcli ({cli}) le {ours} : \
             installe un paquet harness du protocole {ours}"
        ),
        Err(why) => trf!(
            "{harness} did not say which RPC protocol it speaks ({why}), this orcli ({cli}) \
             speaks {ours}: install a harness package of protocol {ours}",
            "{harness} n’a pas dit quel protocole RPC il parle ({why}), ce orcli ({cli}) \
             parle le {ours} : installe un paquet harness du protocole {ours}"
        ),
    }
}

/// The RPC protocol `whose` (`harness.json`, `harness_status`) announces in `value`, or
/// why there is none to compare.
pub fn announced(value: &serde_json::Value, whose: &str) -> Result<u64, String> {
    match value {
        serde_json::Value::Null => Err(trf!(
            "{whose} has no rpcProtocol",
            "{whose} n’a pas de rpcProtocol"
        )),
        value => value.as_u64().ok_or_else(|| {
            tr!(
                "its rpcProtocol is not a number",
                "son rpcProtocol n’est pas un nombre"
            )
            .to_owned()
        }),
    }
}

/// The active package of `home`: `harness/current` names its folder.
pub fn installed(home: &Path) -> Result<Harness, String> {
    let root = home.join("harness");
    let current = std::fs::read_to_string(root.join("current")).map_err(|_| {
        let root = root.display();
        trf!(
            "no harness installed in {root}: give --harness <orcharness-kerneld>",
            "aucun harness installé dans {root} : donne --harness <orcharness-kerneld>"
        )
    })?;
    let name = Path::new(current.trim());
    if !stays_inside(name) || name.components().count() != 1 {
        let pointer = root.join("current");
        let pointer = pointer.display();
        return Err(trf!(
            "{pointer}: invalid package name",
            "{pointer} : nom de paquet invalide"
        ));
    }
    package(&root.join(name))
}

/// Installs the stable compatible package on the first command that starts a local daemon.
pub fn ensure_installed(home: &Path) -> Result<Harness, String> {
    let pointer = home.join("harness/current");
    if std::fs::symlink_metadata(&pointer).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        eprintln!(
            "{}",
            tr!(
                "Installing the compatible stable harness package…",
                "Installation du paquet harness stable compatible…"
            )
        );
        eprintln!("{}", crate::update::update(home)?);
    }
    installed(home)
}

/// The package in `package`, read from its manifest; refused when it speaks another RPC
/// protocol. The installers ask it of a package before it becomes the active one
/// (`orcli check-package`).
pub fn package(package: &Path) -> Result<Harness, String> {
    let manifest = package.join("harness.json");
    let shown = manifest.display();
    let text = std::fs::read(&manifest).map_err(|e| trf!("{shown}: {e}", "{shown} : {e}"))?;
    let Manifest {
        version,
        rpc_protocol,
        launch,
    } = serde_json::from_slice(&text).map_err(|e| trf!("{shown}: {e}", "{shown} : {e}"))?;
    let theirs = announced(&rpc_protocol, "harness.json");
    if theirs != Ok(u64::from(orcharness_rpc::PROTOCOL_VERSION)) {
        let harness = trf!(
            "the harness package {version}",
            "le paquet harness {version}"
        );
        return Err(protocol_refused(&harness, theirs));
    }
    let program = Path::new(&launch.program);
    if !stays_inside(program) {
        return Err(trf!(
            "{shown}: program outside the package",
            "{shown} : programme hors du paquet"
        ));
    }
    Ok(Harness {
        program: package.join(program),
        version: Some(version),
        kind: HarnessKind::Kernel,
    })
}

/// The version of the package `program` belongs to: a folder above it whose manifest
/// launches that very program. None for a program given by hand outside a package.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn version_of(program: &Path) -> Option<String> {
    program
        .ancestors()
        .skip(1)
        .find_map(|folder| package(folder).ok().filter(|h| h.program == program))
        .and_then(|harness| harness.version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{self, Lang};

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_uses_an_absolute_executable_and_a_separate_data_folder() {
        use std::os::unix::fs::PermissionsExt;
        let local = tempfile::tempdir().unwrap();
        let path = local.path().as_os_str();
        let program = local.path().join(BASH_PROGRAM);
        std::fs::write(&program, "").unwrap();
        assert!(bash_program(None, Some(path)).is_err());
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(bash_program(None, Some(path)), Ok(program.clone()));
        assert_eq!(
            bash_program(Some(program.as_os_str()), None),
            Ok(program.clone())
        );
        assert!(bash_program(Some(OsStr::new(BASH_PROGRAM)), Some(path)).is_err());
        let link = local.path().join("linked-daemon");
        std::os::unix::fs::symlink(&program, &link).unwrap();
        assert_eq!(selected(link).unwrap().kind, HarnessKind::Bash);
        let bash = selected(program).unwrap();
        assert_eq!(bash.kind, HarnessKind::Bash);
        assert_eq!(bash.kind.data_folder(), "bash-data");
        let legacy = selected("custom-rpc-daemon".into()).unwrap();
        assert_eq!(legacy.program, Path::new("custom-rpc-daemon"));
        assert_eq!(legacy.kind.data_folder(), "data");
    }

    fn package(home: &Path, protocol: u32, program: &str) {
        let folder = home.join("harness/0.2.3+abc1234-test");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(home.join("harness/current"), "0.2.3+abc1234-test\n").unwrap();
        let manifest = serde_json::json!({
            "format": 1,
            "version": "0.2.3+abc1234",
            "rpcProtocol": protocol,
            "launch": { "protocol": 1, "program": program, "args": ["--stdio"] },
        });
        std::fs::write(folder.join("harness.json"), manifest.to_string()).unwrap();
    }

    #[test]
    fn the_active_package_gives_its_program_and_version() {
        let home = tempfile::tempdir().unwrap();
        package(
            home.path(),
            orcharness_rpc::PROTOCOL_VERSION,
            "bin/orcharness-kerneld",
        );
        assert_eq!(
            installed(home.path()),
            Ok(Harness {
                program: home
                    .path()
                    .join("harness/0.2.3+abc1234-test")
                    .join("bin/orcharness-kerneld"),
                version: Some("0.2.3+abc1234".into()),
                kind: HarnessKind::Kernel,
            })
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_prefers_the_active_linux_package_to_a_standalone_binary() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let kernel = "bin/orcharness-kerneld";
        package(home.path(), orcharness_rpc::PROTOCOL_VERSION, kernel);
        let bash = home
            .path()
            .join("harness/0.2.3+abc1234-test/bin/orcharness-bash");
        std::fs::create_dir(bash.parent().unwrap()).unwrap();
        std::fs::write(&bash, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bash, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(installed_bash(home.path()), Some(bash.clone()));
        package(home.path(), orcharness_rpc::PROTOCOL_VERSION - 1, kernel);
        assert_eq!(installed_bash(home.path()), None);

        let standalone = home.path().join("bin/orcharness-bash");
        std::fs::create_dir(standalone.parent().unwrap()).unwrap();
        std::fs::write(&standalone, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&standalone, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(installed_bash(home.path()), Some(standalone));
        package(home.path(), orcharness_rpc::PROTOCOL_VERSION, kernel);
        assert_eq!(installed_bash(home.path()), Some(bash));
    }

    /// The shared daemon is compared with the package of the program orcli would start.
    #[test]
    fn a_program_knows_its_package_version_and_one_given_by_hand_none() {
        let home = tempfile::tempdir().unwrap();
        package(
            home.path(),
            orcharness_rpc::PROTOCOL_VERSION,
            "bin/orcharness-kerneld",
        );
        let folder = home.path().join("harness/0.2.3+abc1234-test");
        assert_eq!(
            version_of(&folder.join("bin/orcharness-kerneld")),
            Some("0.2.3+abc1234".into())
        );
        assert_eq!(version_of(&folder.join("bin/other")), None);
        assert_eq!(version_of(Path::new("/usr/bin/orcharness-kerneld")), None);
    }

    #[test]
    fn a_package_of_protocol_4_is_accepted_and_one_of_protocol_3_refused() {
        assert_eq!(orcharness_rpc::PROTOCOL_VERSION, 4);
        let home = tempfile::tempdir().unwrap();
        package(home.path(), 4, "bin/orcharness-kerneld");
        assert!(installed(home.path()).is_ok());
        package(home.path(), 3, "bin/orcharness-kerneld");
        let cli = env!("CARGO_PKG_VERSION");
        assert_eq!(
            installed(home.path()),
            Err(format!(
                "le paquet harness 0.2.3+abc1234 parle le protocole RPC 3, ce orcli ({cli}) \
                 le 4 : installe un paquet harness du protocole 4"
            ))
        );
        assert_eq!(
            i18n::with(Lang::En, || installed(home.path())),
            Err(format!(
                "the harness package 0.2.3+abc1234 speaks RPC protocol 3, this orcli ({cli}) \
                 speaks 4: install a harness package of protocol 4"
            ))
        );
    }

    #[test]
    fn a_package_without_rpc_protocol_is_refused_naming_the_expected_one() {
        let home = tempfile::tempdir().unwrap();
        package(home.path(), 4, "bin/orcharness-kerneld");
        let manifest = home.path().join("harness/0.2.3+abc1234-test/harness.json");
        let mut text: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        text.as_object_mut().unwrap().remove("rpcProtocol");
        std::fs::write(&manifest, text.to_string()).unwrap();
        let cli = env!("CARGO_PKG_VERSION");
        assert_eq!(
            installed(home.path()),
            Err(format!(
                "le paquet harness 0.2.3+abc1234 n’a pas dit quel protocole RPC il parle \
                 (harness.json n’a pas de rpcProtocol), ce orcli ({cli}) parle le 4 : \
                 installe un paquet harness du protocole 4"
            ))
        );
        let english = i18n::with(Lang::En, || installed(home.path())).unwrap_err();
        assert!(
            english.contains("(harness.json has no rpcProtocol)")
                && english.ends_with("install a harness package of protocol 4"),
            "{english}"
        );
    }

    #[test]
    fn a_package_of_a_newer_protocol_asks_to_update_orcli() {
        let home = tempfile::tempdir().unwrap();
        package(home.path(), 5, "bin/orcharness-kerneld");
        for (language, expected) in [
            (
                Lang::En,
                "speaks 4: update orcli to a version of protocol 5",
            ),
            (
                Lang::Fr,
                "le 4 : mets orcli à jour vers une version du protocole 5",
            ),
        ] {
            let error = i18n::with(language, || installed(home.path())).unwrap_err();
            assert!(error.ends_with(expected), "{error}");
        }
    }

    #[test]
    fn a_program_outside_the_package_is_refused() {
        let home = tempfile::tempdir().unwrap();
        package(
            home.path(),
            orcharness_rpc::PROTOCOL_VERSION,
            "../../elsewhere",
        );
        assert!(installed(home.path())
            .unwrap_err()
            .contains("hors du paquet"));
    }

    #[test]
    fn a_pointer_outside_the_harness_folder_is_refused() {
        let home = tempfile::tempdir().unwrap();
        package(
            home.path(),
            orcharness_rpc::PROTOCOL_VERSION,
            "bin/orcharness-kerneld",
        );
        std::fs::write(home.path().join("harness/current"), "../data").unwrap();
        assert!(installed(home.path()).unwrap_err().contains("invalide"));
    }

    #[test]
    fn no_package_says_how_to_run_one() {
        let home = tempfile::tempdir().unwrap();
        assert!(installed(home.path()).unwrap_err().contains("--harness"));
    }
}
