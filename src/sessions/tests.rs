use super::{read_sessions, write_transcript, Daemon, Export, HarnessKind};
use crate::daemon::tests::stdio_daemon;
use crate::i18n::{self, Lang};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn fixture(dir: &Path, kind: HarnessKind) -> Daemon {
    let alpha = dir.join("alpha");
    let beta = dir.join("beta");
    fs::create_dir(&alpha).unwrap();
    fs::create_dir(&beta).unwrap();
    let running = json!({"taskId": "desk-alpha", "repo": alpha, "state": "running"});
    let tasks = if kind == HarnessKind::Kernel {
        let listing = json!([
            {"taskId": "desk-beta", "repo": beta, "title": "Beta", "updatedAtMs": 1500, "archived": true},
            {"taskId": "desk-alpha", "repo": alpha, "title": "Alpha", "updatedAtMs": 1000, "archived": false},
            {"taskId": "desk-empty", "repo": beta, "title": null, "updatedAtMs": 900, "archived": false}
        ]);
        fs::write(dir.join("sessions.json"), listing.to_string()).unwrap();
        json!([running])
    } else {
        json!([{"taskId": "desk-beta", "repo": beta, "state": "closed"}, running])
    };
    fs::write(
        dir.join("snapshot.json"),
        json!({"tasks": tasks}).to_string(),
    )
    .unwrap();
    let transcript = json!([
        {"role": "user", "content": [{"type": "text", "text": "Question from Beta"}]},
        {"role": "assistant", "content": [{"type": "text", "text": "Answer from Beta"}]}
    ]);
    fs::write(dir.join("transcript.json"), transcript.to_string()).unwrap();
    // The test transport uses the same JSON RPC as the CLI. Any additional call, such as
    // starting or resuming a task, fails the fixture.
    stdio_daemon(
        dir,
        r#"
cd "$1" || exit 1
while IFS= read -r line; do
    id=${line#*'"id":'}
    id=${id%%,*}
    case "$line" in
        *'"method":"harness_sessions"'*) result=$(cat sessions.json) || exit 1 ;;
        *'"method":"subscribe"'*) result=$(cat snapshot.json) || exit 1 ;;
        *'"method":"harness_transcript"'*'"taskId":"desk-beta"'*) result=$(cat transcript.json) ;;
        *'"method":"harness_transcript"'*) result='[]' ;;
        *'"method":"harness_journal"'*'"kind":"task.created"'*'"taskId":"desk-empty"'*)
            result='[{"kind":"task.created","taskId":"desk-empty"}]' ;;
        *'"method":"harness_journal"'*'"kind":"task.created"'*'"taskId":"desk-unknown"'*) result='[]' ;;
        *) exit 1 ;;
    esac
    printf '{"id":%s,"result":%s}\n' "$id" "$result"
done
"#,
        |_| {},
    )
}

#[test]
fn current_and_all_folders_share_the_same_ids_and_report_live_and_closed_states() {
    let dir = tempfile::tempdir().unwrap();
    let kind = HarnessKind::Kernel;
    let daemon = fixture(dir.path(), kind);
    let alpha = dir.path().join("alpha");
    let beta = dir.path().join("beta");
    let list =
        |scope| serde_json::to_value(read_sessions(&daemon, kind, scope, true).unwrap()).unwrap();
    let running = json!({"id": "desk-alpha", "folder": alpha, "status": "running", "title": "Alpha", "updatedAtMs": 1000, "archived": false});
    let closed = json!({"id": "desk-beta", "folder": beta, "status": "closed", "title": "Beta", "updatedAtMs": 1500, "archived": true});
    let empty = json!({"id": "desk-empty", "folder": beta, "status": "closed", "title": null, "updatedAtMs": 900, "archived": false});
    assert_eq!(list(Some(&alpha)), json!([running]));
    assert_eq!(list(Some(&beta)), json!([closed, empty]));
    assert_eq!(list(None), json!([closed, running, empty]));
}

#[test]
fn bash_history_and_state_come_from_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let kind = HarnessKind::Bash;
    let daemon = fixture(dir.path(), kind);
    let list = serde_json::to_value(read_sessions(&daemon, kind, None, false).unwrap()).unwrap();
    assert_eq!(
        list,
        json!([
            {"id": "desk-alpha", "folder": dir.path().join("alpha"), "status": "running", "title": null, "updatedAtMs": null, "archived": false},
            {"id": "desk-beta", "folder": dir.path().join("beta"), "status": "closed", "title": null, "updatedAtMs": null, "archived": false}
        ])
    );
}

#[test]
fn named_exports_reuse_markdown_and_raw_json_even_for_an_empty_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = fixture(dir.path(), HarnessKind::Kernel);
    let alpha = dir.path().join("alpha");
    let markdown = Export::new("desk-beta", &alpha, None, false, false);
    i18n::with(Lang::En, || {
        write_transcript(&daemon, "desk-beta", &markdown)
    })
    .unwrap();
    assert_eq!(
        fs::read_to_string(alpha.join("desk-beta.md")).unwrap(),
        "## User\n\nQuestion from Beta\n\n## Assistant\n\nAnswer from Beta\n\n"
    );
    let out = Path::new("saved transcript.json");
    let json = Export::new("desk-beta", &alpha, Some(out), true, false);
    write_transcript(&daemon, "desk-beta", &json).unwrap();
    let read = |file| serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap();
    assert_eq!(
        read(alpha.join(out)),
        read(dir.path().join("transcript.json"))
    );

    let empty = Export::new("desk-empty", &alpha, None, true, false);
    write_transcript(&daemon, "desk-empty", &empty).unwrap();
    assert_eq!(read(alpha.join("desk-empty.json")), json!([]));
}

#[test]
fn named_exports_require_force_to_replace_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = fixture(dir.path(), HarnessKind::Kernel);
    let alpha = dir.path().join("alpha");
    let path = Path::new("saved.md");
    fs::write(alpha.join(path), "keep this").unwrap();
    let export = |force| {
        let request = Export::new("desk-beta", &alpha, Some(path), false, force);
        i18n::with(Lang::En, || {
            write_transcript(&daemon, "desk-beta", &request)
        })
    };
    assert!(export(false)
        .unwrap_err()
        .contains("already exists. Use --force"));
    assert_eq!(fs::read_to_string(alpha.join(path)).unwrap(), "keep this");
    export(true).unwrap();
    assert!(fs::read_to_string(alpha.join(path))
        .unwrap()
        .contains("Answer from Beta"));
}

#[test]
fn named_exports_report_unknown_ids_and_destination_errors() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = fixture(dir.path(), HarnessKind::Kernel);
    let alpha = dir.path().join("alpha");
    let export = |id, path| {
        let request = Export::new(id, &alpha, Some(path), false, false);
        let error = i18n::with(Lang::En, || write_transcript(&daemon, id, &request)).unwrap_err();
        assert!(!request.path.exists());
        error
    };
    assert_eq!(
        export("desk-unknown", Path::new("unknown.md")),
        "unknown session: desk-unknown"
    );
    let path = Path::new("missing/out.md");
    assert!(export("desk-beta", path)
        .starts_with(&format!("Could not write {}", alpha.join(path).display())));
}
