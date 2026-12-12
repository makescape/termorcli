use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Jobs,
}

impl Kind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Jobs => tr!("Background jobs", "Tâches en arrière-plan"),
        }
    }

    pub fn events(self) -> &'static [&'static str] {
        match self {
            Self::Jobs => &["kernel.job_started", "kernel.job_finished"],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Read {
    Journal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommandReport {
    pub id: u64,
    pub kind: Kind,
    pub pending: usize,
    journal: Value,
    errors: Vec<String>,
}

fn rows(value: &Value) -> std::slice::Iter<'_, Value> {
    value.as_array().map_or(&[][..], Vec::as_slice).iter()
}

impl CommandReport {
    pub fn new(id: u64, kind: Kind, pending: usize) -> Self {
        Self {
            id,
            kind,
            pending,
            journal: Value::Null,
            errors: Vec::new(),
        }
    }

    pub fn received(&mut self, read: Read, result: Result<Value, String>) {
        self.pending -= 1;
        match (read, result) {
            (Read::Journal, Ok(journal)) => self.journal = journal,
            (_, Err(error)) => self.errors.push(error),
        }
    }

    pub fn lines(&self) -> Vec<String> {
        if self.pending != 0 {
            return vec![tr!("asking the harness…", "interrogation du harness…").into()];
        }
        let mut lines = self.errors.clone();
        lines.extend(match self.kind {
            Kind::Jobs => self.job_lines(),
        });
        if lines.is_empty() {
            lines.push(
                match self.kind {
                    Kind::Jobs => tr!(
                        "no background jobs in this session",
                        "aucune tâche en arrière-plan dans cette session"
                    ),
                }
                .into(),
            );
        }
        lines
    }

    fn job_lines(&self) -> Vec<String> {
        let mut jobs = BTreeMap::<&str, (i64, &str, &str, Option<&str>)>::new();
        for event in rows(&self.journal).rev() {
            let payload = &event["payload"];
            let Some(id) = payload["id"].as_str() else {
                continue;
            };
            let job = jobs.entry(id).or_default();
            job.0 = event["seq"].as_i64().unwrap_or_default();
            if let Some(command) = payload["command"].as_str() {
                job.1 = command.lines().next().unwrap_or_default();
            }
            if let Some(status) = payload["status"].as_str() {
                job.2 = status;
            }
            if let Some(line) = payload["lastLine"].as_str().or_else(|| {
                payload["output"]
                    .as_str()
                    .and_then(|output| output.lines().last())
            }) {
                job.3 = Some(line);
            }
        }
        let mut jobs: Vec<_> = jobs.into_iter().collect();
        jobs.sort_by_key(|(_, (seq, _, _, _))| std::cmp::Reverse(*seq));
        let mut lines = Vec::new();
        for (id, (_, command, state, output)) in jobs {
            let state = match state {
                "" | "running" => tr!("running", "en cours"),
                "succeeded" => tr!("succeeded", "réussi"),
                "failed" => tr!("failed", "échoué"),
                "timed_out" => tr!("timed out", "délai dépassé"),
                "interrupted" => tr!("interrupted", "interrompu"),
                "cpu_limit" => tr!("CPU limit", "limite CPU"),
                "memory_limit" => tr!("memory limit", "limite mémoire"),
                state => state,
            };
            let command = if command.is_empty() { id } else { command };
            lines.push(format!("{command} · {state}"));
            if let Some(output) = output.filter(|line| !line.is_empty()) {
                lines.push(format!("  {output}"));
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reports_state_empty_errors_and_every_job_result_in_each_language() {
        use crate::i18n::{self, Lang};
        for (lang, empty, states) in [
            (
                Lang::En,
                "no background jobs in this session",
                [
                    "succeeded",
                    "failed",
                    "timed out",
                    "interrupted",
                    "CPU limit",
                    "memory limit",
                ],
            ),
            (
                Lang::Fr,
                "aucune tâche en arrière-plan dans cette session",
                [
                    "réussi",
                    "échoué",
                    "délai dépassé",
                    "interrompu",
                    "limite CPU",
                    "limite mémoire",
                ],
            ),
        ] {
            i18n::with(lang, || {
                let mut report = CommandReport::new(1, Kind::Jobs, 1);
                report.received(Read::Journal, Ok(json!([])));
                assert_eq!(report.lines(), [empty]);
                let mut report = CommandReport::new(1, Kind::Jobs, 1);
                report.received(Read::Journal, Err("fixture journal unavailable".into()));
                assert_eq!(report.lines(), ["fixture journal unavailable"]);
                for (raw, translated) in [
                    "succeeded",
                    "failed",
                    "timed_out",
                    "interrupted",
                    "cpu_limit",
                    "memory_limit",
                ]
                .into_iter()
                .zip(states)
                {
                    let mut report = CommandReport::new(1, Kind::Jobs, 1);
                    report.received(
                        Read::Journal,
                        Ok(json!([{"seq": 1, "kind": "kernel.job_finished",
                        "payload": {"id": "job-fixture", "status": raw}}])),
                    );
                    assert_eq!(report.lines(), [format!("job-fixture · {translated}")]);
                }
            });
        }
    }

    #[test]
    fn jobs_join_completion_to_the_command_and_keep_the_last_available_line() {
        let mut report = CommandReport::new(1, Kind::Jobs, 1);
        report.received(Read::Journal, Ok(json!([
            { "seq": 5, "kind": "kernel.job_finished", "payload": { "id": "job-1", "status": "succeeded", "output": "one\ntwo\n" } },
            { "seq": 3, "kind": "kernel.job_started", "payload": { "id": "job-2", "command": "git status" } },
            { "seq": 2, "kind": "kernel.job_started", "payload": { "id": "job-1", "command": "cargo test" } }
        ])));
        assert_eq!(
            report.lines(),
            ["cargo test · réussi", "  two", "git status · en cours"]
        );
    }
}
