//! The client's end of the daemon's JSON lines: one call per line, its answer by `id`,
//! and the events (`{"event": …}`) pushed in between.
use crate::trace::Trace;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The longest a call may take: an engine's catalog, an installation, a sign-in.
pub const CALL_LIMIT: Duration = Duration::from_secs(300);

type Answer = mpsc::Sender<Result<Value, String>>;

#[derive(Deserialize)]
struct Line {
    id: Option<u64>,
    event: Option<Value>,
    /// `Some(Value::Null)` for an explicit `"result": null`; `None` when the line has no
    /// `result` at all, which the daemon never sends (`Response` always holds one).
    #[serde(default, deserialize_with = "present")]
    result: Option<Value>,
    error: Option<String>,
}

/// A field that is there, `null` included.
fn present<'de, D: serde::Deserializer<'de>>(field: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(field).map(Some)
}

pub struct Client {
    /// `None` once closed: the daemon reads the end of its stdin and exits. Shared with
    /// the thread that writes a call's line.
    input: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    next: AtomicU64,
    /// Each call waiting for its answer, and when it left.
    pending: Mutex<HashMap<u64, (Answer, Instant)>>,
    /// Where every line goes as well, under `--debug`.
    trace: Option<Arc<Trace>>,
}

/// What a call says when the connection to the daemon is gone.
fn lost() -> &'static str {
    tr!("connection lost", "connexion perdue")
}

/// Whether `error` says the connection is gone, in either language: the interface may
/// have changed language since the call failed.
pub fn is_lost(error: &str) -> bool {
    error.starts_with("connection lost") || error.starts_with("connexion perdue")
}

/// Whether `text` says, anywhere, that the connection to the daemon is gone: a refusal
/// that quotes the error of its call.
pub fn says_lost(text: &str) -> bool {
    text.contains("connection lost") || text.contains("connexion perdue")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Client {
    #[cfg(test)]
    pub fn new(input: impl Write + Send + 'static) -> Self {
        Self::traced(input, None)
    }

    /// A client whose lines, sent and received, are also kept in `trace`.
    pub fn traced(input: impl Write + Send + 'static, trace: Option<Arc<Trace>>) -> Self {
        Self {
            input: Arc::new(Mutex::new(Some(Box::new(input)))),
            next: AtomicU64::new(1),
            pending: Mutex::default(),
            trace,
        }
    }

    /// One call, answered within `limit` or given up.
    pub fn call(&self, method: &str, params: Value, limit: Duration) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (sender, answer) = mpsc::channel();
        lock(&self.pending).insert(id, (sender, Instant::now()));
        let mut line = json!({ "id": id, "method": method, "params": params }).to_string();
        if let Some(trace) = &self.trace {
            trace.line("out", &line, None);
        }
        line.push('\n');
        // Written by a thread of its own: a daemon that no longer reads blocks the write,
        // and the call behind it on the input, for as long as it lives. The limit covers
        // that wait too; the thread ends with the write (see `close`).
        let deadline = Instant::now() + limit;
        let (input, (wrote, written)) = (Arc::clone(&self.input), mpsc::channel());
        std::thread::spawn(move || {
            let _ = wrote.send(match lock(&input).as_mut() {
                Some(input) => input
                    .write_all(line.as_bytes())
                    .and_then(|()| input.flush()),
                None => Err(std::io::ErrorKind::BrokenPipe.into()),
            });
        });
        let silent = || {
            tr!(
                "the orcharness-kerneld daemon did not answer",
                "le daemon orcharness-kerneld n’a pas répondu"
            )
            .to_owned()
        };
        let result = match written.recv_timeout(limit) {
            Ok(Ok(())) => answer
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| Err(silent())),
            Ok(Err(error)) => Err(trf!(
                "connection lost: {error}",
                "connexion perdue : {error}"
            )),
            Err(_) => Err(silent()),
        };
        lock(&self.pending).remove(&id);
        result
    }

    /// Closes the daemon's stdin: it exits by itself, as when its client goes away. A
    /// write stuck on a daemon that no longer reads holds the input: then nothing is
    /// closed here, and the daemon is killed past its wait, which ends that write.
    /// Whether it could: `false` while a write holds the input.
    pub fn close(&self) -> bool {
        let input = match self.input.try_lock() {
            Ok(input) => Some(input),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        match input {
            Some(mut input) => {
                input.take();
                true
            }
            None => false,
        }
    }

    /// Reads answers and events until the connection ends; then every call still
    /// waiting fails at once instead of waiting out its limit.
    pub fn read(&self, output: impl Read, mut on_event: impl FnMut(Value)) {
        for line in BufReader::new(output).lines() {
            let Ok(line) = line else { break };
            let message = serde_json::from_str::<Line>(&line);
            let waiting = message
                .as_ref()
                .ok()
                .filter(|message| message.event.is_none())
                .and_then(|message| message.id)
                .and_then(|id| lock(&self.pending).remove(&id));
            if let Some(trace) = &self.trace {
                let took = waiting.as_ref().map(|(_, left)| left.elapsed());
                trace.line("in", &line, took);
            }
            let Ok(message) = message else { continue };
            if let Some(event) = message.event {
                on_event(event);
            } else if let Some((sender, _)) = waiting {
                // An answer with neither an error nor a result is malformed: never read as
                // a `null` result, which means something to some calls (no device code).
                let _ = sender.send(match (message.error, message.result) {
                    (Some(error), _) => Err(error),
                    (None, Some(result)) => Ok(result),
                    (None, None) => Err(tr!(
                        "the harness answered without a result",
                        "le harness a répondu sans résultat"
                    )
                    .to_owned()),
                });
            }
        }
        for (_, (sender, _)) in lock(&self.pending).drain() {
            let _ = sender.send(Err(lost().into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A call registered by another thread, and its id.
    fn pending_call(
        client: &Arc<Client>,
        method: &'static str,
    ) -> (u64, std::thread::JoinHandle<Result<Value, String>>) {
        let before = lock(&client.pending).len();
        let caller = Arc::clone(client);
        let call =
            std::thread::spawn(move || caller.call(method, Value::Null, Duration::from_secs(30)));
        while lock(&client.pending).len() == before {
            std::thread::sleep(Duration::from_millis(5));
        }
        let id = *lock(&client.pending).keys().max().unwrap();
        (id, call)
    }

    /// A daemon that no longer reads its input: the write never returns.
    struct Stuck;

    impl Write for Stuck {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_secs(3600));
            Ok(0)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A call's limit covers its write too: on a daemon that stopped reading, the call
    /// whose write is stuck gives up at its limit, and so does the next one, which waits
    /// behind it for the input.
    #[test]
    fn a_call_gives_up_at_its_limit_while_a_write_is_stuck() {
        let client = Arc::new(Client::new(Stuck));
        let (tx, answers) = mpsc::channel();
        use crate::i18n::{with, Lang};
        for language in [Lang::En, Lang::Fr] {
            let (client, tx) = (Arc::clone(&client), tx.clone());
            std::thread::spawn(move || {
                let answer = with(language, || {
                    client.call("harness_status", Value::Null, Duration::from_millis(50))
                });
                let _ = tx.send(answer.unwrap_err());
            });
        }
        let mut errors: Vec<_> = (0..2)
            .map(|_| {
                answers
                    .recv_timeout(Duration::from_secs(5))
                    .expect("the call outlived its limit")
            })
            .collect();
        errors.sort();
        assert_eq!(
            errors,
            [
                "le daemon orcharness-kerneld n’a pas répondu",
                "the orcharness-kerneld daemon did not answer",
            ]
        );
        assert!(lock(&client.pending).is_empty());
    }

    /// A write stuck on a daemon that stopped reading holds the input; closing at exit
    /// returns at once rather than waiting for it forever.
    #[test]
    fn closing_never_waits_for_a_stuck_write() {
        let client = Arc::new(Client::new(Stuck));
        let caller = Arc::clone(&client);
        std::thread::spawn(move || caller.call("x", Value::Null, Duration::from_secs(1)));
        while client.input.try_lock().is_ok() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (done, closed) = mpsc::channel();
        let closer = Arc::clone(&client);
        std::thread::spawn(move || {
            closer.close();
            let _ = done.send(());
        });
        assert!(closed.recv_timeout(Duration::from_secs(2)).is_ok());
    }

    #[test]
    fn answers_out_of_order_reach_their_own_call_between_events() {
        let client = Arc::new(Client::new(std::io::sink()));
        let (a, first) = pending_call(&client, "a");
        let (b, second) = pending_call(&client, "b");
        let lines = format!(
            "{{\"id\":{b},\"result\":\"for b\"}}\n{{\"event\":1}}\nnot json\n{{\"id\":{a},\"error\":\"non\"}}\n"
        );
        let mut events = Vec::new();
        client.read(lines.as_bytes(), |event| events.push(event));
        assert_eq!(events, vec![json!(1)]);
        assert_eq!(first.join().unwrap(), Err("non".into()));
        assert_eq!(second.join().unwrap(), Ok(json!("for b")));
    }

    #[test]
    fn an_answer_without_a_result_is_no_null_result() {
        for (language, expected) in [
            (
                crate::i18n::Lang::En,
                "the harness answered without a result",
            ),
            (crate::i18n::Lang::Fr, "le harness a répondu sans résultat"),
        ] {
            crate::i18n::with(language, || {
                let client = Arc::new(Client::new(std::io::sink()));
                let (a, missing) = pending_call(&client, "harness_login_device_code");
                let (b, null) = pending_call(&client, "harness_login_device_code");
                let lines = format!("{{\"id\":{a}}}\n{{\"id\":{b},\"result\":null}}\n");
                client.read(lines.as_bytes(), |_| {});
                assert_eq!(missing.join().unwrap(), Err(expected.into()));
                assert_eq!(null.join().unwrap(), Ok(Value::Null));
            });
        }
    }

    #[test]
    fn a_closed_connection_fails_the_calls_waiting() {
        for (language, expected) in [
            (crate::i18n::Lang::En, "connection lost"),
            (crate::i18n::Lang::Fr, "connexion perdue"),
        ] {
            crate::i18n::with(language, || {
                let client = Arc::new(Client::new(std::io::sink()));
                let (_, call) = pending_call(&client, "harness_status");
                client.read(&b""[..], |_| {});
                assert_eq!(call.join().unwrap(), Err(expected.into()));
            });
        }
    }

    #[test]
    fn a_traced_client_keeps_what_it_sends_and_receives() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("debug.log");
        let trace = Arc::new(Trace::open(&path, json!({})).unwrap());
        let client = Arc::new(Client::traced(std::io::sink(), Some(trace)));
        let (id, call) = pending_call(&client, "harness_engines");
        let lines =
            format!("{{\"event\":{{\"kind\":\"x\"}}}}\nnot json\n{{\"id\":{id},\"result\":[]}}\n");
        client.read(lines.as_bytes(), |_| {});
        assert_eq!(call.join().unwrap(), Ok(json!([])));
        let written: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let said: Vec<(&str, bool)> = written[1..]
            .iter()
            .map(|line| (line["dir"].as_str().unwrap(), line.get("ms").is_some()))
            .collect();
        // The call, an event, a line that is no JSON, then the answer with its duration.
        assert_eq!(
            said,
            [("out", false), ("in", false), ("in", false), ("in", true)]
        );
        assert_eq!(written[1]["line"]["method"], "harness_engines");
        assert_eq!(written[3]["line"], "not json");
    }

    #[test]
    fn a_call_after_close_is_refused_at_once() {
        let client = Client::new(std::io::sink());
        client.close();
        for (language, expected) in [
            (crate::i18n::Lang::En, "connection lost"),
            (crate::i18n::Lang::Fr, "connexion perdue"),
        ] {
            let answer = crate::i18n::with(language, || {
                client.call("x", Value::Null, Duration::from_secs(30))
            });
            assert!(answer.unwrap_err().starts_with(expected));
        }
    }
}
