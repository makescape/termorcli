//! `orcli doctor` and `/doctor`: what the harness answers about itself and about each
//! engine, read in one go, and for each engine whether a session can run on it or the
//! first thing that stops it. Read-only calls; what the harness says is shown as received.
use serde_json::{json, Map, Value};

/// One answer of the harness in a report: `{"ok": …}`, or `{"error": …}` as it said it,
/// so that a call that fails never hides the others.
fn entry(answer: Result<Value, String>) -> Value {
    match answer {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({ "error": error }),
    }
}

fn list(entry: &Value) -> &[Value] {
    entry["ok"].as_array().map(Vec::as_slice).unwrap_or(&[])
}

/// The instances that borrow the sign-in of the engine's own CLI (`claude-cli`,
/// `codex-cli`), as the harness lists them.
fn cli_instances<'a>(instances: &'a [Value], engine: &str) -> Vec<&'a str> {
    instances
        .iter()
        .filter(|instance| {
            instance["driver"] == engine
                && instance["auth"] == "subscription"
                && instance["borrowed"] == true
        })
        .filter_map(|instance| instance["id"].as_str())
        .collect()
}

/// The instance of the engine's own CLI a session of orcli runs on: none unless the
/// engine's own account reads signed out (`own_signed_out`), then the first borrowed
/// instance the harness lists ready whose account reads signed in (`connected`, asked
/// in that order and no further). The harness never puts the CLI's login in place of an
/// account or instance it is given, so orcli names it.
pub fn cli_login<'a>(
    own_signed_out: bool,
    engine: &str,
    instances: &'a [Value],
    connected: impl Fn(&str) -> bool,
) -> Option<&'a str> {
    if !own_signed_out {
        return None;
    }
    let ready = |id: &&str| {
        instances
            .iter()
            .any(|listed| listed["id"] == *id && listed["availability"]["state"] == "ready")
    };
    cli_instances(instances, engine)
        .into_iter()
        .filter(ready)
        .find(|id| connected(id))
}

/// The account reads signed out, as a read that worked says it: `connected` false and no
/// error. A failed read (`claude auth status` refused) answers `connected` false with
/// its error, and says nothing of the sign-in: the CLI's login never replaces it then.
pub fn signed_out(account: &Value) -> bool {
    account["connected"] == false && account["error"].as_str().is_none_or(str::is_empty)
}

/// Where the engine's sign-in comes from, said in place of « signed in » when it is the
/// login of its own CLI: Claude Code's, or the Codex CLI's.
pub fn via_cli(engine: &str) -> &'static str {
    match engine {
        "claude" => tr!("signed in via Claude Code", "connecté via Claude Code"),
        "codex" => tr!("signed in via the Codex CLI", "connecté via le CLI Codex"),
        "grok" => tr!("signed in via the Grok CLI", "connecté via le CLI Grok"),
        _ => tr!("signed in via its CLI", "connecté via son CLI"),
    }
}

/// The sandbox in one line: its name, said partial when the harness gives a reason under
/// Landlock (no user namespaces: Landlock and seccomp alone).
pub fn sandbox_line(status: &Value) -> String {
    let name = text(&status["sandbox"]);
    match (
        status["sandbox"].as_str(),
        status["sandboxReason"].is_string(),
    ) {
        (Some("landlock"), true) => trf!(
            "{name} (partial confinement)",
            "{name} (confinement partiel)"
        ),
        _ => name,
    }
}

/// Why the harness confines partially, or not at all (`sandboxReason`), for a reader: a
/// control character it may carry from a launcher's output (a line break, an escape
/// sequence) becomes a space. The raw JSON keeps it as received.
pub fn sandbox_reason(status: &Value) -> Option<String> {
    let reason = status["sandboxReason"].as_str()?;
    Some(
        reason
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect(),
    )
}

/// The instance holding a ready API key for `engine`: what an engine billed to the API
/// runs on, as the session picks it.
fn key_instance<'a>(instances: &'a [Value], engine: &str) -> Option<&'a str> {
    instances
        .iter()
        .find(|instance| {
            instance["driver"] == engine
                && instance["auth"] == "api-key"
                && instance["availability"]["state"] == "ready"
        })
        .and_then(|instance| instance["id"].as_str())
}

/// Everything the diagnosis reads, as one object of raw answers: `version`, `status`,
/// `engines`, `instances`, then by engine id `accounts` (`own`, and `cli` by instance)
/// and `models`. `call` is one RPC call on a daemon that is running.
pub fn collect(call: &dyn Fn(&str, Value) -> Result<Value, String>) -> Value {
    let version = entry(call("server_version", Value::Null));
    let status = entry(call("harness_status", Value::Null));
    let engines = entry(call("harness_engines", Value::Null));
    let instances = entry(call("harness_provider_instances", Value::Null));
    let (mut accounts, mut models) = (Map::new(), Map::new());
    for engine in list(&engines) {
        let Some(id) = engine["id"].as_str() else {
            continue;
        };
        let mut picked = None;
        if let (true, Some(provider)) = (engine["accounts"] == true, engine["provider"].as_str()) {
            let own = entry(call("harness_account", json!({ "provider": provider })));
            let mut cli = Map::new();
            for instance in cli_instances(list(&instances), id) {
                let params = json!({ "provider": provider, "instance": instance });
                cli.insert(instance.to_owned(), entry(call("harness_account", params)));
            }
            picked = cli_login(signed_out(&own["ok"]), id, list(&instances), |at| {
                cli[at]["ok"]["connected"] == true
            });
            accounts.insert(id.to_owned(), json!({ "own": own, "cli": cli }));
        }
        // An engine that is off has no models to ask for.
        if engine["enabled"] != false {
            let mut params = json!({ "engine": id });
            let key = (engine["api"] == true)
                .then(|| key_instance(list(&instances), id))
                .flatten();
            // Through the instance its sessions run on: its key, or its CLI's login.
            if let Some(instance) = key.or(picked) {
                params["instance"] = json!(instance);
            }
            models.insert(id.to_owned(), entry(call("harness_models", params)));
        }
    }
    json!({
        "version": version,
        "status": status,
        "engines": engines,
        "instances": instances,
        "accounts": accounts,
        "models": models,
    })
}

/// Whether a session can run on an engine, or the first check that fails.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Usable,
    /// Usable on the login of the engine's own CLI (`via_cli`): its own account borrows
    /// it, or orcli names that CLI's instance.
    UsableViaCli(String),
    /// Turned off, or not installed, on this machine.
    Off,
    /// Billed to the API, and no key kept.
    NoKey,
    /// Neither its account nor a login of its CLI the harness can run is signed in.
    SignedOut,
    /// The harness could not say whether its account is signed in.
    AccountUnknown(String),
    /// The engine's own program is not ready, in the harness's word for its state.
    Runtime(String),
    /// Its models were refused, as the harness said it.
    Models(String),
}

/// The verdict on `engine` (one of `report["engines"]`), from the answers of `report`.
pub fn verdict(engine: &Value, report: &Value) -> Verdict {
    let id = engine["id"].as_str().unwrap_or_default();
    if engine["enabled"] == false {
        return Verdict::Off;
    }
    if engine["api"] == true && key_instance(list(&report["instances"]), id).is_none() {
        return Verdict::NoKey;
    }
    let account = &report["accounts"][id];
    let mut via_cli = false;
    if engine["api"] != true && account.is_object() {
        if let Some(error) = account["own"]["error"].as_str() {
            return Verdict::AccountUnknown(error.to_owned());
        }
        let own = &account["own"]["ok"];
        if let Some(error) = own["error"].as_str().filter(|error| !error.is_empty()) {
            if own["connected"] != true {
                return Verdict::AccountUnknown(error.to_owned());
            }
        }
        // The account a session runs on: its own, else its CLI's login, which the
        // harness must list ready (Claude's may not run under a sandbox somewhere).
        let runs_on = match own["connected"] == true {
            true => own,
            false => {
                let instances = list(&report["instances"]);
                let picked = cli_login(true, id, instances, |at| {
                    account["cli"][at]["ok"]["connected"] == true
                });
                match picked {
                    Some(instance) => &account["cli"][instance]["ok"],
                    None => return Verdict::SignedOut,
                }
            }
        };
        via_cli = runs_on["borrowed"] == true;
        if let Some(state) = runs_on["runtime"]["state"]
            .as_str()
            .filter(|state| *state != "ready")
        {
            return Verdict::Runtime(state.to_owned());
        }
    }
    match report["models"][id]["error"].as_str() {
        Some(error) => Verdict::Models(error.to_owned()),
        None if via_cli => Verdict::UsableViaCli(id.to_owned()),
        None => Verdict::Usable,
    }
}

impl Verdict {
    /// The line that ends an engine's block.
    pub fn text(&self) -> String {
        match self {
            Self::Usable => tr!("usable", "utilisable").to_owned(),
            Self::UsableViaCli(engine) => {
                let via = via_cli(engine);
                trf!("usable: {via}", "utilisable : {via}")
            }
            Self::Off => tr!(
                "not usable: off or not installed on this machine",
                "inutilisable : désactivé ou non installé sur cette machine"
            )
            .to_owned(),
            Self::NoKey => tr!(
                "not usable: no API key kept: /login",
                "inutilisable : aucune clé d’API enregistrée : /connexion"
            )
            .to_owned(),
            Self::SignedOut => tr!(
                "not usable: not signed in: /login",
                "inutilisable : non connecté : /connexion"
            )
            .to_owned(),
            Self::AccountUnknown(error) => trf!(
                "unknown: the harness did not say whether it is signed in: {error}",
                "inconnu : le harness n’a pas dit s’il est connecté : {error}"
            ),
            Self::Runtime(state) => trf!(
                "not usable: its own program is not ready ({state})",
                "inutilisable : son propre programme n’est pas prêt ({state})"
            ),
            Self::Models(error) => trf!(
                "not usable: its models are refused: {error}",
                "inutilisable : ses modèles sont refusés : {error}"
            ),
        }
    }
}

/// The mark that starts a verdict line: the interface colours the line by it.
pub const VERDICT: &str = "→ ";

fn text(value: &Value) -> String {
    match value {
        Value::Null => tr!("unknown", "inconnu").to_owned(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// What an answer says in one line: `shown` of its value, or its error as received.
fn said(entry: &Value, shown: impl Fn(&Value) -> String) -> String {
    match entry["error"].as_str() {
        Some(error) => trf!("error: {error}", "erreur : {error}"),
        None => shown(&entry["ok"]),
    }
}

/// An account of `engine` in one line: signed in or not (through its CLI's login when it
/// borrows it), then its plan and its email as received.
fn account_line(engine: &str, account: &Value) -> String {
    let state = match account["connected"].as_bool() {
        Some(true) if account["borrowed"] == true => via_cli(engine),
        Some(true) => tr!("signed in", "connecté"),
        Some(false) => tr!("not signed in", "non connecté"),
        None => tr!("unknown", "inconnu"),
    };
    let mut parts = vec![state.to_owned()];
    parts.extend(
        [&account["plan"], &account["email"], &account["error"]]
            .into_iter()
            .filter_map(|value| value.as_str().map(str::to_owned)),
    );
    parts.join(" · ")
}

fn runtime_line(runtime: &Value) -> String {
    let state = text(&runtime["state"]);
    let (expected, found) = (text(&runtime["expected"]), text(&runtime["found"]));
    let mut line = trf!(
        "{state} (expected {expected}, found {found})",
        "{state} (attendu {expected}, trouvé {found})"
    );
    if let Some(install) = runtime["installCommand"].as_str() {
        line.push_str(&format!(" · {install}"));
    }
    line
}

/// The report as text, in the language of the interface: `head` rows first (what only
/// the caller knows: the program, the data folder, the trace), then the harness, then
/// one block per engine ending with its verdict.
pub fn render(report: &Value, head: &[(String, String)]) -> Vec<String> {
    // Every label padded to the same column, in either language.
    let row = |label: &str, value: String| {
        let pad = 15usize.saturating_sub(label.chars().count()).max(1);
        format!("{label}{}{value}", " ".repeat(pad))
    };
    let indented = |label: &str, value: String| format!("  {}", row(label, value));
    let mut lines = vec![row("orcli", env!("CARGO_PKG_VERSION").to_owned())];
    lines.push(row("harness", said(&report["version"], text)));
    lines.extend(head.iter().map(|(label, value)| row(label, value.clone())));
    let configuration = &report["configuration"];
    for (key, label) in [
        ("user", "configuration"),
        ("project", tr!("project config", "config. projet")),
        ("profile", tr!("profile", "profil")),
    ] {
        if let Some(value) = configuration[key].as_str() {
            lines.push(row(label, value.to_owned()));
        }
    }
    if let Some(settings) = configuration["settings"].as_object() {
        for (key, path) in settings {
            if let Some(path) = path.as_str() {
                lines.push(indented(key, path.to_owned()));
            }
        }
    }
    let status = &report["status"];
    lines.push(row("sandbox", said(status, sandbox_line)));
    // Why it confines partially, or not at all, as the harness said it.
    if let Some(reason) = sandbox_reason(&status["ok"]) {
        lines.push(row("", reason));
    }
    let ours = orcharness_rpc::PROTOCOL_VERSION;
    lines.push(row(
        tr!("protocol", "protocole"),
        said(status, |status| {
            let theirs = text(&status["rpcProtocol"]);
            trf!("{theirs} (orcli: {ours})", "{theirs} (orcli : {ours})")
        }),
    ));
    if let Some(error) = report["engines"]["error"].as_str() {
        lines.push(row(
            tr!("engines", "moteurs"),
            trf!("error: {error}", "erreur : {error}"),
        ));
    } else if list(&report["engines"]).is_empty() {
        lines.push(row(
            tr!("engines", "moteurs"),
            tr!(
                "the harness announced none",
                "le harness n’en annonce aucun"
            )
            .to_owned(),
        ));
    }
    if let Some(error) = report["instances"]["error"].as_str() {
        lines.push(row("instances", trf!("error: {error}", "erreur : {error}")));
    }
    for engine in list(&report["engines"]) {
        let id = engine["id"].as_str().unwrap_or_default();
        let name = engine["name"].as_str().unwrap_or(id);
        lines.push(String::new());
        lines.push(format!("{name} ({id})"));
        lines.push(indented(
            tr!("enabled", "activé"),
            match engine["enabled"] == false {
                true => tr!("no", "non"),
                false => tr!("yes", "oui"),
            }
            .to_owned(),
        ));
        // Why the harness lists it off here (OpenCode on Windows), as it said it.
        if let Some(reason) = engine["unavailable"].as_str() {
            lines.push(indented(
                tr!("unavailable", "indisponible"),
                reason.to_owned(),
            ));
        }
        let account = &report["accounts"][id];
        if account.is_object() {
            lines.push(indented(
                tr!("account", "compte"),
                said(&account["own"], |own| account_line(id, own)),
            ));
            for (instance, answer) in account["cli"].as_object().into_iter().flatten() {
                let line = said(answer, |cli| account_line(id, cli));
                lines.push(indented(
                    tr!("CLI account", "compte du CLI"),
                    format!("{instance}: {line}"),
                ));
            }
            if account["own"]["ok"]["runtime"].is_object() {
                lines.push(indented(
                    tr!("program", "programme"),
                    runtime_line(&account["own"]["ok"]["runtime"]),
                ));
            }
        }
        let instances: Vec<String> = list(&report["instances"])
            .iter()
            .filter(|instance| instance["driver"] == id)
            .map(|instance| {
                format!(
                    "{} {} {}",
                    text(&instance["id"]),
                    text(&instance["auth"]),
                    text(&instance["availability"]["state"])
                )
            })
            .collect();
        if !instances.is_empty() {
            lines.push(indented("instances", instances.join(", ")));
        }
        if !report["models"][id].is_null() {
            lines.push(indented(
                tr!("models", "modèles"),
                said(&report["models"][id], |models| {
                    models.as_array().map_or(0, Vec::len).to_string()
                }),
            ));
        }
        lines.push(format!("  {VERDICT}{}", verdict(engine, report).text()));
    }
    if report["terminal"].is_object() {
        lines.push(String::new());
        lines.extend(terminal_lines(&report["terminal"]));
    }
    lines
}

/// How the keyboard reaches orcli, as the caller observed it: `Some(true)` when the
/// terminal took the keyboard enhancement (Ctrl+Enter told apart from Enter), `Some(false)`
/// when it did not, `None` when it could not be asked (no terminal).
pub fn terminal(keyboard: Option<bool>) -> Value {
    terminal_from(keyboard, |name| {
        std::env::var(name).ok().filter(|value| !value.is_empty())
    })
}

/// What the process can observe of its terminal, as an object of the report (`terminal`):
/// read from `var`, the environment, and nothing else.
fn terminal_from(keyboard: Option<bool>, var: impl Fn(&str) -> Option<String>) -> Value {
    let keyboard = match keyboard {
        // The Windows console reports modifiers with every key: no enhancement is asked.
        _ if cfg!(windows) => Some("windows"),
        Some(true) => Some("enhanced"),
        Some(false) => Some("legacy"),
        None => None,
    };
    let ssh = ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"]
        .iter()
        .any(|name| var(name).is_some());
    let multiplexer = [("TMUX", "tmux"), ("ZELLIJ", "zellij"), ("STY", "screen")]
        .iter()
        .find(|(name, _)| var(name).is_some())
        .map(|(_, multiplexer)| *multiplexer);
    json!({
        "keyboard": keyboard,
        "ssh": ssh,
        "colorterm": var("COLORTERM"),
        "term": var("TERM"),
        "program": var("TERM_PROGRAM"),
        "multiplexer": multiplexer,
    })
}

/// The heading of the terminal's block in the report.
pub fn terminal_heading() -> &'static str {
    tr!("Terminal", "Terminal")
}

/// The start of a row that says what to do about a finding: the interface colours it.
pub fn fix_mark() -> &'static str {
    tr!("fix: ", "à faire : ")
}

/// The terminal's block: each fact with, when it can get in the way, the exact thing to do.
fn terminal_lines(terminal: &Value) -> Vec<String> {
    let row = |label: &str, value: String| {
        let pad = 15usize.saturating_sub(label.chars().count());
        format!("  {label}{}{value}", " ".repeat(pad))
    };
    let fix = |text: String| row("", format!("{}{text}", fix_mark()));
    let tmux = terminal["multiplexer"] == "tmux";
    let mut lines = vec![terminal_heading().to_owned()];
    lines.push(row(
        tr!("program", "programme"),
        match (terminal["program"].as_str(), terminal["term"].as_str()) {
            (Some(program), Some(term)) => format!("{program} (TERM={term})"),
            (Some(program), None) => program.to_owned(),
            (None, Some(term)) => format!("TERM={term}"),
            (None, None) => tr!("unknown", "inconnu").to_owned(),
        },
    ));
    lines.push(row(
        tr!("new line", "saut de ligne"),
        match terminal["keyboard"].as_str() {
            Some("enhanced") => tr!(
                "ctrl+enter and shift+enter told apart from enter (keyboard enhancement)",
                "ctrl+entrée et maj+entrée distinguées d’entrée (clavier amélioré)"
            ),
            Some("windows") => tr!(
                "ctrl+enter and shift+enter told apart from enter (the console reports modifiers)",
                "ctrl+entrée et maj+entrée distinguées d’entrée (la console donne les modificateurs)"
            ),
            Some(_) => tr!(
                "ctrl+enter and shift+enter arrive as enter or ctrl+j: alt+enter or ctrl+j insert a new line",
                "ctrl+entrée et maj+entrée arrivent comme entrée ou ctrl+j : alt+entrée ou ctrl+j insèrent un saut de ligne"
            ),
            None => tr!(
                "unknown: no terminal to ask (output redirected)",
                "inconnu : aucun terminal à interroger (sortie redirigée)"
            ),
        }
        .to_owned(),
    ));
    if terminal["keyboard"] == "legacy" {
        lines.push(fix(
            tr!(
                "turn on the kitty keyboard protocol (CSI u) in the terminal, or use one that has it: kitty, WezTerm, Ghostty, foot, Alacritty",
                "active le protocole clavier de kitty (CSI u) dans le terminal, ou prends-en un qui l’a : kitty, WezTerm, Ghostty, foot, Alacritty"
            )
            .to_owned(),
        ));
        if tmux {
            lines.push(fix(tr!(
                "tmux may not pass it through: compare outside tmux",
                "tmux peut ne pas le transmettre : compare hors de tmux"
            )
            .to_owned()));
        }
    }
    let ssh = terminal["ssh"] == true;
    lines.push(row(
        tr!("clipboard", "presse-papiers"),
        match ssh {
            true => tr!(
                "OSC 52, unverified over SSH: the local terminal must accept it",
                "OSC 52, non vérifiable en SSH : le terminal local doit l’accepter"
            ),
            false => tr!(
                "OSC 52 through the terminal, which does not say whether it accepted it",
                "OSC 52 par le terminal, qui ne dit pas s’il l’a accepté"
            ),
        }
        .to_owned(),
    ));
    if ssh {
        lines.push(fix(
            tr!(
                "allow applications to write the clipboard in the local terminal’s settings, then copy something and paste it locally",
                "autorise les applications à écrire dans le presse-papiers dans les réglages du terminal local, puis copie et colle en local pour vérifier"
            )
            .to_owned(),
        ));
    }
    if tmux {
        lines.push(fix(tr!(
            "for OSC 52 in tmux: set -g set-clipboard on",
            "pour OSC 52 dans tmux : set -g set-clipboard on"
        )
        .to_owned()));
    }
    let colorterm = terminal["colorterm"].as_str();
    let truecolor = colorterm.is_some_and(|value| value == "truecolor" || value == "24bit");
    lines.push(row(
        tr!("colours", "couleurs"),
        match colorterm {
            Some(value) if truecolor => {
                trf!("24-bit (COLORTERM={value})", "24 bits (COLORTERM={value})")
            }
            Some(value) => trf!(
                "unknown: COLORTERM={value} does not say 24-bit",
                "inconnues : COLORTERM={value} ne dit pas 24 bits"
            ),
            None => tr!(
                "unknown: COLORTERM is not set",
                "inconnues : COLORTERM n’est pas défini"
            )
            .to_owned(),
        },
    ));
    if !truecolor {
        lines.push(fix(
            tr!(
                "orcli paints its greys in 24-bit colour: if the terminal draws it, export COLORTERM=truecolor",
                "orcli peint ses gris en couleurs 24 bits : si le terminal les affiche, exporte COLORTERM=truecolor"
            )
            .to_owned(),
        ));
        if tmux {
            lines.push(fix("tmux: set -as terminal-features \",*:RGB\"".to_owned()));
        }
    }
    lines.push(row(
        tr!("multiplexer", "multiplexeur"),
        terminal["multiplexer"]
            .as_str()
            .map_or_else(|| tr!("none", "aucun").to_owned(), str::to_owned),
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Lang};

    /// A harness as the real one answered on Windows: Codex on the sign-in of its CLI,
    /// Claude with no account of its own and its CLI signed in, OpenRouter with no key,
    /// OpenCode unavailable here. Claude's models come only through its CLI's instance.
    fn harness(method: &str, params: Value) -> Result<Value, String> {
        let runtime = json!({ "state": "ready", "expected": "2.1.319", "found": "2.1.332",
            "installCommand": null });
        match (
            method,
            params["provider"].as_str(),
            params["instance"].as_str(),
        ) {
            ("server_version", ..) => Ok(json!("0.2.4+3d0eb48")),
            ("harness_status", ..) => Ok(json!({ "sandbox": "appcontainer", "rpcProtocol": 4 })),
            ("harness_engines", ..) => Ok(json!([
                { "id": "codex", "name": "Codex", "accounts": true, "provider": "chatgpt" },
                { "id": "claude", "name": "Claude Code", "accounts": true, "provider": "claude" },
                { "id": "openrouter", "name": "OpenRouter", "accounts": false, "api": true,
                  "enabled": true },
                { "id": "opencode", "name": "OpenCode", "accounts": false, "enabled": false,
                  "unavailable": "OpenCode indisponible sur cette machine : boucle locale refusée" },
            ])),
            ("harness_provider_instances", ..) => Ok(json!([
                { "id": "codex-cli", "driver": "codex", "auth": "subscription", "borrowed": true,
                  "availability": { "state": "ready" } },
                { "id": "claude-cli", "driver": "claude", "auth": "subscription",
                  "borrowed": true, "availability": { "state": "ready" } },
                { "id": "claude", "driver": "claude", "auth": "subscription", "borrowed": false,
                  "availability": { "state": "ready" } },
            ])),
            ("harness_account", Some("chatgpt"), _) => Ok(json!({ "connected": true,
                "borrowed": true, "plan": "pro", "email": "a@b.c", "runtime": runtime })),
            ("harness_account", Some("claude"), Some("claude-cli")) => Ok(json!({
                "connected": true, "borrowed": true, "plan": "max", "runtime": runtime })),
            ("harness_account", Some("claude"), None) => {
                Ok(json!({ "connected": false, "borrowed": false, "runtime": runtime }))
            }
            ("harness_models", ..) if params["engine"] == "openrouter" => {
                Err("clé d’API absente".into())
            }
            ("harness_models", ..)
                if params["engine"] == "claude" && params["instance"] != "claude-cli" =>
            {
                Err("non connecté".into())
            }
            ("harness_models", ..) => Ok(json!([{ "id": "default" }, { "id": "opus" }])),
            _ => Err(format!("méthode inconnue : {method}")),
        }
    }

    fn engine<'a>(report: &'a Value, id: &str) -> &'a Value {
        list(&report["engines"])
            .iter()
            .find(|engine| engine["id"] == id)
            .unwrap()
    }

    #[test]
    fn the_terminal_block_says_what_it_observed_and_what_to_do() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        // Over SSH, in tmux, without COLORTERM, on a terminal that took no enhancement.
        let remote = terminal_from(
            Some(false),
            env(&[
                ("SSH_CONNECTION", "1.2.3.4 5 6.7.8.9 22"),
                ("TMUX", "/tmp/tmux-1/default,1,0"),
                ("TERM", "screen-256color"),
            ]),
        );
        assert_eq!(remote["ssh"], true);
        assert_eq!(remote["multiplexer"], "tmux");
        assert!(remote["colorterm"].is_null());
        let lines = with(Lang::Fr, || terminal_lines(&remote)).join("\n");
        assert!(lines.starts_with("Terminal\n  programme      TERM=screen-256color"));
        if !cfg!(windows) {
            assert!(lines.contains("ctrl+entrée et maj+entrée arrivent comme entrée"));
            assert!(lines.contains("à faire : active le protocole clavier de kitty"));
        }
        assert!(lines.contains("OSC 52, non vérifiable en SSH"), "{lines}");
        assert!(lines.contains("à faire : pour OSC 52 dans tmux : set -g set-clipboard on"));
        assert!(lines.contains("inconnues : COLORTERM n’est pas défini"));
        assert!(lines.contains("tmux: set -as terminal-features \",*:RGB\""));
        assert!(lines.contains("multiplexeur   tmux"));
        // Locally, in a terminal that says it all: nothing to do.
        let local = terminal_from(
            Some(true),
            env(&[("COLORTERM", "truecolor"), ("TERM_PROGRAM", "WezTerm")]),
        );
        let lines = with(Lang::En, || terminal_lines(&local)).join("\n");
        assert!(lines.contains("  program        WezTerm"), "{lines}");
        assert!(lines.contains("24-bit (COLORTERM=truecolor)"));
        assert!(lines.contains("multiplexer    none"));
        assert!(!lines.contains("fix: "), "{lines}");
        // No terminal to ask: unknown, never guessed.
        let unknown = terminal_from(None, env(&[]));
        let lines = with(Lang::En, || terminal_lines(&unknown)).join("\n");
        if !cfg!(windows) {
            assert!(
                lines.contains("new line       unknown: no terminal to ask"),
                "{lines}"
            );
        }
        assert!(lines.contains("program        unknown"));
        // The block ends the report, only when the caller observed it.
        let report = json!({ "terminal": local });
        let rendered = with(Lang::En, || render(&report, &[]));
        assert!(rendered.iter().any(|line| line == "Terminal"));
        let without = with(Lang::En, || render(&json!({}), &[]));
        assert!(!without.iter().any(|line| line == "Terminal"));
    }

    #[test]
    fn each_engine_gets_the_first_check_that_fails() {
        let report = collect(&harness);
        let of = |id: &str| verdict(engine(&report, id), &report);
        // Codex's own account borrows its CLI's login; Claude's is signed out, so its
        // CLI's instance is the one named, its models asked through it.
        assert_eq!(of("codex"), Verdict::UsableViaCli("codex".into()));
        assert_eq!(of("claude"), Verdict::UsableViaCli("claude".into()));
        assert_eq!(report["models"]["claude"]["ok"][1]["id"], "opus");
        assert_eq!(of("openrouter"), Verdict::NoKey);
        assert_eq!(of("opencode"), Verdict::Off);
        // An engine that is off is asked for no models.
        assert!(report["models"]["opencode"].is_null());
        assert_eq!(report["models"]["openrouter"]["error"], "clé d’API absente");
    }

    #[test]
    fn the_checks_come_in_order_and_an_unknown_account_is_said_unknown() {
        let mut report = collect(&harness);
        let claude = engine(&report, "claude").clone();
        // A CLI sign-in the harness lists as one it cannot run holds no account: /login.
        report["instances"]["ok"][1]["availability"] =
            json!({ "state": "unavailable", "reason": "pas sous le sandbox" });
        assert_eq!(verdict(&claude, &report), Verdict::SignedOut);
        let lines = render(&report, &[]);
        assert!(lines
            .iter()
            .any(|line| line == "  → inutilisable : non connecté : /connexion"));
        assert!(lines
            .iter()
            .any(|line| line.contains("claude-cli subscription unavailable")));
        report["accounts"]["claude"]["cli"] = json!({});
        assert_eq!(verdict(&claude, &report), Verdict::SignedOut);
        report["accounts"]["claude"]["own"]["ok"]["connected"] = json!(true);
        report["accounts"]["claude"]["own"]["ok"]["runtime"]["state"] = json!("missing");
        assert_eq!(
            verdict(&claude, &report),
            Verdict::Runtime("missing".into())
        );
        report["accounts"]["claude"]["own"]["ok"]["runtime"]["state"] = json!("ready");
        report["models"]["claude"] = json!({ "error": "quota atteint" });
        assert_eq!(
            verdict(&claude, &report),
            Verdict::Models("quota atteint".into())
        );
        report["accounts"]["claude"]["own"] = json!({ "error": "délai dépassé" });
        assert_eq!(
            verdict(&claude, &report),
            Verdict::AccountUnknown("délai dépassé".into())
        );
    }

    #[test]
    fn the_report_reads_in_both_languages_with_what_the_harness_said_as_received() {
        let report = collect(&harness);
        let head = [("données".to_owned(), "/d".to_owned())];
        let french = render(&report, &head).join("\n");
        assert!(french.starts_with(&format!(
            "orcli          {}\nharness        0.2.4+3d0eb48\ndonnées        /d\n\
             sandbox        appcontainer\nprotocole      4 (orcli : 4)\n",
            env!("CARGO_PKG_VERSION")
        )));
        assert!(french.contains(
            "\nClaude Code (claude)\n  activé         oui\n  compte         non connecté\n  \
             compte du CLI  claude-cli: connecté via Claude Code · max\n  programme      ready \
             (attendu 2.1.319, trouvé 2.1.332)\n  instances      claude-cli subscription ready, \
             claude subscription ready\n  modèles        2\n  → utilisable : connecté via \
             Claude Code\n"
        ));
        assert!(french.contains("  compte         connecté via le CLI Codex · pro · a@b.c\n"));
        assert!(french.contains("  → utilisable : connecté via le CLI Codex\n"));
        assert!(french.contains("  modèles        erreur : clé d’API absente\n"));
        assert!(french.contains(
            "OpenCode (opencode)\n  activé         non\n  indisponible   OpenCode indisponible \
             sur cette machine : boucle locale refusée\n  → inutilisable"
        ));
        let english = with(Lang::En, || render(&report, &[])).join("\n");
        assert!(english.contains("  unavailable    OpenCode indisponible sur cette machine"));
        assert!(english.contains("  account        not signed in\n"));
        assert!(english.contains("  CLI account    claude-cli: signed in via Claude Code · max\n"));
        assert!(english.contains("  → usable: signed in via Claude Code\n"));
        assert!(english.contains("  account        signed in via the Codex CLI · pro · a@b.c\n"));
        assert!(english.contains("  models         error: clé d’API absente\n"));
        assert!(!english.contains("compte") && !english.contains("inutilisable"));
    }

    #[test]
    fn a_failed_read_of_the_own_account_never_falls_back_on_the_cli_login() {
        // `claude auth status` failed: the harness answers signed out with its error.
        let failed = |method: &str, params: Value| match (method, params["instance"].as_str()) {
            ("harness_account", None) if params["provider"] == "claude" => Ok(json!({
                "connected": false, "error": "claude auth status : délai dépassé" })),
            _ => harness(method, params),
        };
        let report = collect(&failed);
        let claude = engine(&report, "claude");
        assert_eq!(
            verdict(claude, &report),
            Verdict::AccountUnknown("claude auth status : délai dépassé".into())
        );
        // Its models are not asked through the CLI's login either.
        assert_eq!(report["models"]["claude"]["error"], "non connecté");
    }

    #[test]
    fn landlock_without_namespaces_is_said_partial_with_the_harness_s_reason() {
        let reason = "Linux : confinement partiel (Landlock et seccomp, sans espaces de noms). \
                      Cause : kernel.apparmor_restrict_unprivileged_userns=1";
        let status = json!({ "sandbox": "landlock", "sandboxReason": reason, "rpcProtocol": 4 });
        let report = json!({ "status": { "ok": status } });
        let french = render(&report, &[]);
        assert_eq!(french[2], "sandbox        landlock (confinement partiel)");
        assert_eq!(french[3], format!("               {reason}"));
        let english = with(Lang::En, || sandbox_line(&status));
        assert_eq!(english, "landlock (partial confinement)");
        // A reason that carries a launcher's line break or escape stays on its row.
        let noisy = json!({ "sandbox": "landlock", "sandboxReason": "a\nb\r\u{1b}[31mc" });
        let lines = render(&json!({ "status": { "ok": noisy } }), &[]);
        assert_eq!(lines[3], "               a b  [31mc");
        // With namespaces, no reason: Landlock alone in its name.
        assert_eq!(sandbox_line(&json!({ "sandbox": "landlock" })), "landlock");
    }

    #[test]
    fn a_harness_that_answers_nothing_still_gives_a_report() {
        let report = collect(&|_, _| Err("connexion perdue".into()));
        assert_eq!(report["version"]["error"], "connexion perdue");
        let lines = render(&report, &[]);
        assert_eq!(lines[1], "harness        erreur : connexion perdue");
        assert!(lines
            .iter()
            .any(|line| line == "moteurs        erreur : connexion perdue"));
    }
}
