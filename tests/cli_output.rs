//! The binary as a shell runs it. Unix only: these tests use Unix pipes and bytes,
//! and a shell script that stands for the daemon, one per connection to the data folder's
//! socket, where orcli looks for its shared daemon.
#![cfg(unix)]

use serde_json::{json, Value};
use std::process::{Command, Stdio};
use std::{os::unix::fs::PermissionsExt, path::Path};

fn cli_with_ssh(dir: &Path) -> Command {
    let ssh = dir.join("ssh");
    let protocol = orcharness_rpc::PROTOCOL_VERSION;
    let script = format!("#!/bin/sh\nprotocol={protocol}\n")
        + r#"
printf '%s\n' "$@" > ssh.args
while IFS= read -r line; do
    id=${line#*'"id":'}
    id=${id%%,*}
    method=${line#*'"method":"'}
    method=${method%%'"'*}
    printf '%s\n' "$method" >> rpc.log
    case "$method" in
        harness_status)
            [ ! -f protocol ] || protocol=$(cat protocol)
            result="{\"rpcProtocol\":$protocol,\"available\":true}"
            ;;
        harness_send)
            [ "${line#*'"taskId":"remote-turn"'}" != "$line" ] || exit 1
            printf running > turn.state
            result=null
            ;;
        harness_sessions) result='[{"taskId":"remote-turn","repo":"/srv/remote/project","title":"Remote turn"}]' ;;
        subscribe)
            result="{\"tasks\":[{\"taskId\":\"remote-turn\",\"state\":\"$(cat turn.state)\"}]}"
            ;;
        harness_transcript)
            result='[{"role":"assistant","content":[{"type":"text","text":"Already working remotely"}]}]'
            ;;
        server_version) result='"remote fixture"' ;;
        test_lose_connection)
            printf '%s\n' 'ssh: connection reset by peer' >&2
            exit 255
            ;;
        *) exit 1 ;;
    esac
    printf '{"id":%s,"result":%s}\n' "$id" "$result"
done
"#;
    std::fs::write(&ssh, script).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(dir.to_owned()).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let mut cli = Command::new(env!("CARGO_BIN_EXE_orcli"));
    cli.current_dir(dir)
        .env("PATH", path)
        .env("ORCLI_HOME", dir.join("local-home"))
        .env("ORCLI_HARNESS", dir.join("missing-local-program"))
        .env("ORCLI_LANG", "en")
        .env_remove("ORCLI_PROFILE")
        .env_remove("ORCLI_DEBUG")
        .args(["--ssh", "test-host", "--lang", "en"]);
    cli
}

#[test]
fn ssh_reconnects_to_the_same_running_turn_without_opening_local_data() {
    let dir = tempfile::tempdir().unwrap();
    let mut cli = cli_with_ssh(dir.path());
    let sent = cli
        .args(["call", "harness_send", r#"{"taskId":"remote-turn"}"#])
        .output()
        .unwrap();
    assert!(sent.status.success(), "{sent:?}");
    let listed = cli_with_ssh(dir.path())
        .args(["sessions", "list", "--json"])
        .output()
        .unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let sessions: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        sessions,
        serde_json::json!([{
            "id": "remote-turn", "folder": "/srv/remote/project",
            "status": "running", "title": "Remote turn", "archived": false, "updatedAtMs": null
        }])
    );
    let exported = cli_with_ssh(dir.path())
        .args(["sessions", "export", "remote-turn"])
        .output()
        .unwrap();
    assert!(exported.status.success(), "{exported:?}");
    assert!(std::fs::read_to_string(dir.path().join("remote-turn.md"))
        .unwrap()
        .contains("Already working remotely"));
    let methods = std::fs::read_to_string(dir.path().join("rpc.log")).unwrap();
    assert_eq!(
        methods.lines().collect::<Vec<_>>(),
        [
            "harness_status",
            "harness_send",
            "harness_status",
            "harness_sessions",
            "subscribe",
            "harness_status",
            "harness_transcript"
        ]
    );
    assert!(!dir.path().join("local-home").exists());
}

#[test]
fn ssh_keeps_argument_boundaries_and_reports_protocol_mismatch_and_loss() {
    let dir = tempfile::tempdir().unwrap();
    let mut cli = cli_with_ssh(dir.path());
    let other = orcharness_rpc::PROTOCOL_VERSION + 1;
    std::fs::write(dir.path().join("protocol"), other.to_string()).unwrap();
    let refused = cli.args(["call", "server_version"]).output().unwrap();
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(
        error.contains(&format!(
            "SSH harness on test-host speaks RPC protocol {other}"
        )) && error.contains(&format!("speaks {}", orcharness_rpc::PROTOCOL_VERSION)),
        "{error}"
    );
    let args = std::fs::read_to_string(dir.path().join("ssh.args")).unwrap();
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        [
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "--",
            "test-host",
            "orcharness-kernel-server",
            "attach"
        ]
    );
    let methods = std::fs::read_to_string(dir.path().join("rpc.log")).unwrap();
    assert_eq!(methods, "harness_status\n");

    std::fs::remove_file(dir.path().join("protocol")).unwrap();
    let lost = cli_with_ssh(dir.path())
        .args(["call", "test_lose_connection"])
        .output()
        .unwrap();
    assert!(!lost.status.success());
    let error = String::from_utf8_lossy(&lost.stderr);
    assert!(error.contains("ssh: connection reset by peer"), "{error}");
    assert!(
        error.contains("connection lost: SSH to test-host"),
        "{error}"
    );

    let invalid = cli_with_ssh(dir.path())
        .args(["--ssh", "-oProxyCommand=false", "status"])
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("--ssh expects an OpenSSH host"));
    let methods = std::fs::read_to_string(dir.path().join("rpc.log")).unwrap();
    assert_eq!(
        methods,
        "harness_status\nharness_status\ntest_lose_connection\n"
    );
}

fn cli_with_daemon(dir: &Path) -> Command {
    let daemon = dir.join("harness");
    let protocol = orcharness_rpc::PROTOCOL_VERSION;
    let script = format!("#!/bin/sh\nprotocol={protocol}\n")
        + r#"
resume_repo=$(cat resume-repo 2>/dev/null || pwd)
while IFS= read -r line; do
    id=${line#*'"id":'}
    id=${id%%,*}
    case "$line" in
        *'"method":"harness_status"'*)
            schema_protocol=1
            if [ -f no-schema-protocol ]; then schema_protocol=null; fi
            grants=2
            limits=2
            if [ -f no-extra-directories ]; then grants=null; fi
            if [ -f no-turn-limits ]; then limits=null; fi
            result="{\"rpcProtocol\":$protocol,\"denialNoteProtocol\":1,\"outputSchemaProtocol\":$schema_protocol,\"sessionMetadataProtocol\":1,\"extraDirectoriesProtocol\":$grants,\"turnLimitsProtocol\":$limits}"
            ;;
        *'"method":"harness_answer"'*)
            printf '%s\n' "$line" >> answer.log
            case "$line" in
                *'"cardId":"refused-answer"'*)
                    printf '{"id":%s,"error":"fixture refused answer"}\n' "$id"
                    continue
                    ;;
                *'"cardId":"worker"'*|*'"cardId":"foreign-card"'*) ;;
                *) printf '{"event":{"type":"status","taskId":"%s","state":"idle"}}\n' "$task" ;;
            esac
            result=null
            ;;
        *'"method":"fixture_echo"'*)
            printf '%s\n' "$line" > call.json
            result=${line#*'"params":'}
            result=${result%\}}
            ;;
        *'"method":"server_version"'*) result='"test"' ;;
        *'"method":"subscribe"'*) result='{"tasks":[]}' ;;
        *'"method":"harness_sessions"'*)
            result='[]'
            case "$line:$(cat archive.log 2>/dev/null)" in
                *'"includeArchived":true'*':true') archived=true ;;
                *':true') archived=hidden ;;
                *) archived=false ;;
            esac
            if [ "$archived" != hidden ]; then
                result="[{\"taskId\":\"previous-codex\",\"repo\":\"$resume_repo\",\"title\":\"Fixture\",\"updatedAtMs\":1700,\"archived\":$archived}]"
            fi
            ;;
        *'"method":"harness_session_archive_set"'*)
            printf '%s\n' "$line" >> mutations.log
            case "$line" in
                *'"archived":true'*) printf 'true\n' > archive.log ;;
                *) printf 'false\n' > archive.log ;;
            esac
            result=null
            ;;
        *'"method":"harness_fork_task"'*)
            printf '%s\n' "$line" > fork.json
            fork=${line#*'"forkId":"'}
            fork=${fork%%'"'*}
            result="{\"taskId\":\"$fork\",\"repo\":\"$resume_repo\",\"worktree\":true}"
            ;;
        *'"method":"harness_delete"'*)
            printf '%s\n' "$line" >> mutations.log
            result=null
            ;;
        *'"method":"harness_engines"'*)
            if [ -f grok-provider ]; then
                result='[{"id":"grok","name":"Grok","provider":"grok","accounts":true,"loginMethods":["device"]}]'
            else
                result='[{"id":"first","accounts":false},{"id":"test","accounts":false}]'
            fi
            ;;
        *'"method":"harness_folder_kind"'*) result='{"kind":"worktree"}' ;;
        *'"method":"harness_provider_instances"'*)
            if [ -f grok-provider ]; then
                result='[{"id":"grok-cli","driver":"grok","auth":"subscription","borrowed":true,"availability":{"state":"ready"}}]'
            else
                result='[]'
            fi
            ;;
        *'"method":"harness_account"'*'"provider":"grok"'*)
            case "$line" in
                *'"instance":"grok-cli"'*) result='{"connected":true,"borrowed":true,"account":"cli"}' ;;
                *) if [ "$(cat grok-provider)" = managed ]; then
                       result='{"connected":true,"borrowed":false,"account":"default"}'
                   else
                       result='{"connected":false}'
                   fi ;;
            esac
            ;;
        *'"method":"harness_models"'*)
            if [ -f grok-provider ]; then printf '%s\n' "$line" >> grok-models.log; fi
            result='[]'
            ;;
        *'"method":"harness_journal"'*)
            result='[]'
            case "$line" in
                *'"checkpoint.created"'*'"taskId":"previous-codex"'*)
                    if [ ! -f no-checkpoint ]; then
                        result='[{"kind":"checkpoint.created","turn":7,"payload":{"commit":"ddbd9d2a0b1c"}}]'
                    fi
                    ;;
                *'"engine.message"'*) result="$(cat schema-journal.json)" ;;
                *'"kind":"task.created"'*'"taskId":"previous-codex"'*|*'"beforeSeq":null'*)
                    result="[{\"seq\":1,\"taskId\":\"previous-codex\",\"kind\":\"task.created\",\"payload\":{\"repo\":\"$resume_repo\",\"engine\":\"codex\",\"account\":\"fixture-account\"}}]"
                    ;;
                *'"kind":"task.created"'*'"taskId":"previous-grok"'*)
                    result='[{"seq":1,"taskId":"previous-grok","kind":"task.created","payload":{"repo":"/projects/grok","engine":"grok","account":"named","instance":"grok-named"}}]'
                    ;;
                *'"kind":"task.engine_changed"'*'"taskId":"previous-codex"'*)
                    result='[{"kind":"task.engine_changed","taskId":"previous-codex","payload":{"to":"codex","toAccount":"current-account","toInstance":"fixture-instance"}}]'
                    ;;
                *'"kind":"task.archive_set"'*'"taskId":"previous-codex"'*)
                    if [ "$(cat archive.log 2>/dev/null)" = true ]; then
                        result='[{"kind":"task.archive_set","taskId":"previous-codex","payload":{"archived":true}}]'
                    fi
                    ;;
                *'"kind":"task.created"'*)
                    case "$(cat start.json 2>/dev/null)" in
                        *'"placement":"worktree"'*) result="[{\"kind\":\"task.created\",\"taskId\":\"$task\",\"payload\":{\"inPlace\":false,\"worktree\":\"/data/worktrees/$task\",\"base\":\"ddbd9d2a0b1c\"}}]" ;;
                    esac
                    ;;
            esac
            ;;
        *'"method":"harness_mcp_add"'*) printf '%s\n' "$line" > mcp_add.json; result=null ;;
        *'"method":"harness_mcp_servers"'*)
            if [ -f mcp_fixture.json ]; then
                result="$(cat mcp_fixture.json)"
            else
                result='{"file":"/data/mcp.json","servers":[]}'
            fi
            ;;
        *'"method":"harness_mcp_remove"'*|*'"method":"harness_mcp_enable"'*|*'"method":"harness_mcp_probe"'*)
            printf '%s\n' "$line" >> mcp_calls.log
            case "$line" in
                *'"name":"absent"'*) printf '{"id":%s,"error":"no server absent"}\n' "$id"; continue ;;
                *'"name":"failing"'*) result='{"name":"failing","status":{"status":"failed","error":"synthetic probe refused"}}' ;;
                *harness_mcp_probe*) result='{"name":"srv","status":{"status":"connected"},"tools":[{"name":"search"}]}' ;;
                *) result=null ;;
            esac
            ;;
        *'"method":"harness_mcp_login"'*|*'"method":"harness_mcp_login_status"'*)
            case "$line" in
                *login_status*) printf 'asked\n' >> status.log ;;
                *) printf '%s\n' "$line" > login.json ;;
            esac
            result='{"login":7,"server":"srv","url":"ftp://fake/authorize","redirectUri":"http://127.0.0.1:1/callback","registration":"registered","state":{"status":"waiting"}}'
            ;;
        *'"method":"harness_stop"'*) printf '%s\n' "$line" >> stop.log; result=true ;;
        *'"method":"harness_close"'*)
            printf '%s\n' "$line" >> close.log
            printf '%s\n' "$line" >> mutations.log
            printf '{"event":{"type":"status","taskId":"%s","state":"closed"}}\n' "$task"
            result=null
            ;;
        *'"method":"harness_mcp_login_cancel"'*) printf '%s\n' "$line" >> cancel.log; result='{"login":7,"state":{"status":"failed","error":"cancelled"}}' ;;
        *'"method":"harness_start"'*|*'"method":"harness_resume"'*)
            task=${line#*'"taskId":"'}
            task=${task%%'"'*}
            printf '%s\n' "$line" > start.json
            case "$line" in
                *'"consigne":"refused start"'*)
                    printf '{"id":%s,"error":"fixture refused start"}\n' "$id"
                    continue
                    ;;
                *'"consigne":"refused grants"'*)
                    printf '{"id":%s,"error":"fixture refused extra directories"}\n' "$id"
                    continue
                    ;;
                *'"consigne":"turn cap reached"'*)
                    printf '{"event":{"type":"status","taskId":"%s","state":"failed","error":"fixture step cap reached"}}\n' "$task"
                    printf '{"id":%s,"result":{}}\n' "$id"
                    continue
                    ;;
                *'"consigne":"daemon disconnected"'*)
                    printf '{"event":{"type":"status","taskId":"%s","state":"running"}}\n' "$task"
                    printf '{"id":%s,"result":{}}\n' "$id"
                    exit 0
                    ;;
                *'"consigne":"task failed"'*)
                    printf '{"event":{"type":"status","taskId":"%s","state":"failed","error":"fixture failed"}}\n' "$task"
                    printf '{"id":%s,"result":{}}\n' "$id"
                    continue
                    ;;
                *'"consigne":"task closed"'*)
                    printf '{"event":{"type":"status","taskId":"%s","state":"closed"}}\n' "$task"
                    printf '{"id":%s,"result":{}}\n' "$id"
                    continue
                    ;;
                *'"consigne":"mixed requests"'*)
                    printf '{"event":{"type":"card","card":{"id":"foreign-card","taskId":"unrelated","name":"command.once"}}}\n'
                    printf '{"event":{"type":"question","question":{"id":"foreign-question","taskId":"unrelated"}}}\n'
                    printf '{"event":{"type":"card","card":{"id":"worker","taskId":"%s-w1","name":"command.once"}}}\n' "$task"
                    printf '{"event":{"type":"question","question":{"id":"worker-question","taskId":"%s-w1"}}}\n' "$task"
                    ;;
            esac
            case "$line" in
                *'"outputSchema":{"type":"object"}'*)
                    printf '{"id":%s,"error":"outputSchema: object schemas require a properties object"}\n' "$id"
                    continue
                    ;;
                *'"outputSchema":'*'"permissionMode":"plan"'*)
                    printf '{"id":%s,"error":"outputSchema is unavailable in Plan mode"}\n' "$id"
                    continue
                    ;;
                *'"outputSchema":'*)
                    printf 'admitted\n' > schema-admitted
                    printf '{"event":{"type":"status","taskId":"%s","state":"running"}}\n' "$task"
                    printf '{"event":{"type":"delta","taskId":"%s","kind":"text","text":"unvalidated preview"}}\n' "$task"
                    printf '{"event":{"type":"entries","taskId":"%s","seq":15,"entries":%s}}\n' "$task" "$(cat schema-entries.json)"
                    printf '{"event":{"type":"status","taskId":"%s","state":"idle"}}\n' "$task"
                    printf '{"id":%s,"result":{}}\n' "$id"
                    continue
                    ;;
            esac
            printf '{"event":{"type":"status","taskId":"%s","state":"running"}}\n' "$task"
            case "$line" in
                *'"model":"review-failure"'*)
                    printf '{"event":{"type":"status","taskId":"%s","state":"failed","error":"provider failed"}}\n' "$task"
                    printf '{"id":%s,"result":{}}\n' "$id"
                    continue
                    ;;
                *'"consigne":"Review only the scope below.'*)
                    printf '{"event":{"type":"entries","taskId":"%s","entries":[{"role":"assistant","content":[{"type":"text","text":"High: tracked.txt:1 fixture finding"}]}]}}\n' "$task"
                    printf '{"event":{"type":"status","taskId":"%s","state":"idle"}}\n' "$task"
                    printf '{"id":%s,"result":{}}\n' "$id"
                    continue
                    ;;
            esac
            printf '{"event":{"type":"delta","taskId":"%s","kind":"text","text":"bonjour\\n"}}\n' "$task"
            printf '{"event":{"type":"entries","taskId":"%s","entries":[{"role":"assistant","content":[{"type":"text","text":"bonjour\\n"},{"type":"tool_use","id":"step","name":"read","input":{"path":"README.md"}}]}]}}\n' "$task"
            printf '{"event":{"type":"question","question":{"id":"q","taskId":"%s","questions":[{"id":"a","question":"Continuer ?"}]}}}\n' "$task"
            case "$line" in
                *'"consigne":"two messages"'*) two_messages=yes ;;
                *'"consigne":"committed last"'*) two_messages=committed ;;
                *'"consigne":"never ends"'*) two_messages=never ;;
                *'"consigne":"asks a card"'*) two_messages=card ;;
                *'"consigne":"refused answer"'*) two_messages=refused ;;
                *) two_messages=no ;;
            esac
            result='{}'
            ;;
        *'"method":"harness_answer_question"'*'"answers":{}'*'"questionId":"q"'*)
            printf '%s\n' "$line" >> question.log
            printf '{"event":{"type":"entries","taskId":"%s","entries":[{"role":"tool","content":[{"type":"tool_result","toolUseId":"step","status":"ok"}]}]}}\n' "$task"
            if [ "$two_messages" = yes ]; then
                printf '{"event":{"type":"delta","taskId":"%s","text":"réponse finale"}}\n' "$task"
            fi
            if [ "$two_messages" = yes ] || [ "$two_messages" = committed ]; then
                printf '{"event":{"type":"entries","taskId":"%s","entries":[{"role":"assistant","content":[{"type":"text","text":"réponse "},{"type":"text","text":"finale"}]}]}}\n' "$task"
            fi
            if [ "$two_messages" = card ]; then
                printf '{"event":{"type":"card","card":{"id":"card-1","taskId":"%s","name":"command.once"}}}\n' "$task"
            elif [ "$two_messages" = refused ]; then
                printf '{"event":{"type":"card","card":{"id":"refused-answer","taskId":"%s","name":"command.once"}}}\n' "$task"
            elif [ "$two_messages" != never ]; then
                printf '{"event":{"type":"status","taskId":"%s","state":"idle"}}\n' "$task"
            fi
            result='{}'
            ;;
        *'"method":"harness_answer_question"'*)
            printf '%s\n' "$line" >> question.log
            result='{}'
            ;;
        *) exit 1 ;;
    esac
    printf '{"id":%s,"result":%s}\n' "$id" "$result"
done
"#;
    std::fs::write(&daemon, script).unwrap();
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
    serve(&dir.join("data"), &daemon);
    let mut cli = Command::new(env!("CARGO_BIN_EXE_orcli"));
    cli.current_dir(dir)
        .env("ORCLI_HOME", dir)
        .env("ORCLI_LANG", "en")
        .env_remove("ORCLI_PROFILE")
        .arg("--harness")
        .arg(daemon);
    cli
}

/// The shared daemon of `data`, once per folder: each connection to its socket gets its own
/// `script`, the connection as its standard streams.
fn serve(data: &Path, script: &Path) {
    let socket = data.join("orcharness-kerneld.sock");
    if socket.exists() {
        return;
    }
    std::fs::create_dir_all(data).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (script, folder) = (script.to_owned(), data.parent().unwrap().to_owned());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let input = stream.try_clone().unwrap();
            let _ = Command::new(&script)
                .current_dir(&folder)
                .stdin(std::os::fd::OwnedFd::from(input))
                .stdout(std::os::fd::OwnedFd::from(stream))
                .spawn();
        }
    });
}

#[test]
fn terminal_modes_are_restored_after_editor_exit_and_startup_error() {
    let dir = tempfile::tempdir().unwrap();
    let cli = cli_with_daemon(dir.path());
    let test = r#"
import errno, fcntl, json, os, pty, select, struct, subprocess, sys, termios, time

def check(error):
    settings = {'theme': 'dark', 'mouse': True, 'update': 'disable'}
    if error:
        settings['keys'] = {'commands': 'ctrl+i'}
    with open('config.json', 'w') as config:
        json.dump(settings, config)
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 100, 0, 0))
    before = termios.tcgetattr(slave)

    def controlling_terminal():
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

    process = subprocess.Popen(sys.argv[1:], stdin=slave, stdout=slave, stderr=slave,
                               preexec_fn=controlling_terminal)
    output = bytearray()
    queries = {}
    def drain(timeout):
        if not select.select([master], [], [], timeout)[0]:
            return
        try:
            data = os.read(master, 16384)
        except OSError as err:
            if err.errno == errno.EIO:
                return
            raise
        output.extend(data)
        for request, response in [
            (b'\x1b[6n', b'\x1b[1;1R'),
            (b'\x1b[c', b'\x1b[?1;2c'),
            (b'\x1b]11;?\x1b\\', b'\x1b]11;rgb:0000/0000/0000\x1b\\'),
        ]:
            count = output.count(request)
            if count > queries.get(request, 0) and process.poll() is None:
                os.write(master, response)
                queries[request] = count

    def until(condition):
        deadline = time.monotonic() + 15
        while not condition():
            assert time.monotonic() < deadline, bytes(output)[-3000:]
            drain(0.10)

    try:
        if not error:
            until(lambda: b'orcli' in output)
            assert not termios.tcgetattr(slave)[3] & termios.ICANON
            os.write(master, b'fixture-draft')
            until(lambda: b'fixture-draft' in output)
            resumed = len(output)
            os.write(master, b'\x07')
            until(lambda: output.count(b'\x1b[?1049h') == 2 and b'fixture-draft' in output[resumed:])
            before_quit = len(output)
            os.write(master, b'\x15/quit\r')
            until(lambda: b'orcli?' in output[before_quit:] and b'confirm' in output[before_quit:])
            assert process.poll() is None
            os.write(master, b'\r')
        until(lambda: process.poll() is not None)
        drain(0.10)
        assert (process.returncode != 0) == error, bytes(output)[-3000:]
        if error:
            assert b'this terminal cannot distinguish the bindings' in output, bytes(output)[-3000:]
        cycles = 1 if error else 2
        for on, off in [
            (b'\x1b[?1049h', b'\x1b[?1049l'),
            (b'\x1b[?1000h', b'\x1b[?1000l'),
            (b'\x1b[?2004h', b'\x1b[?2004l'),
            (b'\x1b[6 q', b'\x1b[0 q'),
        ]:
            assert output.count(on) >= cycles and output.count(off) >= cycles, (on, off, bytes(output)[-3000:])
        assert b'\x1b[?25h' in output
        assert termios.tcgetattr(slave) == before
    finally:
        if process.poll() is None:
            process.kill()
        process.wait(timeout=5)
        os.close(slave)
        os.close(master)

check(False)
check(True)
"#;
    let mut python = Command::new("python3");
    python
        .current_dir(dir.path())
        .env("EDITOR", "true")
        .env("TERM", "xterm-256color")
        .env_remove("VISUAL")
        .env_remove("TMUX")
        .args(["-c", test])
        .arg(cli.get_program())
        .args(cli.get_args());
    for (name, value) in cli.get_envs() {
        match value {
            Some(value) => {
                python.env(name, value);
            }
            None => {
                python.env_remove(name);
            }
        }
    }
    let output = python
        .output()
        .expect("Python 3 is required for the Unix terminal test");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn print_cli(dir: &Path) -> Command {
    let mut cli = cli_with_daemon(dir);
    cli.arg("-p");
    cli
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", path.join(".unused-git-config"))
        .args([
            "-c",
            "user.name=Review Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn review_history(root: &Path) -> [String; 3] {
    std::fs::create_dir(root).unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    for file in ["tracked.txt", "second.txt"] {
        std::fs::write(root.join(file), "original\n").unwrap();
    }
    git(root, &["add", "--", "tracked.txt", "second.txt"]);
    git(root, &["commit", "-qm", "root"]);
    let ancestor = git(root, &["rev-parse", "HEAD"]);
    git(root, &["checkout", "-qb", "feature"]);
    std::fs::write(root.join("tracked.txt"), "feature\n").unwrap();
    git(root, &["commit", "-qam", "feature patch"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    git(root, &["checkout", "-q", "main"]);
    std::fs::write(root.join("second.txt"), "base\n").unwrap();
    git(root, &["commit", "-qam", "base patch"]);
    let base = git(root, &["rev-parse", "HEAD"]);
    git(root, &["checkout", "-q", "feature"]);
    [ancestor, base, head]
}

fn review_without_daemon(home: &Path, folder: &Path) -> Command {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_orcli"));
    cli.current_dir(folder)
        .env("ORCLI_HOME", home)
        .env("ORCLI_LANG", "en")
        .env_remove("ORCLI_PROFILE")
        .env_remove("ORCLI_DEBUG")
        .args(["review", "--json", "--harness"])
        .arg(home.join("missing-daemon"));
    cli
}

#[test]
fn review_rejects_bad_scopes_and_conflicting_arguments_before_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    review_history(&repo);
    git(&repo, &["tag", "feature", "main"]);
    for args in [
        ["--base", "missing-ref"],
        ["--base", "feature"],
        ["--commit", "HEAD:tracked.txt"],
    ] {
        let output = review_without_daemon(dir.path(), &repo)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["status"], "invalid_scope");
        assert_eq!(json["isError"], true);
        assert!(json["scope"].is_null());
        assert!(json["error"].as_str().unwrap().contains(args[1]));
    }
    for args in [
        &[][..],
        &["--base", "main", "--commit", "HEAD"],
        &["--uncommitted", "--uncommitted"],
        &["--uncommitted", "custom instructions"],
        &["--base", "main", "--mode", "full"],
        &["--uncommitted", "--workers"],
        &["--uncommitted", "-p"],
    ] {
        let output = review_without_daemon(dir.path(), &repo)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("review"));
    }
    let output = review_without_daemon(dir.path(), dir.path())
        .arg("--uncommitted")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["status"], "invalid_scope");
    assert!(!dir.path().join("data").exists());
}

#[test]
fn review_resolves_git_scopes_and_reports_failures_before_a_turn() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let [ancestor, base, head] = review_history(&repo);
    let invoke = |args: &[&str]| {
        let output = review_without_daemon(dir.path(), &repo)
            .args(args)
            .output()
            .unwrap();
        let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code(), answer)
    };
    let (code, answer) = invoke(&["--uncommitted"]);
    assert_eq!(code, Some(0));
    assert_eq!(answer["status"], "no_changes");
    assert_eq!(answer["isError"], false);
    assert_eq!(answer["scope"], json!({ "kind": "uncommitted" }));
    assert!(!dir.path().join("data").exists());

    std::fs::write(repo.join("tracked.txt"), "staged\n").unwrap();
    git(&repo, &["add", "--", "tracked.txt"]);
    std::fs::write(repo.join("second.txt"), "unstaged\n").unwrap();
    std::fs::write(repo.join("untracked.txt"), "untracked\n").unwrap();
    let index = std::fs::read(repo.join(".git/index")).unwrap();
    for (args, scope) in [
        (&["--uncommitted"][..], json!({ "kind": "uncommitted" })),
        (
            &["--base", "main"],
            json!({ "kind": "base", "base": base, "head": head, "mergeBase": ancestor }),
        ),
        (
            &["--commit", &head[..12]],
            json!({ "kind": "commit", "commit": head }),
        ),
    ] {
        let (code, answer) = invoke(args);
        assert_eq!(code, Some(1), "{answer}");
        assert_eq!(answer["status"], "failed");
        assert_eq!(answer["isError"], true);
        assert_eq!(answer["scope"], scope);
        assert!(answer["result"].is_null());
        assert!(answer["error"].as_str().unwrap().contains("missing-daemon"));
    }
    assert_eq!(std::fs::read(repo.join(".git/index")).unwrap(), index);
    assert_eq!(
        std::fs::read_to_string(repo.join("tracked.txt")).unwrap(),
        "staged\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("second.txt")).unwrap(),
        "unstaged\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("untracked.txt")).unwrap(),
        "untracked\n"
    );
}

#[test]
fn review_runs_in_plan_from_the_git_root_and_keeps_findings_in_the_result() {
    use serde_json::Value;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let [ancestor, _, head] = review_history(&repo);
    let nested = repo.join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("untracked.txt"), "worktree only\n").unwrap();
    std::fs::write(dir.path().join("config.json"), r#"{"mode":"full"}"#).unwrap();
    let output = cli_with_daemon(dir.path())
        .current_dir(&nested)
        .args(["review", "--base", "main", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["status"], "completed");
    assert_eq!(answer["isError"], false);
    assert_eq!(answer["result"], "High: tracked.txt:1 fixture finding");
    let start: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("start.json")).unwrap()).unwrap();
    let params = &start["params"];
    assert_eq!(params["permissionMode"], "plan");
    assert_eq!(params["placement"], "folder");
    assert_eq!(
        params["repo"],
        repo.canonicalize().unwrap().to_str().unwrap()
    );
    let prompt = params["consigne"].as_str().unwrap();
    assert!(prompt.contains(&format!(
        "git diff --no-ext-diff --no-textconv {ancestor} {head} --"
    )));
    assert!(prompt.contains("without modifying files"));

    let output = cli_with_daemon(dir.path())
        .current_dir(&nested)
        .args([
            "review",
            "inspect the command handling",
            "--json",
            "-o",
            "report.txt",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["scope"], serde_json::json!({"kind": "custom"}));
    assert_eq!(answer["result"], "High: tracked.txt:1 fixture finding");
    let report = std::fs::read_to_string(nested.join("report.txt")).unwrap();
    assert_eq!(report, "High: tracked.txt:1 fixture finding");
    let start: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("start.json")).unwrap()).unwrap();
    assert_eq!(start["params"]["permissionMode"], "plan");
    let prompt = start["params"]["consigne"].as_str().unwrap();
    assert!(
        prompt.contains("Scope: inspect the command handling"),
        "{prompt}"
    );

    let output = cli_with_daemon(dir.path())
        .current_dir(&repo)
        .args([
            "review",
            "--uncommitted",
            "--json",
            "--model",
            "review-failure",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["status"], "failed");
    assert_eq!(answer["isError"], true);
    assert_eq!(answer["error"], "provider failed");
    let start: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("start.json")).unwrap()).unwrap();
    let prompt = start["params"]["consigne"].as_str().unwrap();
    for command in [
        "git diff --cached --",
        "git diff --",
        "git ls-files --others --exclude-standard",
    ] {
        assert!(prompt.contains(command), "{prompt}");
    }
}

#[test]
fn sessions_rejects_print_mode_before_starting_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        ["sessions", "list"].as_slice(),
        &["sessions", "wait", "desk-target"],
        &["task", "wait", "desk-target"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_orcli"))
            .env("ORCLI_HOME", dir.path())
            .env("ORCLI_LANG", "en")
            .env_remove("ORCLI_PROFILE")
            .args(args)
            .arg("-p")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("sessions cannot be combined with -p"),
            "{stderr}"
        );
    }
}

#[test]
fn session_wait_aliases_require_an_already_running_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    for command in ["sessions", "task"] {
        let output = Command::new(env!("CARGO_BIN_EXE_orcli"))
            .env("ORCLI_HOME", dir.path())
            .env("ORCLI_LANG", "en")
            .env_remove("ORCLI_PROFILE")
            .arg("--harness")
            .arg(dir.path().join("unused-harness"))
            .arg("--data")
            .arg(&data)
            .args([command, "wait", "desk-target", "--timeout", "1", "--json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("cannot connect to the shared daemon"),
            "{stderr}"
        );
        assert!(!data.exists());
    }
}

#[test]
fn profile_defaults_are_layered_before_the_turn_and_choose_the_language() {
    use serde_json::Value;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.json");
    let saved = dir.path().join("last.json");
    std::fs::write(
        &saved,
        r#"{
        "engine": "test",
        "engines": {
            "file-engine": { "model": "kept-for-file", "effort": "minimal" },
            "test": { "model": "saved-model", "effort": "low" }
        }
    }"#,
    )
    .unwrap();
    std::fs::write(
        &config,
        r#"{
        "engine": "file-engine", "model": "file-model", "mode": "ask", "lang": "en",
        "profiles": { "planning": { "mode": "plan", "model": "profile-model", "lang": "fr" } }
    }"#,
    )
    .unwrap();
    let turn = |args: &[&str], env_profile: Option<&str>, summary: &str| {
        let mut cli = print_cli(dir.path());
        if let Some(profile) = env_profile {
            cli.env("ORCLI_PROFILE", profile);
        }
        let output = cli.args(args).arg("Salut").output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(stderr.starts_with(summary), "{stderr}");
        let start = std::fs::read(dir.path().join("start.json")).unwrap();
        serde_json::from_slice::<Value>(&start).unwrap()["params"].clone()
    };

    let params = turn(&["--profile", "planning"], Some("ignored"), "fini en");
    assert_eq!(params["engine"], "file-engine");
    assert_eq!(params["model"], "profile-model");
    assert_eq!(params["permissionMode"], "plan");
    assert_eq!(params["effort"], "minimal");
    let params = turn(
        &["--engine", "test", "--model", "explicit", "--lang", "en"],
        Some("planning"),
        "done in",
    );
    assert_eq!(params["engine"], "test");
    assert_eq!(params["model"], "explicit");
    assert_eq!(params["permissionMode"], "plan");
    assert_eq!(params["effort"], "low");
    let params = turn(&[], None, "done in");
    assert_eq!(params["engine"], "file-engine");
    assert_eq!(params["model"], "file-model");
    assert_eq!(params["permissionMode"], "auto");

    std::fs::remove_file(config).unwrap();
    let params = turn(&[], None, "done in");
    assert_eq!(params["engine"], "test");
    assert_eq!(params["model"], "saved-model");
    // Without a file, a turn that names no mode runs in the default one.
    assert_eq!(params["permissionMode"], "auto");
    std::fs::remove_file(saved).unwrap();
    let params = turn(&[], None, "done in");
    assert_eq!(params["engine"], "first");
    assert!(params.get("model").is_none());
}

/// A turn works in the folder itself, as the interface does, whatever the harness says the
/// folder could be (a git repository: `worktree`); a worktree only when asked.
#[test]
fn a_turn_works_in_the_folder_unless_a_worktree_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let placement = |args: &[&str]| {
        let output = print_cli(dir.path())
            .args(args)
            .arg("Salut")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let start = std::fs::read(dir.path().join("start.json")).unwrap();
        serde_json::from_slice::<serde_json::Value>(&start).unwrap()["params"]["placement"].clone()
    };
    assert_eq!(placement(&[]), "folder");
    assert_eq!(placement(&["--placement", "folder"]), "folder");
    assert_eq!(placement(&["--placement", "worktree"]), "worktree");
}

#[test]
fn plugin_mcp_registration_requires_confirmation_for_the_named_server() {
    use serde_json::{json, Value};
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("checkout");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("plugin.json"),
        r#"{
        "name":"team", "mcp":{"fixture":{"type":"local","command":["never-executed"]}}
    }"#,
    )
    .unwrap();
    let added = cli_with_daemon(root.path())
        .args(["plugin", "add"])
        .arg(&source)
        .output()
        .unwrap();
    assert!(added.status.success(), "{:?}", added.stderr);
    let logged = |path| root.path().join(path);
    assert!(!logged("mcp_add.json").exists());
    let refused = cli_with_daemon(root.path())
        .args(["plugin", "enable-mcp", "team", "fixture"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--confirm"));
    assert!(!logged("mcp_add.json").exists());

    let registered = cli_with_daemon(root.path())
        .args(["plugin", "enable-mcp", "team", "fixture", "--confirm"])
        .output()
        .unwrap();
    assert!(registered.status.success(), "{:?}", registered.stderr);
    let request: Value =
        serde_json::from_slice(&std::fs::read(logged("mcp_add.json")).unwrap()).unwrap();
    assert_eq!(
        request["params"],
        json!({
            "name":"team-fixture", "config":{"type":"local","command":["never-executed"]}
        })
    );
}

#[test]
fn configuration_errors_name_the_path_and_key_shown_by_help_and_doctor() {
    use serde_json::{json, Value};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    for (file, profile, english, french) in [
        (
            r#"{"unknown": true}"#,
            "planning",
            "unknown: unknown key",
            "unknown : clé inconnue",
        ),
        (
            r#"{"mode": 1}"#,
            "planning",
            "mode: expected a string",
            "mode : chaîne attendue",
        ),
        (
            r#"{"profiles":{"planning":{"effort":true}}}"#,
            "planning",
            "profiles.planning.effort: expected a string",
            "profiles.planning.effort : chaîne attendue",
        ),
        (
            r#"{"profiles":null}"#,
            "planning",
            "profiles: expected an object",
            "profiles : objet attendu",
        ),
        (
            r#"{"mode":"invalid"}"#,
            "planning",
            "mode: expected one of plan, auto, full",
            "mode : valeurs attendues : plan, auto, full",
        ),
        (
            r#"{"profiles":{}}"#,
            "missing",
            "profiles.missing: unknown profile",
            "profiles.missing : profil inconnu",
        ),
    ] {
        std::fs::write(&path, file).unwrap();
        for (language, punctuation, expected) in [("en", ":", english), ("fr", " :", french)] {
            let output = print_cli(dir.path())
                .args(["--lang", language, "--profile", profile, "Salut"])
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(&format!("{}{punctuation} {expected}", path.display())),
                "{stderr}"
            );
        }
    }

    std::fs::write(&path, r#"{"lang":"fr"}"#).unwrap();
    let help = cli_with_daemon(dir.path()).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout)
        .contains(&format!("Fichier de configuration : {}", path.display())));
    let doctor = cli_with_daemon(dir.path()).arg("doctor").output().unwrap();
    assert!(doctor.status.success(), "{:?}", doctor.stderr);
    assert!(String::from_utf8_lossy(&doctor.stdout)
        .contains(&format!("configuration  {}", path.display())));
    let project = dir.path().join(".orcli/config.json");
    std::fs::create_dir(project.parent().unwrap()).unwrap();
    std::fs::write(&project, r#"{"engine": "test", "mode": "plan"}"#).unwrap();
    let doctor = cli_with_daemon(dir.path())
        .current_dir(dir.path())
        .args(["doctor", "--json", "--engine", "fixture"])
        .output()
        .unwrap();
    assert!(doctor.status.success(), "{:?}", doctor.stderr);
    let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let settings = &doctor["configuration"]["settings"];
    assert_eq!(settings["mode"], json!(project));
    assert_eq!(settings["lang"], json!(path));
    assert!(settings.get("engine").is_none());
    let offline_doctor = cli_with_daemon(dir.path())
        .args(["doctor", "--harness"])
        .arg(dir.path().join("missing"))
        .arg("--data")
        .arg(dir.path().join("offline"))
        .output()
        .unwrap();
    assert!(!offline_doctor.status.success());
    assert!(String::from_utf8_lossy(&offline_doctor.stderr)
        .contains(&format!("Fichier de configuration : {}", path.display())));
}

#[test]
fn an_answer_file_preserves_stdout_and_a_write_failure_exits_after_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let output = print_cli(dir.path())
        .args(["-o", "answer.txt", "two messages"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(output.stdout, "bonjour\n\nréponse finale\n".as_bytes());
    assert_eq!(
        std::fs::read(dir.path().join("answer.txt")).unwrap(),
        "réponse finale".as_bytes()
    );

    for (language, expected) in [
        ("en", "could not write the answer to absent/answer.txt"),
        (
            "fr",
            "impossible d’écrire la réponse dans absent/answer.txt",
        ),
    ] {
        let output = print_cli(dir.path())
            .args(["--lang", language, "--output", "absent/answer.txt", "Salut"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stdout, b"bonjour\n");
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
}

#[test]
fn piped_input_is_context_for_a_prompt_and_a_prompt_on_its_own() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    for (args, expected) in [
        (
            &["review this"][..],
            "review this\n\n<stdin>\n+ new line\n</stdin>",
        ),
        (&[][..], "+ new line"),
    ] {
        let mut cli = print_cli(dir.path())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        cli.stdin
            .take()
            .unwrap()
            .write_all(b"+ new line\n")
            .unwrap();
        let output = cli.wait_with_output().unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        let start = std::fs::read(dir.path().join("start.json")).unwrap();
        let start: serde_json::Value = serde_json::from_slice(&start).unwrap();
        assert_eq!(start["params"]["consigne"], expected);
    }
}

#[test]
fn an_open_stdin_announces_its_wait_then_adds_the_context() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::mpsc::channel;

    let dir = tempfile::tempdir().unwrap();
    let mut cli = print_cli(dir.path())
        .arg("review this")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = cli.stdin.take().unwrap();
    let mut stderr = BufReader::new(cli.stderr.take().unwrap());
    let (sent, received) = channel();
    let read = std::thread::spawn(move || {
        let mut line = String::new();
        stderr.read_line(&mut line).unwrap();
        let _ = sent.send(line);
        let mut rest = String::new();
        stderr.read_to_string(&mut rest).unwrap();
        rest
    });
    let notice = received.recv_timeout(std::time::Duration::from_secs(3));
    stdin.write_all(b"delayed context\n").unwrap();
    drop(stdin);
    let output = cli.wait_with_output().unwrap();
    let rest = read.join().unwrap();
    assert_eq!(
        notice.unwrap(),
        "Waiting for standard input to close before sending the prompt.\n"
    );
    assert!(output.status.success(), "{rest}");
    let start: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("start.json")).unwrap()).unwrap();
    assert_eq!(
        start["params"]["consigne"],
        "review this\n\n<stdin>\ndelayed context\n</stdin>"
    );
}

#[test]
fn help_after_print_is_prompt_text_and_help_before_print_is_usage() {
    let dir = tempfile::tempdir().unwrap();
    let output = print_cli(dir.path())
        .args(["dis", "-h", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let start: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("start.json")).unwrap()).unwrap();
    assert_eq!(start["params"]["consigne"], "dis -h --help");
    for args in [&["-h"][..], &["-h", "-p", "dis"][..]] {
        let output = cli_with_daemon(dir.path()).args(args).output().unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout)
            .unwrap()
            .contains("Open an interactive session"));
    }
}

#[test]
fn print_failures_have_a_diagnostic_and_one_final_json_result() {
    use serde_json::Value;
    for (prompt, english, french) in [
        (
            "daemon disconnected",
            "the orcharness-kerneld daemon stopped",
            "le daemon orcharness-kerneld s’est arrêté",
        ),
        ("task failed", "fixture failed", "fixture failed"),
        ("task closed", "the task failed", "la tâche a échoué"),
        (
            "refused start",
            "fixture refused start",
            "fixture refused start",
        ),
        (
            "refused answer",
            "fixture refused answer",
            "fixture refused answer",
        ),
        (
            "never ends",
            "the turn took too long",
            "le tour a pris trop de temps",
        ),
    ] {
        for (format, lang, prefix, expected) in [
            ("--json", "en", "error: ", english),
            ("--json-stream", "fr", "erreur : ", french),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let output = print_cli(dir.path())
                .args([format, "--lang", lang, "--timeout", "1", prompt])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            let said = String::from_utf8_lossy(&output.stderr);
            assert!(said.contains(&format!("{prefix}{expected}")), "{said}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let values: Vec<Value> = stdout
                .lines()
                .map(|line| serde_json::from_str(line).expect("one complete JSON object per line"))
                .collect();
            let answer = values.last().unwrap();
            assert_eq!(answer["isError"], true, "{answer}");
            assert_eq!(answer["error"], expected);
            if format == "--json" {
                assert_eq!(values.len(), 1);
            } else {
                assert_eq!(answer["type"], "result");
                assert_eq!(values.iter().filter(|v| v["type"] == "result").count(), 1);
            }
            assert_eq!(dir.path().join("stop.log").exists(), prompt == "never ends");
            if prompt == "refused start" {
                assert!(!dir.path().join("close.log").exists());
            }
        }
    }
}

#[test]
fn print_handles_its_own_and_worker_requests_without_answering_a_foreign_session() {
    use serde_json::{json, Value};
    let dir = tempfile::tempdir().unwrap();
    let output = print_cli(dir.path())
        .args(["--json-stream", "mixed requests"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let read = |file| -> Vec<Value> {
        std::fs::read_to_string(dir.path().join(file))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let cards = read("answer.log");
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert_eq!(cards[0]["params"]["cardId"], "worker");
    assert_eq!(cards[0]["params"]["decision"], "deny");
    let questions = read("question.log");
    let answered: Vec<_> = questions
        .iter()
        .map(|question| &question["params"])
        .collect();
    assert_eq!(
        answered,
        [
            &json!({"questionId": "worker-question", "answers": {}}),
            &json!({"questionId": "q", "answers": {}}),
        ]
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("foreign-question"));
}

#[test]
fn grok_doctor_and_print_use_the_same_account_destination() {
    use serde_json::Value;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("grok-provider");
    let read = |file: &str| -> Value {
        serde_json::from_slice(&std::fs::read(dir.path().join(file)).unwrap()).unwrap()
    };
    std::fs::write(&marker, "borrowed").unwrap();
    for (language, expected) in [
        ("en", "signed in via the Grok CLI"),
        ("fr", "connecté via le CLI Grok"),
    ] {
        let doctor = cli_with_daemon(dir.path())
            .args(["--lang", language, "doctor"])
            .output()
            .unwrap();
        assert!(doctor.status.success(), "{doctor:?}");
        let report = String::from_utf8_lossy(&doctor.stdout);
        assert!(report.contains(expected), "{report}");
    }
    let models = std::fs::read_to_string(dir.path().join("grok-models.log")).unwrap();
    for line in models.lines() {
        let params: Value = serde_json::from_str(line).unwrap();
        assert_eq!(params["params"]["instance"], "grok-cli");
    }
    for (account, borrowed) in [("borrowed", true), ("managed", false)] {
        std::fs::write(&marker, account).unwrap();
        let printed = print_cli(dir.path())
            .args(["--engine", "grok", "fixture prompt"])
            .output()
            .unwrap();
        assert!(printed.status.success(), "{printed:?}");
        let start = read("start.json");
        assert_eq!(start["params"]["engine"], "grok");
        if borrowed {
            assert_eq!(start["params"]["instance"], "grok-cli");
        } else {
            assert!(start["params"].get("instance").is_none());
        }
    }
    std::fs::write(&marker, "borrowed").unwrap();
    let resumed = print_cli(dir.path())
        .args(["-s", "previous-grok", "resume fixture"])
        .output()
        .unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    let resume = read("start.json");
    assert_eq!(resume["method"], "harness_resume");
    assert_eq!(resume["params"]["account"], "named");
    assert_eq!(resume["params"]["instance"], "grok-named");
    assert_eq!(resume["params"]["engine"], "grok");
}

#[test]
fn print_resume_uses_the_saved_engine_account_and_instance() {
    use serde_json::Value;
    for args in [&["-s", "previous-codex"][..], &["-c"][..]] {
        let dir = tempfile::tempdir().unwrap();
        let output = print_cli(dir.path())
            .args(args)
            .args(["--engine", "test", "--json", "continue"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let start: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("start.json")).unwrap()).unwrap();
        assert_eq!(start["method"], "harness_resume");
        assert_eq!(start["params"]["taskId"], "previous-codex");
        assert_eq!(start["params"]["engine"], "codex");
        assert_eq!(start["params"]["account"], "current-account");
        assert_eq!(start["params"]["instance"], "fixture-instance");
    }
    for (language, message) in [
        ("en", "no session missing in the journal"),
        ("fr", "aucune session missing dans le journal"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let output = print_cli(dir.path())
            .args(["--lang", language, "-s", "missing", "continue"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains(message), "{said}");
        assert!(!dir.path().join("start.json").exists());
    }
}

#[test]
fn cd_applies_to_a_new_turn_and_to_the_latest_session_lookup() {
    use serde_json::Value;
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("another folder");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(dir.path().join("resume-repo"), work.to_str().unwrap()).unwrap();
    let read = || -> Value {
        serde_json::from_slice(&std::fs::read(dir.path().join("start.json")).unwrap()).unwrap()
    };
    let output = print_cli(dir.path())
        .args(["--cd", "another folder", "new turn"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(read()["params"]["repo"], work.to_str().unwrap());
    let output = print_cli(dir.path())
        .args(["-c", "--cd", "another folder", "continue"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(read()["method"], "harness_resume");
    assert_eq!(read()["params"]["taskId"], "previous-codex");
    for (lang, expected) in [
        ("en", "could not enter working folder nowhere"),
        (
            "fr",
            "impossible d’entrer dans le dossier de travail nowhere",
        ),
    ] {
        let output = print_cli(dir.path())
            .args(["--lang", lang, "--cd", "nowhere", "never sent"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains(expected), "{said}");
        assert_eq!(read()["params"]["consigne"], "continue");
    }
}

#[test]
fn print_passes_extra_directories_and_turn_limits_only_to_a_capable_daemon() {
    use serde_json::{json, Value};
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("working");
    std::fs::create_dir(&work).unwrap();
    let output = print_cli(dir.path())
        .args([
            "--cd",
            "working",
            "--add-dir",
            "folder not inspected",
            "--add-dir",
            "/another-folder",
            "--max-cost",
            "1.25",
            "--max-steps",
            "4",
            "--json",
            "new turn",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = dir.path().join("start.json");
    let read = || -> Value { serde_json::from_slice(&std::fs::read(&log).unwrap()).unwrap() };
    let start = read();
    assert_eq!(
        start["params"]["extraDirectories"],
        json!([work.join("folder not inspected"), "/another-folder",])
    );
    assert_eq!(start["params"]["maxCostUsd"], 1.25);
    assert_eq!(start["params"]["maxSteps"], 4);

    let output = print_cli(dir.path())
        .args([
            "-s",
            "previous-codex",
            "--max-cost",
            "2",
            "--max-steps",
            "5",
            "--json",
            "turn cap reached",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let resumed = read();
    assert_eq!(resumed["method"], "harness_resume");
    assert_eq!(resumed["params"]["maxCostUsd"], 2.0);
    assert_eq!(resumed["params"]["maxSteps"], 5);
    let failure: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(failure["isError"], true);
    assert_eq!(failure["error"], "fixture step cap reached");

    let output = print_cli(dir.path())
        .args(["--add-dir", "denied", "--json", "refused grants"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let failure: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(failure["isError"], true);
    assert_eq!(failure["error"], "fixture refused extra directories");
    std::fs::remove_file(&log).unwrap();

    for (marker, option, argument, capability) in [
        (
            "no-extra-directories",
            "--add-dir",
            "extra",
            "extraDirectoriesProtocol",
        ),
        ("no-turn-limits", "--max-cost", "1", "turnLimitsProtocol"),
    ] {
        std::fs::write(dir.path().join(marker), []).unwrap();
        let output = print_cli(dir.path())
            .args([option, argument, "--json-stream", "not sent"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let failure: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(failure["type"], "result");
        assert_eq!(failure["isError"], true);
        assert!(failure["error"].as_str().unwrap().contains(capability));
        assert!(!log.exists());
    }

    for args in [
        &["--max-cost", "NaN"][..],
        &["--max-cost", "inf"][..],
        &["--max-cost", "-1"][..],
        &["--max-steps", "0"][..],
        &["--max-steps", "1.5"][..],
        &["-c", "--add-dir", "extra"][..],
    ] {
        let output = print_cli(dir.path())
            .args(args)
            .arg("not sent")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(!log.exists());
    }
}

#[test]
fn print_attaches_images_and_refuses_unsupported_inputs_before_the_turn() {
    use serde_json::Value;
    let dir = tempfile::tempdir().unwrap();
    image::RgbImage::new(3180, 8)
        .save(dir.path().join("wide.png"))
        .unwrap();
    image::RgbaImage::new(4, 4)
        .save(dir.path().join("small.png"))
        .unwrap();
    std::fs::write(dir.path().join("invalid.png"), b"plain text").unwrap();
    std::fs::write(dir.path().join("unsupported.txt"), b"plain text").unwrap();
    let output = print_cli(dir.path())
        .args(["describe", "-i", "wide.png", "--image", "small.png"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let path = dir.path().join("start.json");
    let start: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let images = start["params"]["images"].as_array().unwrap();
    assert_eq!(images.len(), 2);
    for (image, name, prefix) in [
        (&images[0], "image-1.jpg", "data:image/jpeg;base64,"),
        (&images[1], "image-2.png", "data:image/png;base64,"),
    ] {
        assert_eq!(image["name"], name);
        assert!(image["content"].as_str().unwrap().starts_with(prefix));
    }

    std::fs::remove_file(&path).unwrap();
    for (file, message) in [
        ("absent.png", "image #1 unreadable"),
        ("invalid.png", "unsupported or invalid image: invalid.png"),
        (
            "unsupported.txt",
            "unsupported or invalid image: unsupported.txt",
        ),
    ] {
        let output = print_cli(dir.path())
            .args(["describe", "-i", file])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(message));
        assert!(!path.exists());
    }
    let output = print_cli(dir.path())
        .arg("describe")
        .args(["-i", "small.png"].repeat(11))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("11 images in one message"));
    assert!(!path.exists());
}

#[test]
fn session_archive_and_delete_use_the_durable_id_and_require_consent_for_deletion() {
    use serde_json::{json, Value};
    let dir = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| cli_with_daemon(dir.path()).args(args).output().unwrap();
    let list = |args: &[&str]| {
        let output = cli(args);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let expected = json!({
        "id": "previous-codex", "folder": dir.path(), "title": "Fixture", "status": "closed",
        "archived": false, "updatedAtMs": 1700,
    });
    assert_eq!(list(&["sessions", "list", "--json"]), json!([expected]));
    let output = cli(&["sessions", "archive", "previous-codex"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(list(&["sessions", "list", "--json"]), json!([]));
    let mut archived = expected.clone();
    archived["archived"] = json!(true);
    assert_eq!(
        list(&["sessions", "list", "--archived", "--json"]),
        json!([archived])
    );

    let latest = cli(&["-c", "-p", "continue"]);
    assert_eq!(latest.status.code(), Some(1), "{latest:?}");
    assert!(!dir.path().join("start.json").exists());
    let exact = cli(&["-s", "previous-codex", "-p", "continue"]);
    assert!(exact.status.success(), "{exact:?}");
    let output = cli(&["sessions", "unarchive", "previous-codex"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(list(&["sessions", "list", "--json"]), json!([expected]));

    let refused = cli(&["sessions", "delete", "previous-codex"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("needs confirmation in a terminal"));
    let mutations = dir.path().join("mutations.log");
    assert!(!std::fs::read_to_string(&mutations)
        .unwrap()
        .contains("harness_delete"));
    let deleted = cli(&["sessions", "delete", "previous-codex", "--yes"]);
    assert!(deleted.status.success(), "{deleted:?}");
    let raw = std::fs::read_to_string(&mutations).unwrap();
    let request: Value = serde_json::from_str(raw.lines().last().unwrap()).unwrap();
    assert_eq!(request["method"], "harness_delete");
    assert_eq!(request["params"]["taskId"], "previous-codex");
    for (lang, expected) in [
        ("en", "unknown session: missing"),
        ("fr", "session inconnue : missing"),
    ] {
        let output = cli(&["--lang", lang, "sessions", "archive", "missing"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
}

#[test]
fn print_archives_the_task_after_closing_it_on_success_or_failure() {
    use serde_json::Value;
    for (prompt, code) in [("ok", 0), ("task failed", 1)] {
        let dir = tempfile::tempdir().unwrap();
        let output = print_cli(dir.path())
            .args(["--archived", "--json", prompt])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        let raw = std::fs::read_to_string(dir.path().join("mutations.log")).unwrap();
        let mutations: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(mutations.len(), 2);
        assert_eq!(mutations[0]["method"], "harness_close");
        assert_eq!(mutations[1]["method"], "harness_session_archive_set");
        assert_eq!(mutations[1]["params"]["archived"], true);
        assert_eq!(mutations[1]["params"]["taskId"], answer["taskId"]);
    }
}

#[test]
fn fork_print_continues_the_copy_without_sending_a_turn_to_the_source() {
    use serde_json::Value;
    for args in [&["-s", "previous-codex"][..], &["-c"][..]] {
        let dir = tempfile::tempdir().unwrap();
        let output = print_cli(dir.path())
            .args(args)
            .args(["--fork", "--json", "try a continuation"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let read = |file| -> Value {
            serde_json::from_slice(&std::fs::read(dir.path().join(file)).unwrap()).unwrap()
        };
        let fork = read("fork.json");
        assert_eq!(fork["params"]["taskId"], "previous-codex");
        assert_eq!(fork["params"]["checkpoint"], "7");
        let id = fork["params"]["forkId"].as_str().unwrap();
        assert_ne!(id, "previous-codex");
        let resumed = read("start.json");
        assert_eq!(resumed["method"], "harness_resume");
        assert_eq!(resumed["params"]["taskId"], id);
        assert_eq!(resumed["params"]["account"], "current-account");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["taskId"], id);
        let closed = std::fs::read_to_string(dir.path().join("close.log")).unwrap();
        assert!(
            closed.contains(id) && !closed.contains("previous-codex"),
            "{closed}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let invalid = print_cli(dir.path())
        .args(["--fork", "hello"])
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(2), "{invalid:?}");
    assert!(String::from_utf8_lossy(&invalid.stderr)
        .contains("--fork requires --continue or --session"));
    std::fs::write(dir.path().join("no-checkpoint"), []).unwrap();
    let unavailable = print_cli(dir.path())
        .args(["-c", "--fork", "hello"])
        .output()
        .unwrap();
    assert_eq!(unavailable.status.code(), Some(1), "{unavailable:?}");
    assert!(String::from_utf8_lossy(&unavailable.stderr).contains("no checkpoint to fork"));
    assert!(!dir.path().join("fork.json").exists());
    assert!(!dir.path().join("start.json").exists());
}

#[test]
fn status_and_call_emit_json_and_bad_commands_do_not_contact_the_daemon() {
    use serde_json::{json, Value};
    let dir = tempfile::tempdir().unwrap();
    let output = cli_with_daemon(dir.path())
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["rpcProtocol"], orcharness_rpc::PROTOCOL_VERSION);

    for (args, value) in [
        (&["call", "fixture_echo"][..], Value::Null),
        (
            &["call", "fixture_echo", r#"{"x":[1]}"#][..],
            json!({"x": [1]}),
        ),
    ] {
        let output = cli_with_daemon(dir.path()).args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            value
        );
    }
    let call = dir.path().join("call.json");
    std::fs::remove_file(&call).unwrap();
    let output = cli_with_daemon(dir.path())
        .args(["call", "fixture_echo", "not json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("params:"));
    assert!(!call.exists());
    for args in [
        &["sessions", "unknown-subcommand"][..],
        &["call", "fixture_echo", "null", "extra"][..],
    ] {
        let output = cli_with_daemon(dir.path()).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("orcli <command>"));
        assert!(!call.exists());
    }
}

#[test]
fn status_and_doctor_read_local_update_metadata_without_running_curl() {
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("managed");
    std::fs::create_dir_all(home.join("harness")).unwrap();
    std::fs::create_dir(home.join("updates")).unwrap();
    std::fs::write(
        home.join("config.json"),
        br#"{"updates":{"channel":"latest"}}"#,
    )
    .unwrap();
    std::fs::write(home.join("harness/current"), "2.0.0+0000001\n").unwrap();
    let cli_source = "file:///missing/cli.json";
    let assets = "file:///missing/{tag}";
    let harness_source = "file:///missing/harness.json";
    let protocol = orcharness_rpc::PROTOCOL_VERSION;
    let key = Sha256::digest(format!(
        "{cli_source}\0{assets}\0{harness_source}\0{protocol}"
    ));
    let key: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let target = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        _ => return,
    };
    let cache = home
        .join("updates")
        .join(format!("{target}-latest-{key}.json"));
    let data = json!({
        "attempted_at": 123,
        "checked_at": 123,
        "available": {"orcli":"8.0.0-beta.3", "harness":"3.0.0-beta.2+1234567"},
    });
    std::fs::write(&cache, data.to_string()).unwrap();

    let curl = dir.path().join("curl");
    std::fs::write(
        &curl,
        "#!/bin/sh
touch \"$ORCLI_CURL_PROBE\"
exit 88
",
    )
    .unwrap();
    std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(dir.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    for command in ["status", "doctor"] {
        let output = cli_with_daemon(dir.path())
            .args([command, "--json", "--data"])
            .arg(dir.path().join("data"))
            .env("ORCLI_HOME", &home)
            .env("ORCLI_RELEASES_LATEST", cli_source)
            .env("ORCLI_RELEASE_URL", assets)
            .env("ORCLI_HARNESS_RELEASES", harness_source)
            .env("ORCLI_CURL_PROBE", dir.path().join("curl-ran"))
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            report["updates"],
            json!({
                "channel": "latest",
                "orcliInstalled": env!("CARGO_PKG_VERSION"),
                "harnessInstalled": "2.0.0+0000001",
                "orcliAvailable": "8.0.0-beta.3",
                "harnessAvailable": "3.0.0-beta.2+1234567",
                "checkedAt": 123,
            })
        );
    }
    assert!(!dir.path().join("curl-ran").exists());
    assert_eq!(std::fs::read_to_string(cache).unwrap(), data.to_string());
}

#[test]
fn installation_location_falls_back_from_empty_variables_and_harness_flag_wins() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("user");
    let xdg = dir.path().join("app-data");
    let expected = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/orcli")
    } else {
        xdg.join("orcli")
    };
    std::fs::create_dir_all(&expected).unwrap();
    let fixture = dir.path().join("fixture");
    std::fs::create_dir(&fixture).unwrap();
    let _fixture = cli_with_daemon(&fixture);
    let program = fixture.join("harness");
    serve(&expected.join("data"), &program);
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_orcli"));
        command
            .args(["status", "--json"])
            .env("ORCLI_LANG", "en")
            .env("ORCLI_HOME", "")
            .env("HOME", &home)
            .env("XDG_DATA_HOME", &xdg)
            .env_remove("ORCLI_PROFILE")
            .env_remove("ORCLI_DEBUG");
        command
    };
    let selected = cli()
        .env("ORCLI_HARNESS", "/missing-harness")
        .arg("--harness")
        .arg(&program)
        .output()
        .unwrap();
    assert!(selected.status.success(), "{selected:?}");
    let selected: serde_json::Value = serde_json::from_slice(&selected.stdout).unwrap();
    assert_eq!(selected["rpcProtocol"], orcharness_rpc::PROTOCOL_VERSION);

    let package_root = expected.join("harness");
    let package = package_root.join("fixture");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::copy(&program, package.join("daemon")).unwrap();
    std::fs::write(package_root.join("current"), "fixture\n").unwrap();
    std::fs::write(
        package.join("harness.json"),
        serde_json::json!({
            "version": "fixture",
            "rpcProtocol": orcharness_rpc::PROTOCOL_VERSION,
            "launch": { "program": "daemon" }
        })
        .to_string(),
    )
    .unwrap();
    let fallback = cli().env("ORCLI_HARNESS", "").output().unwrap();
    assert!(fallback.status.success(), "{fallback:?}");
}

#[test]
fn missing_installation_folder_has_a_localized_error() {
    for (lang, expected) in [
        ("en", "orcli folder not found: set ORCLI_HOME"),
        ("fr", "dossier de orcli introuvable : définis ORCLI_HOME"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_orcli"))
            .arg("status")
            .env("ORCLI_LANG", lang)
            .env_remove("ORCLI_HOME")
            .env_remove("ORCLI_HARNESS")
            .env_remove("HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("ORCLI_PROFILE")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
}

/// A text the engine commits without streaming it, after one it streamed, is written too,
/// and the streamed one is not written twice. Each message starts a paragraph (09/12/2026:
/// they were written end to end).
#[test]
fn a_text_committed_without_a_stream_follows_a_streamed_one() {
    let dir = tempfile::tempdir().unwrap();
    let answer = dir.path().join("answer.txt");
    let run = |args: &[&str]| {
        let output = print_cli(dir.path())
            .args(args)
            .arg("committed last")
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(
        run(&["-o", answer.to_str().unwrap()]),
        "bonjour\n\nréponse finale\n"
    );
    assert_eq!(std::fs::read_to_string(&answer).unwrap(), "réponse finale");
    let object: serde_json::Value = serde_json::from_str(&run(&["--json"])).unwrap();
    assert_eq!(object["result"], "bonjour\n\nréponse finale");
    let texts: Vec<String> = run(&["--json-stream"])
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["type"] == "text")
        .map(|event| event["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(texts, ["bonjour\n", "\nréponse finale"]);
}

#[test]
fn json_stream_writes_only_live_json_lines_and_the_same_result_as_json() {
    use serde_json::{json, Value};
    let dir = tempfile::tempdir().unwrap();
    let output = print_cli(dir.path())
        .args(["--json-stream", "Salut"])
        .output()
        .unwrap();
    let lines = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let events: Vec<Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 5);
    assert_eq!(events[0], json!({ "type": "text", "text": "bonjour\n" }));
    assert_eq!(
        events[1],
        json!({ "type": "tool", "id": "step", "name": "read", "target": "README.md", "status": "running" })
    );
    assert_eq!(events[2]["type"], "question");
    assert_eq!(events[2]["status"], "skipped");
    assert_eq!(
        events[2]["question"]["questions"][0]["question"],
        "Continuer ?"
    );
    assert_eq!(
        events[3],
        json!({ "type": "tool", "id": "step", "name": "read", "target": "README.md", "status": "ok" })
    );
    assert_eq!(events[4]["type"], "result");
    assert_eq!(events[4]["result"], "bonjour\n");
    let output = print_cli(dir.path())
        .args(["--json", "Salut"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let final_object: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut streamed = events[4].as_object().unwrap().clone();
    streamed.remove("type");
    streamed.insert("durationMs".into(), final_object["durationMs"].clone());
    streamed.insert("taskId".into(), final_object["taskId"].clone());
    assert_eq!(Value::Object(streamed), final_object);
}

const VERDICT_SCHEMA: &str = r#"{
    "type": "object", "additionalProperties": false, "required": ["verdict", "findings"],
    "properties": {"verdict": {"type": "string"}, "findings": {"type": "array", "items": {"type": "string"}}}
}"#;

#[test]
fn schema_output_uses_the_validated_object_for_text_json_stream_and_file() {
    use serde_json::{json, Value};
    let dir = tempfile::tempdir().unwrap();
    let schema: Value = serde_json::from_str(VERDICT_SCHEMA).unwrap();
    std::fs::write(dir.path().join("verdict.json"), VERDICT_SCHEMA).unwrap();
    for (flags, length, method) in [
        (&["--engine", "codex"][..], 12, "harness_start"),
        (
            &["--json", "--session", "previous-codex"][..],
            5_000,
            "harness_resume",
        ),
        (
            &["--json-stream", "--engine", "codex"][..],
            12,
            "harness_start",
        ),
    ] {
        let expected = json!({"verdict": "pass", "findings": ["x".repeat(length)]});
        let text = expected.to_string();
        let entries = json!([{
            "role": "assistant", "content": [{"type": "text", "text": text}]
        }]);
        std::fs::write(dir.path().join("schema-entries.json"), entries.to_string()).unwrap();
        let mut payload = json!({"text": text, "source": "outputSchema", "final": true});
        let serialized = payload.to_string();
        if serialized.len() > 4096 {
            payload = json!({"truncated": &serialized[..4096]});
        }
        let journal = json!([
            {"seq": 16, "turn": 2, "kind": "turn.finished"},
            {"seq": 15, "turn": 2, "kind": "engine.message", "payload": payload},
        ]);
        std::fs::write(dir.path().join("schema-journal.json"), journal.to_string()).unwrap();
        let output = print_cli(dir.path())
            .args(flags)
            .args([
                "review this",
                "--output-schema",
                "verdict.json",
                "-o",
                "answer.json",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let wire: Value = serde_json::from_slice(&output.stdout).unwrap();
        if flags[0] == "--engine" {
            assert_eq!(wire, expected);
        } else {
            assert_eq!(wire["result"], expected);
            assert_eq!(wire["isError"], false);
            if flags[0] == "--json-stream" {
                assert_eq!(wire["type"], "result");
            }
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("answer.json")).unwrap(),
            text
        );
        let start = std::fs::read(dir.path().join("start.json")).unwrap();
        let start: Value = serde_json::from_slice(&start).unwrap();
        assert_eq!(start["method"], method);
        assert_eq!(start["params"]["engine"], "codex");
        assert_eq!(start["params"]["outputSchema"], schema);
    }
}

#[test]
fn schema_output_rejects_bad_files_before_connecting() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("broken.json"), "{").unwrap();
    std::fs::write(dir.path().join("null.json"), "null").unwrap();
    for (file, message) in [
        ("absent.json", "could not read"),
        ("broken.json", "invalid JSON"),
        ("null.json", "must contain a JSON object"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_orcli"))
            .current_dir(dir.path())
            .env("ORCLI_HOME", dir.path())
            .env("ORCLI_LANG", "en")
            .env_remove("ORCLI_PROFILE")
            .args([
                "--harness",
                "absent-daemon",
                "-p",
                "review this",
                "--output-schema",
                file,
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(file) && error.contains(message), "{error}");
    }
    assert!(!dir.path().join("data").exists());
}

#[test]
fn schema_output_checks_support_and_schema_before_admission() {
    let dir = tempfile::tempdir().unwrap();
    let schema = dir.path().join("verdict.json");
    let run = |options: &[&str], message: &str| {
        let output = print_cli(dir.path())
            .args(["review this", "--output-schema", "verdict.json"])
            .args(options)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(message), "{error}");
        assert!(!dir.path().join("schema-admitted").exists());
    };
    std::fs::write(&schema, VERDICT_SCHEMA).unwrap();
    run(&["--engine", "claude"], "requires Codex");
    let old_daemon = dir.path().join("no-schema-protocol");
    std::fs::write(&old_daemon, "").unwrap();
    run(
        &["--engine", "codex"],
        "requires a Kernel harness with outputSchemaProtocol 1",
    );
    assert!(!dir.path().join("start.json").exists());
    std::fs::remove_file(old_daemon).unwrap();
    run(
        &["--engine", "codex", "--mode", "plan"],
        "unavailable in Plan mode",
    );
    std::fs::write(&schema, r#"{"type":"object"}"#).unwrap();
    run(
        &["--engine", "codex"],
        "object schemas require a properties object",
    );
}

#[test]
fn schema_output_fails_a_malformed_reply_without_writing_the_answer_file() {
    use serde_json::{json, Value};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("verdict.json"), VERDICT_SCHEMA).unwrap();
    std::fs::write(dir.path().join("schema-entries.json"), "[]").unwrap();
    let answer = dir.path().join("answer.json");
    std::fs::write(&answer, "previous answer").unwrap();
    let error = "Structured final response is not valid JSON (line 1, column 2)";
    let journal = json!([
        {"seq": 16, "turn": 2, "kind": "turn.failed", "payload": {"error": error}},
        {"seq": 15, "turn": 1, "kind": "engine.message", "payload": {
            "text": "{}", "source": "outputSchema", "final": true
        }},
    ]);
    std::fs::write(dir.path().join("schema-journal.json"), journal.to_string()).unwrap();
    let output = print_cli(dir.path())
        .args([
            "review this",
            "--engine",
            "codex",
            "--output-schema",
            "verdict.json",
        ])
        .args(["--json-stream", "-o", "answer.json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let wire: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(wire["type"], "result");
    assert_eq!(wire["isError"], true);
    assert_eq!(wire["result"], Value::Null);
    assert_eq!(wire["error"], error);
    assert_eq!(std::fs::read_to_string(answer).unwrap(), "previous answer");
}

/// `orcli --help | head -0`: the pipe is gone before the usage is written, and
/// orcli ends quietly rather than with a panic.
#[test]
fn a_pipe_closed_early_ends_orcli_quietly() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_orcli"))
        .arg("--help")
        .env("ORCLI_HOME", dir.path())
        .env_remove("ORCLI_PROFILE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(!said.contains("panicked"), "{said}");
    assert!(output.status.success(), "{:?}", output.status);
}

/// An argument that is not UTF-8 is refused by name, with the usage's exit code.
#[test]
fn an_argument_that_is_not_utf8_is_refused_without_a_panic() {
    use std::os::unix::ffi::OsStrExt;
    for (lang, args, expected) in [
        ("en", &[][..], "is not valid UTF-8"),
        ("fr", &[][..], "n’est pas de l’UTF-8 valide"),
        ("en", &["--lang", "fr"][..], "n’est pas de l’UTF-8 valide"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_orcli"))
            .arg(std::ffi::OsStr::from_bytes(b"r\xffx"))
            .args(args)
            .env("ORCLI_LANG", lang)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(!said.contains("panicked"), "{said}");
        assert!(said.contains(expected), "{said}");
        assert_eq!(output.status.code(), Some(2));
    }
}

/// `mcp add`: what follows `--` is the server's command, even words that are orcli's
/// options (`--lang`, `--profile`, `--help`): no pre-pass of the entry reads them.
#[test]
fn mcp_add_keeps_orcli_options_after_the_double_dash_for_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let output = cli_with_daemon(dir.path())
        .args([
            "mcp",
            "add",
            "srv",
            "--",
            "tool",
            "--lang",
            "de",
            "--profile",
            "p",
            "--help",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout, "MCP server \"srv\" added to /data/mcp.json\n");
    let sent = std::fs::read_to_string(dir.path().join("mcp_add.json")).unwrap();
    assert!(
        sent.contains(r#""command":["tool","--lang","de","--profile","p","--help"]"#),
        "{sent}"
    );
}

#[test]
fn mcp_cli_actions_reach_the_daemon_and_propagate_failures() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        cli_with_daemon(dir.path())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    for action in ["remove", "enable", "disable", "test"] {
        let output = run(&["mcp", action, "srv"]);
        assert!(
            output.status.success(),
            "{action}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if action == "test" {
            assert!(String::from_utf8_lossy(&output.stdout).contains("search"));
        }
    }
    let log = std::fs::read_to_string(dir.path().join("mcp_calls.log")).unwrap();
    let calls = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(calls[0]["method"], "harness_mcp_remove");
    assert_eq!(calls[1]["method"], "harness_mcp_enable");
    assert_eq!(
        calls[1]["params"],
        json!({ "name": "srv", "enabled": true })
    );
    assert_eq!(calls[2]["method"], "harness_mcp_enable");
    assert_eq!(
        calls[2]["params"],
        json!({ "name": "srv", "enabled": false })
    );
    assert_eq!(calls[3]["method"], "harness_mcp_probe");
    assert_eq!(calls[3]["params"], json!({ "name": "srv" }));
    for (action, name, reason) in [
        ("remove", "absent", "no server absent"),
        ("test", "failing", "synthetic probe refused"),
    ] {
        let output = run(&["mcp", action, name]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
    }
}

#[test]
fn mcp_remote_add_and_lists_only_print_credential_names() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        cli_with_daemon(dir.path())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    std::fs::write(dir.path().join("mcp_fixture.json"), json!({
        "file": "/data/mcp.json",
        "servers": [{
            "name": "srv", "transport": "http", "source": "user", "target": "https://example.test/mcp",
            "status": { "status": "pending" }, "headers": ["Authorization"], "env": ["API_KEY"],
        }],
    }).to_string()).unwrap();
    let added = run(&[
        "mcp",
        "add",
        "srv",
        "--url",
        "https://example.test/mcp",
        "--header",
        "Authorization=fake-header-value",
    ]);
    assert!(added.status.success());
    let sent: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("mcp_add.json")).unwrap())
            .unwrap();
    assert_eq!(sent["params"]["config"]["type"], "remote");
    assert_eq!(
        sent["params"]["config"]["headers"]["Authorization"],
        "fake-header-value"
    );
    let local = run(&[
        "mcp",
        "add",
        "srv",
        "--env",
        "API_KEY=fake-env-value",
        "--",
        "synthetic-tool",
    ]);
    assert!(local.status.success());
    let sent: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("mcp_add.json")).unwrap())
            .unwrap();
    assert_eq!(
        sent["params"]["config"]["environment"]["API_KEY"],
        "fake-env-value"
    );
    for output in [
        added,
        local,
        run(&["mcp", "list"]),
        run(&["mcp", "list", "--json"]),
    ] {
        assert!(output.status.success());
        let shown = String::from_utf8_lossy(&output.stdout);
        assert!(shown.contains("srv"));
        let error = String::from_utf8_lossy(&output.stderr);
        for value in ["fake-header-value", "fake-env-value"] {
            assert!(!shown.contains(value) && !error.contains(value));
        }
    }
}

/// `mcp auth` whose output closed (`| head -n 0`) cancels its login before it ends.
#[test]
fn mcp_auth_cancels_its_login_when_its_output_closes() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = cli_with_daemon(dir.path())
        .args(["mcp", "auth", "srv"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let cancelled = std::fs::read_to_string(dir.path().join("cancel.log")).unwrap_or_default();
    assert!(cancelled.contains(r#""login":7"#), "{cancelled}");
    // No `--source`, no `source`: a harness before 0.2.28 refuses a parameter it does not know.
    let login = std::fs::read_to_string(dir.path().join("login.json")).unwrap();
    assert!(!login.contains("source"), "{login}");
}

/// `mcp auth --source` sends the declaration to use as `source` of `harness_mcp_login`.
#[test]
fn mcp_auth_sends_its_source_to_the_login() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = cli_with_daemon(dir.path())
        .args(["mcp", "auth", "both", "--source", "codex"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    child.wait_with_output().unwrap();
    let login = std::fs::read_to_string(dir.path().join("login.json")).unwrap();
    assert!(
        login.contains(r#""params":{"name":"both","source":"codex"}"#),
        "{login}"
    );
}

/// `mcp auth` with a closed standard input asks where its login stands once a second, not
/// in a tight loop; Ctrl+C then cancels the login.
#[test]
fn mcp_auth_polls_once_a_second_without_standard_input_and_ctrl_c_cancels() {
    let dir = tempfile::tempdir().unwrap();
    let child = cli_with_daemon(dir.path())
        .args(["mcp", "auth", "srv"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2500));
    let interrupted = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(interrupted.success());
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("sign-in to srv cancelled"), "{stderr}");
    let asked = std::fs::read_to_string(dir.path().join("status.log")).unwrap_or_default();
    let polls = asked.lines().count();
    assert!((1..=3).contains(&polls), "{polls} polls in 2.5 s");
    let cancelled = std::fs::read_to_string(dir.path().join("cancel.log")).unwrap_or_default();
    assert!(cancelled.contains(r#""login":7"#), "{cancelled}");
}

/// The task id `harness_start` was given, from the call the fake daemon kept.
fn started_task(dir: &Path) -> String {
    let start = std::fs::read(dir.join("start.json")).unwrap();
    let start: serde_json::Value = serde_json::from_slice(&start).unwrap();
    start["params"]["taskId"].as_str().unwrap().to_owned()
}

/// 09/12/2026: a `-p` task stayed open in the daemon, its kernel alive, and `-c` was refused
/// (« la tâche … est encore ouverte »). Its task is closed once the turn ends.
#[test]
fn the_task_is_closed_once_its_turn_ends() {
    let dir = tempfile::tempdir().unwrap();
    let output = print_cli(dir.path()).arg("Salut").output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let closed = std::fs::read_to_string(dir.path().join("close.log")).unwrap();
    assert!(closed.contains(&started_task(dir.path())), "{closed}");
    assert!(!dir.path().join("stop.log").exists());
}

/// 09/12/2026: Ctrl+C ended `-p` at once and left its turn, and the command it ran, working
/// in the daemon. The turn is stopped and its task closed, then orcli exits with 130.
#[test]
fn ctrl_c_stops_the_turn_and_closes_its_task_before_exiting() {
    let dir = tempfile::tempdir().unwrap();
    let child = print_cli(dir.path())
        .arg("never ends")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !dir.path().join("start.json").exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    let interrupted = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(interrupted.success());
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    assert!(
        stderr.contains("interrupted: the turn was stopped"),
        "{stderr}"
    );
    let task = started_task(dir.path());
    let stopped = std::fs::read_to_string(dir.path().join("stop.log")).unwrap();
    assert!(stopped.contains(&task), "{stopped}");
    let closed = std::fs::read_to_string(dir.path().join("close.log")).unwrap();
    assert!(closed.contains(&task), "{closed}");
}

/// 09/12/2026: `-p --placement worktree` said nowhere where its changes were. It names the
/// worktree on stderr and in `--json`; a turn in the folder names none.
#[test]
fn a_worktree_turn_names_its_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let output = print_cli(dir.path())
        .args(["--placement", "worktree", "Salut"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let task = started_task(dir.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "changes stay in the worktree /data/worktrees/{task} (detached from ddbd9d2, no branch)"
        )),
        "{stderr}"
    );
    let output = print_cli(dir.path())
        .args(["--placement", "worktree", "--json", "Salut"])
        .output()
        .unwrap();
    let object: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let task = started_task(dir.path());
    assert_eq!(
        object["worktree"]["path"],
        format!("/data/worktrees/{task}")
    );
    let output = print_cli(dir.path()).arg("Salut").output().unwrap();
    assert!(!String::from_utf8_lossy(&output.stderr).contains("worktree"));
}

/// 09/12/2026: a card `-p` refused (no one to answer) reached the model as "the user refused
/// this request", which then offered to ask again, and the run exited 0 although nothing it
/// asked was done. The refusal carries a note naming print mode, and the run exits with 1.
#[test]
fn a_refused_card_tells_the_model_why_and_fails_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let output = print_cli(dir.path())
        .args(["--json", "asks a card"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("permission refused: command.once (no one to answer"),
        "{stderr}"
    );
    let object: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        object["permissionDenials"],
        serde_json::json!(["command.once"])
    );
    assert_eq!(object["isError"], false);
    let answer: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("answer.log")).unwrap())
            .unwrap();
    assert_eq!(answer["params"]["decision"], "deny");
    let note = answer["params"]["note"].as_str().unwrap();
    assert!(note.contains("print mode (-p)"), "{note}");
    assert!(note.contains("interactive orcli"), "{note}");
}
