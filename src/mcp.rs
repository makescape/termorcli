//! `orcli mcp`: the MCP servers the harness knows, listed, added, signed in and out, as
//! OpenCode's `opencode mcp` does (`packages/cli-rs/crates/cli/src/commands/mcp.rs`); and
//! what the MCP servers panel reads of the harness's answers.
use serde_json::{json, Map, Value};
use std::io::Write;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

/// The sources `harness_mcp_login` and `harness_mcp_logout` take without a task: the
/// declaration to use when Claude's and Codex's own files declare one name differently.
pub const SOURCES: [&str; 4] = ["claude", "codex", "opencode", "user"];

/// Which agents' own servers (`claude`, `codex`) a list keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agents<'a> {
    /// Every agent's: `mcp list`, which has no session.
    All,
    /// Those a task of this engine gets; an engine not resolved yet (`""`) gets none.
    Of(&'a str),
}

/// Whether a listing row is one `agents` keeps, as the harness reads them for a task
/// (`mcp_servers::declared_servers`): an agent's own file only for that agent's engine,
/// never for another (OpenCode's included); OpenCode's global files, the user's and the
/// project's for every engine.
pub fn for_engine(server: &Value, agents: Agents) -> bool {
    match (server["source"].as_str(), agents) {
        (Some(source @ ("claude" | "codex")), Agents::Of(engine)) => source == engine,
        _ => true,
    }
}

/// The management ID supplied by the harness, or a historical row's name.
pub fn reference_of(server: &Value) -> Option<&str> {
    server["id"].as_str().or_else(|| server["name"].as_str())
}

/// The servers of a listing (`harness_mcp_servers`) `agents` keeps ([`for_engine`]) for the folder whose project is `project` (`harness_project_trust`),
/// sorted by name then source: a trusted declaration of the project replaces the user's
/// servers of the same name, one not trusted only fills a name the user's files leave
/// free. With [`Agents::All`], a name Claude's and Codex's files both declare is one row each.
pub fn folder_servers<'a>(
    listing: &'a Value,
    project: Option<&str>,
    agents: Agents,
) -> Vec<&'a Value> {
    let rows = |value: &'a Value| value.as_array().into_iter().flatten();
    let declared = rows(&listing["projects"])
        .filter(|entry| project.is_some() && entry["project"].as_str() == project)
        .flat_map(|entry| rows(&entry["servers"]));
    let mut servers: Vec<&Value> = rows(&listing["servers"])
        .filter(|server| server["name"].is_string() && for_engine(server, agents))
        .collect();
    for server in declared {
        let Some(reference) = reference_of(server) else {
            continue;
        };
        if server["trusted"] != false {
            servers.retain(|known| reference_of(known) != Some(reference));
            servers.push(server);
        } else if !servers
            .iter()
            .any(|known| reference_of(known) == Some(reference))
        {
            servers.push(server);
        }
    }
    servers.sort_by_key(|server| (server["name"].as_str(), server["source"].as_str()));
    servers
}

/// A row's `source` as the `/mcp` report shows it: the user's file in the reader's words.
pub fn source_label(source: &str) -> &str {
    match source {
        "user" => tr!("user", "utilisateur"),
        source => source,
    }
}

/// The server `name` of `harness_mcp_login` and `harness_mcp_logout`, with its `source`
/// only when one is given: a harness before 0.2.28 refuses a parameter it does not know.
pub fn server_ref(name: &str, source: Option<&str>) -> Value {
    let mut params = json!({ "name": name });
    if let Some(source) = source {
        params["source"] = json!(source);
    }
    params
}

/// A server's status as the harness tags it (`connected`, `pending`, `disabled`, `failed`,
/// `needs_auth`), and its error when it has one. A server the harness could not read
/// (`status` null, `error` set) is failed; a project's declaration the user has not
/// trusted is `untrusted`: the harness starts none of it.
pub fn status_of(server: &Value) -> (&str, Option<&str>) {
    if server["trusted"] == false {
        return ("untrusted", None);
    }
    let error = server["status"]["error"]
        .as_str()
        .or_else(|| server["error"].as_str())
        .filter(|error| !error.is_empty());
    match server["status"]["status"].as_str() {
        Some(status) => (status, error),
        None if error.is_some() => ("failed", error),
        None => ("pending", None),
    }
}

/// `mcp list`: one line per server of [`folder_servers`], as OpenCode prints them, its
/// source after it as the `/mcp` report shows it.
pub fn list_lines(servers: &[&Value]) -> Vec<String> {
    if servers.is_empty() {
        return vec![tr!("No MCP servers configured", "Aucun serveur MCP configuré").to_owned()];
    }
    let width = servers
        .iter()
        .map(|server| server["name"].as_str().unwrap_or_default().chars().count())
        .max()
        .unwrap_or_default();
    servers
        .iter()
        .map(|server| {
            let name = server["name"].as_str().unwrap_or_default();
            let (icon, description) = match status_of(server) {
                ("connected", _) => ("✓", tr!("connected", "connecté").to_owned()),
                ("needs_auth", _) => (
                    "⚠",
                    tr!("needs authentication", "connexion requise").to_owned(),
                ),
                ("failed", error) => {
                    let error = error.unwrap_or_default();
                    ("✗", trf!("failed: {error}", "échec : {error}"))
                }
                ("pending", _) => ("○", tr!("pending", "en attente").to_owned()),
                ("disabled", _) => ("○", tr!("disabled", "désactivé").to_owned()),
                ("untrusted", _) => ("○", tr!("not trusted", "non approuvé").to_owned()),
                (status, _) => ("○", status.to_owned()),
            };
            match server["source"]
                .as_str()
                .filter(|source| !source.is_empty())
            {
                Some(source) => {
                    let source = source_label(source);
                    format!("{icon} {name:<width$}  {description} · {source}")
                }
                None => format!("{icon} {name:<width$}  {description}"),
            }
        })
        .collect()
}

/// `mcp add`: the server's configuration in OpenCode's shape (`type local|remote`,
/// `command`, `url`, `headers`, `environment`), with OpenCode's refusals.
pub fn server_config(
    url: Option<&str>,
    command: &[String],
    headers: &[(String, String)],
    env: &[(String, String)],
) -> Result<Value, String> {
    // Repeated names keep their first place and take the last value, as OpenCode's do.
    let record = |pairs: &[(String, String)]| {
        Value::Object(
            pairs
                .iter()
                .map(|(name, value)| (name.clone(), Value::from(value.as_str())))
                .collect::<Map<_, _>>(),
        )
    };
    match (url, command.is_empty()) {
        (Some(_), false) => Err(tr!(
            "Provide either --url <url> or a command after --, not both",
            "Donne soit --url <url>, soit une commande après --, pas les deux"
        )
        .to_owned()),
        (None, true) => Err(tr!(
            "Provide either --url <url> or a command after --",
            "Donne soit --url <url>, soit une commande après --"
        )
        .to_owned()),
        (Some(url), true) if !web_address(url) => {
            Err(trf!("Invalid URL: {url}", "URL invalide : {url}"))
        }
        (Some(_), true) if !env.is_empty() => Err(tr!(
            "--env is only valid for local MCP servers",
            "--env ne vaut que pour un serveur MCP local"
        )
        .to_owned()),
        (None, false) if !headers.is_empty() => Err(tr!(
            "--header is only valid for remote MCP servers",
            "--header ne vaut que pour un serveur MCP distant"
        )
        .to_owned()),
        (Some(url), true) => {
            let mut server = json!({ "type": "remote", "url": url });
            if !headers.is_empty() {
                server["headers"] = record(headers);
            }
            Ok(server)
        }
        (None, false) => {
            let mut server = json!({ "type": "local", "command": command });
            if !env.is_empty() {
                server["environment"] = record(env);
            }
            Ok(server)
        }
    }
}

/// An `http` or `https` address with a host: what a remote MCP server answers at.
fn web_address(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    rest.and_then(|rest| rest.split(['/', '?', '#']).next())
        .is_some_and(|host| !host.is_empty() && !host.contains(char::is_whitespace))
}

/// `--header name=value`, `--env name=value`.
pub fn pair(option: &str, value: &str) -> Result<(String, String), String> {
    match value.split_once('=') {
        Some((name, value)) if !name.trim().is_empty() => Ok((name.to_owned(), value.to_owned())),
        _ => Err(trf!(
            "{option} expects name=value",
            "{option} attend nom=valeur"
        )),
    }
}

/// The arguments of `mcp add` after `add`, as the MCP servers panel takes them on one line:
/// `name [--url URL] [--header k=v] [--env k=v] [-- command…]`, the command's words also
/// without `--`, as on the command line. The server's name and its configuration
/// ([`server_config`], with its refusals).
pub fn add_args(words: &[String]) -> Result<(String, Value), String> {
    let mut words = words.iter();
    let (mut name, mut url, mut command) = (None, None, Vec::new());
    let (mut headers, mut env) = (Vec::new(), Vec::new());
    while let Some(word) = words.next() {
        let mut value = || {
            words
                .next()
                .ok_or_else(|| trf!("{word} expects a value", "{word} attend une valeur"))
        };
        match word.as_str() {
            "--url" => url = Some(value()?.clone()),
            "--header" => headers.push(pair(word, value()?)?),
            "--env" => env.push(pair(word, value()?)?),
            "--" => command.extend(words.by_ref().cloned()),
            flag if flag.starts_with("--") => {
                return Err(trf!("unknown option: {flag}", "option inconnue : {flag}"))
            }
            _ if name.is_none() => name = Some(word.clone()),
            _ => command.push(word.clone()),
        }
    }
    let Some(name) = name else {
        return Err(tr!(
            "name the server first: name [--url URL] [-- command…]",
            "nomme d’abord le serveur : nom [--url URL] [-- commande…]"
        )
        .to_owned());
    };
    let config = server_config(url.as_deref(), &command, &headers, &env)?;
    Ok((name, config))
}

/// How often `mcp auth` asks where its login stands.
const LOGIN_POLL: Duration = Duration::from_secs(1);

/// `mcp auth <name> [--source …]`: the login's address printed and opened, then followed until it ends.
/// A line typed or pasted on standard input is the address the browser landed on, for a
/// browser that cannot come back to this machine. Ctrl+C cancels the login.
pub fn auth(
    daemon: &crate::daemon::Daemon,
    name: &str,
    source: Option<&str>,
) -> Result<(), String> {
    crate::interrupt::catch();
    let login = daemon.call("harness_mcp_login", server_ref(name, source))?;
    let Some(id) = login["login"].as_u64() else {
        return Err(trf!(
            "the harness gave no login for {name}",
            "le harness n’a donné aucune connexion pour {name}"
        ));
    };
    let cancel = || {
        let _ = daemon.call("harness_mcp_login_cancel", json!({ "login": id }));
    };
    let url = login["url"].as_str().unwrap_or_default();
    // Not `say`, which ends orcli on a closed output: the login is cancelled first.
    let shown = trf!(
        "Open this address to sign in to {name}:\n{url}\nIf the browser cannot come back to \
         this machine, paste here the address it landed on. Ctrl+C cancels.",
        "Ouvre cette adresse pour te connecter à {name} :\n{url}\nSi le navigateur ne peut pas \
         revenir sur cette machine, colle ici l’adresse où il a abouti. Ctrl+C annule."
    );
    if let Err(error) = writeln!(std::io::stdout(), "{shown}") {
        cancel();
        return Err(trf!(
            "standard output: {error}",
            "sortie standard : {error}"
        ));
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        if let Err(error) = crate::tui::open_page(url) {
            eprintln!(
                "{}",
                trf!(
                    "the browser did not open: {error}",
                    "le navigateur ne s’est pas ouvert : {error}"
                )
            );
        }
    }
    let (pasted, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if pasted.send(line).is_err() {
                break;
            }
        }
    });
    let mut state = login["state"].clone();
    loop {
        match state["status"].as_str() {
            Some("done") => {
                crate::say(trf!("Signed in to {name}", "Connecté à {name}"));
                return Ok(());
            }
            Some("failed") => {
                let error = state["error"].as_str().unwrap_or_default();
                return Err(trf!(
                    "sign-in to {name} failed: {error}",
                    "la connexion à {name} a échoué : {error}"
                ));
            }
            _ => {}
        }
        // Paced by the clock, not by what standard input gives: a closed one answers at
        // once, and the harness would be asked in a tight loop.
        let until = Instant::now() + LOGIN_POLL;
        let mut answer = None;
        while Instant::now() < until && answer.is_none() {
            if crate::interrupt::caught() {
                cancel();
                return Err(trf!(
                    "sign-in to {name} cancelled",
                    "connexion à {name} annulée"
                ));
            }
            let step = Duration::from_millis(100);
            match lines.recv_timeout(step) {
                Ok(line) if !line.trim().is_empty() => {
                    let params = json!({ "login": id, "url": line.trim() });
                    answer = Some(daemon.call("harness_mcp_login_paste", params));
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => std::thread::sleep(step),
            }
        }
        let answer = answer
            .unwrap_or_else(|| daemon.call("harness_mcp_login_status", json!({ "login": id })));
        match answer {
            Ok(login) => state = login["state"].clone(),
            // A pasted address the harness refused: said, and the login keeps waiting.
            Err(error) => eprintln!("{error}"),
        }
    }
}

/// `mcp logout <name>`.
pub fn logout_line(name: &str, answer: &Value) -> String {
    match answer["removed"].as_bool() {
        Some(true) => trf!(
            "Removed OAuth credentials for {name}",
            "Identifiants OAuth de {name} supprimés"
        ),
        _ => trf!(
            "No stored credentials for {name}",
            "Aucun identifiant enregistré pour {name}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn add_refuses_what_opencode_refuses() {
        let header = [("Authorization".to_owned(), "Bearer x".to_owned())];
        let env = [("KEY".to_owned(), "v".to_owned())];
        let cat = strings(&["/bin/cat"]);
        let url = Some("https://mcp.example/mcp");
        let refused = |url, command: &[String], headers: &[_], env: &[_]| {
            crate::i18n::with(crate::i18n::Lang::En, || {
                server_config(url, command, headers, env).unwrap_err()
            })
        };
        assert_eq!(
            refused(url, &cat, &[], &[]),
            "Provide either --url <url> or a command after --, not both"
        );
        assert_eq!(
            refused(None, &[], &[], &[]),
            "Provide either --url <url> or a command after --"
        );
        assert_eq!(
            refused(url, &[], &[], &env),
            "--env is only valid for local MCP servers"
        );
        assert_eq!(
            refused(None, &cat, &header, &[]),
            "--header is only valid for remote MCP servers"
        );
        assert_eq!(
            refused(Some("mcp.example"), &[], &[], &[]),
            "Invalid URL: mcp.example"
        );
        assert!(server_config(Some("https://"), &[], &[], &[]).is_err());
    }

    #[test]
    fn add_writes_opencode_shape() {
        let env = [
            ("A".to_owned(), "1".to_owned()),
            ("A".to_owned(), "2".to_owned()),
        ];
        let command = strings(&["npx", "-y", "server", "--stdio"]);
        assert_eq!(
            server_config(None, &command, &[], &env).unwrap(),
            json!({ "type": "local", "command": command, "environment": { "A": "2" } })
        );
        let header = [("X-Key".to_owned(), "a=b".to_owned())];
        assert_eq!(
            server_config(Some("http://127.0.0.1:8080/mcp"), &[], &header, &[]).unwrap(),
            json!({ "type": "remote", "url": "http://127.0.0.1:8080/mcp", "headers": { "X-Key": "a=b" } })
        );
        assert_eq!(pair("--header", "X-Key=a=b").unwrap().1, "a=b");
        assert!(pair("--env", "novalue").is_err());
        assert!(pair("--env", "=v").is_err());
    }

    #[test]
    fn a_status_is_read_as_the_harness_tags_it() {
        let unread = json!({ "name": "x", "status": null, "error": "x : url attendue" });
        assert_eq!(status_of(&unread), ("failed", Some("x : url attendue")));
        let auth = json!({ "name": "n", "status": { "status": "needs_auth", "error": "401" } });
        assert_eq!(status_of(&auth), ("needs_auth", Some("401")));
        let fresh = json!({ "name": "n" });
        assert_eq!(status_of(&fresh), ("pending", None));
    }

    /// The panel's line takes the arguments of `mcp add` and gives what the command
    /// would send, with the same refusals.
    #[test]
    fn add_line_takes_the_arguments_of_mcp_add() {
        let words = |line: &str| -> Vec<String> { line.split(' ').map(str::to_owned).collect() };
        assert_eq!(
            add_args(&words("web --url https://h/mcp --header X-Key=a=b")).unwrap(),
            (
                "web".to_owned(),
                json!({ "type": "remote", "url": "https://h/mcp", "headers": { "X-Key": "a=b" } })
            )
        );
        assert_eq!(
            add_args(&words("cat --env A=1 -- /bin/cat --flag")).unwrap(),
            (
                "cat".to_owned(),
                json!({ "type": "local", "command": ["/bin/cat", "--flag"], "environment": { "A": "1" } })
            )
        );
        assert_eq!(
            add_args(&words("cat /bin/cat")).unwrap().1["command"],
            json!(["/bin/cat"])
        );
        let refused = |line: &str| {
            crate::i18n::with(crate::i18n::Lang::En, || {
                add_args(&words(line)).unwrap_err()
            })
        };
        assert_eq!(
            refused("web"),
            "Provide either --url <url> or a command after --"
        );
        assert_eq!(refused("web --url"), "--url expects a value");
        assert_eq!(refused("web --port 1"), "unknown option: --port");
        assert_eq!(refused("web --url h"), "Invalid URL: h");
        assert!(add_args(&[]).is_err());
    }

    #[test]
    fn list_is_sorted_by_name_and_aligned() {
        let listing = json!({ "servers": [
            { "name": "zeta", "status": { "status": "failed", "error": "boom" } },
            { "name": "a", "status": { "status": "connected" } },
            { "name": "notion", "status": { "status": "needs_auth", "error": "401" } },
        ] });
        let lines = crate::i18n::with(crate::i18n::Lang::En, || {
            list_lines(&folder_servers(&listing, None, Agents::All))
        });
        assert_eq!(
            lines,
            [
                "✓ a       connected",
                "⚠ notion  needs authentication",
                "✗ zeta    failed: boom"
            ]
        );
        let none = crate::i18n::with(crate::i18n::Lang::En, || list_lines(&[]));
        assert_eq!(none, ["No MCP servers configured"]);
    }

    /// A name Claude's and Codex's files both declare is one row each, its source shown; a
    /// trusted project declaration of that name replaces both. A sign-in sends the source
    /// only when one is given.
    #[test]
    fn list_keeps_one_row_per_agent_source() {
        let listing = json!({
            "servers": [
                { "name": "both", "source": "codex", "status": { "status": "needs_auth" } },
                { "name": "both", "source": "claude", "status": { "status": "pending" } },
                { "name": "docs", "source": "user", "status": { "status": "connected" } },
                { "name": "shared", "source": "claude", "status": { "status": "pending" } },
                { "name": "shared", "source": "codex", "status": { "status": "pending" } },
            ],
            "projects": [{ "project": "/work/app", "servers": [
                { "name": "shared", "source": ".mcp.json", "trusted": true,
                  "status": { "status": "connected" } },
            ] }],
        });
        let lines = crate::i18n::with(crate::i18n::Lang::En, || {
            list_lines(&folder_servers(&listing, Some("/work/app"), Agents::All))
        });
        assert_eq!(
            lines,
            [
                "○ both    pending · claude",
                "⚠ both    needs authentication · codex",
                "✓ docs    connected · user",
                "✓ shared  connected · .mcp.json"
            ]
        );
        let french = list_lines(&folder_servers(&listing, None, Agents::All));
        assert_eq!(french[2], "✓ docs    connecté · utilisateur");
        // A session's engine gets its own agent's rows, never the other's.
        let names = |engine| -> Vec<(&str, &str)> {
            folder_servers(&listing, None, Agents::Of(engine))
                .iter()
                .map(|row| {
                    (
                        row["name"].as_str().unwrap(),
                        row["source"].as_str().unwrap(),
                    )
                })
                .collect()
        };
        assert_eq!(
            names("claude"),
            [("both", "claude"), ("docs", "user"), ("shared", "claude")]
        );
        assert_eq!(
            names("codex"),
            [("both", "codex"), ("docs", "user"), ("shared", "codex")]
        );
        assert_eq!(names("openrouter"), [("docs", "user")]);
        // An engine not resolved yet gets no agent's rows, `mcp list` every one.
        assert_eq!(names(""), [("docs", "user")]);
        assert_eq!(folder_servers(&listing, None, Agents::All).len(), 5);
        assert_eq!(server_ref("both", None), json!({ "name": "both" }));
        assert_eq!(
            server_ref("both", Some("codex")),
            json!({ "name": "both", "source": "codex" })
        );
    }

    /// The folder's project declarations join the user's servers; another trusted project's
    /// do not. A trusted one replaces the user's server of its name, one not trusted shows
    /// as such where the name is free.
    #[test]
    fn list_includes_the_folder_project_servers() {
        let listing = json!({
            "servers": [
                { "name": "docs", "source": "user", "status": { "status": "pending" } },
                { "name": "web", "source": "user", "status": { "status": "pending" } },
            ],
            "projects": [
                { "project": "/work/app", "state": "trusted", "servers": [
                    { "name": "docs", "source": ".mcp.json", "trusted": true,
                      "status": { "status": "connected" } },
                    { "name": "db", "source": ".mcp.json", "trusted": false,
                      "status": { "status": "pending" } },
                    { "name": "web", "source": ".mcp.json", "trusted": false,
                      "status": { "status": "pending" } },
                ] },
                { "project": "/work/other", "servers": [
                    { "name": "elsewhere", "trusted": true, "status": { "status": "pending" } },
                ] },
            ],
        });
        let servers = folder_servers(&listing, Some("/work/app"), Agents::All);
        let lines = crate::i18n::with(crate::i18n::Lang::En, || list_lines(&servers));
        assert_eq!(
            lines,
            [
                "○ db    not trusted · .mcp.json",
                "✓ docs  connected · .mcp.json",
                "○ web   pending · user"
            ]
        );
        assert_eq!(status_of(servers[0]).0, "untrusted");
        assert_eq!(folder_servers(&listing, None, Agents::All).len(), 2);
    }
}
