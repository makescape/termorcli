//! `scripts/install-release.sh` against a release on disk (`ORCLI_RELEASE_URL`) and a harness
//! release list on disk (`ORCLI_HARNESS_RELEASES`). No daemon is started: the fixture answers
//! the executable's protocol probe and refuses other arguments.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const LINUX: &str = "x86_64-unknown-linux-gnu";
const MACOS: &str = "aarch64-apple-darwin";
const WINDOWS: &str = "x86_64-pc-windows-msvc";

fn script(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("scripts")
        .join(name)
}

fn executable(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn sums(dir: &Path, assets: &[&str]) {
    let sums = Command::new("sha256sum")
        .args(assets)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(sums.status.success());
    std::fs::write(dir.join("SHA256SUMS"), sums.stdout).unwrap();
}

/// A orcli release of this build in `dir`: its archive and SHA256SUMS.
fn release(dir: &Path) {
    let app = dir.join("app/orcli-test");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_orcli"), app.join("orcli")).unwrap();
    let archive = format!("orcli-{LINUX}.tar.gz");
    let made = Command::new("tar")
        .args(["-I", "gzip -1", "-cf"])
        .arg(dir.join(&archive))
        .arg("-C")
        .arg(dir.join("app"))
        .arg("orcli-test")
        .status()
        .unwrap();
    assert!(made.success());
    sums(dir, &[&archive]);
}

fn install(dir: &Path) -> Command {
    let mut run = Command::new("bash");
    run.arg(script("install-release.sh"))
        .arg("--no-link")
        .env("HOME", dir)
        .env_remove("ORCLI_HOME")
        .env_remove("XDG_DATA_HOME")
        .env("ORCLI_RELEASE_URL", format!("file://{}", dir.display()))
        .env(
            "ORCLI_HARNESS_RELEASES",
            format!("file://{}", dir.join("releases.json").display()),
        )
        .env("ORCLI_LANG", "en");
    run
}

fn run_install(dir: &Path, home: &Path) -> Output {
    install(dir).arg("--home").arg(home).output().unwrap()
}

#[test]
fn update_check_uses_release_metadata_without_creating_or_modifying_the_installation() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("not-installed");
    harness_release(dir.path(), orcharness_rpc::PROTOCOL_VERSION);
    let latest = dir.path().join("latest.json");
    std::fs::write(&latest, r#"{"tag_name":"v9.0.0"}"#).unwrap();
    let check = |command: &str, lang: &str| {
        Command::new(env!("CARGO_BIN_EXE_orcli"))
            .args([command, "--check"])
            .env("ORCLI_LANG", lang)
            .env("ORCLI_HOME", &home)
            .env_remove("ORCLI_PROFILE")
            .env(
                "ORCLI_RELEASES_LATEST",
                format!("file://{}", latest.display()),
            )
            .env(
                "ORCLI_HARNESS_RELEASES",
                format!("file://{}", dir.path().join("releases.json").display()),
            )
            .output()
            .unwrap()
    };
    let output = check("update", "en");
    assert!(output.status.success(), "{output:?}");
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("harness not installed"), "{shown}");
    assert!(shown.contains("Update available: orcli 9.0.0"), "{shown}");
    assert!(shown.contains("harness 1.0.0+0000001"), "{shown}");
    assert!(!home.exists());

    std::fs::create_dir_all(home.join("harness")).unwrap();
    std::fs::write(home.join("harness/current"), "2.0.0+0000002\n").unwrap();
    std::fs::write(&latest, r#"{"tag_name":"v0.0.0"}"#).unwrap();
    let output = check("upgrade", "fr");
    assert!(output.status.success(), "{output:?}");
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("harness 2.0.0+0000002"), "{shown}");
    assert!(shown.contains("Déjà à jour."), "{shown}");
    assert_eq!(
        std::fs::read_to_string(home.join("harness/current")).unwrap(),
        "2.0.0+0000002\n"
    );
    assert_eq!(std::fs::read_dir(&home).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(home.join("harness")).unwrap().count(), 1);
}

fn harness_release(dir: &Path, protocol: u32) {
    harness_release_program(
        dir,
        "v1.0.0",
        "1.0.0+0000001",
        &format!("#!/bin/sh\n[ \"$1\" = --rpc-protocol ] || exit 3\necho {protocol}\n"),
    );
}

fn harness_release_program(dir: &Path, tag: &str, build: &str, body: &str) {
    let package = dir.join("package");
    std::fs::create_dir_all(package.join("bin")).unwrap();
    let program = "bin/orcharness-kerneld";
    executable(&package.join(program), body);
    let digest = Command::new("sha256sum")
        .arg(package.join(program))
        .output()
        .unwrap();
    assert!(digest.status.success());
    let digest = String::from_utf8(digest.stdout).unwrap();
    let manifest = serde_json::json!({
        "format": 1, "id": "orcharness", "version": build, "target": LINUX,
        "rpcProtocol": orcharness_rpc::PROTOCOL_VERSION,
        "launch": { "protocol": 1, "program": program },
        "files": { program: { "sha256": digest.split_whitespace().next().unwrap() } },
    })
    .to_string();
    std::fs::write(package.join("harness.json"), &manifest).unwrap();
    let assets = dir.join("harness-assets");
    std::fs::create_dir_all(&assets).unwrap();
    let archive = format!("orcharness-kernel-{LINUX}.tar.gz");
    let json = format!("orcharness-kernel-{LINUX}.json");
    std::fs::write(assets.join(&json), manifest).unwrap();
    assert!(Command::new("tar")
        .arg("-czf")
        .arg(assets.join(&archive))
        .arg("-C")
        .arg(package)
        .args(["harness.json", program])
        .status()
        .unwrap()
        .success());
    sums(&assets, &[&archive, &json]);
    let files: Vec<_> = [&archive, &json, "SHA256SUMS"].into_iter().map(|name| serde_json::json!({
        "name": name, "browser_download_url": format!("file://{}", assets.join(name).display()),
    })).collect();
    std::fs::write(
        dir.join("releases.json"),
        serde_json::json!([{
            "tag_name": tag, "assets": files,
        }])
        .to_string(),
    )
    .unwrap();
}

#[test]
fn first_launch_installs_and_failed_update_starts_the_previous_daemon_offline() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let data = dir.path().join("data");
    let protocol = orcharness_rpc::PROTOCOL_VERSION;
    let healthy = format!("#!/usr/bin/env python3\nprotocol = {protocol}\n")
        + r#"
import json, pathlib, socket, sys, time
if sys.argv[1] == "--rpc-protocol":
    print(protocol)
    raise SystemExit(0)
path = pathlib.Path(sys.argv[2]) / "orcharness-kerneld.sock"
server = socket.socket(socket.AF_UNIX)
server.bind(str(path))
server.listen()
end = time.monotonic() + 10
server.settimeout(0.25)
try:
    while time.monotonic() < end:
        try:
            peer, _ = server.accept()
        except TimeoutError:
            continue
        with peer, peer.makefile("rb") as stream:
            for line in stream:
                request = json.loads(line)
                method = request["method"]
                result = {"rpcProtocol": protocol, "available": True} if method == "harness_status" else "1.0.0+0000001"
                if method.startswith("server_shutdown"):
                    result = None
                peer.sendall(json.dumps({"id": request["id"], "result": result}).encode() + b"\n")
                if method.startswith("server_shutdown"):
                    raise SystemExit(0)
finally:
    server.close()
    path.unlink(missing_ok=True)
"#;
    harness_release_program(dir.path(), "v1.0.0", "1.0.0+0000001", &healthy);
    let releases = dir.path().join("releases.json");
    let cli = |catalog: &Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_orcli"))
            .args(args)
            .arg("--data")
            .arg(&data)
            .env("ORCLI_HOME", &home)
            .env("ORCLI_LANG", "en")
            .env_remove("ORCLI_HARNESS")
            .env_remove("ORCLI_PROFILE")
            .env(
                "ORCLI_HARNESS_RELEASES",
                format!("file://{}", catalog.display()),
            )
            .output()
            .unwrap()
    };
    let current = || std::fs::read_to_string(home.join("harness/current")).unwrap();
    let output = cli(&releases, &["call", "server_version"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("Installing the compatible stable harness"));
    assert_eq!(current(), "1.0.0+0000001\n");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "\"1.0.0+0000001\""
    );
    let stop = || {
        assert!(cli(&releases, &["call", "server_shutdown"])
            .status
            .success());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while data.join("orcharness-kerneld.sock").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    stop();

    let candidate = format!("#!/bin/sh\n[ \"$1\" = --rpc-protocol ] && {{ echo {protocol}; exit 0; }}\necho injected-startup-failure >&2\nexit 3\n");
    harness_release_program(dir.path(), "v2.0.0", "2.0.0+0000002", &candidate);
    let updated = cli(&releases, &["harness", "update"]);
    assert!(updated.status.success(), "{updated:?}");
    assert_eq!(current(), "2.0.0+0000002\n");
    let output = cli(&dir.path().join("offline"), &["call", "server_version"]);
    assert!(output.status.success(), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("injected-startup-failure")
            && error.contains("Restored harness 1.0.0+0000001"),
        "{error}"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "\"1.0.0+0000001\""
    );
    assert_eq!(current(), "1.0.0+0000001\n");
    stop();
}

#[test]
fn a_harness_that_cannot_be_installed_keeps_the_installed_pair() {
    let dir = tempfile::tempdir().unwrap();
    release(dir.path());
    std::fs::write(dir.path().join("releases.json"), "[]").unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join("bin")).unwrap();
    std::fs::create_dir_all(home.join("harness/previous")).unwrap();
    std::fs::write(home.join("bin/orcli"), "previous orcli").unwrap();
    std::fs::write(home.join("harness/current"), "previous\n").unwrap();
    let run = run_install(dir.path(), &home);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(
        stderr.contains("no harness package is published"),
        "{stderr}"
    );
    harness_release(dir.path(), orcharness_rpc::PROTOCOL_VERSION + 1);
    let run = run_install(dir.path(), &home);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{stderr}");
    assert!(stderr.contains("speaks RPC protocol"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(home.join("bin/orcli")).unwrap(),
        "previous orcli"
    );
    assert_eq!(
        std::fs::read_to_string(home.join("harness/current")).unwrap(),
        "previous\n"
    );
    assert!(home.join("harness/previous").exists());
    assert!(!home.join("harness/1.0.0+0000001").exists());
}

#[test]
fn the_verified_pair_installs_and_a_refused_pointer_switch_restores_the_old_binary() {
    let dir = tempfile::tempdir().unwrap();
    release(dir.path());
    harness_release(dir.path(), orcharness_rpc::PROTOCOL_VERSION);
    let home = dir.path().join("home with spaces");
    std::fs::create_dir_all(home.join("bin")).unwrap();
    std::fs::write(home.join("bin/orcli"), "previous orcli").unwrap();
    std::fs::create_dir_all(home.join("harness/current")).unwrap();
    let failed = run_install(dir.path(), &home);
    assert!(!failed.status.success(), "{failed:?}");
    assert!(!failed.stderr.is_empty(), "{failed:?}");
    assert_eq!(
        std::fs::read_to_string(home.join("bin/orcli")).unwrap(),
        "previous orcli"
    );
    assert!(!home.join("harness/1.0.0+0000001").exists());
    std::fs::remove_dir(home.join("harness/current")).unwrap();
    std::fs::remove_file(home.join("bin/orcli")).unwrap();

    let installed = run_install(dir.path(), &home);
    assert!(installed.status.success(), "{installed:?}");
    assert!(String::from_utf8_lossy(&installed.stdout)
        .contains(concat!("orcli ", env!("CARGO_PKG_VERSION"))));
    assert_eq!(
        std::fs::read_to_string(home.join("harness/current")).unwrap(),
        "1.0.0+0000001\n"
    );
    let probe = Command::new(home.join("bin/orcli"))
        .arg("check-package")
        .arg(home.join("harness/1.0.0+0000001"))
        .output()
        .unwrap();
    assert!(probe.status.success(), "{probe:?}");
    std::fs::write(
        dir.path().join("SHA256SUMS"),
        format!("{}  orcli-{LINUX}.tar.gz\n", "0".repeat(64)),
    )
    .unwrap();
    let tampered = run_install(dir.path(), &home);
    assert!(!tampered.status.success(), "{tampered:?}");
    assert!(String::from_utf8_lossy(&tampered.stderr).contains("does not match its SHA-256"));
    assert_eq!(
        std::fs::read_to_string(home.join("harness/current")).unwrap(),
        "1.0.0+0000001\n"
    );

    // A Darwin uname selects the macOS asset and the macOS default directory. The binary
    // inside this fixture is a Linux build and still uses the local Linux harness fixture.
    let mac_archive = format!("orcli-{MACOS}.tar.gz");
    std::fs::hard_link(
        dir.path().join(format!("orcli-{LINUX}.tar.gz")),
        dir.path().join(&mac_archive),
    )
    .unwrap();
    sums(dir.path(), &[&mac_archive]);
    let fake = dir.path().join("fake-bin");
    std::fs::create_dir(&fake).unwrap();
    executable(
        &fake.join("uname"),
        "#!/bin/sh\ncase \"$1\" in -s) echo Darwin ;; -m) echo arm64 ;; esac\n",
    );
    let path = format!("{}:{}", fake.display(), std::env::var("PATH").unwrap());
    let simulated = install(dir.path()).env("PATH", path).output().unwrap();
    assert!(simulated.status.success(), "{simulated:?}");
    assert!(dir
        .path()
        .join("Library/Application Support/orcli/bin/orcli")
        .is_file());
}

#[test]
fn the_packager_assembles_only_verified_archives_for_all_three_targets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let scripts = root.join("scripts");
    let fake = root.join("fake-bin");
    std::fs::create_dir(&scripts).unwrap();
    std::fs::create_dir(&fake).unwrap();
    for name in [
        "package-release.sh",
        "install-release.sh",
        "install-release.ps1",
        "install.cmd",
    ] {
        std::fs::copy(script(name), scripts.join(name)).unwrap();
    }
    for name in ["Cargo.toml", "README.md", "LICENSE"] {
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join(name),
            root.join(name),
        )
        .unwrap();
    }
    executable(
        &fake.join("rustc"),
        "#!/bin/sh\nprintf 'host: %s\n' \"$FIXTURE_TARGET\"\n",
    );
    executable(&fake.join("cygpath"), "#!/bin/sh\nprintf '%s\n' \"$2\"\n");
    executable(
        &fake.join("cargo"),
        r#"#!/bin/sh
set -eu
[ "$*" = "build --release --locked --target $FIXTURE_TARGET --target-dir target" ]
[ "$ORCLI_RELEASE_BUILD" = 1 ]
case "$FIXTURE_PROGRAM:$CARGO_ENCODED_RUSTFLAGS" in
  orcli.exe:*+crt-static|orcli:*) ;;
  *) exit 1 ;;
esac
base="target/$FIXTURE_TARGET/release"
mkdir -p "$base"
printf 'fixture binary\n' > "$base/$FIXTURE_PROGRAM"
chmod +x "$base/$FIXTURE_PROGRAM"
"#,
    );
    let path = format!("{}:{}", fake.display(), std::env::var("PATH").unwrap());
    let package = || {
        let mut run = Command::new("bash");
        run.arg(scripts.join("package-release.sh"))
            .env("PATH", &path)
            .env("HOME", root);
        run
    };
    let matrix = root.join("matrix");
    for (target, program) in [(LINUX, "orcli"), (MACOS, "orcli"), (WINDOWS, "orcli.exe")] {
        let output = package()
            .env("FIXTURE_TARGET", target)
            .env("FIXTURE_PROGRAM", program)
            .arg("--out")
            .arg(matrix.join(target))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let release = root.join("release");
    let assemble = || {
        package()
            .arg("--assemble")
            .arg(&matrix)
            .arg("--out")
            .arg(&release)
            .output()
            .unwrap()
    };
    let output = assemble();
    assert!(output.status.success(), "{output:?}");
    for installer in ["install.sh", "install.ps1", "install.cmd"] {
        assert!(release.join(installer).is_file());
    }
    let checks = Command::new("sha256sum")
        .args(["-c", "SHA256SUMS"])
        .current_dir(&release)
        .output()
        .unwrap();
    assert!(checks.status.success(), "{checks:?}");
    assert_eq!(String::from_utf8_lossy(&checks.stdout).lines().count(), 3);

    let mac_archive = matrix.join(MACOS).join(format!("orcli-{MACOS}.tar.gz"));
    std::fs::write(&mac_archive, "tampered archive").unwrap();
    let rejected = assemble();
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("does not match"));
    std::fs::remove_file(mac_archive).unwrap();
    let rejected = assemble();
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(String::from_utf8_lossy(&rejected.stderr)
        .contains("missing orcli-aarch64-apple-darwin.tar.gz"));
}

#[test]
fn a_preview_requires_opt_in_and_switching_back_does_not_downgrade() {
    use serde_json::Value;

    let dir = tempfile::tempdir().unwrap();
    let stable = dir.path().join("stable");
    let preview = dir.path().join("preview");
    let home = dir.path().join("home");
    let protocol = orcharness_rpc::PROTOCOL_VERSION;
    let program = format!("#!/bin/sh\n[ \"$1\" = --rpc-protocol ] || exit 3\necho {protocol}\n");
    harness_release_program(&stable, "v1.0.0", "1.0.0+0000001", &program);
    harness_release_program(
        &preview,
        "v2.0.0-beta.10",
        "2.0.0-beta.10+0000002",
        &program,
    );
    let read = |folder: &Path| {
        let releases: Value =
            serde_json::from_slice(&std::fs::read(folder.join("releases.json")).unwrap()).unwrap();
        releases[0].clone()
    };
    let mut preview = read(&preview);
    preview["prerelease"] = Value::Bool(true);
    let release_list = dir.path().join("releases.json");
    std::fs::write(
        &release_list,
        serde_json::json!([preview, read(&stable)]).to_string(),
    )
    .unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_orcli"))
            .args(args)
            .env("HOME", dir.path())
            .env("ORCLI_HOME", &home)
            .env_remove("ORCLI_PROFILE")
            .env(
                "ORCLI_HARNESS_RELEASES",
                format!("file://{}", release_list.display()),
            )
            .env("ORCLI_LANG", "en")
            .output()
            .unwrap()
    };
    let current = || std::fs::read_to_string(home.join("harness/current")).unwrap();
    let installed = cli(&["upgrade", "harness"]);
    assert!(
        installed.status.success(),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    assert_eq!(current().trim(), "1.0.0+0000001");
    assert!(cli(&["upgrade", "harness", "--channel", "latest"])
        .status
        .success());
    assert_eq!(current().trim(), "2.0.0-beta.10+0000002");
    assert!(cli(&["upgrade", "harness", "--channel", "stable"])
        .status
        .success());
    assert_eq!(current().trim(), "2.0.0-beta.10+0000002");
}
