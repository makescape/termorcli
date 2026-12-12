//! Terminal-side settings and effects.
use super::{keymap, theme};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub alerts: Option<Alerts>,
    pub notify: Option<Vec<String>>,
    pub hooks: Option<Hooks>,
    pub terminal_title: Option<bool>,
    pub theme: Option<theme::Preference>,
    pub reduced_motion: Option<bool>,
    pub mouse: Option<bool>,
    pub queue_during_turn: Option<bool>,
    pub vim: Option<bool>,
    pub composer_context: Option<bool>,
    pub status_line: Option<Vec<StatusItem>>,
    /// `false`: the messages of the conversation do not show the time they were written.
    pub timestamps: Option<bool>,
    /// How many of a turn's steps the conversation shows on their own row (`/density`).
    pub density: Option<Density>,
    /// `false`: a message sent leaves the conversation where it is, at its end.
    pub snap_prompt_to_top: Option<bool>,
    pub keys: keymap::Overrides,
    /// When orcli looks for updates (`update`: notify, auto, disable).
    pub update: Option<crate::upgrade::Policy>,
    pub update_channel: Option<crate::update::Channel>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hooks {
    pub session_start: Option<Vec<String>>,
    pub turn_end: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExternalCommand {
    Notify,
    SessionStart,
    TurnEnd,
}

pub fn run_external(
    argv: &[String],
    folder: &Path,
    payload: &serde_json::Value,
    limit: Duration,
) -> io::Result<()> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::other("external command is empty"))?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let bytes = payload.to_string() + "\n";
    let (sent, written) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(stdin.write_all(bytes.as_bytes()));
    });
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return written
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "external command input timed out")
                    })?;
            }
            return Err(io::Error::other("external command failed"));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "external command timed out",
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusItem {
    Engine,
    Model,
    Effort,
    Mode,
    Context,
    Cost,
    Branch,
    Folder,
    Quota,
    Clock,
}

impl StatusItem {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "engine" => Self::Engine,
            "model" => Self::Model,
            "effort" => Self::Effort,
            "mode" => Self::Mode,
            "context" => Self::Context,
            "cost" => Self::Cost,
            "branch" => Self::Branch,
            "folder" => Self::Folder,
            "quota" => Self::Quota,
            "clock" => Self::Clock,
            _ => return None,
        })
    }
}

/// How the conversation shows a turn's steps (tool calls), as Grok's `/density` does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Density {
    /// Every step on its own row, opened: an edit's diff, a command's output.
    Detailed,
    /// Three or more steps that succeeded and read, searched, listed, edited or ran share
    /// one `◈` row.
    #[default]
    Grouped,
    /// Two or more steps that succeeded share one `◈` row, whatever they did.
    Compact,
}

impl Density {
    pub const ALL: [Density; 3] = [Density::Detailed, Density::Grouped, Density::Compact];

    /// Its word in `config.json`, the same in every language.
    pub fn id(self) -> &'static str {
        match self {
            Density::Detailed => "detailed",
            Density::Grouped => "grouped",
            Density::Compact => "compact",
        }
    }

    pub fn of(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|density| density.id() == id)
    }

    pub fn name(self) -> &'static str {
        match self {
            Density::Detailed => tr!("Detailed", "Détaillée"),
            Density::Grouped => tr!("Grouped", "Groupée"),
            Density::Compact => tr!("Compact", "Compacte"),
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Density::Detailed => tr!(
                "Every step on its own row, with its diff or output",
                "Chaque étape sur sa ligne, avec son diff ou sa sortie"
            ),
            Density::Grouped => tr!(
                "Reads, searches, edits and commands that succeed share a row",
                "Lectures, recherches, éditions et commandes réussies partagent une ligne"
            ),
            Density::Compact => tr!(
                "Every run of steps that succeed shares one row",
                "Toute suite d’étapes réussies tient sur une ligne"
            ),
        }
    }
}

impl Settings {
    pub fn show_composer_context(&self) -> bool {
        self.composer_context.unwrap_or(true)
    }

    pub fn motion_reduced(&self) -> bool {
        self.reduced_motion == Some(true)
            || std::env::var_os("NO_MOTION").is_some()
            || ["ORCLI_SCREEN_READER", "SCREEN_READER"].iter().any(|name| {
                std::env::var_os(name).is_some_and(|value| !value.is_empty() && value != "0")
            })
    }

    pub fn capture_mouse(&self) -> bool {
        if self.mouse == Some(false) {
            return false;
        }
        // tmux exposes this pane's effective session option, including inherited defaults.
        let tmux_mouse_off = std::env::var_os("TMUX_PANE")
            .filter(|_| cfg!(unix) && std::env::var_os("TMUX").is_some())
            .and_then(|pane| {
                std::process::Command::new("tmux")
                    .args(["show-options", "-Aqv", "-t"])
                    .arg(pane)
                    .arg("mouse")
                    .output()
                    .ok()
            })
            .is_some_and(|out| {
                out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "off"
            });
        !tmux_mouse_off
    }
}

/// Crossterm exposes OSC replies as an Alt+] and ordinary key events. Read the one
/// reply before starting the input thread. Keep unrelated input in the original order.
pub fn background() -> (Option<theme::Palette>, Vec<Event>) {
    let mut pending = Vec::new();
    let mut reply = Vec::new();
    let mut text = String::new();
    if std::io::stdout().write_all(b"\x1b]11;?\x1b\\").is_err()
        || std::io::stdout().flush().is_err()
    {
        return (None, pending);
    }
    let timeout = Instant::now() + Duration::from_millis(150);
    while timeout > Instant::now()
        && matches!(
            event::poll(timeout.saturating_duration_since(Instant::now())),
            Ok(true)
        )
    {
        let Ok(next) = event::read() else { break };
        let key = |code, modifiers| match &next {
            Event::Key(KeyEvent {
                code: actual,
                modifiers: held,
                ..
            }) => *actual == code && *held == modifiers,
            _ => false,
        };
        if !reply.is_empty() {
            if key(KeyCode::Char('g'), KeyModifiers::CONTROL)
                || key(KeyCode::Char('\\'), KeyModifiers::ALT)
            {
                if let Some(palette) = parse_background(&text) {
                    return (Some(palette), pending);
                }
            } else if let Event::Key(KeyEvent {
                code: KeyCode::Char(ch),
                modifiers,
                ..
            }) = &next
            {
                if modifiers.difference(KeyModifiers::SHIFT).is_empty() && text.len() < 24 {
                    text.push(*ch);
                    if "11;rgb:".starts_with(&text)
                        || (text.starts_with("11;rgb:") && (ch.is_ascii_hexdigit() || *ch == '/'))
                    {
                        reply.push(next);
                        continue;
                    }
                }
            }
            pending.append(&mut reply);
            text.clear();
        }
        if key(KeyCode::Char(']'), KeyModifiers::ALT) {
            reply.push(next);
        } else {
            pending.push(next);
        }
    }
    pending.append(&mut reply);
    (None, pending)
}

fn parse_background(reply: &str) -> Option<theme::Palette> {
    let mut channels = reply.strip_prefix("11;rgb:")?.split('/');
    let mut channel = || {
        let hex = channels.next()?.trim();
        if !(1..=4).contains(&hex.len()) {
            return None;
        }
        let value = u16::from_str_radix(hex, 16).ok()?;
        Some(f64::from(value) / f64::from(u16::MAX >> (16 - hex.len() * 4)))
    };
    let brightness = 0.2126 * channel()? + 0.7152 * channel()? + 0.0722 * channel()?;
    if channels.next().is_some() {
        return None;
    }
    Some(if brightness >= 0.55 {
        theme::Palette::Light
    } else {
        theme::Palette::Dark
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Alerts {
    Desktop,
    Bell,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Alert {
    Done,
    Failed,
    Permission,
    Question,
    Plan,
}

impl Alert {
    pub fn event(self) -> &'static str {
        match self {
            Self::Done => "turn_finished",
            Self::Failed => "turn_failed",
            Self::Permission => "permission_waiting",
            Self::Question => "question_waiting",
            Self::Plan => "plan_waiting",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Done => tr!("Turn complete", "Tour terminé"),
            Self::Failed => tr!("Turn failed", "Échec du tour"),
            Self::Permission => tr!("Permission requested", "Permission demandée"),
            Self::Question => tr!("Answer requested", "Réponse demandée"),
            Self::Plan => tr!("Plan ready for a decision", "Plan prêt pour une décision"),
        }
    }
}

pub fn unfocused(focus: Option<bool>, turn: Option<Duration>) -> bool {
    match focus {
        Some(focused) => !focused,
        None => turn.is_some_and(|elapsed| elapsed >= Duration::from_secs(5)),
    }
}

pub fn safe_text(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control())
        .take(120)
        .collect()
}

#[derive(Default)]
pub struct TabTitle {
    current: Option<String>,
}

impl TabTitle {
    pub fn update(&mut self, title: Option<&str>, waiting: bool) {
        let next = tab_title(title, waiting);
        if self.current.as_ref() == Some(&next) {
            return;
        }
        let mut out = io::stdout().lock();
        if self.current.is_none() {
            // Save both the icon and window title before the first change.
            let _ = out.write_all(b"\x1b[22;0t");
        }
        let _ = write!(out, "\x1b]0;{next}\x1b\\");
        let _ = out.flush();
        self.current = Some(next);
    }

    pub fn restore(&mut self) {
        if self.current.take().is_some() {
            let mut out = io::stdout().lock();
            let _ = out.write_all(b"\x1b[23;0t");
            let _ = out.flush();
        }
    }
}

impl Drop for TabTitle {
    fn drop(&mut self) {
        self.restore();
    }
}

fn tab_title(title: Option<&str>, waiting: bool) -> String {
    let prefix = if waiting { "! " } else { "" };
    match title.map(safe_text).filter(|title| !title.is_empty()) {
        Some(title) => format!("{prefix}orcli · {title}"),
        None => format!("{prefix}orcli"),
    }
}

pub fn write_alert(
    out: &mut impl Write,
    setting: Option<Alerts>,
    title: &str,
    alert: Alert,
) -> io::Result<()> {
    match setting.unwrap_or(Alerts::Desktop) {
        Alerts::Off => return Ok(()),
        Alerts::Bell => out.write_all(b"\x07")?,
        Alerts::Desktop => {
            let title = if title.is_empty() { "orcli" } else { title };
            let message = alert.message();
            if matches!(
                std::env::var("TERM_PROGRAM").as_deref(),
                Ok("WezTerm" | "foot")
            ) || std::env::var_os("VTE_VERSION").is_some()
            {
                // Semicolons separate title and message in OSC 777.
                let title = title.replace(';', " ");
                write!(out, "\x07\x1b]777;notify;{title};{message}\x1b\\")?;
            } else {
                write!(out, "\x07\x1b]9;{title}: {message}\x1b\\")?;
            }
        }
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn external_notifications_deliver_json_and_report_command_failures() {
        use serde_json::json;
        let folder = tempfile::tempdir().unwrap();
        let argv = |script: &str| vec!["/bin/sh".into(), "-c".into(), script.into()];
        let limit = Duration::from_secs(2);
        for alert in [Alert::Done, Alert::Permission] {
            let event = alert.event();
            let payload = json!({
                "event": event, "session": "fixture",
                "folder": "/example", "title": "test", "message": alert.message(),
            });
            run_external(&argv("cat > payload.json"), folder.path(), &payload, limit).unwrap();
            let actual: serde_json::Value =
                serde_json::from_slice(&std::fs::read(folder.path().join("payload.json")).unwrap())
                    .unwrap();
            assert_eq!(actual, payload);
        }
        assert!(run_external(&argv("exit 7"), folder.path(), &json!({}), limit).is_err());
        assert_eq!(
            run_external(
                &argv("while :; do :; done"),
                folder.path(),
                &json!({}),
                Duration::ZERO
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn focus_events_take_precedence_over_the_turn_duration() {
        let short = Some(Duration::from_secs(1));
        let long = Some(Duration::from_secs(5));
        assert!(!unfocused(Some(true), long));
        assert!(unfocused(Some(false), short));
        assert!(!unfocused(None, short));
        assert!(unfocused(None, long));
    }

    #[test]
    fn bell_only_and_off_emit_no_notification_sequence() {
        let mut bytes = Vec::new();
        write_alert(&mut bytes, Some(Alerts::Off), "hello", Alert::Done).unwrap();
        assert!(bytes.is_empty());
        write_alert(&mut bytes, Some(Alerts::Bell), "hello", Alert::Done).unwrap();
        assert_eq!(bytes, b"\x07");
    }

    #[test]
    fn tab_title_marks_an_answer_and_strips_terminal_commands() {
        assert_eq!(tab_title(None, false), "orcli");
        assert_eq!(tab_title(Some("a\x07b\x1b"), true), "! orcli · ab");
    }

    #[test]
    fn terminal_background_uses_the_range_of_each_reported_channel() {
        assert_eq!(
            parse_background("11;rgb:f0/f0/e8"),
            Some(theme::Palette::Light)
        );
        assert_eq!(
            parse_background("11;rgb:1111/2222/3333"),
            Some(theme::Palette::Dark)
        );
        assert_eq!(parse_background("11;rgb:ff/ee"), None);
    }
}
