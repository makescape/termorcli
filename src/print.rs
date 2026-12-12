//! `orcli -p`: one turn without the interface, as `claude -p` does. The answer is
//! written to standard output as the engine writes it; what the turn spent goes to
//! standard error, so a pipe receives the answer alone. With `--json`, one JSON object
//! on standard output instead, or live JSON lines with `--json-stream`.
//! With `--output-schema`, Codex's validated final answer is read from the journal.
//!
//! The daemon keeps its guarantees: a permission card is refused (no one is there to
//! answer it) unless `--mode auto` or `--yolo` asked for fewer cards.
//!
//! The task is closed once its turn ends. Ordinary tasks can then be reopened with `-c`
//! or `-s`. With `--ephemeral`, the daemon discards the in-memory session on close.
//! Ctrl+C stops the turn before orcli ends.
use crate::choices;
use crate::daemon::{Daemon, Endpoint, Incoming};
use crate::tui::activity::{self, Activity};
use crate::tui::sessions::{self, Past};
use crate::{config, install::HarnessKind, review};
use orcharness_rpc::session::SessionRetentionCapabilities;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// The default time a turn may run before orcli stops it.
const TURN_LIMIT: Duration = Duration::from_secs(3600);

/// How often the wait for the daemon looks whether Ctrl+C came.
const TICK: Duration = Duration::from_millis(100);

/// The exit code of a turn stopped by Ctrl+C or a signal, as a shell gives (128 + SIGINT).
const INTERRUPTED: u8 = 130;

/// How long orcli waits for its task to close, behind a turn still stopping.
const CLOSE_WAIT: Duration = Duration::from_secs(10);

pub struct Request<'a> {
    pub prompt: String,
    pub folder: PathBuf,
    pub engine: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: String,
    pub placement: Option<String>,
    pub workers: bool,
    pub ephemeral: bool,
    pub archived: bool,
    pub fork: bool,
    pub timeout: Option<Duration>,
    pub limits: Limits,
    pub extra_directories: Vec<String>,
    pub format: Format,
    pub resume: Option<Resume>,
    pub output: Option<PathBuf>,
    pub output_schema: Option<Value>,
    pub images: Vec<Value>,
    pub review_scope: Option<&'a review::Scope>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Limits {
    pub max_cost: Option<f64>,
    pub max_steps: Option<u32>,
}

impl Limits {
    pub fn active(self) -> bool {
        self.max_cost.is_some() || self.max_steps.is_some()
    }
}

pub enum Resume {
    Last,
    Id(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
    JsonStream,
}

/// How the turn ended, as `--json` and the summary say it.
struct Outcome {
    text: String,
    error: Option<String>,
    denied: Vec<String>,
}

/// The exit code: 0 for a turn that ended well, 1 for one that failed, [`INTERRUPTED`].
pub fn run(endpoint: &Endpoint, request: Request<'_>) -> Result<u8, String> {
    crate::interrupt::catch();
    let (tx, rx) = channel();
    let daemon = endpoint.start(move |incoming| {
        let _ = tx.send(incoming);
    })?;
    let ended = turn(
        &daemon,
        &rx,
        request,
        endpoint.kind() == HarnessKind::Bash,
        crate::interrupt::caught,
    );
    // A daemon started for a run that failed (an unknown engine, a model the engine
    // refuses, a data folder mistyped) is not left behind. A working daemon refuses.
    if daemon.started() && ended != Ok(0) {
        let _ = daemon.call("server_shutdown", Value::Null);
    }
    ended
}

fn turn(
    daemon: &Daemon,
    rx: &Receiver<Incoming>,
    request: Request<'_>,
    bash: bool,
    is_interrupted: impl Fn() -> bool,
) -> Result<u8, String> {
    let call = |method: &str, params: Value| daemon.call(method, params);
    if request.fork && bash {
        return Err(fork_unavailable());
    }
    let retention_status = if request.ephemeral || request.archived {
        let status = call("harness_status", Value::Null)?;
        let retention: SessionRetentionCapabilities =
            serde::Deserialize::deserialize(&status).unwrap_or_default();
        if request.ephemeral && retention.ephemeral_session_protocol != Some(1) {
            return Err(tr!(
                "this harness does not support --ephemeral (requires ephemeralSessionProtocol: 1)",
                "ce harness ne prend pas en charge --ephemeral (ephemeralSessionProtocol: 1 requis)"
            )
            .to_owned());
        }
        if request.archived && (bash || status["sessionMetadataProtocol"].as_u64() != Some(1)) {
            return Err(tr!(
                "--archived requires a Kernel harness with sessionMetadataProtocol: 1",
                "--archived exige un harness Kernel avec sessionMetadataProtocol: 1"
            )
            .to_owned());
        }
        Some(status)
    } else {
        None
    };
    daemon.call("subscribe", Value::Null)?;
    let kept = choices::read(choices::path().as_deref());
    let mut params = json!({
        "consigne": request.prompt,
        "attachments": [],
        "permissionMode": request.mode,
    });
    if !request.images.is_empty() {
        params["images"] = json!(request.images);
    }
    let structured = request.output_schema.is_some();
    let system = if request.resume.is_none() {
        config::project_system(&request.folder)?
    } else {
        None
    };
    if request.workers
        || system.is_some()
        || structured
        || request.limits.active()
        || !request.extra_directories.is_empty()
    {
        let status = match retention_status {
            Some(status) => status,
            None => call("harness_status", Value::Null)?,
        };
        if let Some(schema) = request.output_schema {
            if status["outputSchemaProtocol"].as_u64() != Some(1) {
                return Err(tr!(
                    "--output-schema requires a Kernel harness with outputSchemaProtocol 1. Update the harness or select a compatible package with --harness.",
                    "--output-schema exige un harness Kernel avec outputSchemaProtocol 1. Mets le harness à jour ou sélectionne un paquet compatible avec --harness."
                )
                .to_owned());
            }
            params["outputSchema"] = schema;
        }
        if !request.extra_directories.is_empty() {
            if bash || !supports(&status, "extraDirectoriesProtocol") {
                let error = tr!(
                    "--add-dir requires a Kernel harness with extraDirectoriesProtocol: 1",
                    "--add-dir exige un harness Kernel avec extraDirectoriesProtocol: 1"
                );
                return report_capability_error(
                    request.format,
                    request.engine.as_deref(),
                    structured,
                    error,
                );
            }
            params["extraDirectories"] = json!(request.extra_directories);
        }
        if request.limits.active() {
            if bash || !supports(&status, "turnLimitsProtocol") {
                let error = tr!(
                    "--max-cost and --max-steps require a Kernel harness with turnLimitsProtocol: 1",
                    "--max-cost et --max-steps exigent un harness Kernel avec turnLimitsProtocol: 1"
                );
                return report_capability_error(
                    request.format,
                    request.engine.as_deref(),
                    structured,
                    error,
                );
            }
            if let Some(cost) = request.limits.max_cost {
                params["maxCostUsd"] = json!(cost);
            }
            if let Some(steps) = request.limits.max_steps {
                params["maxSteps"] = json!(steps);
            }
        }
        if let Some(system) = system {
            config::ProjectSystem::require_support(&status)?;
            system.put(&mut params);
        }
        if request.workers {
            if status["workersProtocol"].as_u64() != Some(1) {
                return Err(crate::workers_unavailable().to_owned());
            }
            params["workers"] = json!(true);
        }
    }
    let (method, mut task, engine) = match &request.resume {
        Some(resume) => {
            let past = past_session(&call, resume, Some(&request.folder))?;
            // Older journals name only the instance, which may have a different id.
            let engine = if past.engine_named {
                past.engine
            } else {
                let listed = call("harness_provider_instances", Value::Null)?;
                listed
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|instance| instance["id"] == past.engine)
                    .and_then(|instance| instance["driver"].as_str())
                    .map_or(past.engine, str::to_owned)
            };
            if let Some(account) = past.account {
                params["account"] = json!(account);
            }
            if let Some(instance) = past.instance {
                params["instance"] = json!(instance);
            }
            ("harness_resume", past.id, engine)
        }
        None => {
            if request.ephemeral {
                params["ephemeral"] = json!(true);
            }
            // Listed only when needed: to pick the engine, or a CLI's login below.
            let engines = match &request.engine {
                Some(_) => None,
                None => Some(call("harness_engines", Value::Null)?),
            };
            let engine = request
                .engine
                .or_else(|| {
                    let listed = engines.as_ref().and_then(Value::as_array);
                    choices::engine(
                        listed.map(Vec::as_slice).unwrap_or_default(),
                        kept["engine"].as_str(),
                        bash,
                    )
                })
                .ok_or_else(|| {
                    tr!(
                        "the harness announces no usable engine",
                        "le harness n’annonce aucun moteur utilisable"
                    )
                    .to_owned()
                })?;
            // In place, as the interface works: what the turn changes is in the folder when
            // it ends. A worktree only when asked: nothing here brings its changes back.
            let placement = request.placement.as_deref().unwrap_or("folder");
            params["repo"] = json!(request.folder);
            params["placement"] = json!(placement);
            if let Some(instance) = cli_instance(&call, &engine, engines)? {
                params["instance"] = json!(instance);
            }
            ("harness_start", crate::tui::new_task_id(), engine)
        }
    };
    if structured && engine != "codex" {
        return Err(trf!(
            "--output-schema requires Codex (selected engine: {engine}). Use --engine codex or continue a Codex session.",
            "--output-schema exige Codex (moteur sélectionné : {engine}). Utilise --engine codex ou reprends une session Codex."
        ));
    }
    if bash {
        let account = call("harness_account", json!({"provider": engine}))?;
        if account["connected"] != true {
            if let Some(error) = account["error"].as_str() {
                return Err(error.to_owned());
            }
            return Err(trf!(
                "{engine} is signed out. Run orcli --harness bash login {engine}, or select a connected engine.",
                "{engine} est déconnecté. Lance orcli --harness bash login {engine}, ou sélectionne un moteur connecté."
            ));
        }
    }
    let previous = &kept["engines"][&engine];
    if let Some(model) = request
        .model
        .as_deref()
        .or_else(|| previous["model"].as_str())
    {
        params["model"] = json!(model);
    }
    if let Some(effort) = request
        .effort
        .as_deref()
        .or_else(|| previous["effort"].as_str())
    {
        params["effort"] = json!(effort);
    }
    params["engine"] = json!(engine);
    if is_interrupted() {
        let error = stopped();
        if let (Format::Json, Some(scope)) = (request.format, request.review_scope) {
            review::write_status("failed", Some(scope), None, Some(&error));
        } else {
            eprintln!("{error}");
        }
        return Ok(INTERRUPTED);
    }
    if request.fork {
        task = fork_task(daemon, &task)?;
    }
    params["taskId"] = json!(task);
    let started = Instant::now();
    let admission = daemon.call(method, params);
    if let Err(error) = admission {
        if request.format == Format::Text || request.review_scope.is_some() {
            return Err(error);
        }
        let answer = Outcome {
            text: String::new(),
            error: Some(error.clone()),
            denied: Vec::new(),
        };
        write_result(
            request.format,
            None,
            Some(&task),
            Some(&engine),
            started.elapsed(),
            &answer,
            Details {
                structured,
                ..Details::default()
            },
        );
        return Err(error);
    }

    let mut outcome = Outcome {
        text: String::new(),
        error: None,
        denied: Vec::new(),
    };
    // Whether text was streamed since the last committed message.
    let mut streamed = false;
    // Whether a message ended since the last text: the next one starts a paragraph.
    let mut new_message = false;
    let mut last_answer = None;
    let mut structured_entry = None;
    let mut ran = false;
    let mut stdout = std::io::stdout();
    let mut tools = ToolEvents::default();
    let mut interrupted = false;
    let limit = request.timeout.unwrap_or(TURN_LIMIT);
    // Whether the daemon takes a note with a refusal, asked at the first card.
    let mut notes = None;
    loop {
        if is_interrupted() {
            let _ = daemon.call("harness_stop", json!({ "taskId": task }));
            outcome.error = Some(stopped());
            interrupted = true;
            break;
        }
        let remaining = limit.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            let _ = daemon.call("harness_stop", json!({ "taskId": task }));
            outcome.error =
                Some(tr!("the turn took too long", "le tour a pris trop de temps").to_owned());
            break;
        }
        let event = match rx.recv_timeout(TICK.min(remaining)) {
            Ok(Incoming::Event(event)) => event,
            Ok(Incoming::Closed) | Err(RecvTimeoutError::Disconnected) => {
                outcome.error = Some(daemon.ssh_lost().unwrap_or_else(|| {
                    tr!(
                        "the orcharness-kerneld daemon stopped",
                        "le daemon orcharness-kerneld s’est arrêté"
                    )
                    .to_owned()
                }));
                break;
            }
            Err(RecvTimeoutError::Timeout) => continue,
        };
        // A card of this task or of one of its workers: no one is here to allow it. The
        // daemon sends every client every card: another window's is not refused here.
        if event["type"] == "card" && !card_of(&task, &event["card"]) {
            continue;
        }
        if event["type"] == "card" {
            let card = &event["card"];
            let name = card["name"].as_str().unwrap_or_default().to_owned();
            // A host command asks a human each time, whatever the mode.
            let hint = if request.review_scope.is_some() {
                tr!(
                    "review runs in read-only Plan mode",
                    "la revue se déroule en mode Plan, en lecture seule"
                )
            } else if name == "bash.https" {
                tr!(
                    "HTTPS access in Bash Auto needs an interactive orcli",
                    "l’accès HTTPS en Bash Auto demande un orcli interactif"
                )
            } else if name == "command.once" {
                tr!(
                    "a host command needs an interactive orcli",
                    "une commande sur la machine demande un orcli interactif"
                )
            } else {
                tr!("see --mode auto or --yolo", "vois --mode auto ou --yolo")
            };
            eprintln!(
                "{}",
                trf!(
                    "permission refused: {name} (no one to answer; {hint})",
                    "autorisation refusée : {name} (personne pour répondre ; {hint})"
                )
            );
            let mut answer = json!({ "cardId": card["id"], "decision": "deny", "scope": "once" });
            if *notes.get_or_insert_with(|| takes_notes(daemon)) {
                answer["note"] = json!(if request.review_scope.is_some() {
                    "This is a read-only review and no one can approve a permission request. \
                     Continue within the review scope using read-only tools."
                } else {
                    refusal_note(&name)
                });
            }
            outcome.denied.push(name);
            if let Err(error) = daemon.call("harness_answer", answer) {
                outcome.error = Some(error);
                break;
            }
            continue;
        }
        // A question of the model: no one is here to answer, it goes on without waiting
        // for the harness to give up on an answer.
        if event["type"] == "question" {
            let question = &event["question"];
            if !card_of(&task, question) {
                continue;
            }
            let skipped = json!({ "questionId": question["id"], "answers": {} });
            if let Err(error) = daemon.call("harness_answer_question", skipped) {
                outcome.error = Some(error);
                break;
            }
            if request.format == Format::JsonStream {
                crate::say(
                    json!({ "type": "question", "question": question, "status": "skipped" }),
                );
            }
            continue;
        }
        if event["taskId"].as_str() != Some(task.as_str()) {
            continue;
        }
        match event["type"].as_str().unwrap_or_default() {
            "delta" if !structured && event["kind"].as_str().unwrap_or("text") == "text" => {
                let text = event["text"].as_str().unwrap_or_default();
                streamed = true;
                let text = separated(&mut new_message, &outcome.text, text);
                emit_text(&mut stdout, &mut outcome, request.format, &text);
            }
            "entries" => {
                let entries = &event["entries"];
                if structured {
                    if let Some((seq, text)) =
                        event["seq"].as_i64().zip(assistant_text(entries).last())
                    {
                        structured_entry = Some((seq, text));
                    }
                } else {
                    let mut committed = false;
                    for text in assistant_text(entries) {
                        // A message that was not streamed: its committed text, once.
                        if !streamed {
                            let shown = separated(&mut new_message, &outcome.text, &text);
                            emit_text(&mut stdout, &mut outcome, request.format, &shown);
                        }
                        new_message = true;
                        last_answer = Some(text);
                        committed = true;
                    }
                    // The stream was that message's: the next one may come committed only.
                    if committed {
                        streamed = false;
                    }
                }
                if request.format == Format::JsonStream {
                    tools.emit(entries, crate::say);
                }
            }
            "status" => {
                if let Some(error) = event["error"].as_str() {
                    outcome.error = Some(error.to_owned());
                }
                match event["state"].as_str() {
                    Some("running") => ran = true,
                    // `idle` also precedes the first turn of a task that just opened.
                    Some("idle") if ran => break,
                    Some("failed" | "closed") => {
                        outcome.error.get_or_insert_with(|| {
                            tr!("the task failed", "la tâche a échoué").to_owned()
                        });
                        break;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    let took = started.elapsed();
    if structured && !outcome.denied.is_empty() {
        outcome.error.get_or_insert_with(|| {
            tr!(
                "The turn requested a permission that could not be granted",
                "Le tour a demandé une autorisation qui n’a pas pu être accordée"
            )
            .to_owned()
        });
    }
    let mut structured_reply = None;
    if structured && outcome.error.is_none() {
        // The transcript drops the source marker. Only the journal can identify the
        // validated reply, and its turn must match the latest completion.
        let reply = call(
            "harness_journal",
            json!({
                "taskId": task, "limit": 2,
                "kinds": ["turn.started", "turn.finished", "turn.failed", "engine.message"],
            }),
        )
        .and_then(|events| {
            let missing = || {
                tr!(
                    "--output-schema: the harness published no validated final reply for this turn",
                    "--output-schema : le harness n’a publié aucune réponse finale validée pour ce tour"
                )
                .to_owned()
            };
            let events = events.as_array().map(Vec::as_slice).unwrap_or_default();
            if let Some(failed) = events.first().filter(|event| event["kind"] == "turn.failed") {
                return Err(failed["payload"]["error"]
                    .as_str()
                    .map_or_else(missing, str::to_owned));
            }
            let [finished, reply, ..] = events else {
                return Err(missing());
            };
            if finished["kind"] != "turn.finished"
                || !finished["turn"].is_u64()
                || reply["turn"] != finished["turn"]
                || reply["kind"] != "engine.message"
            {
                return Err(missing());
            }
            let payload = &reply["payload"];
            let text = if payload["source"] == "outputSchema" && payload["final"] == true {
                payload["text"].as_str()
            } else {
                // Journal views cap the payload at 4 KiB. Match the full committed text
                // by sequence and confirm the truncated payload had the structured marker.
                structured_entry
                    .as_ref()
                    .filter(|(seq, text)| {
                        reply["seq"] == *seq && payload["truncated"].as_str().is_some_and(|prefix| {
                            json!({"text": text, "final": true, "source": "outputSchema"})
                                .to_string()
                                .starts_with(prefix)
                        })
                    })
                    .map(|(_, text)| text.as_str())
            }
            .ok_or_else(missing)?;
            serde_json::from_str::<Value>(text)
                .ok()
                .filter(Value::is_object)
                .ok_or_else(|| {
                    tr!(
                        "--output-schema: the validated final reply is not a JSON object",
                        "--output-schema : la réponse finale validée n’est pas un objet JSON"
                    )
                    .to_owned()
                })
        });
        match reply {
            Ok(reply) => structured_reply = Some(reply),
            Err(error) => outcome.error = Some(error),
        }
    }
    let mut usage_params = activity::params(&task);
    if let Some(kinds) = usage_params["kinds"].as_array_mut() {
        kinds.push(json!("turn.started"));
    }
    let events = daemon
        .call("harness_journal", usage_params)
        .unwrap_or_default();
    let spent = Activity::read(&events);
    let (model, usage) = turn_usage(&events);
    let worktree = if request.ephemeral {
        // The close reply confirms cleanup. No closed status follows it, and the
        // in-memory journal must be read before the daemon discards it.
        let details = worktree(&call, &task);
        if let Err(error) = call("harness_close", json!({ "taskId": task })) {
            outcome.error.get_or_insert(error);
        }
        details
    } else {
        close(daemon, rx, &task);
        if request.archived {
            if let Err(error) = crate::sessions::set_archived(daemon, &task, true) {
                let error = trf!(
                    "could not archive session {task}: {error}",
                    "impossible d’archiver la session {task} : {error}"
                );
                if outcome.error.is_some() {
                    eprintln!("{error}");
                } else {
                    outcome.error = Some(error);
                }
            }
        }
        worktree(&call, &task)
    };
    let saved = request
        .output
        .filter(|_| !structured || structured_reply.is_some())
        .map_or(Ok(()), |path| {
            let json = structured_reply.as_ref().map(Value::to_string);
            let answer = json
                .as_deref()
                .or(last_answer.as_deref())
                .unwrap_or(&outcome.text);
            std::fs::write(&path, answer).map_err(|error| {
                let path = path.display();
                trf!(
                    "could not write the answer to {path}: {error}",
                    "impossible d’écrire la réponse dans {path} : {error}"
                )
            })
        });

    if request.review_scope.is_some() && !outcome.denied.is_empty() {
        outcome.error.get_or_insert_with(|| {
            tr!(
                "The review requested a permission that could not be granted",
                "La revue a demandé une autorisation qui n’a pas pu être accordée"
            )
            .to_owned()
        });
    }
    if let Some(error) = &outcome.error {
        eprintln!("{}", trf!("error: {error}", "erreur : {error}"));
    }
    if request.format != Format::Text {
        write_result(
            request.format,
            request.review_scope,
            Some(&task),
            Some(&engine),
            took,
            &outcome,
            Details {
                structured,
                structured_reply,
                model,
                spent,
                usage,
                worktree,
            },
        );
    } else {
        if let Some(reply) = structured_reply {
            crate::say(reply);
        } else if !outcome.text.is_empty() && !outcome.text.ends_with('\n') {
            crate::say("");
        }
        if let Some(worktree) = &worktree {
            eprintln!("{}", in_worktree(worktree));
        }
        eprintln!("{}", summary(took, &spent, &task));
    }
    saved?;
    // A refused card failed what the turn was asked: it says so by its code too.
    Ok(match (interrupted, &outcome.error) {
        (true, _) => INTERRUPTED,
        (false, Some(_)) => 1,
        (false, None) if !outcome.denied.is_empty() => 1,
        (false, None) => 0,
    })
}

#[derive(Default)]
struct Details {
    structured: bool,
    structured_reply: Option<Value>,
    model: Option<String>,
    spent: Activity,
    usage: Value,
    worktree: Option<Value>,
}

fn write_result(
    format: Format,
    scope: Option<&review::Scope>,
    task: Option<&str>,
    engine: Option<&str>,
    took: Duration,
    outcome: &Outcome,
    details: Details,
) {
    let mut answer = json!({
        "result": if details.structured {
            details.structured_reply.unwrap_or(Value::Null)
        } else {
            json!(outcome.text)
        },
        "isError": outcome.error.is_some(),
        "error": outcome.error,
        "taskId": task,
        "engine": engine,
        "model": details.model,
        "durationMs": took.as_millis() as u64,
        "costUsd": details.spent.usd,
        "contextTokens": details.spent.tokens,
        "usage": details.usage,
        "toolCalls": details.spent.tools,
        "permissionDenials": outcome.denied,
        "worktree": details.worktree,
    });
    if format == Format::JsonStream {
        answer["type"] = json!("result");
    }
    if let Some(scope) = scope {
        answer["scope"] = json!(scope);
        answer["status"] = json!(if outcome.error.is_some() {
            "failed"
        } else {
            "completed"
        });
    }
    crate::say(answer);
}

fn supports(status: &Value, capability: &str) -> bool {
    status[capability]
        .as_u64()
        .is_some_and(|version| version >= 1)
}

fn report_capability_error(
    format: Format,
    engine: Option<&str>,
    structured: bool,
    error: &str,
) -> Result<u8, String> {
    if format != Format::Text {
        write_result(
            format,
            None,
            None,
            engine,
            Duration::ZERO,
            &Outcome {
                text: String::new(),
                error: Some(error.to_owned()),
                denied: Vec::new(),
            },
            Details {
                structured,
                ..Details::default()
            },
        );
    }
    Err(error.to_owned())
}

/// Whether the daemon takes a note with a refusal (`denialNoteProtocol`, harness 0.2.11):
/// one that does not would leave the card pending on the unknown field.
fn takes_notes(daemon: &Daemon) -> bool {
    daemon
        .call("harness_status", Value::Null)
        .is_ok_and(|status| status["denialNoteProtocol"].as_u64() >= Some(1))
}

/// What the model reads with a card refused because no one is here: without it, the daemon
/// says "the user refused this request", and the model offers to ask again. English, as
/// every text the model reads.
fn refusal_note(card: &str) -> &'static str {
    if card == "command.once" {
        "No one can answer: orcli runs this turn in print mode (-p), which refuses every \
         card. A host command needs an interactive orcli. Do not ask again in this turn; \
         tell the user what to run there."
    } else {
        "No one can answer: orcli runs this turn in print mode (-p), which refuses every \
         card. Do not ask again in this turn; tell the user what it needs: an interactive \
         orcli, or a run with --mode auto or --yolo."
    }
}

/// Closes `task` and waits until the daemon says it is (`closed`), within [`CLOSE_WAIT`]: a
/// task left open keeps its kernel, and the daemon refuses to reopen it for a `-c` or `-s`
/// that follows at once. The close is queued behind a turn still stopping.
fn close(daemon: &Daemon, events: &Receiver<Incoming>, task: &str) {
    if daemon
        .call("harness_close", json!({ "taskId": task }))
        .is_err()
    {
        return;
    }
    let deadline = Instant::now() + CLOSE_WAIT;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Ok(Incoming::Event(event)) = events.recv_timeout(left) else {
            return;
        };
        if event["type"] == "status"
            && event["taskId"] == task
            && matches!(event["state"].as_str(), Some("closed" | "failed"))
        {
            return;
        }
    }
}

/// Where a task that does not work in place keeps its changes, from its `task.created`: its
/// worktree (`path`, detached, no branch) and the commit it started from (`base`). `None` in
/// place, or when the journal does not say.
fn worktree(call: &dyn Fn(&str, Value) -> Result<Value, String>, task: &str) -> Option<Value> {
    let created = call(
        "harness_journal",
        json!({ "limit": 1, "taskId": task, "kind": "task.created" }),
    )
    .ok()?;
    let payload = &created.get(0)?["payload"];
    (payload["inPlace"] == false && payload["worktree"].is_string())
        .then(|| json!({ "path": payload["worktree"], "base": payload["base"] }))
}

/// The line that says where a worktree task's changes are: nothing brings them back here.
fn in_worktree(worktree: &Value) -> String {
    let path = worktree["path"].as_str().unwrap_or_default();
    let base: String = worktree["base"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(7)
        .collect();
    trf!(
        "changes stay in the worktree {path} (detached from {base}, no branch), not in this folder",
        "les changements restent dans le worktree {path} (détaché de {base}, sans branche), pas dans ce dossier"
    )
}

/// What a turn stopped by Ctrl+C or a signal says.
fn stopped() -> String {
    tr!(
        "interrupted: the turn was stopped",
        "interrompu : le tour a été arrêté"
    )
    .to_owned()
}

/// Whether a card is of `task` or of one of its workers (`<task>-w<n>`).
fn card_of(task: &str, card: &Value) -> bool {
    card["taskId"].as_str().is_some_and(|id| {
        id == task
            || id
                .strip_prefix(task)
                .and_then(|rest| rest.strip_prefix("-w"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn emit_text(stdout: &mut impl Write, outcome: &mut Outcome, format: Format, text: &str) {
    outcome.text.push_str(text);
    match format {
        Format::Text => {
            let _ = stdout.write_all(text.as_bytes());
            let _ = stdout.flush();
        }
        Format::Json => {}
        Format::JsonStream => crate::say(json!({ "type": "text", "text": text })),
    }
}

/// The tokens of the turn that just ran and the model that wrote most of them, from its
/// `budget.usage` events: the counts the cost comes from, whatever the engine. `null` when
/// the journal has none.
fn turn_usage(events: &Value) -> (Option<String>, Value) {
    let rows = events.as_array().map(Vec::as_slice).unwrap_or_default();
    let latest = |kind: &str| {
        rows.iter()
            .filter(|event| event["kind"] == kind)
            .filter_map(|event| event["turn"].as_u64())
            .max()
    };
    let Some(turn) = latest("turn.started").or_else(|| latest("budget.usage")) else {
        return (None, Value::Null);
    };
    let mut counted = rows
        .iter()
        .filter(|event| event["kind"] == "budget.usage" && event["turn"].as_u64() == Some(turn))
        .peekable();
    if counted.peek().is_none() {
        return (None, Value::Null);
    }
    let (mut input, mut output, mut read, mut written) = (0, 0, 0, 0);
    let mut wrote: HashMap<&str, u64> = HashMap::new();
    for model in
        counted.flat_map(|event| event["payload"]["models"].as_array().into_iter().flatten())
    {
        let count = |key: &str| model[key].as_u64().unwrap_or(0);
        input += count("input");
        output += count("output");
        read += count("cacheRead");
        written += count("cacheWrite") + count("cacheWriteLong");
        if let Some(name) = model["model"].as_str() {
            *wrote.entry(name).or_default() += count("output");
        }
    }
    let model = wrote
        .into_iter()
        .max_by_key(|(_, tokens)| *tokens)
        .map(|(name, _)| name.to_owned());
    let usage = json!({
        "inputTokens": input, "outputTokens": output,
        "cacheReadTokens": read, "cacheWriteTokens": written,
    });
    (model, usage)
}

/// `text`, the start of a new message when one ended before it (`new_message`), as a
/// paragraph of its own: the turn's messages were written end to end (`…tests.Cause : …`).
fn separated(new_message: &mut bool, before: &str, text: &str) -> String {
    if !std::mem::take(new_message) {
        return text.to_owned();
    }
    let gap = if before.is_empty() || before.ends_with("\n\n") {
        ""
    } else if before.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{gap}{text}")
}

/// The result block names its call by id. Keep the start's name and target for it.
#[derive(Default)]
struct ToolEvents {
    running: HashMap<String, Value>,
}

impl ToolEvents {
    fn emit(&mut self, entries: &Value, mut emit: impl FnMut(Value)) {
        for block in entries
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|entry| entry["content"].as_array().into_iter().flatten())
        {
            match block["type"].as_str() {
                Some("tool_use") => {
                    let Some(id) = block["id"].as_str() else {
                        continue;
                    };
                    let input = &block["input"];
                    let target = input["title"]
                        .as_str()
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                        .map_or_else(|| crate::tui::target_of(input), str::to_owned);
                    let step = json!({
                        "type": "tool", "id": id, "name": block["name"],
                        "target": target, "status": "running",
                    });
                    self.running.insert(id.to_owned(), step.clone());
                    emit(step);
                }
                Some("tool_result") => {
                    let Some(id) = block["toolUseId"].as_str() else {
                        continue;
                    };
                    let mut step = self.running.remove(id).unwrap_or_else(
                        || json!({ "type": "tool", "id": id, "name": null, "target": null }),
                    );
                    step["status"] = block["status"].clone();
                    emit(step);
                }
                _ => {}
            }
        }
    }
}

/// An exact id can be looked up directly. For the last session, creation and turn
/// events share the same journal order. Read pages until one belongs to this folder.
pub(crate) fn fork_unavailable() -> String {
    tr!(
        "--fork requires the Kernel harness",
        "--fork exige le harness Kernel"
    )
    .to_owned()
}

pub(crate) fn fork_resume(
    daemon: &Daemon,
    resume: &Resume,
    folder: Option<&Path>,
) -> Result<String, String> {
    let past = past_session(
        &|method, params| daemon.call(method, params),
        resume,
        folder,
    )?;
    fork_task(daemon, &past.id)
}

fn fork_task(daemon: &Daemon, source: &str) -> Result<String, String> {
    let checkpoints = daemon.call(
        "harness_journal",
        json!({
            "taskId": source, "limit": 1,
            "kinds": ["checkpoint.created", "checkpoint.restored", "task.rebased"]
        }),
    )?;
    let points = sessions::fork_points(&checkpoints);
    let point = points.first().ok_or_else(|| {
        trf!(
            "session {source} has no checkpoint to fork",
            "la session {source} n’a aucun checkpoint à bifurquer"
        )
    })?;
    let id = crate::tui::new_task_id();
    let created = daemon.call(
        "harness_fork_task",
        json!({ "taskId": source, "checkpoint": point.checkpoint, "forkId": id }),
    )?;
    if created["taskId"] != id {
        return Err(trf!(
            "the harness did not confirm fork {id} of session {source}",
            "le harness n’a pas confirmé la bifurcation {id} de la session {source}"
        ));
    }
    Ok(id)
}

fn past_session(
    call: &dyn Fn(&str, Value) -> Result<Value, String>,
    resume: &Resume,
    folder: Option<&Path>,
) -> Result<Past, String> {
    let with_current_engine = |mut past: Past| {
        let changes = call(
            "harness_journal",
            json!({ "limit": 1, "taskId": past.id, "kind": "task.engine_changed" }),
        )?;
        if let Some(change) = changes.as_array().and_then(|events| events.first()) {
            past.apply_engine_change(change);
        }
        Ok(past)
    };
    let by_id = |id: &str| {
        let created = call(
            "harness_journal",
            json!({ "limit": 1, "taskId": id, "kind": "task.created" }),
        )?;
        Ok::<_, String>(sessions::read_with_workers(&created, &Value::Null).pop())
    };
    if let Resume::Id(id) = resume {
        return with_current_engine(by_id(id)?.ok_or_else(|| {
            trf!(
                "no session {id} in the journal",
                "aucune session {id} dans le journal"
            )
        })?);
    }

    let mut before = None;
    let mut seen = HashSet::new();
    loop {
        let page = call(
            "harness_journal",
            json!({ "limit": sessions::JOURNAL_LIMIT, "beforeSeq": before }),
        )?;
        let Some(last) = page.as_array().and_then(|page| page.last()) else {
            break;
        };
        for event in page.as_array().into_iter().flatten() {
            let Some(id) = event["taskId"].as_str() else {
                continue;
            };
            let past = match event["kind"].as_str() {
                Some("task.created") if seen.insert(id.to_owned()) => {
                    sessions::read(&json!([event]), &Value::Null).pop()
                }
                Some("turn.started") if seen.insert(id.to_owned()) => by_id(id)?,
                _ => continue,
            };
            if let Some(past) = past.filter(|past| {
                past.coordinator.is_none()
                    && folder.is_none_or(|folder| sessions::same_folder(&past.repo, folder))
            }) {
                let archive = call(
                    "harness_journal",
                    json!({ "limit": 1, "taskId": past.id, "kind": "task.archive_set" }),
                )?;
                if archive[0]["payload"]["archived"] == true {
                    continue;
                }
                return with_current_engine(past);
            }
        }
        before = Some(last["seq"].as_i64().ok_or_else(|| {
            tr!(
                "the journal page has no sequence number",
                "la page du journal n’a pas de numéro de séquence"
            )
            .to_owned()
        })?);
    }
    Err(if folder.is_some() {
        tr!(
            "no session to resume in this folder",
            "aucune session à reprendre dans ce dossier"
        )
    } else {
        tr!("no session to resume", "aucune session à reprendre")
    }
    .to_owned())
}

/// The instance of the engine's own CLI the turn runs on, its own account reading signed
/// out (`doctor::cli_login`), as the interface picks it. Only the listing of instances is
/// asked when none of them borrows a ready CLI's login of `engine`; then the engines (for
/// its provider, unless `engines` has them) and its own account. Its CLI's account is
/// read only once the own one reads signed out. A refused listing fails only an engine
/// that signs in, whose choice needs it.
fn cli_instance(
    call: &dyn Fn(&str, Value) -> Result<Value, String>,
    engine: &str,
    engines: Option<Value>,
) -> Result<Option<String>, String> {
    let listed = call("harness_provider_instances", Value::Null);
    let instances = match &listed {
        Ok(listed) => listed.as_array().map(Vec::as_slice).unwrap_or_default(),
        Err(_) => &[],
    };
    // Every instance counts as signed in here: is there one to ask about at all?
    if listed.is_ok() && crate::doctor::cli_login(true, engine, instances, |_| true).is_none() {
        return Ok(None);
    }
    let engines = match engines {
        Some(engines) => engines,
        None => call("harness_engines", Value::Null)?,
    };
    let provider = engines
        .as_array()
        .into_iter()
        .flatten()
        .find(|described| described["id"] == engine && described["accounts"] == true)
        .and_then(|described| described["provider"].as_str());
    // An engine without accounts never runs on a CLI's login: a refused listing is not
    // its concern, and the harness says at the start what it lacks.
    let Some(provider) = provider else {
        return Ok(None);
    };
    if let Err(error) = &listed {
        return Err(error.clone());
    }
    let own = call("harness_account", json!({ "provider": provider }))?;
    let connected = |instance: &str| {
        let params = json!({ "provider": provider, "instance": instance });
        call("harness_account", params).is_ok_and(|account| account["connected"] == true)
    };
    let picked = crate::doctor::cli_login(
        crate::doctor::signed_out(&own),
        engine,
        instances,
        connected,
    );
    Ok(picked.map(str::to_owned))
}

/// The text of each committed assistant message, with its blocks joined.
fn assistant_text(entries: &Value) -> impl Iterator<Item = String> + '_ {
    entries
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["role"] == "assistant")
        .filter_map(|entry| {
            let mut blocks = entry["content"]
                .as_array()
                .into_iter()
                .flatten()
                // A plan the harness sets apart is the model's answer too.
                .filter(|block| block["type"] == "text" || block["type"] == "plan")
                .filter_map(|block| block["text"].as_str());
            let mut text = blocks.next()?.to_owned();
            for block in blocks {
                text.push_str(block);
            }
            Some(text)
        })
}

/// `done in 3.2 s · 11,279 tokens · $0.0016 · desk-cli-…`, on standard error.
fn summary(took: Duration, spent: &Activity, task: &str) -> String {
    let seconds = format!("{:.1}", took.as_secs_f64());
    let mut parts = vec![trf!("done in {seconds} s", "fini en {seconds} s")];
    if let Some(tokens) = spent.tokens {
        let tokens = activity::count(tokens);
        parts.push(trf!("{tokens} tokens", "{tokens} jetons"));
    }
    if let Some(usd) = spent.usd {
        parts.push(activity::dollars(usd));
    }
    parts.push(task.to_owned());
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    /// 09/12/2026: a `-p` run refused every card the daemon broadcast, a window's
    /// `command.once` included. Only its own task's and its workers' now.
    #[test]
    fn only_cards_of_the_task_and_its_workers_are_refused() {
        let card = |task: &str| json!({ "id": "c", "taskId": task });
        assert!(card_of("desk-a", &card("desk-a")));
        assert!(card_of("desk-a", &card("desk-a-w3")));
        for other in ["desk-b", "desk-ab", "desk-a-wx", "desk-a-w", "desk-a-w1-w2"] {
            assert!(!card_of("desk-a", &card(other)), "{other}");
        }
        assert!(!card_of("desk-a", &json!({ "id": "c" })));
    }

    use super::*;
    use crate::i18n::{with, Lang};

    #[cfg(unix)]
    #[test]
    fn a_structured_turn_uses_the_committed_reply_over_stdio() {
        let dir = tempfile::tempdir().unwrap();
        let text = json!({"answer": "x".repeat(5_000)}).to_string();
        let entries = json!([{
            "role": "assistant", "content": [{"type": "text", "text": text}]
        }]);
        std::fs::write(dir.path().join("entries.json"), entries.to_string()).unwrap();
        let payload = json!({"text": text, "final": true, "source": "outputSchema"}).to_string();
        let journal = dir.path().join("journal.json");
        let events = json!([
            {"kind": "turn.finished", "turn": 1},
            {"kind": "engine.message", "turn": 1, "seq": 15, "payload": {"truncated": &payload[..4096]}},
        ]);
        std::fs::write(&journal, events.to_string()).unwrap();
        let program = crate::daemon::tests::script(
            dir.path(),
            r#"
while IFS= read -r line; do
    id=${line#*'"id":'}
    id=${id%%,*}
    case "$line" in
        *'"method":"harness_status"'*) result='{"outputSchemaProtocol":1}' ;;
        *'"method":"subscribe"'*) result='{}' ;;
        *'"method":"harness_provider_instances"'*) result='[]' ;;
        *'"method":"harness_start"'*'"engine":"codex"'*'"outputSchema":{"additionalProperties":false,"properties":{"answer":{"type":"string"}},"required":["answer"],"type":"object"}'*)
            task=${line#*'"taskId":"'}
            task=${task%%'"'*}
            printf '{"event":{"type":"status","taskId":"%s","state":"running"}}\n' "$task"
            printf '{"event":{"type":"delta","taskId":"%s","text":"unvalidated"}}\n' "$task"
            printf '{"event":{"type":"entries","taskId":"%s","seq":15,"entries":%s}}\n' "$task" "$(cat "${0%/*}/entries.json")"
            printf '{"event":{"type":"status","taskId":"%s","state":"idle"}}\n' "$task"
            result='{}'
            ;;
        *'"method":"harness_journal"'*'"engine.message"'*)
            result="$(cat "${0%/*}/journal.json")"
            ;;
        *'"method":"harness_journal"'*) result='[]' ;;
        *'"method":"harness_close"'*)
            printf '{"event":{"type":"status","taskId":"%s","state":"closed"}}\n' "$task"
            result=null
            ;;
        *) exit 1 ;;
    esac
    printf '{"id":%s,"result":%s}\n' "$id" "$result"
done
"#,
        );
        let (tx, rx) = channel();
        let daemon = Daemon::spawn(&program, &dir.path().join("data"), move |event| {
            let _ = tx.send(event);
        })
        .unwrap();
        let answer = dir.path().join("answer.json");
        let request = || Request {
            prompt: "Return an answer".into(),
            folder: dir.path().to_owned(),
            engine: Some("codex".into()),
            model: None,
            effort: None,
            mode: "auto".into(),
            placement: None,
            workers: false,
            ephemeral: false,
            archived: false,
            fork: false,
            images: Vec::new(),
            timeout: None,
            limits: Limits::default(),
            extra_directories: Vec::new(),
            format: Format::Text,
            resume: None,
            output: Some(answer.clone()),
            output_schema: Some(json!({
                "type": "object", "properties": {"answer": {"type": "string"}},
                "required": ["answer"], "additionalProperties": false,
            })),
            review_scope: None,
        };
        assert_eq!(turn(&daemon, &rx, request(), false, || false), Ok(0));
        assert_eq!(std::fs::read_to_string(&answer).unwrap(), text);

        let failed = json!([
            {"kind": "turn.failed", "turn": 2, "payload": {"error": "Structured final response is not valid JSON"}},
            events[1].clone(),
        ]);
        std::fs::write(journal, failed.to_string()).unwrap();
        assert_eq!(turn(&daemon, &rx, request(), false, || false), Ok(1));
        assert_eq!(std::fs::read_to_string(answer).unwrap(), text);
    }

    #[cfg(unix)]
    #[test]
    fn project_system_on_print_start_is_exact_and_is_never_sent_on_resume() {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};

        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("harness");
        let calls = dir.path().join("calls.jsonl");
        let capability = dir.path().join("supports-pin");
        fs::write(
            &program,
            r#"#!/bin/sh
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$3/calls.jsonl"
    id=${line#*'"id":'}
    id=${id%%,*}
    case "$line" in
        *'"method":"subscribe"'*) reply='"result":{}' ;;
        *'"method":"harness_status"'*)
            if [ -f "$3/supports-pin" ]; then
                reply='"result":{"systemDigestProtocol":1}'
            else
                reply='"result":{}'
            fi ;;
        *'"method":"harness_provider_instances"'*|*'"kind":"task.engine_changed"'*) reply='"result":[]' ;;
        *'"kind":"task.created"'*) reply='"result":[{"kind":"task.created","taskId":"saved","payload":{"repo":"/saved","engine":"codex","system":{"id":"shared","digest":"saved-digest"}}}]' ;;
        *'"method":"harness_start"'*|*'"method":"harness_resume"'*) reply='"error":"fixture admission refusal"' ;;
        *) exit 1 ;;
    esac
    printf '{"id":%s,%s}\n' "$id" "$reply"
done
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let daemon = Daemon::spawn(&program, dir.path(), |_| {}).unwrap();
        let (_tx, rx) = channel();
        let invoke = |folder, resume| {
            fs::write(&calls, "").unwrap();
            let request = Request {
                prompt: "hello".into(),
                folder,
                engine: Some("codex".into()),
                model: None,
                effort: None,
                mode: "auto".into(),
                placement: None,
                workers: false,
                ephemeral: false,
                archived: false,
                fork: false,
                images: Vec::new(),
                timeout: None,
                limits: Limits::default(),
                extra_directories: Vec::new(),
                format: Format::Text,
                resume,
                output: None,
                output_schema: None,
                review_scope: None,
            };
            let result = turn(&daemon, &rx, request, false, || false);
            let calls = fs::read_to_string(&calls)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            (result, calls)
        };
        fs::write(&capability, "").unwrap();
        for (name, digit) in [("older", "a"), ("newer", "b")] {
            let project = dir.path().join(name);
            let nested = project.join("src");
            fs::create_dir_all(&nested).unwrap();
            assert!(Command::new("git")
                .args(["init", "-q"])
                .current_dir(&project)
                .status()
                .unwrap()
                .success());
            fs::create_dir(project.join(".orcli")).unwrap();
            let digest = digit.repeat(64);
            fs::write(
                project.join(".orcli/system.json"),
                json!({ "id": "shared", "digest": digest }).to_string(),
            )
            .unwrap();

            let (result, calls) = invoke(nested.clone(), None);
            assert_eq!(result, Err("fixture admission refusal".into()));
            let start = calls.last().unwrap();
            assert_eq!(start["method"], "harness_start");
            assert_eq!(start["params"]["system"], "shared");
            assert_eq!(start["params"]["systemDigest"], digest);
            assert_eq!(start["params"]["repo"], json!(nested));
            assert_eq!(start["params"]["permissionMode"], "auto");
        }

        fs::remove_file(capability).unwrap();
        let project = dir.path().join("older/src");
        let (result, calls) = invoke(project.clone(), None);
        assert!(result.unwrap_err().contains(".orcli/system.json"));
        assert_eq!(calls.last().unwrap()["method"], "harness_status");

        let (result, calls) = invoke(project, Some(Resume::Id("saved".into())));
        assert_eq!(result, Err("fixture admission refusal".into()));
        assert!(calls.iter().all(|call| call["method"] != "harness_status"));
        let resume = calls.last().unwrap();
        assert_eq!(resume["method"], "harness_resume");
        assert_eq!(resume["params"]["taskId"], "saved");
        assert!(resume["params"].get("system").is_none());
        assert!(resume["params"].get("systemDigest").is_none());
    }

    #[cfg(unix)]
    mod ephemeral {
        use super::*;
        use crate::daemon::tests::stdio_daemon;
        use std::{cell::Cell, fs};

        const DAEMON: &str = r#"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$1/calls"
    id=${line#*'"id":'}
    id=${id%%,*}
    method=${line#*'"method":"'}
    method=${method%%'"'*}
    case "$method" in
        harness_status) result=$(cat "$1/status") ;;
        subscribe) result='{}' ;;
        harness_provider_instances|harness_journal) result='[]' ;;
        harness_start)
            task=${line#*'"taskId":"'}
            task=${task%%'"'*}
            printf '{"event":{"type":"status","taskId":"%s","state":"running"}}\n' "$task"
            case $(cat "$1/ending") in
                success)
                    printf '{"event":{"type":"entries","taskId":"%s","entries":[{"role":"assistant","content":[{"type":"text","text":"fixture answer"}]}]}}\n' "$task"
                    printf '{"event":{"type":"status","taskId":"%s","state":"idle"}}\n' "$task"
                    ;;
                failure)
                    printf '{"event":{"type":"status","taskId":"%s","state":"idle","error":"fixture engine failed"}}\n' "$task"
                    ;;
            esac
            case "$line" in
                *'"ephemeral":true'*) ephemeral=yes ;;
            esac
            result='{}'
            ;;
        harness_stop) result=true ;;
        harness_close)
            if [ "$ephemeral" != yes ]; then
                printf '{"event":{"type":"status","taskId":"%s","state":"closed"}}\n' "$task"
            fi
            result=null
            ;;
        *) exit 1 ;;
    esac
    printf '{"id":%s,"result":%s}\n' "$id" "$result"
done
"#;

        fn run(dir: &Path, status: Value, ending: &str, ephemeral: bool) -> Result<u8, String> {
            fs::write(dir.join("status"), status.to_string()).unwrap();
            fs::write(dir.join("ending"), ending).unwrap();
            let (send, events) = channel();
            let daemon = stdio_daemon(dir, DAEMON, move |event| {
                let _ = send.send(Incoming::Event(event));
            });
            let checked = Cell::new(false);
            turn(
                &daemon,
                &events,
                Request {
                    prompt: "fixture prompt".to_owned(),
                    folder: dir.to_owned(),
                    engine: Some("fixture".to_owned()),
                    model: None,
                    effort: None,
                    mode: "auto".to_owned(),
                    placement: Some("worktree".to_owned()),
                    workers: false,
                    ephemeral,
                    archived: false,
                    fork: false,
                    images: Vec::new(),
                    timeout: None,
                    limits: Limits::default(),
                    extra_directories: Vec::new(),
                    format: Format::Json,
                    resume: None,
                    output: Some(dir.join("answer.txt")),
                    output_schema: None,
                    review_scope: None,
                },
                false,
                || ending == "cancel" && checked.replace(true),
            )
        }

        fn calls(dir: &Path) -> Vec<Value> {
            fs::read_to_string(dir.join("calls"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        #[test]
        fn ephemeral_print_refuses_unsupported_daemons_before_sending_a_prompt() {
            for status in [json!({}), json!({ "ephemeralSessionProtocol": 2 })] {
                let dir = tempfile::tempdir().unwrap();
                let error = run(dir.path(), status, "success", true).unwrap_err();
                assert!(error.contains("ephemeralSessionProtocol: 1"), "{error}");
                let calls = calls(dir.path());
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0]["method"], "harness_status");
                assert_eq!(calls[0]["params"], Value::Null);
            }
        }

        #[test]
        fn ephemeral_print_reads_live_details_and_closes_after_each_outcome() {
            for (ending, code) in [("success", 0), ("failure", 1), ("cancel", INTERRUPTED)] {
                let dir = tempfile::tempdir().unwrap();
                assert_eq!(
                    run(
                        dir.path(),
                        json!({ "ephemeralSessionProtocol": 1 }),
                        ending,
                        true
                    ),
                    Ok(code)
                );
                let calls = calls(dir.path());
                assert_eq!(calls[0]["method"], "harness_status");
                let start = &calls[3];
                assert_eq!(start["method"], "harness_start");
                assert_eq!(start["params"]["ephemeral"], true);
                for call in &calls[4..] {
                    assert_eq!(call["params"]["taskId"], start["params"]["taskId"]);
                }
                let rest = &calls[4..];
                if ending == "cancel" {
                    assert_eq!(rest[0]["method"], "harness_stop");
                }
                let [usage, details, close] = &rest[usize::from(ending == "cancel")..] else {
                    panic!("unexpected requests after start: {rest:?}");
                };
                assert_eq!(usage["method"], "harness_journal");
                assert_eq!(details["method"], "harness_journal");
                assert_eq!(details["params"]["kind"], "task.created");
                assert_eq!(close["method"], "harness_close");
                if ending == "success" {
                    assert_eq!(
                        fs::read_to_string(dir.path().join("answer.txt")).unwrap(),
                        "fixture answer"
                    );
                }
            }
        }

        #[test]
        fn ordinary_print_uses_the_same_start_without_requesting_ephemeral_retention() {
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(run(dir.path(), json!({}), "success", false), Ok(0));
            let calls = calls(dir.path());
            assert_eq!(calls[0]["method"], "subscribe");
            assert_eq!(calls[2]["method"], "harness_start");
            assert!(calls[2]["params"].get("ephemeral").is_none());
            assert_eq!(calls[4]["method"], "harness_close");
            assert_eq!(calls[5]["params"]["kind"], "task.created");
        }
    }

    #[test]
    fn a_print_resume_finds_the_latest_session_here_or_an_exact_id_anywhere() {
        let here = Path::new("here");
        let created = |id: &str, repo: &str| {
            json!({ "kind": "task.created", "taskId": id, "payload": {
                "repo": repo, "engine": "claude", "instance": "claude-cli", "account": "default"
            } })
        };
        let call = |method: &str, params: Value| {
            assert_eq!(method, "harness_journal");
            if params["kind"] == "task.archive_set" {
                return Ok(json!([]));
            }
            if params["kind"] == "task.engine_changed" {
                return Ok(if params["taskId"] == "old" {
                    json!([{ "kind": "task.engine_changed", "payload": { "to": "grok" } }])
                } else {
                    json!([])
                });
            }
            Ok(match params["taskId"].as_str() {
                Some("old") => json!([created("old", "here")]),
                Some("new") => json!([created("new", "elsewhere")]),
                Some("unknown") => json!([]),
                None if params["beforeSeq"].is_null() => json!([
                    { "kind": "turn.started", "seq": 8, "taskId": "new" },
                    { "kind": "turn.started", "seq": 7, "taskId": "new" },
                ]),
                None => {
                    assert_eq!(params["beforeSeq"], 7);
                    json!([{ "kind": "turn.started", "seq": 6, "taskId": "old" }])
                }
                _ => panic!("unexpected parameters: {params}"),
            })
        };
        let last = past_session(&call, &Resume::Last, Some(here)).unwrap();
        assert_eq!(last.id, "old");
        assert_eq!(last.engine, "grok");
        assert_eq!(last.instance, None);
        assert_eq!(last.account, None);
        let switched = past_session(&call, &Resume::Id("old".into()), Some(here)).unwrap();
        assert_eq!(switched, last);
        let named = past_session(&call, &Resume::Id("new".into()), Some(here)).unwrap();
        assert_eq!(named.id, "new");
        assert_eq!(named.engine, "claude");
        assert_eq!(named.instance.as_deref(), Some("claude-cli"));
        assert_eq!(named.account.as_deref(), Some("default"));
        let error = past_session(&call, &Resume::Id("unknown".into()), Some(here)).unwrap_err();
        assert_eq!(error, "aucune session unknown dans le journal");
    }

    /// 09/12/2026: `-p --placement worktree` left its changes in a worktree of the data
    /// folder and said nowhere which one. The worktree and its base are read from the journal.
    #[test]
    fn a_worktree_task_says_where_its_changes_are() {
        let created = |payload: Value| {
            move |method: &str, params: Value| {
                assert_eq!(method, "harness_journal");
                assert_eq!(params["kind"], "task.created");
                Ok(json!([{ "kind": "task.created", "payload": payload.clone() }]))
            }
        };
        let away = created(json!({
            "inPlace": false, "worktree": "/data/worktrees/desk-a", "base": "ddbd9d2a0b1c"
        }));
        let found = worktree(&away, "desk-a").unwrap();
        assert_eq!(
            found,
            json!({ "path": "/data/worktrees/desk-a", "base": "ddbd9d2a0b1c" })
        );
        assert_eq!(
            with(Lang::En, || in_worktree(&found)),
            "changes stay in the worktree /data/worktrees/desk-a (detached from ddbd9d2, no branch), not in this folder"
        );
        let here = created(json!({ "inPlace": true, "worktree": "/projets/demo" }));
        assert_eq!(worktree(&here, "desk-a"), None);
        assert_eq!(worktree(&|_: &str, _| Ok(json!([])), "desk-a"), None);
    }

    /// 09/12/2026: two messages of a turn read `…stops before \`n\`.Kévin, j'ai corrigé…`
    /// on stdout and in `result`. The second starts a paragraph of its own.
    #[test]
    fn a_new_message_starts_a_paragraph() {
        let mut new_message = true;
        assert_eq!(separated(&mut new_message, "tests.", "Cause"), "\n\nCause");
        assert!(!new_message);
        assert_eq!(separated(&mut new_message, "tests.", "Cause"), "Cause");
        for (before, gap) in [("a\n", "\n"), ("a\n\n", ""), ("", "")] {
            let mut new_message = true;
            assert_eq!(
                separated(&mut new_message, before, "b"),
                format!("{gap}b"),
                "{before:?}"
            );
        }
    }

    /// 09/12/2026: `--json` gave neither the model nor the tokens of the turn, so a run on
    /// the wrong model went unseen. Both come from the turn's `budget.usage` events.
    #[test]
    fn the_json_says_the_turn_s_model_and_tokens() {
        let counted = |turn: u64, models: Value| json!({ "kind": "budget.usage", "turn": turn, "payload": { "models": models } });
        let events = json!([
            counted(1, json!([{ "model": "old", "input": 9, "output": 900 }])),
            counted(2, json!([
                { "model": "claude-opus-5-5", "input": 2, "output": 110,
                  "cacheRead": 16281, "cacheWrite": 1, "cacheWriteLong": 252 },
            ])),
            counted(2, json!([
                { "model": "claude-haiku-5-5", "input": 5, "output": 20 },
                { "model": "claude-opus-5-5", "input": 2, "output": 193, "cacheRead": 3225 },
            ])),
            { "kind": "tool.requested", "turn": 2 },
        ]);
        let (model, usage) = turn_usage(&events);
        assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(
            usage,
            json!({ "inputTokens": 9, "outputTokens": 323,
                    "cacheReadTokens": 19506, "cacheWriteTokens": 253 })
        );
        assert_eq!(turn_usage(&json!([])), (None, Value::Null));
        let mut failed_turn = events;
        failed_turn.as_array_mut().unwrap().push(json!({
            "kind": "turn.started",
            "turn": 3,
        }));
        assert_eq!(turn_usage(&failed_turn), (None, Value::Null));
    }

    #[test]
    fn the_first_engine_not_turned_off_answers() {
        let engines = [
            json!({ "id": "opencode", "enabled": false }),
            json!({ "id": "codex" }),
        ];
        assert_eq!(
            choices::engine(&engines, Some("opencode"), false),
            Some("codex".into())
        );
        assert_eq!(
            choices::engine(&engines, Some("opencode"), true),
            Some("opencode".to_owned())
        );
        assert_eq!(choices::engine(&[], None, false), None);
    }

    /// A harness with Claude's CLI listed ready: its own account and its CLI's as given.
    /// Every call is kept in `calls`.
    fn harness<'a>(
        own: Value,
        cli: Value,
        calls: &'a std::cell::RefCell<Vec<String>>,
    ) -> impl Fn(&str, Value) -> Result<Value, String> + 'a {
        move |method, params| {
            calls.borrow_mut().push(method.to_owned());
            match (method, params["instance"].as_str()) {
                ("harness_provider_instances", _) => Ok(json!([
                    { "id": "claude-cli", "driver": "claude", "auth": "subscription",
                      "borrowed": true, "availability": { "state": "ready" } },
                ])),
                ("harness_engines", _) => Ok(json!([
                    { "id": "codex", "accounts": true, "provider": "chatgpt" },
                    { "id": "claude", "accounts": true, "provider": "claude" },
                ])),
                ("harness_account", None) => Ok(own.clone()),
                ("harness_account", Some(_)) => Ok(cli.clone()),
                _ => Err(format!("méthode inconnue : {method}")),
            }
        }
    }

    #[test]
    fn a_turn_names_the_cli_s_instance_only_when_the_own_account_reads_signed_out() {
        let calls = std::cell::RefCell::default();
        let signed_in = json!({ "connected": true });
        let cli = json!({ "connected": true, "borrowed": true });
        // An engine without a ready CLI's login: the listing alone is asked.
        let call = harness(signed_in.clone(), cli.clone(), &calls);
        assert_eq!(cli_instance(&call, "codex", None), Ok(None));
        assert_eq!(*calls.borrow(), ["harness_provider_instances"]);
        // Its own account signed in: the CLI's account is not read.
        calls.borrow_mut().clear();
        assert_eq!(cli_instance(&call, "claude", None), Ok(None));
        assert_eq!(
            *calls.borrow(),
            [
                "harness_provider_instances",
                "harness_engines",
                "harness_account"
            ]
        );
        // Signed out: its CLI's instance; a failed read of its own is not signed out.
        let call = harness(json!({ "connected": false }), cli.clone(), &calls);
        assert_eq!(
            cli_instance(&call, "claude", None),
            Ok(Some("claude-cli".into()))
        );
        let failed = json!({ "connected": false, "error": "délai dépassé" });
        let call = harness(failed, cli, &calls);
        assert_eq!(cli_instance(&call, "claude", None), Ok(None));
    }

    #[test]
    fn a_refused_listing_stops_only_an_engine_that_signs_in() {
        let calls = std::cell::RefCell::default();
        let call = harness(json!({ "connected": true }), json!({}), &calls);
        let refused = |method: &str, params: Value| match method {
            "harness_provider_instances" => Err("liste refusée".to_owned()),
            _ => call(method, params),
        };
        let engines = json!([{ "id": "opencode", "accounts": false }]);
        assert_eq!(cli_instance(&refused, "opencode", Some(engines)), Ok(None));
        assert_eq!(
            cli_instance(&refused, "claude", None),
            Err("liste refusée".to_owned())
        );
    }

    #[test]
    fn only_the_assistant_s_text_is_printed_from_entries() {
        let entries = json!([
            { "role": "user", "content": [{ "type": "text", "text": "salut" }] },
            { "role": "assistant", "content": [
                { "type": "reasoning", "text": "je réfléchis" },
                { "type": "text", "text": "bonjour" },
                { "type": "plan", "text": "1. lire" },
            ] },
        ]);
        assert_eq!(
            assistant_text(&entries).collect::<Vec<_>>(),
            ["bonjour1. lire"]
        );
    }

    #[test]
    fn the_summary_says_time_tokens_and_a_cost_under_a_cent() {
        let spent = Activity {
            tokens: Some(11279),
            usd: Some(0.0015756),
            ..Activity::default()
        };
        let line = |lang| {
            with(lang, || {
                summary(Duration::from_millis(3240), &spent, "desk-cli-1")
            })
        };
        assert_eq!(
            line(Lang::En),
            "done in 3.2 s · 11,279 tokens · $0.0016 · desk-cli-1"
        );
        assert_eq!(
            line(Lang::Fr),
            "fini en 3.2 s · 11 279 jetons · 0,0016 $ · desk-cli-1"
        );
    }
}
