//! The trace of `--debug`: every line exchanged with the daemon, appended to
//! `<orcli folder>/debug.log` as one JSON line with its time, its direction and, for an
//! answer, how long its call took. Secrets are masked before anything is written.
use serde_json::{json, Value};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Past this size the trace starts again, the previous one kept as `debug.log.1`.
const ROTATE_AT: u64 = 5 * 1024 * 1024;

/// What stands for a secret in the trace.
const MASKED: &str = "***";

/// The calls whose parameters carry a secret under a name a later harness may change:
/// every text of theirs is masked, the names below aside. An MCP server added holds its
/// headers, environment and command arguments, any of which may be a key; a return address
/// pasted after an OAuth sign-in holds its `code` and `state`.
const SECRET_METHODS: [&str; 6] = [
    "harness_side_question",
    "harness_provider_instance_add",
    "harness_provider_endpoint_add",
    "harness_login_code",
    "harness_mcp_add",
    "harness_mcp_login_paste",
];

/// What the calls above say that is no secret, and tells them apart in a trace: their own
/// parameters of these names only, never a key of the same name deeper (a header named
/// `auth`, a variable named `name`). A number (`login`) is never masked.
const PLAIN_PARAMS: [&str; 6] = ["provider", "driver", "endpoint", "auth", "label", "name"];

pub struct Trace {
    path: PathBuf,
    /// `None` once a write failed: the trace is off, and said so once.
    file: Mutex<Option<File>>,
}

static ACTIVE: OnceLock<Arc<Trace>> = OnceLock::new();

/// Turns the trace on for this run of orcli, on `path`.
pub fn start(path: &Path, header: Value) -> Result<(), String> {
    let trace = Trace::open(path, header)?;
    let _ = ACTIVE.set(Arc::new(trace));
    Ok(())
}

/// The trace of this run, when `--debug` asked for one.
pub fn active() -> Option<Arc<Trace>> {
    ACTIVE.get().cloned()
}

/// Where the trace of this run goes.
pub fn path() -> Option<PathBuf> {
    ACTIVE.get().map(|trace| trace.path.clone())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0)
}

/// Whether a text under this name is a secret, whatever the call.
fn secret_name(name: &str) -> bool {
    // `api_key`, `x-api-key` and `apiKey` are the same name.
    let name: String = name
        .to_lowercase()
        .chars()
        .filter(|ch| !matches!(ch, '_' | '-'))
        .collect();
    [
        "apikey",
        "baseurl",
        "token",
        "secret",
        "password",
        "authorization",
        "privatekey",
        "cookie",
        "devicecode",
        "usercode",
    ]
    .iter()
    .any(|part| name.contains(part))
        || name == "key"
        || name == "code"
}

/// Replaces every secret text of `value`, at any depth. Only texts are: a count of tokens
/// stays a number. `named`: `value` sits under a secret's name, so every text in it is one,
/// in a list or an object too.
fn mask_in(value: &mut Value, named: bool) {
    match value {
        Value::String(text) if named => *text = MASKED.to_owned(),
        Value::Object(fields) => {
            for (name, field) in fields.iter_mut() {
                mask_in(field, named || secret_name(name));
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| mask_in(item, named)),
        _ => {}
    }
}

/// One RPC line without its secrets: a call (`method`, `params`), an answer or an event.
pub fn mask(line: &mut Value) {
    let secret_call = line["method"]
        .as_str()
        .is_some_and(|method| SECRET_METHODS.contains(&method));
    if secret_call {
        if let Some(params) = line.get_mut("params") {
            match params {
                // Every text at any depth (the `config` of an MCP server whole), but the
                // plain parameters of the call itself.
                Value::Object(fields) => {
                    for (name, field) in fields.iter_mut() {
                        mask_in(field, !PLAIN_PARAMS.contains(&name.as_str()));
                    }
                }
                other => mask_in(other, true),
            }
        }
    }
    // harness_read_file returns a whole preview even when the composer asks for a few
    // lines. Keep its metadata without logging contents that the user did not select.
    if let Some(result) = line.get_mut("result").filter(|result| {
        result["path"].is_string()
            && result["binary"].is_boolean()
            && result["truncated"].is_boolean()
            && result["content"].is_string()
    }) {
        result["content"] = json!(MASKED);
    }
    // Login replies carry no method, including a late reply after the caller timed out.
    // The browser URL may be wrapped in an OSC 8 link. The device URL and code travel together.
    if let Some(result) = line.get_mut("result") {
        // A side answer can arrive after its caller timed out and forgot the id.
        if result["answer"].is_string() {
            result["answer"] = json!(MASKED);
        }
        if result
            .as_str()
            .is_some_and(|text| text.contains("https://"))
        {
            *result = json!(MASKED);
        } else if result["url"].is_string() && result["code"].is_string() {
            result["url"] = json!(MASKED);
        }
    }
    // An MCP OAuth sign-in (`harness_mcp_login` and the calls that follow it), told by its
    // shape since an answer does not name its call: its authorization address carries the
    // `state` and the PKCE challenge.
    if let Some(result) = line
        .get_mut("result")
        .filter(|result| result["login"].is_u64() && result["redirectUri"].is_string())
    {
        for key in ["url", "state"] {
            if result[key].is_string() {
                result[key] = json!(MASKED);
            }
        }
    }
    mask_in(line, false);
}

impl Trace {
    /// Opens the trace of a run: appended to what is there, after a first line that says
    /// which orcli ran and how.
    pub fn open(path: &Path, header: Value) -> Result<Self, String> {
        let failed = |e: std::io::Error| {
            let path = path.display();
            trf!("{path}: {e}", "{path} : {e}")
        };
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder).map_err(failed)?;
        }
        // A trace written before, readable by others, becomes the user's alone, before it
        // is kept as `.1` as after.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        if std::fs::metadata(path).is_ok_and(|file| file.len() > ROTATE_AT) {
            let mut kept = path.as_os_str().to_owned();
            kept.push(".1");
            let _ = std::fs::rename(path, kept);
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        // It holds the messages and the answers of the sessions: the user's alone.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path).map_err(failed)?;
        let trace = Self {
            path: path.to_owned(),
            file: Mutex::new(Some(file)),
        };
        trace.write(json!({ "t": now_ms(), "start": header }));
        Ok(trace)
    }

    /// One line sent to (`out`) or received from (`in`) the daemon, as it was on the wire
    /// but for its secrets; a line that is not JSON is kept as text.
    pub fn line(&self, direction: &str, raw: &str, took: Option<Duration>) {
        let line = match serde_json::from_str::<Value>(raw) {
            Ok(mut line) => {
                mask(&mut line);
                line
            }
            Err(_) => Value::String(raw.to_owned()),
        };
        let mut entry = json!({ "t": now_ms(), "dir": direction, "line": line });
        if let Some(took) = took {
            entry["ms"] = json!(took.as_millis() as u64);
        }
        self.write(entry);
    }

    fn write(&self, entry: Value) {
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(open) = file.as_mut() else { return };
        if let Err(error) = writeln!(open, "{entry}") {
            // Never a failed call for a trace: it stops, and says so once.
            let path = self.path.display();
            eprintln!(
                "{}",
                trf!(
                    "trace stopped: {path}: {error}",
                    "trace arrêtée : {path} : {error}"
                )
            );
            *file = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn a_file_preview_keeps_only_its_metadata_in_the_trace() {
        let mut line = json!({
            "id": 1,
            "result": { "path": "notes", "content": "unselected text", "binary": false, "truncated": false }
        });
        mask(&mut line);
        assert_eq!(line["result"]["content"], "***");
        assert_eq!(line["result"]["path"], "notes");
        assert_eq!(line["result"]["binary"], false);
    }

    #[test]
    fn each_line_is_kept_with_its_direction_and_an_answer_with_its_duration() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("deep").join("debug.log");
        let trace = Trace::open(&path, json!({ "orcli": "0.1.0" })).unwrap();
        trace.line(
            "out",
            r#"{"id":1,"method":"harness_engines","params":null}"#,
            None,
        );
        trace.line(
            "in",
            r#"{"id":1,"result":[]}"#,
            Some(Duration::from_millis(42)),
        );
        trace.line("in", "not json", None);
        let written = lines(&path);
        assert_eq!(written[0]["start"]["orcli"], "0.1.0");
        assert_eq!(written[1]["dir"], "out");
        assert_eq!(written[1]["line"]["method"], "harness_engines");
        assert!(written[1].get("ms").is_none());
        assert_eq!(written[2]["ms"], 42);
        assert_eq!(written[2]["line"]["result"], json!([]));
        assert_eq!(written[3]["line"], "not json");
        assert!(written.iter().all(|line| line["t"].as_u64().unwrap() > 0));
        // A second run adds to the first.
        Trace::open(&path, json!({})).unwrap();
        assert_eq!(lines(&path).len(), 5);
    }

    /// However a call spells the name of a secret, its value is masked.
    #[test]
    fn every_spelling_of_a_secret_s_name_is_masked() {
        for name in [
            "api_key",
            "x-api-key",
            "apiKey",
            "privateKey",
            "private_key",
            "device_code",
            "userCode",
            "cookie",
            "Set-Cookie",
            "refresh_token",
            "key",
            "code",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in ["driver", "label", "endpoint", "model", "status"] {
            assert!(!secret_name(name), "{name}");
        }
    }

    #[test]
    fn a_private_side_question_and_even_a_late_answer_stay_out_of_the_trace() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("trace");
        let trace = Trace::open(&path, json!({})).unwrap();
        let query =
            json!({"method":"harness_side_question","params":{"question":"private-ask"},"id":1});
        trace.line("out", &query.to_string(), None);
        for took in [Some(Duration::from_millis(18)), None] {
            trace.line(
                "in",
                r#"{"id":1,"result":{"answer":"private-reply"}}"#,
                took,
            );
        }
        let output = std::fs::read_to_string(path).unwrap();
        assert!(output.contains("harness_side_question"));
        assert!(!output.contains("private-"));
    }

    /// A secret is masked wherever it sits under its name, in a list or in an object; a
    /// number stays, and so does a text under a name that is no secret.
    #[test]
    fn a_secret_inside_a_list_or_an_object_is_masked() {
        let mut line = json!({ "result": {
            "token": ["dummy-secret", ["dummy-secret"]],
            "secret": { "value": "dummy-secret", "tries": 2 },
            "contextTokens": 1200,
            "model": "plain",
        } });
        mask(&mut line);
        assert_eq!(
            line,
            json!({ "result": {
                "token": [MASKED, [MASKED]],
                "secret": { "value": MASKED, "tries": 2 },
                "contextTokens": 1200,
                "model": "plain",
            } })
        );
    }

    /// The trace holds the sessions' messages: only its user reads it, a trace left by an
    /// older orcli included.
    #[cfg(unix)]
    #[test]
    fn the_trace_is_readable_by_its_user_alone() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("debug.log");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
        Trace::open(&path, json!({})).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        // One past the rotation size is kept as `.1`, the user's alone as well.
        std::fs::write(&path, vec![b'x'; ROTATE_AT as usize + 1]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        Trace::open(&path, json!({})).unwrap();
        assert_eq!(mode(&folder.path().join("debug.log.1")), 0o600);
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn custom_provider_credentials_are_masked_in_requests_and_results() {
        let mut add = json!({ "id": 3, "method": "harness_provider_endpoint_add", "params": {
            "label": "Fixture", "baseUrl": "https://provider.example/opaque", "apiKey": "fixture-key",
            "models": [{ "id": "vendor/model" }],
        } });
        mask(&mut add);
        assert_eq!(
            add["params"],
            json!({
                "label": "Fixture", "baseUrl": "***", "apiKey": "***", "models": [{ "id": "***" }],
            })
        );
        let mut instance = json!({ "id": 3, "result": {
            "id": "fixture", "baseUrl": "https://provider.example/opaque"
        } });
        mask(&mut instance);
        assert_eq!(
            instance["result"],
            json!({ "id": "fixture", "baseUrl": "***" })
        );
    }

    #[test]
    fn browser_and_device_authorization_links_never_reach_the_trace() {
        for mut answer in [
            json!({"id":7,"result":"https://auth.openai.com/oauth/authorize?state=synthetic-state"}),
            json!({"id":8,"result":"\u{1b}]8;;https://claude.ai/oauth/authorize?code=synthetic-code\u{7}link"}),
            json!({"id":9,"result":{"url":"https://example.test/device?prompt=synthetic-state","code":"synthetic-code"}}),
        ] {
            mask(&mut answer);
            assert!(!answer.to_string().contains("synthetic-"));
        }
    }

    #[test]
    fn an_api_key_and_a_sign_in_code_never_reach_the_trace() {
        let mut key = json!({ "id": 3, "method": "harness_provider_instance_add", "params": {
            "driver": "openrouter", "label": "OpenRouter", "auth": "api-key",
            "endpoint": "openrouter", "apiKey": "sk-or-v1-secret", "later": "also secret",
        } });
        mask(&mut key);
        assert_eq!(
            key["params"],
            json!({ "driver": "openrouter", "label": "OpenRouter", "auth": "api-key",
                "endpoint": "openrouter", "apiKey": "***", "later": "***" })
        );
        let mut code = json!({ "id": 4, "method": "harness_login_code",
            "params": { "provider": "claude", "code": "abc#def" } });
        mask(&mut code);
        assert_eq!(
            code["params"],
            json!({ "provider": "claude", "code": "***" })
        );
        // Whatever the call, at any depth; a number of tokens is no secret.
        let mut answer = json!({ "id": 5, "result": { "contextTokens": 1200, "email": "a@b.c",
            "accounts": [{ "accessToken": "eyJ", "plan": "max" }] } });
        mask(&mut answer);
        assert_eq!(
            answer["result"],
            json!({ "contextTokens": 1200, "email": "a@b.c",
                "accounts": [{ "accessToken": "***", "plan": "max" }] })
        );
        let text = format!("{key}{code}{answer}");
        assert!(!text.contains("sk-or") && !text.contains("abc#def") && !text.contains("eyJ"));
    }

    /// The lines of an MCP server added and of its OAuth sign-in, as the trace writes them:
    /// no header, environment value or command argument, no pasted return address, no
    /// authorization address.
    #[test]
    fn an_mcp_server_and_its_sign_in_never_reach_the_trace() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("debug.log");
        let trace = Trace::open(&path, json!({})).unwrap();
        let wire = [
            r#"{"id":1,"method":"harness_mcp_add","params":{"name":"web","config":{"type":"remote","url":"https://h/mcp?k=urlsecret","headers":{"X-Session":"hdrsecret","auth":"authhdrsecret","name":"namehdrsecret","type":"typehdrsecret","login":"loginhdrsecret"}}}}"#,
            r#"{"id":2,"method":"harness_mcp_add","params":{"name":"local","config":{"type":"local","command":["tool","--api","argsecret"],"environment":{"PLAIN":"envsecret","auth":"authenvsecret","name":"nameenvsecret","type":"typeenvsecret","login":"loginenvsecret"}}}}"#,
            r#"{"id":3,"result":{"login":7,"server":"web","url":"https://as/authorize?state=statesecret&code_challenge=pkcesecret","redirectUri":"http://127.0.0.1:1/callback","registration":"registered","state":{"status":"waiting"}}}"#,
            r#"{"id":4,"method":"harness_mcp_login_paste","params":{"login":7,"url":"http://127.0.0.1:1/callback?code=codesecret&state=statesecret"}}"#,
        ];
        for line in wire {
            trace.line("out", line, None);
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for secret in [
            "urlsecret",
            "hdrsecret",
            "argsecret",
            "envsecret",
            "statesecret",
            "pkcesecret",
            "codesecret",
            "authhdrsecret",
            "namehdrsecret",
            "typehdrsecret",
            "loginhdrsecret",
            "authenvsecret",
            "nameenvsecret",
            "typeenvsecret",
            "loginenvsecret",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        // What tells the lines apart stays.
        assert!(text.contains(r#""name":"web""#) && text.contains(r#""name":"local""#));
        assert!(text.contains(r#""login":7"#) && text.contains(r#""server":"web""#));
    }

    #[test]
    fn a_trace_too_big_starts_again_beside_the_previous_one() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("debug.log");
        let big = File::create(&path).unwrap();
        big.set_len(ROTATE_AT + 1).unwrap();
        drop(big);
        Trace::open(&path, json!({})).unwrap();
        assert_eq!(lines(&path).len(), 1);
        let kept = std::fs::metadata(folder.path().join("debug.log.1")).unwrap();
        assert_eq!(kept.len(), ROTATE_AT + 1);
    }
}
