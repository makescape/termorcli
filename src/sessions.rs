//! Session commands. The harness owns the history and each live task's state.
use crate::install::HarnessKind;
use crate::tui::{export::Export, sessions::same_folder};
use crate::{daemon::Daemon, endpoint, say, start_daemon, Options};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::Path;

pub mod wait;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    task_id: String,
    repo: Option<String>,
    title: Option<String>,
    state: Option<String>,
    updated_at_ms: Option<i64>,
    #[serde(default)]
    archived: bool,
}

#[derive(Deserialize)]
struct Snapshot {
    tasks: Vec<Row>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    id: String,
    folder: Option<String>,
    status: String,
    title: Option<String>,
    updated_at_ms: Option<i64>,
    archived: bool,
}

pub fn list(options: &Options) -> Result<(), String> {
    let folder = (!options.all && options.ssh.is_none())
        .then(std::env::current_dir)
        .transpose()
        .map_err(|error| trf!("current folder: {error}", "dossier courant : {error}"))?;
    let endpoint = endpoint(options)?;
    let daemon = endpoint.start(|_| {})?;
    let sessions = read_sessions(
        &daemon,
        endpoint.kind(),
        folder.as_deref(),
        options.archived,
    )?;
    let invalid = |error| trf!("session list: {error}", "liste des sessions : {error}");
    if options.json {
        say(serde_json::to_string(&sessions).map_err(invalid)?);
    } else {
        for session in sessions {
            say(format_args!(
                "{}\t{}\t{}\t{}",
                session.id,
                session.status,
                session.folder.as_deref().unwrap_or_default(),
                session.title.as_deref().unwrap_or_default(),
            ));
        }
    }
    Ok(())
}

fn read_sessions(
    daemon: &Daemon,
    kind: HarnessKind,
    folder: Option<&Path>,
    include_archived: bool,
) -> Result<Vec<Session>, String> {
    let invalid = |error| trf!("session list: {error}", "liste des sessions : {error}");
    let durable = if kind == HarnessKind::Kernel {
        let rows = daemon.call(
            "harness_sessions",
            json!({ "includeArchived": include_archived }),
        )?;
        Some(serde_json::from_value::<Vec<Row>>(rows).map_err(invalid)?)
    } else {
        None
    };
    let snapshot = daemon.call("subscribe", json!({ "includeArchived": include_archived }))?;
    let Snapshot { mut tasks } = serde_json::from_value(snapshot).map_err(invalid)?;
    let mut states = HashMap::new();
    let rows = match durable {
        Some(rows) => {
            // The Kernel snapshot is live only. Closed sessions come from the durable list.
            states.extend(
                tasks
                    .into_iter()
                    .filter_map(|row| Some((row.task_id, row.state?))),
            );
            rows
        }
        None => {
            // Bash restores its saved sessions into the snapshot, in no particular order.
            tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));
            tasks
        }
    };
    Ok(rows
        .into_iter()
        .filter(|row| {
            folder.is_none_or(|folder| {
                row.repo
                    .as_ref()
                    .is_some_and(|repo| same_folder(Path::new(repo), folder))
            })
        })
        .map(|row| Session {
            status: states
                .remove(&row.task_id)
                .or(row.state)
                .unwrap_or_else(|| "closed".into()),
            id: row.task_id,
            folder: row.repo,
            title: row.title,
            updated_at_ms: row.updated_at_ms,
            archived: row.archived,
        })
        .collect())
}

pub fn delete(options: &Options, id: &str) -> Result<(), String> {
    let daemon = start_for_mutation(options)?;
    require_session(&daemon, id)?;
    if !options.yes {
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Err(tr!(
                "sessions delete needs confirmation in a terminal or --yes",
                "sessions delete demande une confirmation dans un terminal ou --yes"
            )
            .to_owned());
        }
        eprintln!("{}", trf!(
            "Permanently delete {id}, its transcript, its worktree and uncommitted changes? [y/N]",
            "Supprimer définitivement {id}, sa transcription, son worktree et ses changements non commités ? [o/N]"
        ));
        let mut answer = String::new();
        stdin.read_line(&mut answer).map_err(|error| {
            trf!(
                "could not read confirmation: {error}",
                "impossible de lire la confirmation : {error}"
            )
        })?;
        if !matches!(
            answer.trim().to_ascii_lowercase().as_str(),
            "y" | "yes" | "o" | "oui"
        ) {
            return Ok(());
        }
    }
    daemon.call("harness_delete", json!({ "taskId": id }))?;
    say(trf!("Session {id} deleted.", "Session {id} supprimée."));
    Ok(())
}

pub fn archive(options: &Options, id: &str, archived: bool) -> Result<(), String> {
    let daemon = start_for_mutation(options)?;
    require_session(&daemon, id)?;
    set_archived(&daemon, id, archived)?;
    say(if archived {
        trf!("Session {id} archived.", "Session {id} archivée.")
    } else {
        trf!("Session {id} unarchived.", "Session {id} désarchivée.")
    });
    Ok(())
}

fn start_for_mutation(options: &Options) -> Result<Daemon, String> {
    let endpoint = endpoint(options)?;
    if endpoint.kind() == HarnessKind::Bash {
        return Err(tr!(
            "deleting and archiving sessions require the Kernel harness",
            "la suppression et l’archivage des sessions exigent le harness Kernel"
        )
        .to_owned());
    }
    endpoint.start(|_| {})
}

pub(crate) fn set_archived(daemon: &Daemon, id: &str, archived: bool) -> Result<(), String> {
    daemon.call(
        "harness_session_archive_set",
        json!({ "taskId": id, "archived": archived }),
    )?;
    Ok(())
}

fn require_session(daemon: &Daemon, id: &str) -> Result<(), String> {
    // The Kernel returns no creation entry for an unknown session.
    let created = daemon
        .call(
            "harness_journal",
            json!({ "taskId": id, "kind": "task.created", "limit": 1 }),
        )
        .map_err(|error| trf!("session {id}: {error}", "session {id} : {error}"))?;
    match created.as_array().map(Vec::as_slice) {
        Some([event]) if event["kind"] == "task.created" && event["taskId"] == id => Ok(()),
        Some([]) => Err(trf!("unknown session: {id}", "session inconnue : {id}")),
        _ => Err(trf!(
            "invalid journal for session {id}",
            "journal invalide pour la session {id}"
        )),
    }
}

pub fn export(options: &Options, id: &str, path: Option<&Path>) -> Result<(), String> {
    if path.is_some() && options.output.is_some() {
        return Err(tr!(
            "give the export path once, as a path or with --output",
            "indique une seule fois le chemin d’export, directement ou avec --output"
        )
        .to_owned());
    }
    let path = path.or(options.output.as_deref());
    if path.is_none()
        && (id.is_empty()
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))
    {
        return Err(trf!(
            "session ID {id:?} cannot be used as a filename; give a path with --output",
            "l’identifiant {id:?} ne peut pas servir de nom de fichier. Indique un chemin avec --output"
        ));
    }
    let folder = std::env::current_dir()
        .map_err(|error| trf!("current folder: {error}", "dossier courant : {error}"))?;
    let daemon = start_daemon(options)?;
    let export = Export::new(id, &folder, path, options.json, options.force);
    write_transcript(&daemon, id, &export)?;
    say(export.path.display());
    Ok(())
}

fn write_transcript(daemon: &Daemon, id: &str, export: &Export) -> Result<(), String> {
    let read_error = |error: String| trf!("session {id}: {error}", "session {id} : {error}");
    let entries = daemon
        .call("harness_transcript", json!({ "taskId": id }))
        .map_err(read_error)?;
    let Some(transcript) = entries.as_array() else {
        return Err(trf!(
            "invalid transcript for session {id}",
            "transcription invalide pour la session {id}"
        ));
    };
    if transcript.is_empty() {
        // The Kernel returns an empty transcript both for a session with no turns and
        // for an unknown ID. Look for its creation without resuming it.
        require_session(daemon, id)?;
    }
    let path = export.path.display();
    export.write(&entries).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            trf!(
                "{path} already exists. Use --force to overwrite it.",
                "{path} existe déjà. Utilise --force pour le remplacer."
            )
        } else {
            trf!(
                "Could not write {path}: {error}",
                "Impossible d’écrire {path} : {error}"
            )
        }
    })
}

#[cfg(all(test, unix))]
mod tests;
