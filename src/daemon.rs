//! The `orcharness-kerneld` of orcli's own data folder.
//!
//! On Linux and macOS, one daemon per data folder, shared by every orcli on it (sessions,
//! `-p`, `status`, `call`, `doctor`): reached on its socket `<data>/orcharness-kerneld.sock`, started
//! in the background when none answers, and left running when orcli closes, its agents
//! with it. Windows has no such socket: there each command starts its own `--stdio` daemon,
//! ended when orcli closes its stdin, so one command at a time per data folder.
//! Over SSH, only the OpenSSH client belongs to orcli. The attach command bridges to the
//! remote server's own socket, and closing the SSH connection leaves that server running.
use crate::client::{Client, CALL_LIMIT};
use crate::install::{Harness, HarnessKind};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
mod job;

/// How long the daemon gets to exit by itself once its stdin is closed.
const EXIT_WAIT: Duration = Duration::from_secs(10);

/// How long a new daemon gets to say which RPC protocol it speaks; past it, it is refused.
pub const PROTOCOL_WAIT: Duration = Duration::from_secs(5);

/// Covers the SSH connection and the remote attach command's wait for its daemon.
const SSH_PROTOCOL_WAIT: Duration = Duration::from_secs(25);

/// How long the protocol check runs before the waiting is said (`on_wait`).
const WAIT_NOTICE: Duration = Duration::from_millis(300);

/// What the daemon pushes between answers, then the end of its output.
pub enum Incoming {
    Event(Value),
    /// The daemon closed its stdout: it exited, or was killed.
    Closed,
}

/// How orcli reaches its daemon.
enum Link {
    /// A daemon of its own on its standard streams, ended with orcli. Behind a lock so
    /// that `shutdown` ends it while calls in flight still hold the daemon. Windows only,
    /// and the tests' fake daemons elsewhere.
    #[cfg_attr(all(unix, not(test)), allow(dead_code))]
    Stdio(StdioProcess),
    Ssh {
        child: Mutex<Child>,
        host: String,
    },
    /// The daemon shared on the data folder's socket: only this connection ends with orcli.
    #[cfg(unix)]
    Shared(std::os::unix::net::UnixStream),
}

struct StdioProcess {
    child: Mutex<Child>,
    #[cfg(windows)]
    job: job::Job,
}

impl StdioProcess {
    fn terminate(&self, child: &mut Child) {
        #[cfg(windows)]
        self.job.terminate();
        kill_group(child);
    }
}

pub struct Daemon {
    link: Link,
    client: Arc<Client>,
    data: Option<PathBuf>,
    /// Whether this orcli started the shared daemon it reached (none answered on the
    /// socket). A daemon of its own (`spawn`) ends with it: `false`.
    started: bool,
}

pub enum Endpoint {
    Local { harness: Harness, data: PathBuf },
    Ssh(String),
}

impl Endpoint {
    pub fn kind(&self) -> HarnessKind {
        match self {
            Self::Local { harness, .. } => harness.kind,
            Self::Ssh(_) => HarnessKind::Kernel,
        }
    }

    pub fn start(
        &self,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
    ) -> Result<Daemon, String> {
        match self {
            Self::Local { harness, data } => Daemon::start(harness, data, on_incoming),
            Self::Ssh(host) => Daemon::connect_ssh(host, on_incoming, || {}),
        }
    }

    pub fn start_waiting(
        &self,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
        on_wait: impl FnOnce(),
    ) -> Result<Daemon, String> {
        match self {
            Self::Local { harness, data } => {
                Daemon::start_waiting(harness, data, on_incoming, PROTOCOL_WAIT, on_wait)
            }
            Self::Ssh(host) => Daemon::connect_ssh(host, on_incoming, on_wait),
        }
    }
}

/// The lock a `orcharness-kerneld` holds on its data folder for its whole life
/// (`orcharness-kernel-host`, `daemon/local.rs`, `LOCK`). A second daemon on the same folder
/// waits up to 15 s for it, longer than [`PROTOCOL_WAIT`], before it gives up.
// Shared with the previous daemon to detect a data folder that is already open.
const DATA_LOCK: &str = "termorch-kerneld.lock";
const BASH_DATA_MARKER: &str = "orcharness-bash.data";
const BASH_VERSION_PREFIX: &str = "orcharness-bash ";
const KERNEL_DATA_FILES: &[&str] = &[
    "journal.sqlite3",
    "journal.sqlite3-wal",
    "journal.sqlite3-shm",
    "journal.sqlite3-journal",
];

fn check_data_kind(data: &Path, kind: HarnessKind) -> Result<(), String> {
    let names = match kind {
        HarnessKind::Kernel => &[BASH_DATA_MARKER],
        HarnessKind::Bash => KERNEL_DATA_FILES,
    };
    for name in names {
        let entry = data.join(name);
        match std::fs::symlink_metadata(&entry) {
            Ok(_) => {
                let data = data.display();
                return Err(trf!(
                    "the data folder {data} belongs to another harness ({name}). Choose a separate folder with --data",
                    "le dossier de données {data} appartient à un autre harness ({name}). Choisis un dossier séparé avec --data"
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let entry = entry.display();
                return Err(trf!("{entry}: {error}", "{entry} : {error}"));
            }
        }
    }
    Ok(())
}

/// Whether another process holds `data`'s daemon lock: another orcli session, or a
/// harness, is running on that folder. Asked only once a start failed, so a lock held a
/// moment by a daemon that is exiting does not refuse a start that would have worked.
fn data_in_use(data: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new()
        .write(true)
        .open(data.join(DATA_LOCK))
    else {
        return false;
    };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// The socket a shared daemon listens on, in its data folder (`orcharness-kernel-host`,
/// `daemon/local.rs`, `SOCKET`).
#[cfg(unix)]
const SOCKET: &str = "orcharness-kerneld.sock";

/// How long a shared daemon started by orcli gets to answer on its socket. Longer than
/// the 15 s it waits for the data folder's lock, so that it says why it gave up first.
#[cfg(unix)]
const START_WAIT: Duration = Duration::from_secs(20);

/// The refusal of a data folder another daemon holds alone.
fn in_use(data: &Path) -> String {
    let data = data.display();
    trf!(
        "the data folder {data} is already used by another orcli session or harness: \
         close it, or start this one with --data <another folder>",
        "le dossier de données {data} est déjà utilisé par une autre session orcli ou un \
         autre harness : ferme-la, ou lance celle-ci avec --data <autre dossier>"
    )
}

/// The shared daemon of `data`, on a connection of its own: the one that answers on its
/// socket, else one of `program` started for it. A daemon of another package than
/// `program`'s (orcli or its harness was updated since it started) is asked to stop
/// for the update, then replaced; one still at work refuses and is kept. With whether it
/// was started here.
#[cfg(unix)]
fn reach(harness: &Harness, data: &Path) -> Result<(std::os::unix::net::UnixStream, bool), String> {
    use std::os::unix::net::UnixStream;
    let socket = data.join(SOCKET);
    if let Ok(probe) = UnixStream::connect(&socket) {
        let version = match harness.kind {
            HarnessKind::Kernel => crate::install::version_of(&harness.program),
            HarnessKind::Bash => bash_version(&harness.program, PROTOCOL_WAIT).filter(|_| {
                check_bash_program(&harness.program, PROTOCOL_WAIT).is_ok()
                    && check_program(&harness.program, PROTOCOL_WAIT).is_ok()
            }),
        };
        let Some(version) = version else {
            return Ok((probe, false));
        };
        // The probe read its own connection: the caller gets a fresh one.
        if !replaced(probe, &socket, &version, harness.kind) {
            if let Ok(stream) = UnixStream::connect(&socket) {
                return Ok((stream, false));
            }
        }
    }
    if harness.kind == HarnessKind::Bash {
        check_bash_program(&harness.program, PROTOCOL_WAIT)?;
    }
    start_shared(&harness.program, data).map(|stream| (stream, true))
}

/// Whether the daemon on `probe` has stopped so that another build can use the data.
#[cfg(unix)]
fn replaced(
    probe: std::os::unix::net::UnixStream,
    socket: &Path,
    ours: &str,
    kind: HarnessKind,
) -> bool {
    let (Ok(input), Ok(output)) = (probe.try_clone(), probe.try_clone()) else {
        return false;
    };
    let client = Arc::new(Client::traced(input, None));
    let reader = Arc::clone(&client);
    std::thread::spawn(move || reader.read(output, |_| {}));
    let call = |method: &str| client.call(method, Value::Null, PROTOCOL_WAIT);
    let stopped = replacement(call, ours, kind);
    let _ = probe.shutdown(std::net::Shutdown::Both);
    if !stopped {
        return false;
    }
    // It removes its socket, then exits; the next daemon waits for its lock.
    let deadline = Instant::now() + EXIT_WAIT;
    while socket.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Asks a daemon whose build is not `ours` to stop for the update: whether it agreed. One
/// that does not say its build, or is busy, is kept.
#[cfg_attr(not(unix), allow(dead_code))]
fn replacement(
    mut call: impl FnMut(&str) -> Result<Value, String>,
    ours: &str,
    kind: HarnessKind,
) -> bool {
    let version = call("server_version").ok();
    let version = version.as_ref().and_then(Value::as_str);
    version.is_some_and(|version| {
        version != ours && version.starts_with(BASH_VERSION_PREFIX) == (kind == HarnessKind::Bash)
    }) && call("server_shutdown_for_update").is_ok()
}

/// Starts `program` as the shared daemon of `data`, out of orcli's process group (a
/// Ctrl+C in this terminal leaves it running), its output in `orcharness-kerneld.log`, and
/// connects to it once it answers. Two orcli starting at once each start one: the
/// second sees the first answer, says so in the log and exits, and both connect to the
/// first.
#[cfg(unix)]
fn start_shared(program: &Path, data: &Path) -> Result<std::os::unix::net::UnixStream, String> {
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    let failed = |path: &Path, e: std::io::Error| {
        let path = path.display();
        trf!("{path}: {e}", "{path} : {e}")
    };
    std::fs::create_dir_all(data).map_err(|e| failed(data, e))?;
    let log = data.join("orcharness-kerneld.log");
    let output = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .map_err(|e| failed(&log, e))?;
    let errors = output.try_clone().map_err(|e| failed(&log, e))?;
    let mut command = Command::new(program);
    command
        .arg("--data")
        .arg(data)
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors)
        .process_group(0);
    // A test's daemon ends with the test (`orcharness-kernel-host`, `WATCH_PID_ENV`): none is
    // left behind by `cargo test`.
    #[cfg(test)]
    command.env(
        "ORCHARNESS_KERNELD_WATCH_PID",
        std::process::id().to_string(),
    );
    let mut child = command.spawn().map_err(|e| failed(program, e))?;
    let socket = data.join(SOCKET);
    let deadline = Instant::now() + START_WAIT;
    let outcome = loop {
        if let Ok(stream) = UnixStream::connect(&socket) {
            break Ok(stream);
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            // It exited: beside a daemon that answers now, or giving up.
            break UnixStream::connect(&socket).map_err(|_| match data_in_use(data) {
                true => in_use(data),
                false => stopped(data),
            });
        }
        if Instant::now() >= deadline {
            kill_group(&mut child);
            let seconds = START_WAIT.as_secs();
            let log = log.display();
            break Err(trf!(
                "the harness did not answer on its socket within {seconds} s (log: {log})",
                "le harness n’a pas répondu sur son socket en {seconds} s (journal : {log})"
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Reaped when it ends, so that it leaves no zombie while orcli lives.
    std::thread::spawn(move || child.wait());
    outcome
}

/// A daemon that stopped as it started, and the last line of its log, which says why.
#[cfg(unix)]
fn stopped(data: &Path) -> String {
    let last = log_tail(data, 1).pop().unwrap_or_default();
    trf!(
        "the harness stopped as it started; its log ends with:\n  {last}",
        "le harness s’est arrêté en démarrant ; son journal finit par :\n  {last}"
    )
}

impl Daemon {
    /// Opens `harness` on `data` and checks the daemon's identity and RPC protocol.
    pub fn start(
        harness: &Harness,
        data: &Path,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
    ) -> Result<Self, String> {
        Self::start_waiting(harness, data, on_incoming, PROTOCOL_WAIT, || {})
    }

    /// Connects only to the daemon already serving this data folder. A waiter must not
    /// start or replace that daemon, even when the installed package has changed.
    #[cfg(unix)]
    pub fn attach(
        harness: &Harness,
        data: &Path,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
    ) -> Result<Self, String> {
        check_data_kind(data, harness.kind)?;
        let socket = data.join(SOCKET);
        let stream = std::os::unix::net::UnixStream::connect(&socket).map_err(|error| {
            let socket = socket.display();
            trf!(
                "cannot connect to the shared daemon at {socket}: {error}",
                "impossible de se connecter au daemon partagé sur {socket} : {error}"
            )
        })?;
        let mut daemon = Self::from_socket(data, stream, false, on_incoming)?;
        daemon.check_kind(harness.kind, data, || {})?;
        daemon.check(&harness.program, PROTOCOL_WAIT, || {})?;
        Ok(daemon)
    }

    #[cfg(not(unix))]
    pub fn attach(
        _harness: &Harness,
        _data: &Path,
        _on_incoming: impl FnMut(Incoming) + Send + 'static,
    ) -> Result<Self, String> {
        Err(tr!(
            "sessions wait requires a shared daemon on Linux or macOS",
            "sessions wait exige un daemon partagé sous Linux ou macOS"
        )
        .to_owned())
    }

    /// `start`, with `on_wait` called when the daemon is slow to say its protocol.
    pub fn start_waiting(
        harness: &Harness,
        data: &Path,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
        limit: Duration,
        on_wait: impl FnOnce(),
    ) -> Result<Self, String> {
        let Some(trial) = crate::update::StartupTrial::of(harness) else {
            return Self::start_once(harness, data, on_incoming, limit, on_wait);
        };
        check_data_kind(data, harness.kind)?;
        let incoming = Arc::new(Mutex::new(on_incoming));
        let forward = Arc::clone(&incoming);
        let queued = Arc::new(Mutex::new(Some(Vec::new())));
        let buffer = Arc::clone(&queued);
        let mut on_wait = Some(on_wait);
        let mut notify = || {
            if let Some(wait) = on_wait.take() {
                wait();
            }
        };
        let first = Self::start_once(
            harness,
            data,
            move |message| {
                let mut queue = buffer.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(queue) = queue.as_mut() {
                    queue.push(message);
                } else {
                    forward.lock().unwrap_or_else(|p| p.into_inner())(message);
                }
            },
            limit,
            &mut notify,
        );
        match first {
            Ok(daemon) => {
                if let Ok(Ok(version)) = daemon
                    .call_detached("server_version", Value::Null, limit)
                    .recv()
                {
                    if let Some(version) = version.as_str() {
                        trial.confirm(version);
                    }
                }
                let mut queue = queued.lock().unwrap_or_else(|p| p.into_inner());
                let mut forward = incoming.lock().unwrap_or_else(|p| p.into_inner());
                for message in queue.take().unwrap_or_default() {
                    forward(message);
                }
                Ok(daemon)
            }
            Err(error) => {
                let prior = trial
                    .roll_back()
                    .map_err(|why| {
                        trf!(
                            "{error}\nCould not restore the previous harness: {why}",
                            "{error}\nImpossible de rétablir le harness précédent : {why}"
                        )
                    })?
                    .ok_or(error.clone())?;
                let previous = prior.version.as_deref().unwrap_or_default();
                eprintln!(
                    "{}",
                    trf!(
                        "The new harness did not start ({error}). Restored harness {previous}.",
                        "Le nouveau harness n’a pas démarré ({error}). Harness {previous} rétabli."
                    )
                );
                Self::start_once(
                    &prior,
                    data,
                    move |message| incoming.lock().unwrap_or_else(|p| p.into_inner())(message),
                    limit,
                    notify,
                )
            }
        }
    }

    fn start_once(
        harness: &Harness,
        data: &Path,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
        limit: Duration,
        on_wait: impl FnOnce(),
    ) -> Result<Self, String> {
        // Said once, whichever is slow: reaching the daemon (one started meanwhile waits
        // for the data folder) or its answer.
        let mut on_wait = Some(on_wait);
        let mut said = || {
            if let Some(on_wait) = on_wait.take() {
                on_wait()
            }
        };
        let mut daemon = Self::open_waiting(harness, data, on_incoming, &mut said)?;
        if let Err(error) = daemon.check(&harness.program, limit, said) {
            if daemon.started() {
                let _ = daemon
                    .call_detached("server_shutdown_for_update", Value::Null, limit)
                    .recv();
            }
            return Err(error);
        }
        Ok(daemon)
    }

    /// Opens the daemon of `data` with its identity checked. The doctor checks the RPC protocol
    /// separately so it can include a startup failure in its diagnosis.
    pub fn open(
        harness: &Harness,
        data: &Path,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
    ) -> Result<Self, String> {
        Self::open_waiting(harness, data, on_incoming, || {})
    }

    fn open_waiting(
        harness: &Harness,
        data: &Path,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
        mut on_wait: impl FnMut(),
    ) -> Result<Self, String> {
        check_data_kind(data, harness.kind)?;
        let daemon = Self::connect(harness, data, on_incoming, &mut on_wait)?;
        daemon.check_kind(harness.kind, data, on_wait)?;
        Ok(daemon)
    }

    fn check_kind(
        &self,
        kind: HarnessKind,
        data: &Path,
        on_wait: impl FnOnce(),
    ) -> Result<(), String> {
        let answer = self.call_detached("server_version", Value::Null, PROTOCOL_WAIT);
        let version = answer
            .recv_timeout(WAIT_NOTICE)
            .or_else(|_| {
                on_wait();
                answer.recv()
            })
            .ok()
            .and_then(Result::ok);
        let version = version.as_ref().and_then(Value::as_str);
        let bash = version.is_some_and(|version| version.starts_with(BASH_VERSION_PREFIX));
        if bash != (kind == HarnessKind::Bash) {
            let data = data.display();
            return Err(match kind {
                HarnessKind::Bash => trf!(
                    "the daemon for {data} did not identify itself as the Bash harness",
                    "le daemon de {data} ne s’est pas identifié comme le harness Bash"
                ),
                HarnessKind::Kernel => trf!(
                    "the Bash harness is serving {data}. Select it with --harness bash or choose a separate folder with --data",
                    "le harness Bash utilise {data}. Sélectionne-le avec --harness bash ou choisis un dossier séparé avec --data"
                ),
            });
        }
        Ok(())
    }

    #[cfg(unix)]
    fn connect(
        harness: &Harness,
        data: &Path,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
        on_wait: impl FnOnce(),
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let (harness, folder) = (harness.clone(), data.to_owned());
        std::thread::spawn(move || {
            let _ = tx.send(reach(&harness, &folder));
        });
        let stream = rx.recv_timeout(WAIT_NOTICE).or_else(|_| {
            on_wait();
            rx.recv()
        });
        let (stream, started) = stream
            .unwrap_or_else(|_| Err(tr!("connection lost", "connexion perdue").to_owned()))?;
        Self::from_socket(data, stream, started, on_incoming)
    }

    #[cfg(unix)]
    fn from_socket(
        data: &Path,
        stream: std::os::unix::net::UnixStream,
        started: bool,
        mut on_incoming: impl FnMut(Incoming) + Send + 'static,
    ) -> Result<Self, String> {
        let lost = |e: std::io::Error| trf!("harness socket: {e}", "socket du harness : {e}");
        let input = stream.try_clone().map_err(lost)?;
        let output = stream.try_clone().map_err(lost)?;
        let client = Arc::new(Client::traced(input, crate::trace::active()));
        let reader = Arc::clone(&client);
        std::thread::spawn(move || {
            reader.read(output, |event| on_incoming(Incoming::Event(event)));
            on_incoming(Incoming::Closed);
        });
        Ok(Self {
            link: Link::Shared(stream),
            client,
            data: Some(data.to_owned()),
            started,
        })
    }

    #[cfg(not(unix))]
    fn connect(
        harness: &Harness,
        data: &Path,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
        _on_wait: impl FnOnce(),
    ) -> Result<Self, String> {
        Self::spawn(&harness.program, data, on_incoming)
    }

    /// Starts `program` on `data` as a daemon of its own on its standard streams, unchecked;
    /// its log (stderr) goes to `orcharness-kerneld.log` there. Windows only, and the tests' fake
    /// daemons elsewhere.
    #[cfg_attr(all(unix, not(test)), allow(dead_code))]
    pub fn spawn(
        program: &Path,
        data: &Path,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
    ) -> Result<Self, String> {
        let failed = |path: &Path, e: std::io::Error| {
            let path = path.display();
            trf!("{path}: {e}", "{path} : {e}")
        };
        std::fs::create_dir_all(data).map_err(|e| failed(data, e))?;
        let log = data.join("orcharness-kerneld.log");
        let stderr = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|e| failed(&log, e))?;
        let mut command = Command::new(program);
        command
            .arg("--stdio")
            .arg("--data")
            .arg(data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr);
        own_process_group(&mut command);
        let mut child = command.spawn().map_err(|e| failed(program, e))?;
        #[cfg(windows)]
        let job = job::Job::attach(&mut child).map_err(|e| failed(program, e))?;
        let client = Self::stdio_client(&mut child, on_incoming);
        Ok(Self {
            link: Link::Stdio(StdioProcess {
                child: Mutex::new(child),
                #[cfg(windows)]
                job,
            }),
            client,
            data: Some(data.to_owned()),
            started: false,
        })
    }

    fn connect_ssh(
        host: &str,
        on_incoming: impl FnMut(Incoming) + Send + 'static,
        on_wait: impl FnOnce(),
    ) -> Result<Self, String> {
        // OpenSSH reads the user's host configuration, known hosts and identity files.
        // The destination is one argument; OpenSSH sends only the fixed command to a shell.
        let mut command = Command::new("ssh");
        command
            .args([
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
                host,
                "orcharness-kernel-server",
                "attach",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        // The print command handles Ctrl+C itself and sends harness_stop over this link.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn().map_err(|error| {
            trf!(
                "could not start SSH for {host}: {error}",
                "impossible de lancer SSH pour {host} : {error}"
            )
        })?;
        let client = Self::stdio_client(&mut child, on_incoming);
        let daemon = Self {
            link: Link::Ssh {
                child: Mutex::new(child),
                host: host.to_owned(),
            },
            client,
            data: None,
            started: false,
        };
        let status = daemon.protocol_status(SSH_PROTOCOL_WAIT, on_wait);
        let status = match status {
            Err(error) if crate::client::is_lost(&error) => return Err(error),
            status => status,
        };
        let label = trf!("the SSH harness on {host}", "le harness SSH sur {host}");
        if let Some(error) = refused(status, &label) {
            return Err(error);
        }
        Ok(daemon)
    }

    fn stdio_client(
        child: &mut Child,
        mut on_incoming: impl FnMut(Incoming) + Send + 'static,
    ) -> Arc<Client> {
        let input = child.stdin.take().expect("stdin is piped");
        let output = child.stdout.take().expect("stdout is piped");
        let client = Arc::new(Client::traced(input, crate::trace::active()));
        let reader = Arc::clone(&client);
        std::thread::spawn(move || {
            reader.read(output, |event| on_incoming(Incoming::Event(event)));
            on_incoming(Incoming::Closed);
        });
        client
    }

    /// Refuses the daemon unless its `harness_status` announces orcli's RPC protocol
    /// within `limit`: another protocol, none, or no answer stops orcli before any
    /// other call. `on_wait` is called once the answer is late.
    pub fn check(
        &mut self,
        program: &Path,
        limit: Duration,
        on_wait: impl FnOnce(),
    ) -> Result<(), String> {
        let status = self.protocol_status(limit, on_wait);
        let program = program.display();
        let label = trf!("the harness {program}", "le harness {program}");
        match refused(status, &label) {
            Some(refusal) => {
                self.client.close();
                match &mut self.link {
                    // Refused, or silent: killed now, never waited for as a daemon that may
                    // still answer (`Drop` gives that one ten seconds).
                    Link::Stdio(process) => {
                        let mut child = process.child.lock().unwrap_or_else(|p| p.into_inner());
                        process.terminate(&mut child);
                        if let Some(data) = self.data.as_deref().filter(|data| data_in_use(data)) {
                            return Err(in_use(data));
                        }
                    }
                    // Shared: other sessions may use it, only this connection ends.
                    #[cfg(unix)]
                    Link::Shared(stream) => {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    }
                    Link::Ssh { .. } => self.shutdown(),
                }
                Err(refusal)
            }
            None => Ok(()),
        }
    }

    fn protocol_status(&self, limit: Duration, on_wait: impl FnOnce()) -> Result<Value, String> {
        let answer = self.call_detached("harness_status", Value::Null, limit);
        answer
            .recv_timeout(WAIT_NOTICE)
            .or_else(|_| {
                on_wait();
                answer.recv()
            })
            .unwrap_or_else(|_| Err(tr!("connection lost", "connexion perdue").to_owned()))
            .map_err(|error| match (&self.link, &self.data) {
                // A silent stdio child may already have said why it cannot start on stderr.
                (Link::Stdio(_), Some(data)) => with_local_log(error, data),
                _ => self.with_log(error),
            })
    }

    /// The call `doctor` makes, answered within `limit` or given up.
    pub fn call_within(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value, String> {
        self.client
            .call(method, params, limit)
            .map_err(|error| self.with_log(error))
    }

    /// One call; a lost connection names the log, where the daemon says why it stopped
    /// (data already open by another harness, for one).
    pub fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.client
            .call(method, params, CALL_LIMIT)
            .map_err(|error| self.with_log(error))
    }

    /// One call on a thread of its own, answered on the receiver within `limit`: the caller
    /// never waits on the write either, which a daemon that stopped reading can hold. The
    /// thread keeps the connection, not the daemon, whose drop still ends it.
    pub fn call_detached(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> mpsc::Receiver<Result<Value, String>> {
        let (sender, answer) = mpsc::channel();
        let (client, method) = (self.client.clone(), method.to_owned());
        std::thread::spawn(move || {
            let _ = sender.send(client.call(&method, params, limit));
        });
        answer
    }

    pub fn ssh_host(&self) -> Option<&str> {
        match &self.link {
            Link::Ssh { host, .. } => Some(host),
            _ => None,
        }
    }

    pub fn ssh_lost(&self) -> Option<String> {
        self.ssh_host().map(|host| {
            trf!(
                "connection lost: SSH to {host}. Reconnect to see the remote session",
                "connexion perdue : SSH vers {host}. Reconnecte-toi pour voir la session distante"
            )
        })
    }

    /// A lost connection names the local log or the SSH host.
    fn with_log(&self, error: String) -> String {
        if !crate::client::is_lost(&error) {
            return error;
        }
        if let Some(data) = &self.data {
            return with_local_log(error, data);
        }
        self.ssh_lost().unwrap_or(error)
    }
}

fn with_local_log(error: String, data: &Path) -> String {
    let log = data.join("orcharness-kerneld.log");
    let log = log.display();
    trf!("{error} (log: {log})", "{error} (journal : {log})")
}

/// Why the daemon is refused, from its answer to `harness_status`: it
/// announces another RPC protocol than orcli's, none, or did not answer.
fn refused(status: Result<Value, String>, harness: &str) -> Option<String> {
    let theirs = status
        .and_then(|status| crate::install::announced(&status["rpcProtocol"], "harness_status"));
    if theirs == Ok(u64::from(orcharness_rpc::PROTOCOL_VERSION)) {
        return None;
    }
    Some(crate::install::protocol_refused(harness, theirs))
}

/// The flag that makes `orcharness-kerneld` print its RPC protocol and exit, touching nothing.
const RPC_PROTOCOL_ARG: &str = "--rpc-protocol";
#[cfg(unix)]
const HARNESS_ID_ARG: &str = "--harness-id";

/// The data folder given to a candidate daemon: a path no folder can be created at (under
/// a device, not a folder). A daemon that knows the check's flag never looks at it. If an
/// older daemon tries to start, it fails to create it instead of opening the user's real data.
///
/// On Windows, `\\.\NUL\orcli-check`: absolute, in the Win32 device namespace (`\\.\`),
/// under the NUL device, which is no folder (Microsoft, "Naming Files, Paths, and
/// Namespaces": `\\.\` reaches devices directly, and NUL is a reserved device name).
/// Untested on Windows.
#[cfg(windows)]
const NO_DATA: &str = r"\\.\NUL\orcli-check";
#[cfg(not(windows))]
const NO_DATA: &str = "/dev/null/orcli-check";

/// Refuses `program` unless `program --rpc-protocol` prints orcli's RPC protocol and
/// exits 0 within `limit`: another number, a failure (a daemon older than the flag), an
/// output that is no number, or no end in time (killed then) are refused alike.
pub fn check_program(program: &Path, limit: Duration) -> Result<(), String> {
    let shown = program.display();
    check_program_flag(program, RPC_PROTOCOL_ARG, limit, |answer| {
        let unsupported = || {
            trf!(
                "it does not answer {RPC_PROTOCOL_ARG}: update the harness package to a \
                 build that supports it",
                "il ne répond pas à {RPC_PROTOCOL_ARG} : mets le paquet harness à jour \
                 vers une version qui le prend en charge"
            )
        };
        let theirs = match answer {
            FlagAnswer::Output(output) => output.parse::<u64>().map_err(|_| unsupported()),
            FlagAnswer::Failed => Err(unsupported()),
            FlagAnswer::Timeout => {
                let seconds = limit.as_secs_f32();
                Err(trf!(
                    "it did not answer {RPC_PROTOCOL_ARG} within {seconds} s",
                    "il n’a pas répondu à {RPC_PROTOCOL_ARG} en {seconds} s"
                ))
            }
        };
        if theirs == Ok(u64::from(orcharness_rpc::PROTOCOL_VERSION)) {
            return Ok(());
        }
        let harness = trf!("the harness {shown}", "le harness {shown}");
        Err(crate::install::protocol_refused(&harness, theirs))
    })
}

#[cfg(unix)]
pub(crate) fn check_bash_program(program: &Path, limit: Duration) -> Result<(), String> {
    check_program_flag(program, HARNESS_ID_ARG, limit, |answer| match answer {
        FlagAnswer::Output(crate::install::BASH_PROGRAM) => Ok(()),
        _ => {
            let shown = program.display();
            Err(trf!(
                "{shown} did not identify itself as the Bash harness with {HARNESS_ID_ARG}",
                "{shown} ne s’est pas identifié comme le harness Bash avec {HARNESS_ID_ARG}"
            ))
        }
    })
}

/// Older Bash executables have no version flag. Keep the answering daemon in that case.
#[cfg(unix)]
fn bash_version(program: &Path, limit: Duration) -> Option<String> {
    check_program_flag(program, "--version", limit, |answer| match answer {
        FlagAnswer::Output(output)
            if output
                .strip_prefix(BASH_VERSION_PREFIX)
                .is_some_and(|version| {
                    !version.is_empty() && !version.contains(char::is_whitespace)
                }) =>
        {
            Ok(output.to_owned())
        }
        _ => Err("unavailable Bash version".into()),
    })
    .ok()
}

enum FlagAnswer<'a> {
    Output(&'a str),
    Failed,
    Timeout,
}

fn check_program_flag<T>(
    program: &Path,
    flag: &str,
    limit: Duration,
    check: impl FnOnce(FlagAnswer<'_>) -> Result<T, String>,
) -> Result<T, String> {
    let shown = program.display();
    let mut command = Command::new(program);
    command
        .arg(flag)
        .arg("--data")
        .arg(NO_DATA)
        .env("ORCHARNESS_KERNEL_DATA", NO_DATA)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // A group of its own on Unix: what it started (a helper still holding its output) is
    // killed with it.
    own_process_group(&mut command);
    let deadline = Instant::now() + limit;
    let mut child = command
        .spawn()
        .map_err(|e| trf!("{shown}: {e}", "{shown} : {e}"))?;
    // Its output read apart, at most FLAG_OUTPUT bytes, to its end.
    let (sender, read) = mpsc::channel();
    let stdout = child.stdout.take().expect("stdout is piped");
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let ended = std::io::Read::read_to_end(
            &mut std::io::Read::take(stdout, FLAG_OUTPUT as u64 + 1),
            &mut out,
        )
        .is_ok();
        // When its output ended (or was cut), to compare with the deadline.
        let _ = sender.send((
            (ended && out.len() <= FLAG_OUTPUT).then_some(out),
            Instant::now(),
        ));
    });
    let mut status = None;
    let mut output = None;
    let outcome = loop {
        if crate::interrupt::caught() {
            break Err(tr!(
                "package check interrupted",
                "vérification du paquet interrompue"
            )
            .to_owned());
        }
        if status.is_none() && Instant::now() < deadline {
            match observe_exit(&mut child) {
                Ok(exit) if Instant::now() < deadline => status = exit,
                Ok(_) => (),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => break Err(trf!("{shown}: {error}", "{shown} : {error}")),
            }
        }
        if output.is_none() {
            match read.try_recv() {
                Ok((out, at)) if at <= deadline => output = Some(out),
                Ok(_) => break check(FlagAnswer::Timeout),
                Err(mpsc::TryRecvError::Disconnected) => break check(FlagAnswer::Failed),
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        if let (Some(success), Some(out)) = (status, &output) {
            break match (success, out) {
                (true, Some(out)) => {
                    let text = String::from_utf8_lossy(out);
                    check(FlagAnswer::Output(text.trim()))
                }
                _ => check(FlagAnswer::Failed),
            };
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break check(FlagAnswer::Timeout);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(20)));
    };
    // Nothing remains from a refused candidate, including its helper processes on Unix.
    if outcome.is_err() {
        kill_group(&mut child);
    } else {
        let _ = child.wait();
    }
    outcome
}

/// Observe the leader without reaping it: the process-group ID is reserved until the
/// caller has decided whether it needs to kill the group.
#[cfg(unix)]
fn observe_exit(child: &mut Child) -> std::io::Result<Option<bool>> {
    // SAFETY: waitid initializes info when a child changes state. For WNOHANG keep
    // si_pid at zero if no state is available, including on systems that leave it alone.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let result = libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        if result == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((info.si_pid() != 0).then(|| info.si_code == libc::CLD_EXITED && info.si_status() == 0))
    }
}

fn own_process_group(command: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        command,
        windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
    );
}

#[cfg(not(unix))]
fn observe_exit(child: &mut Child) -> std::io::Result<Option<bool>> {
    child.try_wait().map(|exit| exit.map(|exit| exit.success()))
}

/// The most a candidate check may print: a number or an identity and its line end.
const FLAG_OUTPUT: usize = 64;

/// Kills `child` and, on Unix, the group it leads: a helper it left holding its output
/// goes too. On Windows only the process itself (no job object here).
fn kill_group(child: &mut Child) {
    #[cfg(unix)]
    {
        // Verify we still own the unreaped leader before signaling the group.
        loop {
            match observe_exit(child) {
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }
        if let Ok(group) = i32::try_from(child.id()) {
            // SAFETY: this is the group we created, whose leader we have yet to reap.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The last lines of the daemon's log in `data`: where it says why it stopped.
pub fn log_tail(data: &Path, lines: usize) -> Vec<String> {
    let text = std::fs::read(data.join("orcharness-kerneld.log")).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    kept[kept.len().saturating_sub(lines)..]
        .iter()
        .map(|line| (*line).to_owned())
        .collect()
}

impl Daemon {
    /// Ends the daemon: its stdin closed, it gets `EXIT_WAIT` to exit, then it is killed.
    /// A write in progress holds the input: closing is tried again within that time, so a
    /// healthy write finishes and the daemon still exits by itself; one stuck on a daemon
    /// that no longer reads ends when the daemon is killed. Runs whoever still holds the
    /// daemon (a call in flight keeps it alive past orcli's exit otherwise); again on
    /// drop, where it finds the process already gone.
    /// A shared daemon goes on: only this connection is closed.
    /// Whether this orcli started the shared daemon it reached.
    pub fn started(&self) -> bool {
        self.started
    }

    pub fn shutdown(&self) {
        let process = match &self.link {
            Link::Stdio(process) => process,
            Link::Ssh { child, .. } => {
                // This child only forwards the RPC streams. End it without telling the
                // remote daemon to stop or waiting for the remote turn.
                self.client.close();
                let mut child = child.lock().unwrap_or_else(|p| p.into_inner());
                if matches!(child.try_wait(), Ok(None)) {
                    kill_group(&mut child);
                }
                return;
            }
            #[cfg(unix)]
            Link::Shared(stream) => {
                self.client.close();
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return;
            }
        };
        let mut child = process.child.lock().unwrap_or_else(|p| p.into_inner());
        let deadline = Instant::now() + EXIT_WAIT;
        let mut closed = false;
        while Instant::now() < deadline {
            closed = closed || self.client.close();
            match observe_exit(&mut child) {
                Ok(Some(_)) => break,
                Err(error) if error.kind() != std::io::ErrorKind::Interrupted => break,
                _ => (),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        process.terminate(&mut child);
    }

    /// How the process ended, once `shutdown` reaped it.
    #[cfg(all(test, unix))]
    pub fn status(&self) -> Option<std::process::ExitStatus> {
        let mut child = self.child().lock().unwrap_or_else(|p| p.into_inner());
        child.try_wait().ok().flatten()
    }

    #[cfg(all(test, unix))]
    pub fn id(&self) -> u32 {
        self.child().lock().unwrap_or_else(|p| p.into_inner()).id()
    }

    /// The process of a daemon of its own.
    #[cfg(all(test, unix))]
    fn child(&self) -> &Mutex<Child> {
        match &self.link {
            Link::Stdio(process) => &process.child,
            Link::Ssh { child, .. } => child,
            #[cfg(unix)]
            Link::Shared(_) => panic!("a shared daemon is no child of orcli"),
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::i18n::{with, Lang};
    use serde_json::json;

    #[test]
    fn a_daemon_of_another_protocol_or_none_is_refused_with_both_versions() {
        let program = tr!(
            "the harness orcharness-kerneld",
            "le harness orcharness-kerneld"
        );
        let cli = env!("CARGO_PKG_VERSION");
        assert_eq!(refused(Ok(json!({ "rpcProtocol": 4 })), program), None);
        assert_eq!(
            refused(Ok(json!({ "rpcProtocol": 2 })), program),
            Some(format!(
                "le harness orcharness-kerneld parle le protocole RPC 2, ce orcli ({cli}) le 4 : \
                 installe un paquet harness du protocole 4"
            ))
        );
        assert_eq!(
            with(Lang::En, || refused(
                Ok(json!({ "rpcProtocol": 5 })),
                "the harness orcharness-kerneld"
            )),
            Some(format!(
                "the harness orcharness-kerneld speaks RPC protocol 5, this orcli ({cli}) speaks \
                 4: update orcli to a version of protocol 5"
            ))
        );
        assert_eq!(
            refused(Ok(json!({ "sandbox": "landlock" })), program),
            Some(format!(
                "le harness orcharness-kerneld n’a pas dit quel protocole RPC il parle \
                 (harness_status n’a pas de rpcProtocol), ce orcli ({cli}) parle le 4 : \
                 installe un paquet harness du protocole 4"
            ))
        );
        assert_eq!(
            with(Lang::En, || refused(
                Ok(json!({ "rpcProtocol": "4" })),
                "the harness orcharness-kerneld"
            )),
            Some(format!(
                "the harness orcharness-kerneld did not say which RPC protocol it speaks (its \
                 rpcProtocol is not a number), this orcli ({cli}) speaks 4: install a harness \
                 package of protocol 4"
            ))
        );
        let error = refused(Err("méthode inconnue".into()), program).unwrap();
        assert!(
            error.contains("n’a pas dit quel protocole RPC il parle (méthode inconnue)"),
            "{error}"
        );
    }

    /// A shared daemon of another build stops for the update; one of this build, one that
    /// does not say its build, and one at work (it refuses) are kept.
    #[test]
    fn only_a_shared_daemon_of_another_build_is_asked_to_stop() {
        let asked = |kind, ours, version: Result<Value, String>, stops: bool| {
            let mut methods = Vec::new();
            let replaced = replacement(
                |method| {
                    methods.push(method.to_owned());
                    match method {
                        "server_version" => version.clone(),
                        _ if stops => Ok(Value::Null),
                        _ => Err("busy".into()),
                    }
                },
                ours,
                kind,
            );
            (replaced, methods)
        };
        let both = ["server_version", "server_shutdown_for_update"];
        for (kind, ours, outdated, other_harness) in [
            (
                HarnessKind::Kernel,
                "0.2.14+new",
                "0.2.13+old",
                "orcharness-bash 0.1.0",
            ),
            (
                HarnessKind::Bash,
                "orcharness-bash 0.1.1",
                "orcharness-bash 0.1.0",
                "0.2.14+new",
            ),
        ] {
            assert_eq!(
                asked(kind, ours, Ok(json!(outdated)), true),
                (true, both.map(String::from).to_vec())
            );
            assert_eq!(
                asked(kind, ours, Ok(json!(outdated)), false),
                (false, both.map(String::from).to_vec())
            );
            for version in [
                Ok(json!(ours)),
                Ok(json!(other_harness)),
                Err("lost".into()),
            ] {
                assert_eq!(
                    asked(kind, ours, version, true),
                    (false, vec!["server_version".into()])
                );
            }
        }
    }

    /// A fake shared daemon on `data`'s socket: each method is sent on the receiver, then
    /// answered with `version` or `result`, on as many connections as come.
    #[cfg(unix)]
    pub(crate) fn socket_daemon(
        data: &Path,
        version: Value,
        result: Value,
    ) -> mpsc::Receiver<String> {
        use std::io::{BufRead, BufReader, Write};
        std::fs::create_dir_all(data).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(data.join(SOCKET)).unwrap();
        let (calls, asked) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (mut stream, calls) = (stream.unwrap(), calls.clone());
                let (version, result) = (version.clone(), result.clone());
                std::thread::spawn(move || {
                    let reader = BufReader::new(stream.try_clone().unwrap());
                    for line in reader.lines() {
                        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
                        let method = request["method"].as_str().unwrap_or("");
                        let _ = calls.send(method.to_owned());
                        let result = if method == "server_version" {
                            &version
                        } else {
                            &result
                        };
                        let answer = json!({ "id": request["id"], "result": result });
                        writeln!(stream, "{answer}").unwrap();
                    }
                });
            }
        });
        asked
    }

    #[test]
    fn a_data_folder_with_another_harness_marker_is_refused_before_starting() {
        for (marker, kind, program) in [
            (BASH_DATA_MARKER, HarnessKind::Kernel, "orcharness-kerneld"),
            ("journal.sqlite3", HarnessKind::Bash, "orcharness-bash"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path();
            std::fs::write(data.join(marker), "").unwrap();
            let harness = Harness {
                program: data.join(program),
                version: None,
                kind,
            };
            let error = Daemon::start(&harness, data, |_| {}).err().unwrap();
            assert!(error.contains(marker), "{error}");
            assert!(!data.join("orcharness-kerneld.log").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn shared_daemon_identity_is_checked_before_protocol_and_update_shutdown() {
        for (kind, version) in [
            (HarnessKind::Kernel, "orcharness-bash 0.1.0"),
            (HarnessKind::Bash, "0.2.14+kernel"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join("data");
            let asked = socket_daemon(&data, json!(version), json!({ "rpcProtocol": 4 }));
            let package = dir.path().join("package");
            std::fs::create_dir(&package).unwrap();
            std::fs::write(
                package.join("harness.json"),
                json!({ "version": "0.2.15", "rpcProtocol": 4, "launch": { "program": "daemon" } })
                    .to_string(),
            )
            .unwrap();
            let mut harness = crate::install::package(&package).unwrap();
            harness.kind = kind;
            let error = Daemon::start(&harness, &data, |_| {}).err().unwrap();
            assert!(error.contains("harness Bash"), "{error}");
            let expected: &[_] = match kind {
                HarnessKind::Kernel => &["server_version", "server_version"],
                HarnessKind::Bash => &["server_version"],
            };
            assert_eq!(asked.try_iter().collect::<Vec<_>>(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_bash_harness_passes_identity_and_protocol_checks() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let asked = socket_daemon(
            data,
            json!("orcharness-bash 0.1.0"),
            json!({ "rpcProtocol": 4 }),
        );
        std::fs::write(data.join(BASH_DATA_MARKER), "").unwrap();
        let harness = Harness {
            program: data.join("orcharness-bash"),
            version: None,
            kind: HarnessKind::Bash,
        };
        let daemon = Daemon::start(&harness, data, |_| {}).unwrap();
        assert!(!daemon.started());
        assert_eq!(
            asked.try_iter().collect::<Vec<_>>(),
            ["server_version", "harness_status"]
        );
    }

    /// Issue #48: a second orcli on the same data folder was refused. Two commands now
    /// both reach the daemon that answers on the folder's socket, and neither starts one
    /// (the program does not exist); closing one leaves the daemon to the other.
    #[cfg(unix)]
    #[test]
    fn two_commands_share_the_daemon_on_the_data_folder_socket() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let _asked = socket_daemon(&data, Value::Null, json!({ "rpcProtocol": 4 }));
        let harness =
            crate::install::selected(dir.path().join("missing-orcharness-kerneld")).unwrap();
        let first = Daemon::start(&harness, &data, |_| {}).unwrap();
        let second = Daemon::start(&harness, &data, |_| {}).unwrap();
        assert!(!first.started() && !second.started());
        first.shutdown();
        assert!(first.call("harness_status", Value::Null).is_err());
        assert_eq!(
            second.call("harness_status", Value::Null),
            Ok(json!({ "rpcProtocol": 4 }))
        );
    }

    /// The same with the real harness, which the shared daemon is started from: run by hand
    /// with `ORCLI_HARNESS=<orcharness-kerneld> cargo test -- --ignored --nocapture`.
    #[cfg(unix)]
    #[test]
    #[ignore]
    fn two_commands_start_and_share_one_real_daemon() {
        let harness = crate::install::selected(
            std::env::var_os("ORCLI_HARNESS")
                .expect("ORCLI_HARNESS")
                .into(),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let first = Daemon::start(&harness, &data, |_| {}).unwrap();
        let second = Daemon::start(&harness, &data, |_| {}).unwrap();
        assert!(first.started() && !second.started());
        let version = first.call("server_version", Value::Null).unwrap();
        first.shutdown();
        assert_eq!(second.call("server_version", Value::Null), Ok(version));
        second.call("server_shutdown", Value::Null).unwrap();
    }

    /// A fake `orcharness-kerneld`: a shell script that answers the first call with `answer`
    /// after `delay` seconds (`None`: never), then waits for its stdin to close. Unix only:
    /// the check itself is the same on Windows.
    #[cfg(unix)]
    fn fake_daemon(dir: &Path, delay: &str, answer: Option<&str>) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let program = dir.join("orcharness-kerneld");
        let reply = match answer {
            Some(answer) => format!("read line\nsleep {delay}\nprintf '%s\\n' '{answer}'\n"),
            None => String::new(),
        };
        std::fs::write(&program, format!("#!/bin/sh\n{reply}cat >/dev/null\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_waits_for_a_write_in_progress_and_lets_the_daemon_exit_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, writing) = shell_daemon(
            dir.path(),
            "while [ ! -f \"$1/drain\" ]; do sleep 0.02; done\nexec cat >/dev/null\n",
        );
        let _writing = daemon.call_detached(
            "harness_status",
            json!({ "pad": "x".repeat(1 << 20) }),
            Duration::from_secs(30),
        );
        writing
            .recv_timeout(Duration::from_secs(5))
            .expect("the write reached the pipe");
        std::thread::scope(|scope| {
            scope.spawn(|| {
                // The rest of the write can drain once shutdown has locked the child.
                let deadline = Instant::now() + Duration::from_secs(5);
                while daemon.child().try_lock().is_ok() {
                    assert!(Instant::now() < deadline, "shutdown did not start");
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::fs::write(dir.path().join("drain"), b"").unwrap();
            });
            let started = Instant::now();
            daemon.shutdown();
            let waited = started.elapsed();
            assert!(waited < EXIT_WAIT, "{waited:?}");
        });
        let status = daemon.status().expect("the daemon ended");
        assert!(status.success(), "killed instead of exiting: {status:?}");
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_kills_the_stuck_stdio_daemon_and_its_child_after_the_grace_period() {
        use std::os::unix::process::ExitStatusExt;

        let dir = tempfile::tempdir().unwrap();
        let daemon = stdio_daemon(
            dir.path(),
            "sleep 60 &\nprintf '%s\\n' \"$!\" > \"$1/child.pid\"\nwait\n",
            |_| {},
        );
        let file = dir.path().join("child.pid");
        let deadline = Instant::now() + Duration::from_secs(3);
        let pid = loop {
            if let Ok(raw) = std::fs::read_to_string(&file) {
                if let Ok(pid) = raw.trim().parse::<i32>() {
                    break pid;
                }
            }
            assert!(
                Instant::now() < deadline,
                "the fake daemon did not start its child"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let started = Instant::now();
        daemon.shutdown();
        assert!(started.elapsed() >= EXIT_WAIT);
        assert_eq!(daemon.status().unwrap().signal(), Some(libc::SIGKILL));
        let file_pid = pid.to_string();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !dead_or_zombie(&file_pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let stopped = dead_or_zombie(&file_pid);
        if !stopped {
            // SAFETY: this is the sleep process just started by the test fixture.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(stopped, "daemon child {pid} survived shutdown");
    }

    /// Reads one byte to signal that the caller has started writing, then runs `body`.
    #[cfg(unix)]
    pub(crate) fn shell_daemon(data: &Path, body: &str) -> (Daemon, mpsc::Receiver<()>) {
        let body = format!(
            "dd bs=1 count=1 of=/dev/null 2>/dev/null || exit 1\n\
             printf '%s\\n' '{{\"event\":true}}'\n{body}"
        );
        let (started, writing) = mpsc::channel();
        let daemon = stdio_daemon(data, &body, move |_| {
            let _ = started.send(());
        });
        (daemon, writing)
    }

    /// Runs a fake daemon speaking JSON lines directly on its standard streams.
    #[cfg(unix)]
    pub(crate) fn stdio_daemon(
        data: &Path,
        body: &str,
        on_event: impl FnMut(Value) + Send + 'static,
    ) -> Daemon {
        let log = data.join("orcharness-kerneld.log");
        // Execute the installed shell so a concurrent fork cannot hold its program open
        // for writing and cause ETXTBSY.
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(body)
            .arg("fake-daemon")
            .arg(data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).unwrap());
        own_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let client = Arc::new(Client::new(child.stdin.take().unwrap()));
        let output = child.stdout.take().unwrap();
        let reader = Arc::clone(&client);
        std::thread::spawn(move || {
            reader.read(output, on_event);
        });
        Daemon {
            link: Link::Stdio(StdioProcess {
                child: Mutex::new(child),
            }),
            client,
            data: Some(data.to_owned()),
            started: false,
        }
    }

    /// A fake `orcharness-kerneld` of `script` (a shell script body), in `dir`.
    #[cfg(unix)]
    pub(crate) fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let program = dir.join("orcharness-kerneld");
        std::fs::write(&program, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    /// `check_program` again while another test's fork may still hold the script open
    /// for writing (`Text file busy`).
    #[cfg(unix)]
    fn check_fake(program: &Path, limit: Duration) -> Result<(), String> {
        for _ in 0..50 {
            match check_program(program, limit) {
                Err(error) if error.contains("Text file busy") => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                other => return other,
            }
        }
        panic!("{} stays busy", program.display())
    }

    #[cfg(unix)]
    #[test]
    fn a_new_bash_daemon_must_identify_its_binary_without_opening_data() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("bash-data");
        let program = script(
            dir.path(),
            "while [ $# -gt 0 ]; do [ \"$1\" = --data ] && data=\"$2\"; shift; done\n\
             mkdir -p \"$data\" && touch \"$data/legacy-journal\"\n\
             exit 1\n",
        );
        let harness = Harness {
            program,
            version: None,
            kind: HarnessKind::Bash,
        };
        let refusal = Daemon::start(&harness, &data, |_| {}).err().unwrap();
        assert!(refusal.contains(HARNESS_ID_ARG), "{refusal}");
        assert!(!data.exists());

        let bash = script(
            dir.path(),
            "[ \"$1\" = --harness-id ] && [ \"$2\" = --data ] && [ \"$3\" = /dev/null/orcli-check ] || exit 2\n\
             printf 'orcharness-bash\\n'\n",
        );
        assert_eq!(check_bash_program(&bash, PROTOCOL_WAIT), Ok(()));
        assert!(!data.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_candidate_daemon_is_asked_its_protocol_by_flag() {
        let cli = env!("CARGO_PKG_VERSION");
        // Protocol 4: accepted.
        let dir = tempfile::tempdir().unwrap();
        let current = script(
            dir.path(),
            "[ \"$1\" = --rpc-protocol ] && { echo 4; exit 0; }\nexit 3\n",
        );
        assert_eq!(check_fake(&current, PROTOCOL_WAIT), Ok(()));
        // A daemon of protocol 1 does not know the flag: refused.
        let dir = tempfile::tempdir().unwrap();
        let v1 = script(
            dir.path(),
            "echo \"orcharness-kerneld : option inconnue : $1\" >&2\nexit 1\n",
        );
        assert_eq!(
            check_fake(&v1, PROTOCOL_WAIT),
            Err(format!(
                "le harness {} n’a pas dit quel protocole RPC il parle (il ne répond pas à \
                 --rpc-protocol : mets le paquet harness à jour vers une version qui le prend \
                 en charge), ce orcli ({cli}) parle le 4 : installe un paquet harness du \
                 protocole 4",
                v1.display()
            ))
        );
        // One older than the flag that ignores it and starts as a daemon would, on its
        // default data (`real-data` beside it) unless told otherwise: it is given a data
        // folder that cannot be made, fails on it, and writes nothing anywhere.
        let dir = tempfile::tempdir().unwrap();
        let starts = script(
            dir.path(),
            "data=\"$ORCHARNESS_KERNEL_DATA\"\n\
             while [ $# -gt 0 ]; do [ \"$1\" = --data ] && data=\"$2\"; shift; done\n\
             [ -n \"$data\" ] || data=\"$(dirname \"$0\")/real-data\"\n\
             mkdir -p \"$data\" && echo marker > \"$data/marker\" && sleep 60\n\
             exit 1\n",
        );
        let error = check_fake(&starts, PROTOCOL_WAIT).unwrap_err();
        assert!(
            error.contains("il ne répond pas à --rpc-protocol"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "only the script itself"
        );
        assert!(!Path::new(NO_DATA).exists());
        // Another number, and an output that is no number.
        let dir = tempfile::tempdir().unwrap();
        let newer = script(dir.path(), "echo 5\n");
        let error = check_fake(&newer, PROTOCOL_WAIT).unwrap_err();
        assert!(error.contains("parle le protocole RPC 5"), "{error}");
        let dir = tempfile::tempdir().unwrap();
        let noise = script(dir.path(), "echo protocole\n");
        let error = check_fake(&noise, PROTOCOL_WAIT).unwrap_err();
        assert!(
            error.contains("il ne répond pas à --rpc-protocol"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[derive(Debug, PartialEq, Eq)]
    enum ProcessState {
        Running,
        Zombie,
        Gone,
    }

    #[cfg(target_os = "linux")]
    fn process_state(pid: &str) -> std::io::Result<ProcessState> {
        let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ProcessState::Gone)
            }
            result => result?,
        };
        // The state follows the command name, which ends at the last `)`.
        let state = stat
            .rsplit_once(')')
            .map(|(_, rest)| rest.trim_start())
            .unwrap_or_default();
        match state.as_bytes().first() {
            Some(b'Z') => Ok(ProcessState::Zombie),
            Some(code) if code.is_ascii_alphabetic() => Ok(ProcessState::Running),
            _ => Err(std::io::Error::other(format!(
                "no state in /proc/{pid}/stat"
            ))),
        }
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn process_state(pid: &str) -> std::io::Result<ProcessState> {
        let number = pid.parse::<i32>().map_err(std::io::Error::other)?;
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()?;
        if state.status.success() {
            match String::from_utf8_lossy(&state.stdout)
                .trim_start()
                .as_bytes()
                .first()
            {
                Some(b'Z') => return Ok(ProcessState::Zombie),
                Some(code) if code.is_ascii_alphabetic() => return Ok(ProcessState::Running),
                _ => (),
            }
        }
        // SAFETY: signal 0 does not deliver a signal. It independently checks whether
        // an empty or failing ps means the process is gone or could not be inspected.
        if unsafe { libc::kill(number, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return Ok(ProcessState::Gone);
        }
        Err(std::io::Error::other(format!(
            "ps could not read state of {pid}: {state:?}"
        )))
    }

    #[cfg(unix)]
    fn dead_or_zombie(pid: &str) -> bool {
        process_state(pid).unwrap() != ProcessState::Running
    }

    #[cfg(unix)]
    #[test]
    fn a_candidate_must_end_its_output_in_time_and_keep_it_short() {
        // It prints 4 and exits 0, but a helper it started keeps its output open: refused
        // within the limit, and the helper killed with its group.
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("helper.pid");
        let wrapper = script(
            dir.path(),
            &format!(
                "echo 4\nsleep 60 &\necho $! > '{}'\nexit 0\n",
                helper.display()
            ),
        );
        let started = Instant::now();
        let error = check_fake(&wrapper, Duration::from_millis(500)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(
            error.contains("il n’a pas répondu à --rpc-protocol"),
            "{error}"
        );
        let pid = std::fs::read_to_string(&helper).unwrap();
        // Killed, it may stay a moment as a zombie its new parent has not reaped yet: dead
        // or a zombie, within a bounded wait.
        let waited = Instant::now();
        while !dead_or_zombie(pid.trim()) && waited.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            dead_or_zombie(pid.trim()),
            "the helper {} still runs",
            pid.trim()
        );
        // An output longer than a number, then an exit, while a helper still holds the
        // output: refused on the cap, and the helper killed with its group too.
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("helper.pid");
        let long = script(
            dir.path(),
            &format!(
                "sleep 60 &\necho $! > '{}'\necho 4\nhead -c 1000 /dev/zero\nexit 0\n",
                helper.display()
            ),
        );
        let error = check_fake(&long, PROTOCOL_WAIT).unwrap_err();
        assert!(
            error.contains("il ne répond pas à --rpc-protocol"),
            "{error}"
        );
        let pid = std::fs::read_to_string(&helper).unwrap();
        let waited = Instant::now();
        while !dead_or_zombie(pid.trim()) && waited.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            dead_or_zombie(pid.trim()),
            "the helper {} still runs",
            pid.trim()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_mute_candidate_is_killed_and_refused_in_time() {
        let dir = tempfile::tempdir().unwrap();
        let mute = script(dir.path(), "exec sleep 60\n");
        let started = Instant::now();
        let error = check_fake(&mute, Duration::from_millis(500)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(
            error.contains("il n’a pas répondu à --rpc-protocol en 0.5 s"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_candidate_that_closes_its_output_early_must_still_exit_before_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let protocol = orcharness_rpc::PROTOCOL_VERSION;
        let late = script(
            dir.path(),
            &format!("echo {protocol}\nexec >&-\nexec sleep 2\n"),
        );
        let started = Instant::now();
        let error = check_fake(&late, Duration::from_millis(100)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            error.contains("il n’a pas répondu à --rpc-protocol en 0.1 s"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_daemon_that_ignores_the_end_of_its_input_is_killed_at_once_on_refusal() {
        let dir = tempfile::tempdir().unwrap();
        // Never reads its input, so its end does not stop it: only a kill does.
        let program = script(dir.path(), "exec sleep 60\n");
        let started = Instant::now();
        let error = start_fake(
            &program,
            &dir.path().join("data"),
            Duration::from_millis(500),
            || {},
        )
        .err()
        .unwrap();
        assert!(error.contains("n’a pas répondu"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    /// A fake daemon of its own on its standard streams, checked as `start_waiting` checks
    /// a daemon, again while another test's fork may still hold the
    /// script open for writing (`Text file busy`).
    #[cfg(unix)]
    pub(crate) fn start_fake(
        program: &Path,
        data: &Path,
        limit: Duration,
        on_wait: impl FnOnce() + Clone,
    ) -> Result<Daemon, String> {
        for _ in 0..50 {
            let started = Daemon::spawn(program, data, |_| {}).and_then(|mut daemon| {
                daemon.check(program, limit, on_wait.clone())?;
                Ok(daemon)
            });
            match started {
                Err(error) if error.contains("Text file busy") => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                other => return other,
            }
        }
        panic!("{} stays busy", program.display())
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_daemon_is_waited_for_and_said_then_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_daemon(
            dir.path(),
            "1",
            Some(r#"{"id":1,"result":{"rpcProtocol":4}}"#),
        );
        let waited = std::sync::atomic::AtomicBool::new(false);
        let daemon = start_fake(&program, &dir.path().join("data"), PROTOCOL_WAIT, || {
            waited.store(true, std::sync::atomic::Ordering::SeqCst)
        });
        assert!(daemon.is_ok());
        assert!(waited.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[cfg(unix)]
    #[test]
    fn a_mute_daemon_is_refused_within_the_limit_and_names_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let log = data.join("orcharness-kerneld.log");
        let program = fake_daemon(dir.path(), "0", None);
        let started = Instant::now();
        let error = start_fake(&program, &data, Duration::from_millis(500), || {})
            .err()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            error.contains("n’a pas dit quel protocole RPC il parle (le daemon orcharness-kerneld n’a pas répondu"),
            "{error}"
        );
        assert!(
            error.contains(&format!("journal : {}", log.display())),
            "{error}"
        );
        assert!(log.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_mute_daemon_on_a_data_folder_in_use_is_refused_saying_so() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_daemon(dir.path(), "0", None);
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let held = std::fs::File::create(data.join(DATA_LOCK)).unwrap();
        held.lock().unwrap();
        let error = start_fake(&program, &data, Duration::from_millis(500), || {})
            .err()
            .unwrap();
        assert!(
            error.contains("est déjà utilisé par une autre session orcli"),
            "{error}"
        );
        drop(held);
        let error = start_fake(&program, &data, Duration::from_millis(500), || {})
            .err()
            .unwrap();
        assert!(error.contains("n’a pas dit quel protocole RPC"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_daemon_of_protocol_2_is_refused_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_daemon(
            dir.path(),
            "0",
            Some(r#"{"id":1,"result":{"rpcProtocol":2}}"#),
        );
        let error = start_fake(&program, &dir.path().join("data"), PROTOCOL_WAIT, || {})
            .err()
            .unwrap();
        assert!(error.contains("parle le protocole RPC 2"), "{error}");
    }
}
