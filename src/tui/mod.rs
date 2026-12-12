//! The interactive interface: a full-screen session in the terminal.
//!
//! - [`app`]: the state, and what a key, a daemon event or a call's answer changes in it
//! - [`view`]: the screen drawn from that state
//! - [`transcript`]: the conversation, reduced from what the daemon pushes, its live text
//!   revealed at a steady pace
//! - [`activity`]: what the session spent (context, cost, tool calls), from the journal
//! - [`catalog`]: the skills and agents `$` names
//! - [`editor`]: the message being typed
//! - [`dialog`]: lists to pick from, the help, the answers of a permission card
//! - [`paste`]: a paste told apart from typing, its images and file references
//! - [`code`]: code blocks of answers on a neutral panel, highlighted; inline code
//! - [`history`]: the messages sent, kept across sessions for the arrows
//! - [`sessions`]: past sessions read from the journal, for `orcli resume`
//! - [`icon`]: Bloub on the opening screen, drawn from `assets/bloub.bin`
//! - [`wrap`], [`theme`]: text cut to a width, colours
pub(crate) mod activity;
mod app;
pub(crate) mod attachment;
pub(crate) use app::new_task_id;
pub(crate) use app::open_page;
mod catalog;
pub(crate) mod chrome;
mod code;
mod custom;
mod dialog;
mod diff;
mod editor;
pub(crate) mod export;
mod files;
mod find;
mod help;
mod history;
mod icon;
pub(crate) mod keymap;
mod logout;
mod markdown;
mod mcp_panel;
mod modal;
mod orb;
mod paste;
mod prompts;
mod ranges;
mod reader;
mod reports;
pub(crate) mod sessions;
mod shrink;
mod status;
pub(crate) mod theme;
mod transcript;
pub(crate) use transcript::target_of;
mod view;
mod wrap;

pub use app::Settings;
pub use sessions::Resume;

#[cfg(test)]
use crate::daemon::Daemon;
use crate::{daemon::Endpoint, install::Harness};
use app::{App, Msg};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::{SetCursorStyle, Show};
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture,
};
use ratatui::crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    enable_raw_mode, supports_keyboard_enhancement, BeginSynchronizedUpdate, Clear, ClearType,
    EndSynchronizedUpdate, EnterAlternateScreen,
};
use std::io::IsTerminal;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The spinner's pace, and how often the elapsed time of a turn is redrawn.
const TICK: Duration = Duration::from_millis(250);

/// Opens the session on the chosen endpoint and runs it until the user leaves.
pub fn run(
    endpoint: &Endpoint,
    mut settings: Settings,
    draft: Option<&str>,
    fork: bool,
    extra_directories: Vec<String>,
) -> Result<(), String> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(tr!(
            "orcli opens in an interactive terminal; for a script, see `orcli help`",
            "orcli s’ouvre dans un terminal interactif ; pour un script, vois `orcli help`"
        )
        .to_owned());
    }
    let (tx, rx) = channel();
    let events = tx.clone();
    let bash = endpoint.kind() == crate::install::HarnessKind::Bash;
    if fork && bash {
        return Err(crate::print::fork_unavailable());
    }
    // The interface opens once the daemon has said its protocol; until then, a line says why
    // nothing shows yet.
    let daemon = Arc::new(endpoint.start_waiting(
        move |incoming| {
            let _ = events.send(Msg::Daemon(incoming));
        },
        || {
            eprintln!(
                "{}",
                tr!(
                    "Waiting for the harness to answer…",
                    "En attente de la réponse du harness…"
                )
            )
        },
    )?);
    if fork {
        let (resume, folder) = match settings.resume.take() {
            Some(Resume::Id(id)) => (crate::print::Resume::Id(id), None),
            Some(Resume::Last { all }) => (
                crate::print::Resume::Last,
                (!all).then_some(settings.folder.as_path()),
            ),
            _ => {
                return Err(tr!(
                    "--fork requires --continue or --session",
                    "--fork exige --continue ou --session"
                )
                .to_owned())
            }
        };
        let id = crate::print::fork_resume(&daemon, &resume, folder)?;
        settings.resume = Some(Resume::Id(id));
    }
    let mut app = App::new(Some(daemon), tx.clone(), settings);
    app.set_extra_directories(extra_directories);
    if let Some(draft) = draft {
        app.editor.set(draft.to_owned());
    }
    app.bash_harness = bash;

    // `init` also restores the terminal if orcli panics.
    let mut terminal = ratatui::init();
    // Asked before the key reader starts: the reader would take the terminal's answer,
    // and crossterm would wait 2 s for it at every launch.
    let mouse = app.settings.chrome.capture_mouse();
    enable_input(mouse);
    let (background, pending) = chrome::background();
    app.detected_background = background;
    let mut enhanced = !cfg!(windows)
        && matches!(supports_keyboard_enhancement(), Ok(true))
        && push_key_enhancement();
    if let Err(why) = app.keys.set_terminal(!cfg!(windows) && !enhanced) {
        disable_input(enhanced, mouse);
        ratatui::restore();
        return Err(trf!("keys: {why}", "keys : {why}"));
    }
    app.boot();
    // The local release cache shares the check across simultaneous interactive sessions.
    let updates = tx.clone();
    let policy = app.settings.chrome.update.unwrap_or_default();
    let update_channel = app.settings.chrome.update_channel.unwrap_or_default();
    std::thread::spawn(move || {
        crate::upgrade::watch(policy, update_channel, |event| {
            updates.send(Msg::Update(event)).is_ok()
        })
    });
    let keys = tx.clone();
    for event in pending {
        let _ = keys.send(Msg::Term(event));
    }
    let (pause, requested) = channel::<PauseInput>();
    // What waits is read with what came first: a paste that arrives as keys (Windows)
    // is one burst, told apart from typing, and its chunks are waited for.
    std::thread::spawn(move || {
        loop {
            match requested.try_recv() {
                Ok(request) => {
                    if request.ready.send(()).is_err() || request.resume.recv().is_err() {
                        return;
                    }
                }
                Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => {}
            }
            // A bounded poll lets the reader give up stdin before an editor takes it.
            match event::poll(Duration::from_millis(25)) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => return,
            }
            let Ok(first) = event::read() else {
                return;
            };
            let batch = paste::read_batch(
                first,
                |wait| matches!(event::poll(wait), Ok(true)),
                || event::read().ok(),
            );
            let events = match paste::read_as_keys() {
                true => paste::coalesce(batch),
                false => batch,
            };
            for event in events {
                if keys.send(Msg::Term(event)).is_err() {
                    return;
                }
            }
        }
    });
    std::thread::spawn(move || {
        while tx.send(Msg::Tick).is_ok() {
            std::thread::sleep(TICK);
        }
    });

    let outcome = pump(
        &mut terminal,
        &mut app,
        &rx,
        &pause,
        &mut enhanced,
        mouse,
        match endpoint {
            Endpoint::Local { harness, .. } => Some(harness),
            Endpoint::Ssh(_) => None,
        },
    );
    drop(pause);
    // The terminal is given back first: the cleanup below never holds it.
    disable_input(enhanced, mouse);
    ratatui::restore();
    app.leave();
    if let Some(epilogue) = epilogue(&app) {
        println!("{epilogue}");
    }
    outcome
}

fn enable_input(mouse: bool) {
    if mouse {
        // Shift still gives selection to the terminal.
        let _ = execute!(std::io::stdout(), EnableMouseCapture);
    }
    let _ = execute!(
        std::io::stdout(),
        EnableBracketedPaste,
        EnableFocusChange,
        // A blinking cursor restarts its blink at each frame.
        SetCursorStyle::SteadyBar
    );
}

fn disable_input(enhanced: bool, mouse: bool) {
    if enhanced {
        let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
    if mouse {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
    }
    let _ = execute!(
        std::io::stdout(),
        DisableBracketedPaste,
        DisableFocusChange,
        SetCursorStyle::DefaultUserShape,
        Show
    );
}

struct PauseInput {
    ready: Sender<()>,
    resume: Receiver<()>,
}

fn in_terminal<T>(
    terminal: &mut ratatui::DefaultTerminal,
    pause: &Sender<PauseInput>,
    enhanced: &mut bool,
    mouse: bool,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<Result<T, String>, String> {
    let (ready, paused) = channel();
    let (resume, wait) = channel();
    if pause
        .send(PauseInput {
            ready,
            resume: wait,
        })
        .is_err()
        || paused.recv().is_err()
    {
        return Ok(Err(tr!(
            "terminal input is unavailable",
            "l’entrée du terminal est indisponible"
        )
        .to_owned()));
    }
    let terminal_error = |error| trf!("terminal: {error}", "terminal : {error}");
    let had_enhancement = std::mem::take(enhanced);
    disable_input(had_enhancement, mouse);
    let result = ratatui::try_restore()
        .map_err(terminal_error)
        .and_then(|()| run());
    enable_raw_mode().map_err(terminal_error)?;
    execute!(
        std::io::stdout(),
        EnterAlternateScreen,
        Clear(ClearType::All)
    )
    .map_err(terminal_error)?;
    enable_input(mouse);
    *enhanced = had_enhancement && push_key_enhancement();
    // Both draw buffers belong to the previous screen. Recreate them without querying
    // the cursor, which a PTY or a terminal multiplexer may not report.
    *terminal =
        ratatui::Terminal::new(CrosstermBackend::new(std::io::stdout())).map_err(terminal_error)?;
    let _ = resume.send(());
    Ok(result)
}

/// What stays in the terminal once orcli closes on a session, as OpenCode and Codex
/// leave it: the name, the session's title, the command that takes it up again, and
/// what it cost. Nothing when no message was sent.
fn epilogue(app: &App) -> Option<String> {
    const BOLD: &str = "\x1b[1m";
    const RESET: &str = "\x1b[0m";
    let task = app.task.as_ref()?;
    let (accent, muted) = theme::with_custom(app.palette(), app.custom_theme(), || {
        (
            theme::terminal_fg(theme::STRONG),
            theme::terminal_fg(theme::MUTED),
        )
    });
    let row = |label: &str, value: &str| format!("  {muted}{label:<10}{RESET}{BOLD}{value}{RESET}");
    let mut lines = vec![
        format!("  {accent}▌{RESET}{BOLD}orcli{RESET}"),
        String::new(),
    ];
    // The title is the first line of a message: its control characters would reach the
    // terminal as commands.
    let title: Option<String> = app
        .title
        .as_deref()
        .map(|title| title.chars().filter(|ch| !ch.is_control()).collect());
    if let Some(title) = title.filter(|title| !title.is_empty()) {
        lines.push(row("Session", &title));
    }
    let resume = match app.ssh_host() {
        Some(host) => format!("orcli --ssh {host} -s {task}"),
        None => format!("orcli -s {task}"),
    };
    lines.push(row(tr!("Continue", "Reprendre"), &resume));
    if let Some(tokens) = app.activity.tokens.filter(|tokens| *tokens > 0) {
        let tokens = activity::count(tokens);
        lines.push(row(
            tr!("Context", "Contexte"),
            &trf!("{tokens} tokens", "{tokens} jetons"),
        ));
    }
    if let Some(usd) = app.activity.usd.filter(|usd| *usd > 0.0) {
        lines.push(row(tr!("Spent", "Dépensé"), &activity::dollars(usd)));
    }
    lines.push(String::new());
    Some(lines.join("\n"))
}

/// Tell Ctrl+Enter from Enter, which a legacy terminal sends as the same byte (or as
/// Ctrl+J). Windows reports modifiers already and does not use this flag.
fn push_key_enhancement() -> bool {
    execute!(
        std::io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
    .is_ok()
}

/// Whether what `messages` did calls for a new frame: anything but time passing, or
/// time passing while something on screen moves with it.
fn redraw_after(app: &mut App, messages: impl IntoIterator<Item = Msg>) -> bool {
    let mut redraw = false;
    for message in messages {
        let tick = matches!(message, Msg::Tick);
        // The mouse moving redraws only when it comes over a link or leaves one.
        let moved = matches!(&message, Msg::Term(ratatui::crossterm::event::Event::Mouse(mouse))
            if mouse.kind == ratatui::crossterm::event::MouseEventKind::Moved);
        let hover = app.hover.clone();
        // A footer message that goes on this tick still needs the frame without it.
        let clock_changed = tick && app.status_has(chrome::StatusItem::Clock) && {
            let minute = sessions::now_ms().div_euclid(60_000);
            app.status_minute.replace(minute) != Some(minute)
        };
        let moves = !tick || app.animated() || clock_changed;
        app.update(message);
        redraw |= match moved {
            true => app.hover != hover,
            false => moves,
        };
        if app.external_editor.is_some() || app.external_login.is_some() {
            break;
        }
    }
    redraw
}

/// What the toast says once a selection of the conversation went to the clipboard: how
/// many lines, as Codex and opencode say it.
fn selection_toast(text: &str, sent: bool) -> String {
    if !sent {
        return tr!(
            "Could not send copy to terminal",
            "Impossible d’envoyer la copie au terminal"
        )
        .to_owned();
    }
    match text.lines().count() {
        1 => tr!("1 line copied", "1 ligne copiée").to_owned(),
        lines => trf!("{lines} lines copied", "{lines} lignes copiées"),
    }
}

/// `text` to the system clipboard through the terminal (OSC 52): Windows Terminal, kitty,
/// WezTerm, iTerm2 and most terminals take it; others ignore it.
fn write_clipboard(out: &mut impl std::io::Write, text: &str) -> std::io::Result<()> {
    write!(out, "\x1b]52;c;{}\x07", paste::base64(text.as_bytes()))?;
    out.flush()
}

fn pump(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    messages: &Receiver<Msg>,
    pause: &Sender<PauseInput>,
    enhanced: &mut bool,
    mouse: bool,
    harness: Option<&Harness>,
) -> Result<(), String> {
    let mut redraw = true;
    let mut drawn_at = Instant::now();
    let mut tab = chrome::TabTitle::default();
    while !app.quit {
        if let Some(command) = app.external_editor.take() {
            tab.restore();
            let (draft, images) = app.external_draft();
            let result = in_terminal(terminal, pause, enhanced, mouse, || {
                editor::edit_externally(&command, &draft)
            })?;
            app.edited_externally(result, images);
            redraw = true;
        }
        if let (Some(engine), Some(harness)) = (app.external_login.take(), harness) {
            tab.restore();
            let result = in_terminal(terminal, pause, enhanced, mouse, || {
                harness.bash_login(&engine, false)
            })?;
            app.finished_external_login(&engine, result);
            redraw = true;
        }
        if redraw {
            if app.settings.chrome.terminal_title != Some(false) {
                let waiting =
                    !app.cards.is_empty() || !app.questions.is_empty() || app.plan_offer.is_some();
                tab.update(app.title.as_deref(), waiting);
            }
            drawn_at = Instant::now();
            // One frame shown at once: without it the terminal shows its cursor going to
            // the spinner and back to the input, a flicker beside the spinner. Terminals that
            // do not know the mode (2026) ignore it.
            let _ = execute!(std::io::stdout(), BeginSynchronizedUpdate);
            let drawn = terminal.draw(|frame| view::draw(frame, app));
            let _ = execute!(std::io::stdout(), EndSynchronizedUpdate);
            // What a selection just copied: to the clipboard, through the terminal.
            let screen = app.drawn.borrow_mut().copy.take();
            let is_selection = screen.is_some();
            let pending = app.copy.borrow_mut().take().or(screen);
            if let Some(text) = pending {
                let sent = write_clipboard(&mut std::io::stdout(), &text);
                if is_selection {
                    app.toast(selection_toast(&text, sent.is_ok()));
                }
            }
            drawn.map_err(|e| trf!("terminal: {e}", "terminal : {e}"))?;
        }
        let message = match next(app, messages, drawn_at) {
            Next::Message(message) => Some(message),
            Next::Frame => None,
            Next::Closed => break,
        };
        let frame_due = message.is_none();
        // Everything that waits is taken before the next frame: a burst of deltas is one redraw.
        let waiting = message
            .into_iter()
            .chain(std::iter::from_fn(|| messages.try_recv().ok()));
        redraw = redraw_after(app, waiting);
        if app.focus != Some(true) {
            for (title, alert) in app.alerts.drain(..) {
                let _ = chrome::write_alert(
                    &mut std::io::stdout(),
                    app.settings.chrome.alerts,
                    &title,
                    alert,
                );
            }
        } else {
            app.alerts.clear();
        }
        // Text waiting to be shown moves on by one frame's share.
        redraw |= app.reveal(Instant::now());
        redraw |= frame_due && app.bloub_moves();
    }
    Ok(())
}

enum Next {
    Message(Msg),
    /// Time for the next frame of text being revealed.
    Frame,
    Closed,
}

/// What the pump does next: while text is being revealed, a message or the next frame,
/// whichever comes first (about 60 frames a second); while Bloub looks around on the
/// opening screen, the same at 20 frames a second; otherwise it waits for a message as long as it
/// takes, and an idle screen is never drawn again.
fn next(app: &App, messages: &Receiver<Msg>, drawn_at: Instant) -> Next {
    let frame = if app.revealing() {
        transcript::FRAME
    } else if app.bloub_moves() {
        icon::FRAME
    } else {
        return messages.recv().map_or(Next::Closed, Next::Message);
    };
    let wait = frame.saturating_sub(drawn_at.elapsed());
    match messages.recv_timeout(wait) {
        Ok(message) => Next::Message(message),
        Err(RecvTimeoutError::Timeout) => Next::Frame,
        Err(RecvTimeoutError::Disconnected) => Next::Closed,
    }
}

#[cfg(test)]
mod tests {
    use super::app::{Call, Change, Destination};
    use super::transcript::Item;
    use super::*;
    use crate::daemon::Incoming;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use serde_json::json;
    use std::path::PathBuf;

    fn settings() -> Settings {
        Settings {
            folder: PathBuf::from("/projets/demo"),
            engine: None,
            model: None,
            mode: "auto".into(),
            placement: Some("worktree".into()),
            workers: false,
            resume: None,
            effort: None,
            history: None,
            last: None,
            user: None,
            chrome: Default::default(),
        }
    }

    fn engines() -> Msg {
        Msg::Reply(
            Call::Engines,
            Ok(json!([{ "id": "codex", "name": "Codex", "providerName": "ChatGPT" }])),
        )
    }

    /// The screen as text, one string per row, trailing spaces off.
    fn screen(app: &mut App, columns: u16, rows: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
        terminal.draw(|frame| view::draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..rows)
            .map(|y| {
                let row: String = (0..columns).map(|x| buffer[(x, y)].symbol()).collect();
                row.trim_end().to_owned()
            })
            .collect()
    }

    /// The footer: the last row that says something (Grok leaves a blank row under it).
    fn footer_row(rows: &[String]) -> &str {
        rows.iter().rev().find(|row| !row.is_empty()).unwrap()
    }

    #[test]
    fn the_diagnosis_shows_each_engine_with_its_verdict_and_scrolls() {
        let mut app = App::new(None, channel().0, settings());
        app.update(engines());
        app.editor.set("/diagnostic".into());
        press(&mut app, KeyCode::Enter);
        let asking = screen(&mut app, 100, 30);
        assert!(has(&asking, "Diagnostic"), "{asking:#?}");
        assert!(has(&asking, "interrogation du harness…"), "{asking:#?}");
        let answers = json!({
            "version": { "ok": "0.2.4" },
            "status": { "ok": { "sandbox": "appcontainer", "rpcProtocol": 2 } },
            "engines": { "ok": [
                { "id": "codex", "name": "Codex", "accounts": true, "provider": "chatgpt" },
                { "id": "claude", "name": "Claude Code", "accounts": true, "provider": "claude" },
            ] },
            "instances": { "ok": [{ "id": "claude-cli", "driver": "claude",
                "auth": "subscription", "borrowed": true, "availability": { "state": "ready" } }] },
            "accounts": {
                "codex": { "own": { "ok": { "connected": true, "plan": "pro" } }, "cli": {} },
                "claude": { "own": { "ok": { "connected": false } },
                    "cli": { "claude-cli": { "ok": { "connected": true, "borrowed": true,
                        "plan": "max" } } } },
            },
            "models": {
                "codex": { "error": "le compte n’a accès à aucun modèle de ce programme, \
                    mets à jour Codex puis vérifie à nouveau" },
                "claude": { "ok": [] },
            },
        });
        app.update(Msg::Reply(app::Call::Doctor, Ok(answers)));
        let buffer = {
            let mut terminal = Terminal::new(TestBackend::new(100, 40)).unwrap();
            terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
            terminal.backend().buffer().clone()
        };
        let report = screen(&mut app, 100, 40);
        assert!(has(&report, "harness        0.2.4"), "{report:#?}");
        assert!(has(&report, "Codex (codex)"), "{report:#?}");
        assert!(
            has(&report, "  compte         connecté · pro"),
            "{report:#?}"
        );
        // Claude's own account is signed out: its sessions run on its CLI's login.
        assert!(
            has(
                &report,
                "  compte du CLI  claude-cli: connecté via Claude Code · max"
            ),
            "{report:#?}"
        );
        assert!(
            has(&report, "  → utilisable : connecté via Claude Code"),
            "{report:#?}"
        );
        assert!(
            has(&report, "→ inutilisable : ses modèles sont refusés"),
            "{report:#?}"
        );
        assert!(has(&report, "↑/↓ défiler  |  Échap fermer"), "{report:#?}");
        // The verdict that runs on to a second row keeps its red; the usable one is green.
        let colour = |text: &str| {
            let (y, row) = report
                .iter()
                .enumerate()
                .find(|(_, row)| row.contains(text))
                .unwrap();
            let x = row
                .chars()
                .take_while(|ch| !ch.is_alphanumeric() && *ch != '→')
                .count();
            buffer[(x as u16, y as u16)].fg
        };
        assert_eq!(colour("→ utilisable : connecté via"), theme::GREEN);
        assert_eq!(colour("→ inutilisable"), theme::RED);
        let next = report
            .iter()
            .position(|row| row.contains("→ inutilisable"))
            .map(|at| report[at + 1].clone())
            .unwrap();
        let words = next.trim_matches(|ch: char| !ch.is_alphanumeric());
        assert!(words.len() > 20, "the verdict did not wrap: {next}");
        assert_eq!(colour(words), theme::RED);
        // Too low for all of it: the wheel of the keyboard brings the end.
        let low = screen(&mut app, 100, 20);
        assert!(!has(&low, "→ utilisable"), "{low:#?}");
        for _ in 0..30 {
            press(&mut app, KeyCode::Down);
        }
        let end = screen(&mut app, 100, 20);
        assert!(has(&end, "→ utilisable"), "{end:#?}");
        assert!(!has(&end, "harness        0.2.4"), "{end:#?}");
    }

    #[test]
    fn a_quick_list_opens_above_the_input_between_two_rules() {
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let at = |rows: &[String], text: &str| {
            let found = rows.iter().position(|row| row.contains(text));
            found.unwrap_or_else(|| panic!("{text}: {rows:#?}"))
        };
        let open_modes = |app: &mut App, height| {
            let buffer = frame(app, 100, height);
            let (x, y) = locate(&buffer, "auto ─╯").unwrap();
            tap(app, x, y);
        };
        // On the opening screen: against the input, which stays in view; the card goes, as
        // Grok's goes once a list opens.
        open_modes(&mut app, 36);
        let home = screen(&mut app, 100, 36);
        let top = at(&home, "Mode de permissions");
        assert!(home[top].starts_with("  ── Mode de permissions  › tape pour filtrer"));
        assert!(home[top].ends_with("3─"), "{home:#?}");
        assert_eq!(at(&home, "❯ plan"), top + 1, "{home:#?}");
        // Its last rule is a rule: its keys are the footer's alone.
        assert_eq!(home[top + 4].trim(), "─".repeat(96), "{home:#?}");
        assert_eq!(
            footer_row(&home).trim(),
            "↑↓:déplacer  │  Entrée:choisir  │  Échap:fermer"
        );
        assert_eq!(at(&home, "Demande quelque chose…"), top + 6, "{home:#?}");
        assert!(!has(&home, "▌orcli"), "{home:#?}");
        // The selected row's grey starts at its marker, two columns in, as Grok's.
        let buffer = frame(&mut app, 100, 36);
        let (x, y) = locate(&buffer, "❯ plan").unwrap();
        assert_eq!(buffer[(x, y)].bg, theme::SELECTED_BG);
        assert_eq!(buffer[(x - 1, y)].bg, theme::SURFACE);
        assert_eq!(buffer[(x - 2, y)].bg, theme::SURFACE);
        // Typed letters filter it, on its first rule.
        type_text(&mut app, "yo");
        let filtered = screen(&mut app, 100, 36);
        assert!(has(&filtered, "Mode de permissions  › yo"), "{filtered:#?}");
        assert!(has(&filtered, "❯ yolo") && !has(&filtered, "auto   En sandbox"));
        // The cursor stands after what is typed.
        let mut terminal = Terminal::new(TestBackend::new(100, 36)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let (x, y) = locate(terminal.backend().buffer(), "› yo").unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!((cursor.x, cursor.y), (x + 4, y));
        assert!(
            filtered[at(&filtered, "› yo")].ends_with("1─"),
            "{filtered:#?}"
        );
        // Closed, the card is back.
        press(&mut app, KeyCode::Esc);
        assert!(has(&screen(&mut app, 100, 36), "▌orcli"));
        // In a session: above the input, under the conversation.
        app.task = Some("desk-status".into());
        app.transcript.push(Item::User("salut".into()));
        open_modes(&mut app, 24);
        let session = screen(&mut app, 100, 24);
        assert!(at(&session, "❯ salut") < at(&session, "Mode de permissions"));
        assert!(!has(&session, "⏎ envoyer"), "{session:#?}");
        // A low terminal (a half of tmux): fewer rows, the selected one in view, the
        // footer whole.
        let low = screen(&mut app, 40, 12);
        assert!(has(&low, "❯ plan"), "{low:#?}");
        assert!(
            footer_row(&low).trim().starts_with("↑↓:déplacer"),
            "{low:#?}"
        );
        press(&mut app, KeyCode::Esc);
        crate::i18n::with(crate::i18n::Lang::En, || {
            open_modes(&mut app, 24);
            let english = screen(&mut app, 100, 24);
            assert!(
                has(&english, "Permission mode  › type to filter"),
                "{english:#?}"
            );
            assert!(has(&english, "Enter:choose  │  Esc:close"), "{english:#?}");
        });
    }

    #[test]
    fn a_refused_folder_says_no_project_on_the_opening_screen_and_its_reason_in_status() {
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let refusal = "/projets/demo est trop gros pour une tâche sans git";
        app.update(Msg::Reply(Call::Folder, Err(refusal.into())));
        // The opening screen's first row says only that there is no project.
        let home = screen(&mut app, 160, 24);
        assert!(has(&home, "· sans projet"), "{home:#?}");
        assert!(!has(&home, "trop gros"), "{home:#?}");
        crate::i18n::with(crate::i18n::Lang::En, || {
            let english = screen(&mut app, 160, 24);
            assert!(has(&english, "· no project"), "{english:#?}");
            assert!(!has(&english, "trop gros"), "{english:#?}");
        });
        // /status gives the harness's reason, whole, under the placement.
        app.editor.set("/status".into());
        press(&mut app, KeyCode::Enter);
        let status = screen(&mut app, 160, 40);
        assert!(
            has(&status, "sans projet, un dossier à part"),
            "{status:#?}"
        );
        let said = |rows: &[String], label: &str| {
            rows.iter()
                .any(|row| row.contains(label) && row.contains(refusal))
        };
        assert!(said(&status, "Pourquoi"), "{status:#?}");
        press(&mut app, KeyCode::Esc);
        crate::i18n::with(crate::i18n::Lang::En, || {
            app.editor.set("/status".into());
            press(&mut app, KeyCode::Enter);
            let english = screen(&mut app, 160, 40);
            assert!(said(&english, "Why "), "{english:#?}");
            press(&mut app, KeyCode::Esc);
        });
        let task = app.own_folder.as_ref().unwrap().task.clone();
        app.update(Msg::Reply(
            Call::SessionFolder(task.clone()),
            Ok(json!("/données/sessions/x")),
        ));
        app.task = Some(task);
        app.transcript.push(Item::User("salut".into()));
        let session = screen(&mut app, 80, 24);
        assert!(has(&session, "· sans projet"), "{session:#?}");
    }

    #[test]
    fn a_long_refusal_wraps_whole_in_status_at_80_columns() {
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let refusal = "/projets/demo est trop gros pour une tâche sans git : 120 000 fichiers \
            dont node_modules et target dépassent les 50 000 que le harness accepte hors \
            dépôt, déplace-toi dans un projet FINAL";
        app.update(Msg::Reply(Call::Folder, Err(refusal.into())));
        app.editor.set("/status".into());
        press(&mut app, KeyCode::Enter);
        let status = screen(&mut app, 80, 40);
        let why = status.iter().position(|row| row.contains("Pourquoi"));
        let end = status.iter().position(|row| row.contains("FINAL"));
        assert!(
            why.is_some_and(|why| status[why].contains("/projets/demo est")),
            "{status:#?}"
        );
        assert!(why < end, "{status:#?}");
        // Its rows stay in the value's column, under the reason's start.
        let column = status[why.unwrap()].find("/projets").unwrap();
        let last = &status[end.unwrap()];
        assert!(
            last[..column].trim_matches([' ', '│']).is_empty(),
            "{status:#?}"
        );
    }

    #[test]
    fn a_long_engine_modal_keeps_the_selected_row_visible_on_a_low_terminal() {
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.task = Some("desk".into());
        app.transcript.push(Item::User("salut".into()));
        let engines: Vec<serde_json::Value> = (0..13)
            .map(|at| json!({ "id": format!("engine{at}"), "name": format!("Moteur {at}") }))
            .collect();
        app.update(Msg::Reply(Call::Engines, Ok(json!(engines))));
        app.editor.set("/engine".into());
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.dialog, Some(dialog::Dialog::Picker(_))));
        for size in [(80, 13), (80, 24)] {
            let rows = screen(&mut app, size.0, size.1);
            assert!(
                has(&rows, "┌─ Moteur") && has(&rows, "[✗]"),
                "{size:?}: {rows:#?}"
            );
            assert!(has(&rows, "chercher :"), "{rows:#?}");
            assert!(has(&rows, "Entrée choisir  |  Échap fermer"), "{rows:#?}");
            let buffer = frame(&mut app, size.0, size.1);
            let at = locate(&buffer, "◆ Moteur 0").unwrap();
            assert_eq!(buffer[at].bg, theme::SELECTED_BG);
        }
        for _ in 0..12 {
            press(&mut app, KeyCode::Down);
        }
        let buffer = frame(&mut app, 80, 13);
        assert!(locate(&buffer, "◆ Moteur 0").is_none());
        let at = locate(&buffer, "◆ Moteur 12").unwrap();
        assert_eq!(buffer[at].bg, theme::SELECTED_BG);
    }

    #[test]
    fn model_command_opens_a_modal_that_updates_with_the_engine_catalog() {
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.editor.set("/model".into());
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        let rows = screen(&mut app, 100, 40);
        assert!(has(&rows, "Modèle") && has(&rows, "[✗]"), "{rows:#?}");
        assert!(has(&rows, "Chargement des modèles"), "{rows:#?}");

        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Err("La session Codex a expiré".into()),
        ));
        let rows = screen(&mut app, 100, 40);
        assert!(has(&rows, "La session Codex a expiré"), "{rows:#?}");

        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Ok(json!([{ "id": "gpt-sol", "name": "GPT Sol" }])),
        ));
        let rows = screen(&mut app, 100, 40);
        assert!(has(&rows, "Par défaut (GPT Sol)"), "{rows:#?}");
        press(&mut app, KeyCode::Char('g'));
        press_ctrl(&mut app, 'f');
        let rows = screen(&mut app, 100, 40);
        assert!(has(&rows, "★ GPT Sol"), "{rows:#?}");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.settings.model.as_deref(), Some("gpt-sol"));
    }

    #[test]
    fn status_opens_as_a_modal_that_its_close_button_closes() {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.task = Some("desk-status".into());
        app.transcript.push(Item::User("salut".into()));
        app.editor.set("/status".into());
        press(&mut app, KeyCode::Enter);
        let buffer = frame(&mut app, 100, 40);
        let rows = screen(&mut app, 100, 40);
        // A square frame, its tabs on the first row under a rule, its keys centred last.
        let (close_x, close_y) = locate(&buffer, "[✗]").expect("a close button");
        assert!(rows[usize::from(close_y)].trim_start().starts_with('┌'));
        assert!(rows[usize::from(close_y)].ends_with("[✗] ─┐"), "{rows:#?}");
        let tabs = usize::from(close_y) + 1;
        assert!(
            rows[tabs].contains("│  État  Réglages  Usage  Stats"),
            "{rows:#?}"
        );
        assert!(rows[tabs + 1].contains("│───"), "{rows:#?}");
        assert!(has(
            &rows,
            "Tab/←→ onglets  |  ↑/↓ défiler  |  Échap fermer"
        ));
        // The open tab is bold body text, as Grok's, the others a hint; all on the canvas.
        let (x, y) = locate(&buffer, "État").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::TEXT);
        assert_eq!(buffer[(x, y)].bg, theme::CANVAS);
        assert!(buffer[(x, y)]
            .modifier
            .contains(ratatui::style::Modifier::BOLD));
        let (x, y) = locate(&buffer, "Réglages").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::HINT);
        // A click on [✗] closes it, as esc does: the input is back.
        app.update(Msg::Term(Event::Mouse(
            ratatui::crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: close_x + 1,
                row: close_y,
                modifiers: KeyModifiers::NONE,
            },
        )));
        assert!(app.dialog.is_none());
        assert!(has(&screen(&mut app, 100, 40), "❯ Demande quelque chose…"));
        crate::i18n::with(crate::i18n::Lang::En, || {
            app.editor.set("/status".into());
            press(&mut app, KeyCode::Enter);
            let english = screen(&mut app, 100, 40);
            assert!(
                has(&english, "│  Status  Config  Usage  Stats"),
                "{english:#?}"
            );
            assert!(has(&english, "Tab/←→ tabs  |  ↑/↓ scroll  |  Esc close"));
        });
    }

    #[test]
    fn claude_init_displays_the_running_model_before_a_response_report() {
        use crate::i18n::{with, Lang};
        for (lang, model_label, running_label, response_label) in [
            (Lang::Fr, "Modèle", "Modèle en cours", "Dernière réponse"),
            (Lang::En, "Model", "Running model", "Last response"),
        ] {
            with(lang, || {
                let (tx, _) = channel();
                let mut app = App::new(None, tx, settings());
                app.settings.engine = Some("claude".into());
                app.models = vec![
                    json!({"id":"default","description":"Opus 5.5 · Best for everyday tasks","defaultEffort":"medium"}),
                    json!({"id":"haiku","name":"Haiku 5.5","defaultEffort":"low"}),
                ];
                app.task = Some("desk-model".into());
                app.busy = true;
                app.settings.chrome.status_line = Some(vec![super::chrome::StatusItem::Model]);
                app.transcript.begin_turn(transcript::Head {
                    family: app.family(),
                    engine: app.engine_name(),
                    model: "Opus 5.5".into(),
                    effort: Some("medium".into()),
                });
                app.transcript.push(Item::Assistant {
                    text: "Preview".into(),
                    live: false,
                });
                let update = |app: &mut App, event| {
                    app.update(Msg::Daemon(crate::daemon::Incoming::Event(event)));
                };
                let activity = |app: &mut App, task, seq, kind, payload| {
                    update(
                        app,
                        json!({"type":"activity","taskId":task,"seq":seq,"kind":kind,"payload":payload}),
                    );
                };
                let status_row = |rows: &[String], label: &str, value: &str| {
                    rows.iter()
                        .any(|row| row.contains(label) && row.contains(value))
                };
                let previous = json!({"seq":6,"turn":1,"kind":"engine.claude.model_ran",
                    "payload":{"model":"claude-opus-4-7","requested":null,"source":"message"}});
                activity(&mut app, "desk-model", 7, "turn.started", json!({}));
                assert!(has(&screen(&mut app, 144, 44), "◆ Opus 5.5"));
                activity(
                    &mut app,
                    "desk-model",
                    10,
                    "engine.claude.init",
                    json!({"model":"claude-sonnet-5-5"}),
                );
                app.update(Msg::Reply(
                    Call::Activity("desk-model".into()),
                    Ok(json!([previous])),
                ));
                activity(
                    &mut app,
                    "desk-model",
                    11,
                    "engine.claude.usage",
                    json!({
                        "modelUsage":{"claude-haiku-5-5":{"outputTokens":9999}}
                    }),
                );
                activity(
                    &mut app,
                    "other-task",
                    12,
                    "engine.claude.init",
                    json!({"model":"claude-haiku-5-5"}),
                );
                let rows = screen(&mut app, 144, 44);
                assert!(
                    has(&rows, &format!("{model_label:<9}Sonnet 5.5")),
                    "{rows:#?}"
                );
                assert!(has(&rows, "◆ Sonnet 5.5 · medium"), "{rows:#?}");
                assert!(has(&rows, "Sonnet 5.5 (medium) · auto"), "{rows:#?}");
                assert!(rows
                    .iter()
                    .any(|row| row.contains("[") && row.contains(" · Sonnet 5.5 ")));
                assert!(!has(&rows, "Opus 4.7"));

                app.editor.set("/status".into());
                press(&mut app, KeyCode::Enter);
                let status = screen(&mut app, 144, 52);
                assert!(
                    status_row(&status, running_label, "Sonnet 5.5"),
                    "{status:#?}"
                );
                assert!(
                    status_row(&status, response_label, "claude-opus-4-7"),
                    "{status:#?}"
                );
                assert!(!has(&status, "claude-haiku-5-5"));
                press(&mut app, KeyCode::Esc);

                app.settings.model = Some("haiku".into());
                activity(
                    &mut app,
                    "desk-model",
                    13,
                    "engine.claude.model_ran",
                    json!({
                        "model":"claude-opus-5-5","requested":null,
                        "advertised":"claude-sonnet-5-5","source":"message"
                    }),
                );
                let rows = screen(&mut app, 144, 44);
                assert!(has(&rows, "◆ Opus 5.5 · medium"), "{rows:#?}");
                assert!(has(&rows, "Haiku 5.5 (low) · auto"), "{rows:#?}");
                app.editor.set("/status".into());
                press(&mut app, KeyCode::Enter);
                let status = screen(&mut app, 144, 52);
                assert!(
                    status_row(&status, running_label, "Opus 5.5"),
                    "{status:#?}"
                );
                assert!(
                    status_row(&status, response_label, "claude-opus-5-5"),
                    "{status:#?}"
                );
                app.settings.engine = Some("codex".into());
                let status = screen(&mut app, 144, 52);
                assert!(
                    !has(&status, running_label) && !has(&status, response_label),
                    "{status:#?}"
                );
            });
        }
    }

    #[test]
    fn projected_cache_and_unconfirmed_follow_up_notices_each_render_once() {
        use crate::i18n::{with, Lang};
        for (lang, cache) in [
            (Lang::Fr, "Cache du prompt manqué : 31 000 jetons renvoyés sans cache (début du contexte modifié)"),
            (Lang::En, "Prompt cache missed: 31,000 tokens sent again without the cache (the start of the context changed)"),
        ] {
            with(lang, || {
                let (tx, _) = channel();
                let mut app = App::new(None, tx, settings());
                app.task = Some("desk-notices".into());
                let send = |app: &mut App, event| {
                    app.update(Msg::Daemon(crate::daemon::Incoming::Event(event)));
                };
                for (seq, kind, text) in [
                    (7, "cache.miss", "Prompt cache missed: 31\u{202f}000 tokens sent again without the cache (start of the context changed)"),
                    (8, "cache.model_change", "Changing model to Sonnet may resend about 31\u{202f}000 tokens without the cache."),
                    (9, "turn.steer_unconfirmed", "Delivery unconfirmed for follow-up “Check the schema”. It will not be resent."),
                ] {
                    send(&mut app, json!({"type":"activity", "taskId":"desk-notices", "seq":seq, "kind":kind, "payload":{"preview":"Check the schema"}}));
                    send(&mut app, json!({"type":"entries", "taskId":"desk-notices", "seq":seq, "entries":[{
                        "role":"assistant", "content":[{"type":"notice","kind":kind,"text":text}]
                    }]}));
                }
                let rows = screen(&mut app, 160, 44);
                for text in [cache,
                    "Changing model to Sonnet may resend about 31\u{202f}000 tokens without the cache.",
                    "Delivery unconfirmed for follow-up “Check the schema”. It will not be resent.",
                ] {
                    assert_eq!(rows.iter().filter(|row| row.contains(text)).count(), 1, "{rows:#?}");
                }
                assert!(app.sent.borrow().iter().all(|(method, _)| *method != "harness_send"));
            });
        }
    }

    #[test]
    fn status_shows_reported_context_quotas_and_usage_by_period() {
        use super::status::{StatusRead, DAY_MS, SLOT_MS};
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.engines[0]["provider"] = json!("chatgpt");
        app.task = Some("desk-status".into());
        app.activity.tokens = Some(12_000);
        app.activity.window = Some(100_000);
        app.transcript.limit = Some("seven_day: allowed_warning".to_owned());
        app.editor.set("/etat".into());
        press(&mut app, KeyCode::Enter);
        let now = sessions::now_ms();
        let end = (now.div_euclid(SLOT_MS) + 1) * SLOT_MS;
        app.update(Msg::Reply(
            Call::StatusReport(1, StatusRead::Journal),
            Ok(json!([
                { "kind": "task.model_selected", "payload": {
                    "model": "sol", "effort": "high", "fast": "priority"
                } }
            ])),
        ));
        app.update(Msg::Reply(
            Call::StatusReport(1, StatusRead::Account),
            Ok(json!({
                "account": "cli", "plan": "Pro",
                "windows": [
                    { "limit": "five_hour", "used": 35, "resetsAtMs": now + 60 * 60_000 },
                    { "limit": "expired", "used": 99, "resetsAtMs": now - 60 * 60_000 },
                    { "limit": "unknown" }
                ]
            })),
        ));
        app.update(Msg::Reply(Call::StatusReport(1, StatusRead::Usage), Ok(json!({
            "untilMs": end,
            "buckets": [
                { "slotStartMs": end - SLOT_MS, "provider": "chatgpt", "model": "sol", "input": 12,
                  "cacheRead": 2, "cacheWrite": 1, "cacheWriteLong": 1, "output": 4 },
                { "slotStartMs": end - 2 * DAY_MS, "provider": "chatgpt", "model": "sol", "input": 31,
                  "cacheRead": 0, "cacheWrite": 0, "cacheWriteLong": 0, "output": 6 },
                { "slotStartMs": end - 21 * DAY_MS, "provider": "anthropic", "model": "opus", "input": 1,
                  "cacheRead": 0, "cacheWrite": 0, "cacheWriteLong": 0, "output": 2 }
            ]
        }))));
        // What fills the context, as Claude Code's last report after a turn says it.
        app.update(Msg::Reply(
            Call::StatusReport(1, StatusRead::Context),
            Ok(json!([{ "kind": "engine.codex.context", "payload": {
                "categories": [
                    { "name": "System prompt", "tokens": 1300 },
                    { "id": "messages", "tokens": 0 },
                    { "name": "sans nombre" }
                ],
                "maxTokens": 256_000
            } }])),
        ));
        // Four tabs, the first one open; the arrows go from one to the next and around.
        let tab = |app: &mut App, rows: &[&str]| {
            let report = screen(app, 120, 55);
            assert!(has(&report, "État  Réglages  Usage  Stats"), "{report:#?}");
            assert!(has(&report, "Tab/←→ onglets"), "{report:#?}");
            for row in rows {
                assert!(has(&report, row), "{row}: {report:#?}");
            }
            report
        };
        let status = tab(
            &mut app,
            &[
                "Version        orcli",
                "Session        /rename pour lui donner un nom",
                "Identifiant    desk-status",
                "Modèle         sol · high · Rapide",
                "Mode           auto · En sandbox · demande pour les appels sensibles",
                "██░░░░░░░░░░░░░░░░░░  12 % utilisé (12 k / 100 k)",
                "cli (Pro)",
                "Avis de quota  Limite de la semaine presque épuisée",
                "Ce qui remplit le contexte",
                "◆ System prompt  1,3 k jetons  (0,5 %)",
                "◆ messages       0 jetons  (0,0 %)",
            ],
        );
        assert!(!has(&status, "sans nombre"), "{status:#?}");
        assert!(!has(&status, "Entrée période"), "{status:#?}");
        assert!(has(&status, "Tab/←→ onglets"), "{status:#?}");
        assert!(!has(&status, "Dernière réponse"), "{status:#?}");
        press(&mut app, KeyCode::Right);
        tab(
            &mut app,
            &[
                "Langue                          Français",
                "Thème                           auto (par défaut)",
                "Mettre en file pendant un tour  non (par défaut)",
                "config.json, puis relance orcli.",
            ],
        );
        press(&mut app, KeyCode::Right);
        let usage = tab(
            &mut app,
            &[
                "Contexte  12 000 / 100 000 jetons",
                "Limite sur 5 heures",
                "██████████████████░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░  35 % utilisé",
                "Réinitialisation dans 1 h 00 min",
                "Réinitialisé il y a 1 h",
                "ChatGPT · cli · Pro",
                "Dernières 24 heures",
                "sol  16 entrants · 4 sortants",
                "7 derniers jours",
                "sol  47 entrants · 10 sortants",
                "30 derniers jours",
                "ChatGPT seulement. Stats compte tous les moteurs.",
            ],
        );
        // Another provider's tokens are not this engine's: only Stats counts them.
        assert!(!has(&usage, "opus") && !has(&usage, "Total"), "{usage:#?}");
        // A window whose reset is past says no percentage, one without anything is left out.
        assert!(
            !has(&usage, "99 %") && !has(&usage, "unknown"),
            "{usage:#?}"
        );
        press(&mut app, KeyCode::Right);
        let stats = tab(
            &mut app,
            &[
                "Moins ░░ ▒▒ ▓▓ ██ Plus",
                "98 derniers jours · 7 derniers jours · 30 derniers jours",
                "Modèle préféré      sol",
                "Jetons au total     60",
                "Jours actifs        3/98",
                "Entrée 44 · Sortie 12 · Cache lu 2 · Cache écrit 2",
                "Entrée période",
            ],
        );
        assert!(stats
            .iter()
            .filter_map(|row| row.split_once("lun."))
            .any(|(_, cells)| cells.contains('·')));
        assert!(stats
            .iter()
            .any(|row| row.contains("██") && !row.contains("Moins")));
        // Enter narrows the numbers to the last week, where the oldest day is not counted.
        press(&mut app, KeyCode::Enter);
        tab(
            &mut app,
            &["Jetons au total     57", "Jours actifs        2/7"],
        );
        // Tab goes to the next tab and around, shift+tab back.
        press(&mut app, KeyCode::Tab);
        tab(&mut app, &["Identifiant    desk-status"]);
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::BackTab,
            KeyModifiers::SHIFT,
        ))));
        tab(&mut app, &["Jetons au total     57"]);
        crate::i18n::with(crate::i18n::Lang::En, || {
            let stats = screen(&mut app, 120, 55);
            assert!(has(&stats, "Total tokens"), "{stats:#?}");
            assert!(has(&stats, "Status  Config  Usage  Stats"), "{stats:#?}");
            press(&mut app, KeyCode::Right);
            let status = screen(&mut app, 120, 55);
            assert!(has(&status, "desk-status"), "{status:#?}");
            assert!(has(&status, "What fills the context"), "{status:#?}");
        });
    }

    fn press(app: &mut App, code: KeyCode) {
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            code,
            KeyModifiers::NONE,
        ))));
    }

    fn type_text(app: &mut App, text: &str) {
        text.chars().for_each(|ch| press(app, KeyCode::Char(ch)));
    }

    fn has(screen: &[String], text: &str) -> bool {
        screen.iter().any(|row| row.contains(text))
    }

    /// `/mcp` opens the MCP servers panel over the opening screen, as Grok's: from the row
    /// under the first row to the row above the composer, two thirds of a wide screen and
    /// the whole width less the margins of a narrow one, a row per server with its status
    /// and its source against the right edge, the keys on its last row.
    #[test]
    fn the_mcp_panel_fills_the_screen_between_the_first_row_and_the_composer() {
        for (columns, rows, x, width, last) in [(196, 82, 33, 130, 75), (100, 30, 2, 96, 23)] {
            let mut app = App::new(None, channel().0, settings());
            app.settings.engine = Some("claude".into());
            app.editor.set("/mcp".into());
            press(&mut app, KeyCode::Enter);
            let opening = app.mcps.opening;
            app.update(Msg::Reply(
                Call::McpProject(opening, app.settings.folder.clone()),
                Ok(json!({})),
            ));
            let listing = json!({ "servers": [
                { "name": "docs", "source": "user", "status": { "status": "pending" } },
                { "name": "notion", "source": "claude", "status": { "status": "needs_auth" } },
            ] });
            app.update(Msg::Reply(Call::McpStatuses(opening), Ok(listing)));
            let probe = json!({ "name": "docs", "source": "user", "status": { "status": "connected" },
                "tools": [{ "name": "search", "description": "Finds pages" }] });
            let key = ("docs".to_owned(), Some("user".to_owned()));
            app.update(Msg::Reply(Call::McpProbe(app.mcps.opening, key), Ok(probe)));
            let probe = json!({ "name": "notion", "source": "claude", "tools": [],
                "status": { "status": "needs_auth" } });
            let key = ("notion".to_owned(), Some("claude".to_owned()));
            app.update(Msg::Reply(Call::McpProbe(app.mcps.opening, key), Ok(probe)));
            let shown = screen(&mut app, columns, rows);
            let from = |y: usize| -> String { shown[y].chars().skip(x).collect() };
            assert!(from(2).starts_with("┌─ Serveurs MCP "), "{shown:#?}");
            assert!(from(2).ends_with("[✗] ─┐"), "{shown:#?}");
            assert_eq!(from(2).chars().count(), width);
            assert!(from(last).starts_with('└'), "{shown:#?}");
            assert!(shown[last + 1].contains("╭"), "{shown:#?}");
            assert!(from(3).starts_with("│ / pour chercher"), "{shown:#?}");
            assert!(from(3).ends_with("f filtre : Tous  │"), "{shown:#?}");
            assert!(
                from(5).starts_with("│ v Claude (0 prêt, 1 au total)"),
                "{shown:#?}"
            );
            assert!(
                from(7).starts_with("│ v orcli (1 prêt, 1 au total)"),
                "{shown:#?}"
            );
            assert!(
                from(6).starts_with("│   › notion [connexion requise]"),
                "{shown:#?}"
            );
            assert!(from(6).ends_with("(claude)  │"), "{shown:#?}");
            assert!(
                from(8).starts_with("│   › docs [prêt] · 1 outil"),
                "{shown:#?}"
            );
            assert!(from(8).ends_with("(utilisateur)  │"), "{shown:#?}");
            let keys = (last - 2..last).find(|y| from(*y).starts_with("│ / chercher | f filtrer"));
            assert!(keys.is_some(), "{shown:#?}");
            assert!(from(last - 1).contains("Échap fermer"), "{shown:#?}");
            // The opening screen's card does not show beside it.
            assert!(!has(&shown, "▀▀▀▀"), "{shown:#?}");
            assert!(!has(&shown, "maj+entrée"), "{shown:#?}");
        }
    }

    #[test]
    fn an_empty_or_unavailable_mcp_listing_tells_the_user_in_both_languages() {
        use crate::i18n::{with, Lang};
        for (lang, empty, error) in [
            (
                Lang::En,
                "no MCP server: a adds one",
                "fixture listing unavailable",
            ),
            (
                Lang::Fr,
                "aucun serveur MCP : a en ajoute un",
                "liste de test indisponible",
            ),
        ] {
            with(lang, || {
                let (tx, _) = channel();
                let mut app = App::new(None, tx, settings());
                app.update(engines());
                app.editor.set("/mcp".to_owned());
                press(&mut app, KeyCode::Enter);
                let opening = app.mcps.opening;
                app.update(Msg::Reply(
                    Call::McpProject(opening, app.settings.folder.clone()),
                    Ok(json!({})),
                ));
                app.update(Msg::Reply(
                    Call::McpStatuses(opening),
                    Err(error.to_owned()),
                ));
                let shown = screen(&mut app, 120, 45);
                assert!(has(&shown, empty), "{shown:#?}");
                assert_eq!(app.flash_text(), Some(error));
            });
        }
    }

    #[test]
    fn the_footer_offers_the_keys_of_the_state_the_screen_is_in() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        // Just under the sidebar's width: the footer is the conversation's column's.
        let footer = |app: &mut App| footer_row(&screen(app, 109, 24)).trim().to_owned();
        assert_eq!(
            footer(&mut app),
            "Maj+Tab:mode  │  Ctrl+p:commandes  │  Ctrl+o:outils  │  Ctrl+c:quitter"
        );
        // Typing: how to send it, and the rest.
        type_text(&mut app, "bonjour");
        assert_eq!(
            footer(&mut app),
            "Entrée:envoyer  │  Maj+Entrée:nouvelle ligne  │  Ctrl+g:éditeur  │  Ctrl+p:commandes"
        );
        // Each key is bold `TEXT`, what it does `HINT`, as Grok's.
        let buffer = frame(&mut app, 109, 24);
        let (x, y) = locate(&buffer, "Entrée:envoyer").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::TEXT);
        assert!(buffer[(x, y)]
            .modifier
            .contains(ratatui::style::Modifier::BOLD));
        assert_eq!(buffer[(x + 6, y)].fg, theme::HINT);
        // A turn running, with a message typed: it goes in line.
        app.task = Some("desk".into());
        app.transcript.push(Item::User("salut".into()));
        app.busy = true;
        app.turn_started = Some(Instant::now());
        assert_eq!(
            footer(&mut app),
            "Échap:interrompre  │  Entrée:mettre en file  │  Ctrl+Entrée:interrompre et envoyer  │  \
             Ctrl+o:outils"
        );
        // A narrow footer leaves out the last hints, never cuts one.
        let narrow = screen(&mut app, 60, 24);
        assert_eq!(
            footer_row(&narrow).trim(),
            "Échap:interrompre  │  Entrée:mettre en file"
        );
        // A card waits: its own keys.
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "card", "card": { "id": "c1", "name": "run_code", "summary": "x" } }),
        )));
        assert_eq!(
            footer(&mut app),
            "1–2:répondre  │  Tab:option suivante  │  Échap:refuser"
        );
        app.cards.clear();
        app.busy = false;
        app.editor.take();
        // A message wins over the keys; a confirmation is a toast instead, above the input.
        app.flash("aucune réponse à copier");
        assert_eq!(footer(&mut app), "aucune réponse à copier");
        app.toast("copié");
        let shown = screen(&mut app, 109, 24);
        assert!(
            footer_row(&shown).contains("Ctrl+p:commandes"),
            "{shown:#?}"
        );
        let input = shown.iter().rposition(|row| row.contains('╭')).unwrap();
        assert!(shown[input - 1].ends_with("✓ copié"), "{shown:#?}");
        // A first ctrl+c on nothing: the footer asks for the second, as Grok's.
        press_ctrl(&mut app, 'c');
        assert_eq!(footer(&mut app), "Ctrl+c:appuie encore pour quitter");
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(footer(&mut app), "Ctrl+c:press again to quit");
            press(&mut app, KeyCode::Char('x'));
            press(&mut app, KeyCode::Backspace);
            // A conversation to read: Tab gives it the focus.
            assert_eq!(
                footer(&mut app),
                "Shift+Tab:mode  │  Ctrl+p:commands  │  Ctrl+o:tools  │  Ctrl+c:quit  │  \
                 Tab:conversation"
            );
        });
    }

    fn press_ctrl(app: &mut App, ch: char) {
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::CONTROL,
        ))));
    }

    /// A trust card the harness asks while the session is prepared, before any message, takes
    /// every key: the welcome gives way so that it is on screen with its answers, and once it
    /// is answered the welcome comes back and the keys reach the composer again.
    #[test]
    fn a_card_asked_before_the_first_message_is_drawn_in_place_of_the_welcome() {
        let mut app = App::new(None, channel().0, settings());
        let tagline = "un agent de code dans ton terminal";
        // Nothing waits for an answer: the welcome, and every key reaches the composer.
        assert!(has(&screen(&mut app, 100, 30), tagline));
        type_text(&mut app, "bonjour");
        assert_eq!(app.editor.text(), "bonjour");
        app.editor.take();
        let summary = "Charger ce que déclare ce projet : 1 skill";
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "card", "card": {
            "id": "card-1", "kind": "trust", "name": "project", "summary": summary,
            "taskId": "desk-cli-1", "turn": 1,
        } }),
        )));
        assert!(!app.home());
        let shown = screen(&mut app, 100, 30);
        assert!(has(&shown, summary), "{shown:#?}");
        assert!(
            has(&shown, "Autoriser") && has(&shown, "Refuser"),
            "{shown:#?}"
        );
        assert!(!has(&shown, tagline), "{shown:#?}");
        // Drawn, it is answered by its shortcut; the next letters are the message's.
        press(&mut app, KeyCode::Char('o'));
        app.acknowledge_card();
        assert!(app.cards.is_empty());
        type_text(&mut app, "bonjour test");
        assert_eq!(app.editor.text(), "bonjour test");
        assert!(has(&screen(&mut app, 100, 30), tagline));
    }

    #[test]
    fn the_first_row_names_the_branch_and_the_sidebar_toggle_is_a_click_away() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/grok-iso\n").unwrap();
        let folder = dir.path().join("src");
        std::fs::create_dir_all(&folder).unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(
            None,
            tx,
            Settings {
                folder: folder.clone(),
                ..settings()
            },
        );
        app.update(engines());
        app.task = Some("desk".into());
        app.transcript.push(Item::User("salut".into()));
        let shown = screen(&mut app, 100, 24);
        // On row 1 under a blank row, two columns in, as Grok's.
        assert!(shown[0].is_empty(), "{shown:#?}");
        assert!(shown[1].starts_with("  grok-iso "), "{shown:#?}");
        assert!(
            shown[1].ends_with("src") || shown[1].contains("src "),
            "{}",
            shown[1]
        );
        let buffer = frame(&mut app, 100, 24);
        assert_eq!(buffer[(2, 1)].fg, theme::FAINT);
        let (x, _) = locate(&buffer, "src").unwrap();
        assert_eq!(buffer[(x, 1)].fg, theme::TEXT);
        // `[Panneau]` toggles the sidebar, as ctrl+b does.
        let (x, y) = locate(&buffer, "[Panneau]").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::HINT);
        assert!(!app.sidebar_overlay);
        tap(&mut app, x + 1, y);
        assert!(app.sidebar_overlay);
    }

    #[test]
    fn the_opening_screen_shows_the_name_the_input_and_the_folder() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let screen = screen(&mut app, 100, 30);
        assert!(has(&screen, "▌orcli"), "{screen:#?}");
        assert!(has(&screen, "❯ Demande quelque chose…"));
        // What the next turn runs with is on the composer's border, as Grok writes it;
        // `ask`, Grok's Normal, has no word.
        let border = screen.iter().rfind(|row| row.contains('╰')).unwrap();
        assert!(border.ends_with("─ … · auto ─╯"), "{border}");
        assert!(has(&screen, "/projets/demo · worktree isolé"));
        assert_eq!(
            footer_row(&screen).trim(),
            "Maj+Tab:mode  │  Ctrl+p:commandes  │  Ctrl+o:outils  │  Ctrl+c:quitter"
        );
    }

    #[test]
    fn the_opening_screen_speaks_english_when_asked() {
        crate::i18n::with(crate::i18n::Lang::En, || {
            let (tx, _rx) = channel();
            let mut app = App::new(None, tx, settings());
            app.update(engines());
            let screen = screen(&mut app, 100, 30);
            assert!(has(&screen, "❯ Ask anything…"), "{screen:#?}");
            assert!(has(&screen, "a coding agent in your terminal"));
            assert!(has(&screen, "─ … · auto ─╯"));
            assert!(has(&screen, "/projets/demo · isolated worktree"));
            for row in ["Send", "New line", "Commands", "Resume a session", "Quit"] {
                assert!(has(&screen, row), "{row}");
            }
            assert!(has(&screen, "/resume") && has(&screen, "shift+enter"));
            // Bloub and the card above, the input at the bottom, then the footer.
            // Under the input a blank row, the footer and a blank row, as Grok's.
            let input = screen.iter().rposition(|row| row.contains("Ask anything…"));
            assert_eq!(input, Some(screen.len() - 5));
            assert!(has(
                &screen,
                "Shift+Tab:mode  │  Ctrl+p:commands  │  Ctrl+o:tools  │  Ctrl+c:quit"
            ));
            assert!(!has(&screen, "Demande") && !has(&screen, "commandes"));
        });
    }

    #[test]
    fn a_card_and_the_help_speak_english_when_asked() {
        crate::i18n::with(crate::i18n::Lang::En, || {
            let (tx, _rx) = channel();
            let mut app = App::new(None, tx, settings());
            app.update(engines());
            app.transcript.push(Item::User("hi".into()));
            app.update(Msg::Daemon(Incoming::Event(
                json!({ "type": "card", "card": {
                "id": "c1", "name": "run_code", "summary": "Run 1 line", "groupable": true,
            } }),
            )));
            let with_card = screen(&mut app, 100, 30);
            for row in [
                "┃  ›  Run 1 line",
                "┃  1 (●) Allow (y)",
                "┃  2 (○) Whole turn (t)",
                "┃  4 (○) Deny (n)",
            ] {
                assert!(has(&with_card, row), "{row}: {with_card:#?}");
            }
            // Its keys are the footer's, not a row of the card.
            assert_eq!(
                footer_row(&with_card).trim(),
                "1–4:answer  │  Tab:next option  │  Esc:deny",
                "{with_card:#?}"
            );
            // The question bold and italic, the chosen answer in the selected style.
            let buffer = frame(&mut app, 100, 30);
            let (x, y) = locate(&buffer, "Run 1 line").unwrap();
            let bold_italic = ratatui::style::Modifier::BOLD | ratatui::style::Modifier::ITALIC;
            assert!(buffer[(x, y)].modifier.contains(bold_italic));
            let (x, y) = locate(&buffer, "(●) Allow").unwrap();
            assert_eq!(buffer[(x, y)].bg, theme::SELECTED_BG);
            assert_eq!(buffer[(x + 4, y)].fg, theme::STRONG);
            // Its digit chooses and answers: the third, the whole task.
            press(&mut app, KeyCode::Char('3'));
            app.acknowledge_card();
            assert!(app.cards.is_empty());
            app.editor.set("/help".into());
            press(&mut app, KeyCode::Enter);
            // Grok's shortcuts: groups with their count, Essentials open.
            let help = screen(&mut app, 100, 40);
            for row in [
                "┌─ Keyboard shortcuts ─",
                "/ to search",
                "▾ Essentials",
                "◆ Send, or queue during a turn",
                "Shift+Enter / Alt+Enter / Ctrl+j",
                "› Input (",
                "› Conversation (",
                "nav  |  e/Space/→ expand  |  ← collapse  |  / search  |  Esc close",
            ] {
                assert!(has(&help, row), "{row}: {help:#?}");
            }
            // The modal says its keys: the footer under it is empty, as Grok's.
            assert!(help[help.len() - 2].is_empty(), "{help:#?}");
            assert!(!has(&help, "Interrupt and send now"), "{help:#?}");
            // `/` searches every group, esc ends the search, then closes.
            type_text(&mut app, "/interrupt and");
            let found = screen(&mut app, 100, 40);
            assert!(has(&found, "◆ Interrupt and send now"), "{found:#?}");
            assert!(
                has(&found, "▾ Input") && !has(&found, "Essentials"),
                "{found:#?}"
            );
            press(&mut app, KeyCode::Esc);
            assert!(app.dialog.is_some());
            // ← closes the group of the row selected, → opens the group selected.
            press(&mut app, KeyCode::Left);
            let closed = screen(&mut app, 100, 40);
            assert!(has(&closed, "› Essentials (") && !has(&closed, "Send, or queue"));
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Right);
            let opened = screen(&mut app, 100, 40);
            assert!(
                has(&opened, "▾ Input") && has(&opened, "Ctrl+Enter"),
                "{opened:#?}"
            );
            press(&mut app, KeyCode::Left);
            assert!(has(&screen(&mut app, 100, 40), "› Input ("));
            // Taller than the screen, it keeps the selected row in view.
            for _ in 0..40 {
                press(&mut app, KeyCode::Down);
            }
            let short = screen(&mut app, 100, 14);
            assert!(has(&short, "Esc close"), "{short:#?}");
            press(&mut app, KeyCode::Esc);
            assert!(app.dialog.is_none());
        });
    }

    #[test]
    fn queued_messages_show_above_the_status_line() {
        crate::i18n::with(crate::i18n::Lang::En, || {
            let (tx, _rx) = channel();
            let mut app = App::new(None, tx, settings());
            app.update(engines());
            app.editor.set("first".into());
            press(&mut app, KeyCode::Enter);
            for text in ["two", "three\nmore", "four", "five"] {
                app.editor.set(text.into());
                press(&mut app, KeyCode::Enter);
            }
            let shown = screen(&mut app, 100, 30);
            assert!(
                has(&shown, "  › two") && has(&shown, "  › three …"),
                "{shown:#?}"
            );
            assert!(has(&shown, "  › four") && !has(&shown, "› five"));
            assert!(has(&shown, "… 1 more") && has(&shown, "4 queued"));
            assert!(has(
                &shown,
                "    Ctrl+Enter:interrupt and send now  │  ↑:edit"
            ));
        });
    }

    #[test]
    fn the_opening_screen_says_why_the_harness_refuses_the_folder() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.update(Msg::Reply(Call::Folder, Err("demo est trop gros".into())));
        let screen = screen(&mut app, 100, 30);
        assert!(has(&screen, "demo est trop gros"), "{screen:#?}");
        assert!(!has(&screen, "worktree isolé"));
    }

    /// Windows Terminal hands a paste over in pieces, none of them a whole path.
    #[test]
    fn an_image_path_pasted_in_pieces_or_typed_becomes_a_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("{8A5E}.png");
        std::fs::write(&image, b"png").unwrap();
        let path = image.display().to_string();
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let (head, tail) = path.split_at(path.len() / 2);
        for piece in [head, tail] {
            app.update(Msg::Term(Event::Paste(piece.into())));
        }
        assert_eq!(app.editor.text(), "[Image #1] ");
        // Typed key by key, then a word after it.
        type_text(&mut app, "puis ");
        type_text(&mut app, &path);
        type_text(&mut app, "ok");
        assert_eq!(app.editor.text(), "[Image #1] puis [Image #2] ok");
        assert_eq!(
            app.editor.images(),
            [paste::Image::Path(image.clone()), paste::Image::Path(image)]
        );
        // A path that names no file stays text.
        type_text(&mut app, " C:\\nulle.png");
        assert!(app.editor.text().ends_with(" C:\\nulle.png"));
    }

    /// On the opening screen Bloub asks for a frame every 50 ms; with reduced motion, or once
    /// a conversation starts, the pump waits for a message as before.
    #[test]
    fn bloub_asks_for_frames_only_on_the_opening_screen_with_motion() {
        let (tx, rx) = channel();
        let mut app = App::new(None, tx, settings());
        assert!(app.home() && app.bloub_moves());
        let drawn_at = Instant::now() - icon::FRAME;
        assert!(matches!(next(&app, &rx, drawn_at), Next::Frame));
        app.reduced_motion = true;
        assert!(!app.bloub_moves());
        app.reduced_motion = false;
        app.transcript.push(Item::User("bonjour".into()));
        assert!(!app.bloub_moves());
    }

    #[test]
    fn the_sidebar_and_status_show_extra_directories_as_a_list() {
        use crate::i18n::{with, Lang};
        for (lang, label) in [
            (Lang::En, "Extra directories"),
            (Lang::Fr, "Dossiers supplémentaires"),
        ] {
            with(lang, || {
                let mut app = a_turn(("codex", "Codex"));
                app.set_extra_directories(vec![
                    "/fixture/shared files".to_owned(),
                    "/fixture/tools".to_owned(),
                ]);
                let sidebar = screen(&mut app, 160, 45);
                assert!(
                    has(&sidebar, label)
                        && has(&sidebar, "/fixture/shared files")
                        && has(&sidebar, "/fixture/tools"),
                    "{sidebar:#?}"
                );
                app.editor.set("/status".to_owned());
                press(&mut app, KeyCode::Enter);
                let report = screen(&mut app, 160, 45);
                assert!(
                    has(&report, label)
                        && has(&report, "/fixture/shared files")
                        && has(&report, "/fixture/tools"),
                    "{report:#?}"
                );
            });
        }
    }

    #[test]
    fn configured_status_items_follow_the_requested_order_and_keep_the_default() {
        use chrome::StatusItem::*;
        let mut app = a_turn(("codex", "Codex"));
        app.activity.tokens = Some(25);
        app.activity.window = Some(100);
        app.activity.usd = Some(1.25);
        let default = screen(&mut app, 160, 45);
        assert_eq!(
            default
                .iter()
                .filter(|row| row.contains("Contexte 25 / 100 · 75 % restants"))
                .count(),
            1
        );
        app.settings.chrome.status_line = Some(Vec::new());
        assert_eq!(screen(&mut app, 160, 45), default);
        app.settings.chrome.composer_context = Some(false);
        app.settings.chrome.status_line = Some(vec![Mode]);
        let hidden = screen(&mut app, 160, 45);
        assert!(!has(&hidden, "Contexte 25 / 100"));
        assert!(has(&hidden, "25 / 100 jetons utilisés"));
        assert!(!hidden[1].contains("25 / 100"));

        app.settings.chrome.status_line = Some(vec![Mode, Folder, Context, Cost, Quota, Clock]);
        app.quotas = json!({ "windows": [
            {"limit": "five_hour", "used": 35},
            {"limit": "seven_day", "used": 80},
        ]});
        let shown = screen(&mut app, 160, 45);
        assert!(has(&shown, "auto · /projets/demo · Contexte 25 / 100 · 75 % restants · 1,25 $ · Limite de la semaine : 80 % utilisé"), "{shown:#?}");
        assert!(redraw_after(&mut app, [Msg::Tick]));
        assert!(!redraw_after(&mut app, [Msg::Tick]));
    }

    #[test]
    fn grok_context_shows_the_same_catalog_estimate_in_both_places() {
        use crate::i18n::{with, Lang};
        for (lang, remaining, detail, unknown) in [
            (
                Lang::En,
                "≈97% left",
                "7,038 / 256k tokens used",
                "7,038 tokens · limit unknown",
            ),
            (
                Lang::Fr,
                "≈97 % restants",
                "7 038 / 256 k jetons utilisés",
                "7 038 jetons · limite inconnue",
            ),
        ] {
            with(lang, || {
                let mut app = a_turn(("grok", "Grok"));
                app.settings.model = Some("grok-4.7-build-fast".into());
                let task = app.task.clone().unwrap();
                let usage = |seq: u64, window: u64| {
                    Msg::Daemon(Incoming::Event(json!({
                        "type":"activity", "taskId":task, "seq":seq, "kind":"engine.grok.usage",
                        "payload":{"usage":{"model":"grok-4.7-build-fast","totalTokens":7038,"contextWindow":window}}
                    })))
                };
                app.update(usage(1, 256000));
                let rows = screen(&mut app, 144, 38);
                assert!(has(&rows, detail), "{rows:#?}");
                assert_eq!(rows.iter().filter(|row| row.contains(remaining)).count(), 2);
                assert!(rows
                    .iter()
                    .any(|row| row.contains("╰") && row.contains(remaining)));
                assert!(has(&rows, &"█".repeat(34)));
                app.update(usage(2, 0));
                let rows = screen(&mut app, 144, 38);
                assert!(has(&rows, unknown) && !has(&rows, remaining), "{rows:#?}");
            });
        }
    }

    #[test]
    fn composer_context_and_sidebar_share_the_reading_without_repeating_it_above() {
        use crate::i18n::{with, Lang};
        for (lang, full, short, remaining, detail, stop) in [
            (
                Lang::En,
                "Context 13k / 258k · 95% left",
                "Context 95% left",
                "95% left",
                "12,547 / 258k tokens used",
                "[stop]",
            ),
            (
                Lang::Fr,
                "Contexte 13 k / 258 k · 95 % restants",
                "Contexte 95 % restants",
                "95 % restants",
                "12 547 / 258 k jetons utilisés",
                "[arrêt]",
            ),
        ] {
            with(lang, || {
                let mut app = a_turn(("codex", "Codex"));
                app.settings.model = Some("GPT-6.3-Astra".into());
                app.activity.tokens = Some(12_547);
                app.activity.window = Some(258_000);
                app.busy = true;
                app.transcript.delta("text", "Hello");
                for (columns, label) in [(120, full), (80, full), (60, short), (42, "")] {
                    let rows = screen(&mut app, columns, 40);
                    let border = rows
                        .iter()
                        .find(|s| s.contains('╰') && s.contains("auto ─╯"))
                        .unwrap();
                    assert!(border.contains("GPT-6.3-Astra"), "{border}");
                    if label.is_empty() {
                        assert!(
                            !border.contains("Context") && !border.contains("95"),
                            "{border}"
                        );
                    } else {
                        assert!(
                            border.contains(&format!("╰─ {label} ─")),
                            "{columns}: {border}"
                        );
                    }
                    assert!(!rows[1].contains("258"));
                    assert!(rows
                        .iter()
                        .any(|r| r.contains(stop) && !r.contains("Context")));
                    assert_eq!(
                        rows.iter().filter(|r| r.contains(remaining)).count(),
                        usize::from(columns >= 110) + usize::from(!label.is_empty()),
                        "{rows:#?}"
                    );
                    if columns >= 110 {
                        assert!(has(&rows, detail));
                        assert!(has(&rows, &format!("{}░░", "█".repeat(34))));
                    }
                }
                app.settings.effort = Some("medium".into());
                let narrow = screen(&mut app, 60, 30);
                let label = tr!("Context 95% left", "Ctx 95 % restants");
                assert!(
                    narrow.iter().any(|row| row.contains(label)
                        && row.contains("GPT-6.3-Astra (medium) · auto ─╯")),
                    "{narrow:#?}"
                );
            });
        }
    }

    #[test]
    fn composer_context_setting_is_saved_without_changing_the_sidebar_or_other_keys() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(&path, r#"{"timestamps":false}"#).unwrap();
        let mut app = a_turn(("codex", "Codex"));
        app.settings.user = Some(directory.path().to_owned());
        app.activity.tokens = Some(64_000);
        app.activity.window = Some(256_000);
        let open = |app: &mut App, command: &str| {
            app.editor.set(command.into());
            press(app, KeyCode::Enter);
        };
        open(&mut app, "/config");
        let menu = screen(&mut app, 140, 38);
        assert!(
            has(&menu, "Contexte dans la saisie") && has(&menu, "Activé"),
            "{menu:#?}"
        );
        press(&mut app, KeyCode::Esc);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"timestamps":false}"#
        );
        open(&mut app, "/réglages");
        press(&mut app, KeyCode::Enter);
        let hidden = screen(&mut app, 140, 38);
        assert!(!has(&hidden, "Contexte 64 k / 256 k"));
        assert!(has(&hidden, "64 000 / 256 k jetons utilisés") && has(&hidden, "75 % restants"));
        let (defaults, _) = crate::config::resolve(Some(&path), None, None).unwrap();
        assert_eq!(defaults.chrome.composer_context, Some(false));
        assert_eq!(defaults.chrome.timestamps, Some(false));
        app.settings.chrome = defaults.chrome;
        crate::i18n::with(crate::i18n::Lang::En, || {
            open(&mut app, "/config");
            let menu = screen(&mut app, 140, 38);
            assert!(
                has(&menu, "Composer context") && has(&menu, "Off"),
                "{menu:#?}"
            );
            press(&mut app, KeyCode::Enter);
            assert!(has(
                &screen(&mut app, 80, 30),
                "╰─ Context 64k / 256k · 75% left"
            ));
        });
        let (defaults, _) = crate::config::resolve(Some(&path), None, None).unwrap();
        assert_eq!(defaults.chrome.composer_context, Some(true));
        std::fs::write(&path, "invalid").unwrap();
        open(&mut app, "/config");
        press(&mut app, KeyCode::Enter);
        assert!(
            matches!(&app.dialog, Some(dialog::Dialog::Notice { message, .. }) if message.contains("config.json"))
        );
        assert!(has(&screen(&mut app, 100, 26), "[✗]"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "invalid");
        assert_eq!(app.settings.chrome.composer_context, Some(true));
    }

    #[test]
    fn status_context_fits_between_the_live_action_and_controls() {
        use crate::i18n::{with, Lang};
        for (lang, action, full, short, stop) in [
            (
                Lang::Fr,
                "Codex écrit",
                "Contexte 64 k / 256 k · 75 % restants",
                "Contexte 75 % restants",
                "[arrêt]",
            ),
            (
                Lang::En,
                "Codex is writing",
                "Context 64k / 256k · 75% left",
                "Context 75% left",
                "[stop]",
            ),
        ] {
            with(lang, || {
                let mut app = a_turn(("codex", "Codex"));
                app.settings.chrome.status_line = Some(vec![chrome::StatusItem::Context]);
                app.settings.chrome.composer_context = Some(false);
                app.busy = true;
                app.activity.tokens = Some(64_000);
                app.activity.window = Some(256_000);
                app.transcript.delta("text", "Réponse");
                for (columns, expected) in [(120, full), (80, full), (60, short), (42, "")] {
                    let rows = screen(&mut app, columns, 24);
                    let at = rows.iter().position(|row| row.contains(stop)).unwrap();
                    let row = &rows[at];
                    let left = row
                        .split("  ")
                        .find(|part| part.contains(action))
                        .unwrap_or("");
                    let expected = if expected.is_empty() {
                        action.to_owned()
                    } else {
                        format!("{action} · {expected}")
                    };
                    assert!(left.ends_with(&expected), "{columns}: {row:?}");
                    assert!(rows[at + 2].contains('╭'), "{rows:#?}");
                }
                for n in 0..40 {
                    app.transcript.push(Item::Info(format!("line {n}")));
                }
                frame(&mut app, 80, 24);
                press(&mut app, KeyCode::PageUp);
                let buffer = frame(&mut app, 80, 24);
                let (x, y) = locate(&buffer, &format!("[↓]{stop}")).unwrap();
                assert_eq!(locate(&buffer, "75").unwrap().1, y);
                tap(&mut app, x + 1, y);
                assert!(app.reading.anchor.is_none());
            });
        }
    }

    #[test]
    fn status_context_needs_both_counts_from_the_same_request() {
        let mut app = a_turn(("codex", "Codex"));
        let task = app.task.clone().unwrap();
        for usage in [
            json!({"last":{"totalTokens":64000}}),
            json!({"last":{"totalTokens":64000}, "modelContextWindow":0}),
            json!({"last":{"outputTokens":25}, "total":{"totalTokens":64000}, "modelContextWindow":256000}),
        ] {
            app.update(Msg::Reply(
                Call::Activity(task.clone()),
                Ok(json!([
                    {"seq":1, "kind":"budget.usage", "payload":{"added":{"tokens":42000}}},
                    {"seq":2, "kind":"engine.codex.usage", "payload":{"tokenUsage":usage}}
                ])),
            ));
            let rows = screen(&mut app, 80, 24);
            assert!(!has(&rows, "Contexte"), "{rows:#?}");
        }
    }

    #[test]
    fn status_context_tracks_current_usage_and_compaction() {
        let mut app = a_turn(("codex", "Codex"));
        let task = app.task.clone().unwrap();
        let usage = |seq: u64, tokens: u64| {
            json!({
                "type":"activity", "taskId":task, "seq":seq, "kind":"engine.codex.usage",
                "payload":{"tokenUsage":{"last":{"totalTokens":tokens}, "modelContextWindow":256_000}}
            })
        };
        for (seq, tokens, remaining, color) in [
            (1, 179_200, "30 % restants", theme::YELLOW),
            (2, 230_400, "10 % restants", theme::RED),
            (3, 256_000, "0 % restants", theme::RED),
            (4, 257_000, "0 % restants", theme::RED),
        ] {
            app.update(Msg::Daemon(Incoming::Event(usage(seq, tokens))));
            let buffer = frame(&mut app, 80, 24);
            let at = locate(&buffer, remaining).expect(remaining);
            assert_eq!(buffer[at].fg, color);
        }
        let compacted = json!({"seq":5,"kind":"engine.codex.compacted"});
        let old = usage(4, 257_000);
        app.update(Msg::Reply(
            Call::Activity(task.clone()),
            Ok(json!([old, compacted])),
        ));
        assert!(!has(&screen(&mut app, 80, 24), "Contexte"));
        app.update(Msg::Daemon(Incoming::Event(usage(6, 64_000))));
        app.update(Msg::Reply(
            Call::Activity("another-task".into()),
            Ok(json!([usage(7, 256_000)])),
        ));
        assert!(has(
            &screen(&mut app, 80, 24),
            "Contexte 64 k / 256 k · 75 % restants"
        ));
        app.update(Msg::Reply(
            Call::Activity(task.clone()),
            Ok(json!([old, compacted, usage(6, 64_000)])),
        ));
        assert!(has(
            &screen(&mut app, 80, 24),
            "Contexte 64 k / 256 k · 75 % restants"
        ));
    }

    #[test]
    fn time_alone_redraws_only_what_moves() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        assert!(!redraw_after(&mut app, [Msg::Tick, Msg::Tick]));
        assert!(redraw_after(
            &mut app,
            [
                Msg::Tick,
                Msg::Term(Event::Key(KeyEvent::new(
                    KeyCode::Char('a'),
                    KeyModifiers::NONE
                )))
            ]
        ));
        app.flash("note");
        let ticks = || std::iter::repeat_with(|| Msg::Tick).take(1);
        assert!(redraw_after(&mut app, ticks()));
        // The tick that takes the message away still redraws, the next one does not.
        while app.flash_text().is_some() {
            assert!(redraw_after(&mut app, ticks()));
        }
        assert!(!redraw_after(&mut app, ticks()));
        // Nothing is being revealed: no frame of its own either.
        assert!(!app.revealing() && !app.reveal(Instant::now()));
        app.busy = true;
        assert!(redraw_after(&mut app, ticks()));
    }

    #[test]
    fn yolo_says_in_red_that_permissions_are_bypassed() {
        let (tx, _rx) = channel();
        let mut app = App::new(
            None,
            tx,
            Settings {
                mode: app::BYPASS.into(),
                ..settings()
            },
        );
        app.update(engines());
        let home = screen(&mut app, 100, 30);
        assert!(has(&home, "⏵⏵ bypass permissions on"), "{home:#?}");
        let buffer = {
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
            terminal.backend().buffer().clone()
        };
        let red = (0..30u16)
            .flat_map(|y| (0..100u16).map(move |x| (x, y)))
            .any(|(x, y)| buffer[(x, y)].symbol() == "b" && buffer[(x, y)].fg == theme::RED);
        assert!(red, "the bypass line is not red");
        app.transcript.push(Item::User("salut".into()));
        let wide = screen(&mut app, 130, 30);
        assert!(has(&wide, "Mode     bypass"), "{wide:#?}");
    }

    #[test]
    fn a_plan_a_question_and_the_choice_after_a_plan_are_drawn_under_the_conversation() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.transcript.push(Item::User("propose".into()));
        // The plan the harness sets apart is framed and titled, its Markdown drawn.
        app.transcript
            .entries(&json!([{ "role": "assistant", "content": [
            { "type": "plan", "text": "## Contexte\n\n1. Ajouter `--version`" }] }]));
        app.plan_offer = Some(0);
        let planned = screen(&mut app, 100, 30);
        assert!(has(&planned, "Plan ───"), "{planned:#?}");
        assert!(has(&planned, "Ajouter --version"), "{planned:#?}");
        // The choice takes the place of the input: the plan stays above it.
        let at = |text: &str| planned.iter().position(|row| row.contains(text)).unwrap();
        assert!(at("Ajouter --version") < at("Plan prêt"), "{planned:#?}");
        assert!(has(&planned, "construire · auto"), "{planned:#?}");
        assert!(has(&planned, "affiner le plan"), "{planned:#?}");
        crate::i18n::with(crate::i18n::Lang::En, || {
            let shown = screen(&mut app, 100, 30);
            assert!(
                has(&shown, "Plan ready") && has(&shown, "build · auto"),
                "{shown:#?}"
            );
            assert!(has(&shown, "keep planning"), "{shown:#?}");
        });
        assert!(!has(&planned, "Ask anything"), "{planned:#?}");
        // A question comes before that choice: its options, then the free answer.
        app.questions.push_back(
            json!({ "id": "q-1", "taskId": "t", "turn": 1, "questions": [
            { "id": "db", "header": "Base", "question": "Quelle base ?", "multiSelect": true,
              "options": [{ "label": "PostgreSQL", "description": "recommandé" },
                          { "label": "SQLite", "description": "plus simple" }] },
            { "id": "x", "header": "", "question": "Et après ?", "multiSelect": false,
              "options": [] }] }),
        );
        app.asking.draft_mut().checked.push(1);
        let asked = screen(&mut app, 100, 30);
        assert!(has(&asked, "Question 1/2 · Base"), "{asked:#?}");
        assert!(has(&asked, "Quelle base ?"), "{asked:#?}");
        assert!(has(&asked, "[ ] PostgreSQL   recommandé"), "{asked:#?}");
        assert!(has(&asked, "[x] SQLite"), "{asked:#?}");
        assert!(has(&asked, "Autre :"), "{asked:#?}");
        crate::i18n::with(crate::i18n::Lang::En, || {
            let shown = screen(&mut app, 100, 30);
            assert!(
                has(&shown, "Question 1/2 · Base") && has(&shown, "Other:"),
                "{shown:#?}"
            );
            assert!(has(&shown, "waiting for your answer"), "{shown:#?}");
        });
        assert!(has(&asked, "en attente de ta réponse"), "{asked:#?}");
        assert!(!has(&asked, "Plan prêt"), "{asked:#?}");
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        let review = screen(&mut app, 100, 30);
        assert!(has(&review, "Relis tes réponses"), "{review:#?}");
        assert!(has(&review, "Quelle base ? → SQLite"), "{review:#?}");
        assert!(has(&review, "Et après ? → Sans réponse"), "{review:#?}");
        press(&mut app, KeyCode::Enter);
        let confirm = screen(&mut app, 100, 30);
        // The question's keys are the footer's.
        assert!(
            footer_row(&confirm).contains("Entrée:à nouveau pour envoyer  │  Maj+Tab:modifier"),
            "{confirm:#?}"
        );
        assert_eq!(app.questions.len(), 1);
        press(&mut app, KeyCode::BackTab);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.questions.len(), 1);
        press(&mut app, KeyCode::Enter);
        assert!(app.questions.is_empty());
    }

    #[test]
    fn a_single_model_question_sends_on_the_first_enter() {
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.questions.push_back(json!({ "id": "q", "questions": [
            { "id": "db", "question": "Quelle base ?", "options": [{ "label": "SQLite" }] }
        ] }));
        press(&mut app, KeyCode::Enter);
        assert!(app.questions.is_empty());
        assert_eq!(
            app.transcript.items,
            [Item::Info("Quelle base ? → SQLite".into())]
        );
    }

    #[test]
    fn plan_mode_is_said_in_its_colour_on_the_input_s_border_and_in_the_sidebar() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        press(&mut app, KeyCode::BackTab);
        press(&mut app, KeyCode::BackTab);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let home = screen(&mut app, 100, 30);
        assert!(has(&home, "─ … · plan ─╯"), "{home:#?}");
        let buffer = terminal.backend().buffer().clone();
        let border = (0..30u16)
            .find(|&y| buffer[(2, y)].symbol() == "╰")
            .unwrap();
        // The word in the plan colour, the whole border in its tint, as Grok's.
        let word = (0..100u16)
            .find(|&x| buffer[(x, border)].symbol() == "p")
            .unwrap();
        assert_eq!(buffer[(word, border)].fg, theme::PLAN);
        assert_eq!(buffer[(2, border)].fg, theme::PLAN_BORDER);
        assert_eq!(buffer[(2, border - 2)].fg, theme::PLAN_BORDER);
        // The switch is confirmed above the input, right-aligned, as a toast.
        let toast = home
            .iter()
            .find(|row| row.contains("✓ mode plan : le prochain tour"))
            .unwrap_or_else(|| panic!("{home:#?}"));
        assert!(toast.ends_with("sans rien modifier"), "{toast}");
        app.transcript.push(Item::User("salut".into()));
        let wide = screen(&mut app, 160, 30);
        assert!(has(&wide, "Mode     plan"), "{wide:#?}");
        crate::i18n::with(crate::i18n::Lang::En, || {
            let english = screen(&mut app, 160, 30);
            assert!(has(&english, "· plan ─╯"), "{english:#?}");
            assert!(has(
                &english,
                "Shift+Tab:mode  │  Ctrl+p:commands  │  Ctrl+o:tools  │  Ctrl+c:quit"
            ));
        });
        // Back to Auto: the mode word stays visible with the plain border.
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::BackTab,
            KeyModifiers::SHIFT,
        ))));
        let mut terminal = Terminal::new(TestBackend::new(160, 30)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let border = (0..30u16)
            .find(|&y| buffer[(2, y)].symbol() == "╰")
            .unwrap();
        assert_eq!(buffer[(2, border)].fg, theme::BORDER);
        let built = screen(&mut app, 160, 30);
        assert!(has(&built, "─ … · auto ─╯"), "{built:#?}");
    }

    #[test]
    fn each_mode_tints_the_input_s_border_and_a_dimmed_input_goes_grey() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let border_of = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            terminal.draw(|frame| view::draw(frame, app)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            // Two columns in, as Grok's composer.
            let y = (0..30u16)
                .find(|&y| buffer[(2, y)].symbol() == "╰")
                .unwrap();
            let row: String = (0..100u16).map(|x| buffer[(x, y)].symbol()).collect();
            (buffer[(2, y)].fg, row.trim_end().to_owned())
        };
        for (mode, word, tint) in [
            ("auto", "· auto ─╯", theme::BORDER),
            (
                "full",
                "· ⏵⏵ bypass permissions on ─╯",
                theme::BYPASS_BORDER,
            ),
        ] {
            app.settings.mode = mode.into();
            let (color, row) = border_of(&mut app);
            assert!(row.ends_with(word), "{mode}: {row}");
            assert_eq!(color, tint, "{mode}");
        }
        // The focus elsewhere: the border goes to its idle grey, whatever the mode.
        app.settings.mode = "plan".into();
        app.composer_idle = true;
        assert_eq!(border_of(&mut app).0, theme::BORDER_IDLE);
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "❯ Demande").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::FOCUS);
        assert_eq!(buffer[(x + 2, y)].fg, theme::BORDER);
        let (x, y) = locate(&buffer, "… · plan").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::FAINT);
        theme::with(theme::Palette::Light, || {
            assert_eq!(
                theme::color(theme::BORDER_IDLE),
                ratatui::style::Color::Rgb(201, 201, 207)
            );
        });
    }

    #[test]
    fn the_skills_list_says_why_it_is_empty() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.update(Msg::Reply(
            Call::Catalog(app.catalog_asked),
            Err("méthode inconnue : harness_catalog".into()),
        ));
        press(&mut app, KeyCode::Char('$'));
        let list = screen(&mut app, 100, 30);
        assert!(
            has(&list, "la liste vient avec le premier message"),
            "{list:#?}"
        );
        assert_eq!(app.editor.text(), "$");
        app.update(Msg::Reply(
            Call::Catalog(app.catalog_asked),
            Ok(json!({ "skills": [{ "name": "pdf", "description": "Lire un PDF" }], "agents": [] })),
        ));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Char('$'));
        let list = screen(&mut app, 100, 30);
        assert!(
            has(&list, "pdf") && has(&list, "compétence · Lire un PDF"),
            "{list:#?}"
        );
    }

    #[test]
    fn resume_takes_the_whole_screen() {
        let here = std::env::current_dir().unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(
            None,
            tx,
            Settings {
                folder: here.clone(),
                resume: Some(Resume::Pick { all: false }),
                ..settings()
            },
        );
        app.update(engines());
        let now = sessions::now_ms();
        let created = json!([
            { "kind": "task.created", "taskId": "desk-a", "tsMs": now - 3_600_000,
              "payload": { "repo": here.display().to_string(), "instance": "codex" } },
            { "kind": "task.created", "taskId": "desk-b", "tsMs": now - 7_200_000,
              "payload": { "repo": "/ailleurs/projet", "instance": "codex" } },
        ]);
        let turns = json!([
            { "kind": "turn.started", "taskId": "desk-a", "tsMs": now - 14 * 60_000,
              "payload": { "consigne": "Recenser les features" } },
        ]);
        app.update(Msg::SessionsPage(
            app.sessions_asked.get(),
            Ok(sessions::Page {
                sessions: sessions::read(&created, &turns),
                before: None,
            }),
        ));
        let screen_here = screen(&mut app, 100, 20);
        assert!(
            has(&screen_here, "Reprendre une session"),
            "{screen_here:#?}"
        );
        assert!(has(&screen_here, "il y a 14 min") && has(&screen_here, "Recenser les features"));
        assert!(has(&screen_here, "1 / 1"));
        // Nothing of the opening screen behind it.
        assert!(!has(&screen_here, "Demande quelque chose") && !has(&screen_here, "orcli"));
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Tab,
            KeyModifiers::NONE,
        ))));
        let everywhere = screen(&mut app, 100, 20);
        assert!(
            has(&everywhere, "projet") && has(&everywhere, "1 / 2"),
            "{everywhere:#?}"
        );
    }

    #[test]
    fn resume_loads_older_rows_and_keeps_enter_available_with_a_preview() {
        let mut app = App::new(
            None,
            channel().0,
            Settings {
                resume: Some(Resume::Pick { all: true }),
                ..settings()
            },
        );
        app.boot();
        app.update(Msg::Reply(Call::Status, Ok(json!({}))));
        app.update(Msg::Reply(Call::Subscribe, Ok(json!({}))));
        let page = |id: &str, before| sessions::Page {
            sessions: sessions::read(
                &json!([{
                    "kind": "task.created", "taskId": id, "payload": { "repo": ".", "engine": "codex" }
                }]),
                &json!([]),
            ),
            before,
        };
        let asked = app.sessions_asked.get();
        app.update(Msg::SessionsPage(asked, Ok(page("desk-new", Some(500)))));
        press(&mut app, KeyCode::Down);
        assert!(app.sessions_loading);
        app.update(Msg::SessionsPage(asked, Ok(page("desk-old", None))));
        press(&mut app, KeyCode::Down);
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('e'),
            KeyModifiers::CONTROL,
        ))));
        app.update(Msg::Reply(
            Call::SessionPreview("desk-old".into(), 1),
            Ok(json!([
                { "role": "user", "content": [{ "type": "text", "text": "Question ancienne" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "Réponse ancienne" }] }
            ])),
        ));
        let rows = screen(&mut app, 110, 22);
        assert!(has(&rows, "2 / 2"));
        assert!(has(&rows, "Toi: Question ancienne") && has(&rows, "Assistant: Réponse ancienne"));
        // The first sentence of its last answer stays under its row, the preview closed.
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('e'),
            KeyModifiers::CONTROL,
        ))));
        let rows = screen(&mut app, 110, 22);
        let at = rows.iter().position(|row| row.contains("❯ ")).unwrap();
        assert_eq!(rows[at + 1].trim(), "Réponse ancienne", "{rows:#?}");
        assert!(!has(&rows, "Assistant:"), "{rows:#?}");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.task.as_deref(), Some("desk-old"));
    }

    #[test]
    fn rename_in_the_picker_and_from_the_composer_updates_the_title() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new(
            None,
            channel().0,
            Settings {
                resume: Some(Resume::Pick { all: true }),
                history: Some(directory.path().join("history.jsonl")),
                ..settings()
            },
        );
        app.boot();
        app.update(Msg::Reply(Call::Status, Ok(json!({}))));
        app.update(Msg::Reply(Call::Subscribe, Ok(json!({}))));
        app.update(Msg::SessionsPage(app.sessions_asked.get(), Ok(sessions::Page {
            sessions: sessions::read(&json!([{
                "kind": "task.created", "taskId": "desk-title", "payload": { "repo": ".", "engine": "codex" }
            }]), &json!([{
                "kind": "turn.started", "taskId": "desk-title", "payload": { "consigne": "Premier message" }
            }])),
            before: None,
        })));
        let ctrl = |app: &mut App, ch| {
            app.update(Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::CONTROL,
            ))))
        };
        ctrl(&mut app, 'r');
        assert!(has(&screen(&mut app, 110, 22), "› Premier message"));
        ctrl(&mut app, 'u');
        type_text(&mut app, "Titre du sélecteur");
        press(&mut app, KeyCode::Enter);
        assert!(has(&screen(&mut app, 110, 22), "Titre du sélecteur"));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.title.as_deref(), Some("Titre du sélecteur"));
        type_text(&mut app, "/renommer Le nouveau titre");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.title.as_deref(), Some("Titre du sélecteur"));
        assert!(has(&screen(&mut app, 120, 26), "› Le nouveau titre"));
        press(&mut app, KeyCode::Enter);
        assert!(has(&screen(&mut app, 120, 26), "Le nouveau titre"));
        assert!(epilogue(&app).unwrap().contains("Le nouveau titre"));
        assert_eq!(
            sessions::titles(&directory.path().join("session-titles.json")).unwrap()["desk-title"],
            "Le nouveau titre"
        );
    }

    #[test]
    fn daemon_metadata_supplies_titles_and_archives_without_deleting_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new(
            None,
            channel().0,
            Settings {
                resume: Some(Resume::Pick { all: true }),
                history: Some(directory.path().join("history.jsonl")),
                ..settings()
            },
        );
        app.boot();
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "sessionMetadataProtocol": 1 })),
        ));
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &("subscribe", json!({ "includeArchived": true }))
        );
        app.update(Msg::Reply(Call::Subscribe, Ok(json!({
            "tasks": [{ "taskId": "desk-open", "state": "idle", "title": "Titre du snapshot", "archived": false }]
        }))));
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &("harness_sessions", json!({ "includeArchived": true }))
        );
        let asked = app.sessions_asked.get();
        app.update(Msg::Reply(
            Call::SessionListing(asked, 0),
            Ok(json!([
                { "taskId": "desk-closed", "title": "Titre du daemon", "archived": false },
                { "taskId": "desk-archived", "title": "Ancienne session", "archived": true },
            ])),
        ));
        app.update(Msg::SessionsPage(asked, Ok(sessions::Page {
            sessions: sessions::read(&json!([
                { "kind": "task.created", "taskId": "desk-closed", "tsMs": 3, "payload": { "repo": ".", "engine": "codex" } },
                { "kind": "task.created", "taskId": "desk-open", "tsMs": 2, "payload": { "repo": ".", "engine": "codex" } },
                { "kind": "task.created", "taskId": "desk-archived", "tsMs": 1, "payload": { "repo": ".", "engine": "codex" } },
            ]), &json!([])),
            before: None,
        })));
        let rows = screen(&mut app, 120, 25);
        assert!(has(&rows, "Titre du daemon") && has(&rows, "Titre du snapshot"));
        assert!(!has(&rows, "Ancienne session"));
        let ctrl = |app: &mut App, ch| {
            app.update(Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::CONTROL,
            ))));
        };
        let metadata = |task, title, archived, seq| {
            Msg::Daemon(Incoming::Event(json!({
                "type": "sessionMetadataChanged", "taskId": task, "title": title, "archived": archived, "seq": seq
            })))
        };
        ctrl(&mut app, 'r');
        assert!(has(&screen(&mut app, 120, 25), "› Titre du daemon"));
        ctrl(&mut app, 'u');
        type_text(&mut app, "Nouveau titre");
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_session_title_set",
                json!({ "taskId": "desk-closed", "title": "Nouveau titre" })
            )
        );
        let error = "le titre doit contenir de 1 à 120 caractères";
        app.update(Msg::Reply(
            Call::SessionTitle("desk-closed".into()),
            Err(error.into()),
        ));
        assert!(has(&screen(&mut app, 120, 25), error));
        press(&mut app, KeyCode::Enter);
        app.update(metadata("desk-closed", Some("Nouveau titre"), None, 1));
        app.update(Msg::Reply(
            Call::SessionTitle("desk-closed".into()),
            Ok(json!(null)),
        ));
        assert!(has(&screen(&mut app, 120, 25), "Nouveau titre"));

        ctrl(&mut app, 'a');
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_session_archive_set",
                json!({ "taskId": "desk-closed", "archived": true })
            )
        );
        app.update(metadata("desk-closed", None, Some(true), 2));
        app.update(Msg::Reply(Call::SessionArchive(true), Ok(json!(null))));
        assert!(!has(&screen(&mut app, 120, 25), "Nouveau titre"));
        ctrl(&mut app, 't');
        let rows = screen(&mut app, 120, 25);
        assert!(
            has(&rows, "Nouveau titre")
                && has(&rows, "Ancienne session")
                && !has(&rows, "Titre du snapshot")
        );
        assert!(has(&rows, "Ctrl+a:restaurer"));
        ctrl(&mut app, 'a');
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_session_archive_set",
                json!({ "taskId": "desk-closed", "archived": false })
            )
        );
        app.update(metadata("desk-closed", None, Some(false), 3));
        app.update(Msg::Reply(Call::SessionArchive(false), Ok(json!(null))));
        ctrl(&mut app, 't');
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.title.as_deref(), Some("Nouveau titre"));
        type_text(&mut app, "/renommer Dernier titre");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.title.as_deref(), Some("Nouveau titre"));
        assert!(has(&screen(&mut app, 120, 26), "› Dernier titre"));
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_session_title_set",
                json!({ "taskId": "desk-closed", "title": "Dernier titre" })
            )
        );
        app.update(metadata("desk-closed", Some("Dernier titre"), None, 4));
        assert_eq!(app.title.as_deref(), Some("Dernier titre"));
        assert!(!directory.path().join("session-titles.json").exists());
    }

    #[test]
    fn the_effort_is_shown_right_of_the_model() {
        let (tx, _rx) = channel();
        let mut app = App::new(
            None,
            tx,
            Settings {
                model: Some("gpt-sol".into()),
                effort: Some("high".into()),
                ..settings()
            },
        );
        app.update(engines());
        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Ok(
                json!([{ "id": "gpt-sol", "name": "GPT-Sol", "defaultEffort": "low",
                "efforts": ["low", "high"] }]),
            ),
        ));
        let home = screen(&mut app, 100, 30);
        assert!(has(&home, "─ GPT-Sol (high) · auto ─╯"), "{home:#?}");
        // Not chosen: the model's own default, as it will run.
        app.settings.effort = None;
        app.transcript.push(Item::User("salut".into()));
        let wide = screen(&mut app, 130, 30);
        assert!(has(&wide, "─ GPT-Sol (low) · auto ─╯"), "{wide:#?}");
        // A border too short gives up the effort and keeps the mode.
        app.settings.mode = "plan".into();
        let narrow = screen(&mut app, 29, 30);
        assert!(has(&narrow, "─ GPT-Sol · plan ─╯"), "{narrow:#?}");
        assert!(has(&wide, "Effort   low"), "{wide:#?}");
    }

    fn click(app: &mut App, column: u16, row: u16) {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        app.update(Msg::Term(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })));
    }

    /// Where `text` is on the screen of `app`, as the frame drew it.
    fn find(app: &mut App, text: &str) -> (u16, u16) {
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| view::draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        for y in 0..30 {
            let row: String = (0..100)
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect();
            if let Some(at) = row.find(text) {
                return (row[..at].chars().count() as u16, y);
            }
        }
        panic!("{text} not on screen");
    }

    #[test]
    fn clicking_outside_a_list_dismisses_it_and_consumes_the_click() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        type_text(&mut app, "/help");
        press(&mut app, KeyCode::Enter);
        let (left, row) = find(&mut app, "[✗]");
        click(&mut app, left - 1, row);
        assert!(matches!(app.dialog, Some(dialog::Dialog::Help(_))));
        click(&mut app, 0, 0);
        assert!(app.dialog.is_none());
        assert!(app.editor.is_empty());

        frame(&mut app, 100, 30);
        let (area, _) = app.drawn.borrow().toolbar[0];
        type_text(&mut app, "/lang");
        press(&mut app, KeyCode::Enter);
        frame(&mut app, 100, 30);
        assert!(app.dialog.is_some());
        click(&mut app, area.x, area.y);
        assert!(app.dialog.is_none());
        assert_eq!(crate::i18n::lang(), crate::i18n::Lang::Fr);
    }

    #[test]
    fn a_click_selects_a_placeholder_and_backspace_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("a.png"), dir.path().join("b.png"));
        std::fs::write(&first, b"png").unwrap();
        std::fs::write(&second, b"png").unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        for image in [&first, &second] {
            app.update(Msg::Term(Event::Paste(image.display().to_string())));
        }
        assert_eq!(app.editor.text(), "[Image #1] [Image #2] ");
        // A click on the first one, on its `#`: selected, drawn reversed.
        let (x, y) = find(&mut app, "[Image #1]");
        click(&mut app, x + 7, y);
        assert_eq!(app.editor.selection(), Some(0..10));
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        assert_eq!(terminal.backend().buffer()[(x, y)].bg, theme::BLUE);
        // Backspace removes it whole; the other one is #1 now, with its own image.
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.editor.text(), " [Image #1] ");
        assert_eq!(app.editor.images(), [paste::Image::Path(second)]);
        // Typed text takes the place of a selection; a click elsewhere puts the cursor there.
        let (x, y) = find(&mut app, "[Image #1]");
        click(&mut app, x, y);
        type_text(&mut app, "x");
        assert_eq!(app.editor.text(), " x ");
        assert!(app.editor.images().is_empty());
        let (x, y) = find(&mut app, " x ");
        click(&mut app, x, y);
        assert_eq!((app.editor.split().0, app.editor.selection()), ("", None));
        // An arrow forgets a selection without touching the text.
        app.editor.take();
        app.editor.insert_image(paste::Image::Path(first));
        let (x, y) = find(&mut app, "[Image #1]");
        click(&mut app, x, y);
        press(&mut app, KeyCode::Left);
        assert_eq!(
            (app.editor.text(), app.editor.selection()),
            ("[Image #1]", None)
        );
    }

    fn mouse(
        app: &mut App,
        kind: ratatui::crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
    ) {
        app.update(Msg::Term(Event::Mouse(
            ratatui::crossterm::event::MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
        )));
    }

    #[test]
    fn a_drag_in_the_input_selects_text_that_backspace_removes_and_release_copies() {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.editor.set("bonjour le monde".into());
        let (x, y) = find(&mut app, "bonjour le monde");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x + 8, y);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 11, y);
        assert_eq!(app.editor.selection(), Some(8..11));
        // Drawn on the selection's background.
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        assert_eq!(terminal.backend().buffer()[(x + 9, y)].bg, theme::SELECTION);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x + 11, y);
        assert_eq!(app.copy.borrow().as_deref(), Some("le "));
        assert_eq!(app.flash_text(), Some("copié"));
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.editor.text(), "bonjour monde");
        // A click alone copies nothing.
        *app.copy.borrow_mut() = None;
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x + 2, y);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x + 2, y);
        assert!(app.copy.borrow().is_none() && app.editor.selection().is_none());
    }

    #[test]
    fn a_drag_in_the_conversation_highlights_and_copies_its_text() {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.transcript.push(Item::Assistant {
            text: "première ligne\nseconde ligne".into(),
            live: false,
        });
        let (x, y) = find(&mut app, "première ligne");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x + 9, y);
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            x + 6,
            y + 1,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            x + 6,
            y + 1,
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        assert!(buffer[(x + 9, y)]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED));
        assert_ne!(buffer[(x + 8, y)].bg, theme::SELECTION);
        let copied = app.drawn.borrow_mut().copy.take();
        // From the cell pressed to the cell released, both included.
        assert_eq!(copied.as_deref(), Some("ligne\n   seconde"));
        let mut out = Vec::new();
        write_clipboard(&mut out, "abc").unwrap();
        assert_eq!(out, b"\x1b]52;c;YWJj\x07");
        assert_eq!(
            selection_toast(copied.as_deref().unwrap(), true),
            "2 lignes copiées"
        );
        assert_eq!(selection_toast("ligne", true), "1 ligne copiée");
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(selection_toast("a\nb\nc", true), "3 lines copied");
        });
        assert!(has(&screen(&mut app, 100, 30), "copier et suivre"));
        app.transcript.push(Item::Assistant {
            text: "new output\n".repeat(40),
            live: true,
        });
        app.editor.set("draft".into());
        app.busy = true;
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        ))));
        screen(&mut app, 100, 30);
        assert_eq!(app.drawn.borrow_mut().copy.take(), copied);
        assert!(app.screen_selection.is_some());
        press(&mut app, KeyCode::Enter);
        screen(&mut app, 100, 30);
        assert_eq!(app.drawn.borrow_mut().copy.take(), copied);
        assert!(app.reading.anchor.is_none());
        assert!(app.screen_selection.is_none());
        assert_eq!(app.editor.text(), "draft");
        assert!(app.busy && !app.halting);
        let (x, y) = find(&mut app, "new output");
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 2, y);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x + 2, y);
        screen(&mut app, 100, 30);
        press(&mut app, KeyCode::Esc);
        assert!(app.screen_selection.is_none() && !app.halting);
        // Ordinary typing still reaches the composer.
        press(&mut app, KeyCode::Char('a'));
        assert!(app.screen_selection.is_none());
    }

    #[test]
    fn the_mouse_over_a_link_underlines_it_and_ctrl_click_opens_its_page() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::style::Modifier;
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.transcript.push(super::transcript::Item::Assistant {
            text: "Voir [Watson](https://www.watson.ch/fr) ici.".into(),
            live: false,
        });
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "Watson").unwrap();
        let underlined = |app: &mut App| {
            let buffer = frame(app, 100, 30);
            buffer[(x, y)].modifier.contains(Modifier::UNDERLINED)
        };
        // Underlined at rest, as Grok's links are.
        assert!(underlined(&mut app));
        // Over the label: the footer says where it leads.
        mouse(&mut app, MouseEventKind::Moved, x + 2, y);
        assert!(underlined(&mut app));
        assert!(has(
            &screen(&mut app, 100, 30),
            "ctrl+clic ouvre https://www.watson.ch/fr"
        ));
        // A click alone opens nothing; with ctrl held it opens the page.
        tap(&mut app, x + 2, y);
        assert_eq!(app.opened, None);
        app.update(Msg::Term(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x + 2,
            row: y,
            modifiers: KeyModifiers::CONTROL,
        })));
        assert_eq!(app.opened.as_deref(), Some("https://www.watson.ch/fr"));
        // The address under the answer is a link too; away from one, nothing is underlined.
        frame(&mut app, 100, 30);
        mouse(&mut app, MouseEventKind::Moved, x + 2, y + 2);
        assert!(app.hover.is_some());
        mouse(&mut app, MouseEventKind::Moved, 0, y);
        assert!(app.hover.is_none());
        assert!(!has(&screen(&mut app, 100, 30), "ctrl+clic ouvre"));
    }

    #[test]
    fn openrouter_engine_shows_frontier_then_masks_the_key_in_both_languages() {
        use super::dialog::{Dialog, OpenRouterConnect};
        for (lang, checking, retry, prompt) in [
            (
                crate::i18n::Lang::En,
                "Checking saved API keys",
                "Retry",
                "Paste your OpenRouter API key",
            ),
            (
                crate::i18n::Lang::Fr,
                "Vérification des clés d’API",
                "Réessayer",
                "Colle ta clé d’API OpenRouter",
            ),
        ] {
            crate::i18n::with(lang, || {
                let (tx, _rx) = channel();
                let mut app = App::new(None, tx, settings());
                app.update(Msg::Reply(
                    Call::Engines,
                    Ok(json!([{
                        "id": "openrouter", "name": "OpenRouter", "api": true, "enabled": true,
                        "apiEndpoints": [{ "id": "openrouter", "name": "OpenRouter" }]
                    }])),
                ));
                for ch in "/engine openrouter".chars() {
                    press(&mut app, KeyCode::Char(ch));
                }
                press(&mut app, KeyCode::Enter);
                assert!(matches!(&app.dialog, Some(Dialog::Picker(picker))
                    if picker.chosen().is_some_and(|choice| choice.id == "openrouter")));
                press(&mut app, KeyCode::Enter);
                let Some(Dialog::Picker(picker)) = &app.dialog else {
                    panic!("expected OpenRouter catalog picker");
                };
                let Some(OpenRouterConnect::Catalog(request)) = picker.openrouter else {
                    panic!("expected catalog request");
                };
                app.update(Msg::Reply(
                    Call::OpenRouterCatalog(request),
                    Ok(json!({
                        "models": [
                            { "id": "vendor/one", "name": "First", "compatible": true },
                            { "id": "vendor/two", "name": "Second", "compatible": true }
                        ],
                        "frontier": ["vendor/two"]
                    })),
                ));
                let models = screen(&mut app, 76, 24);
                assert!(has(&models, "Frontier"));
                assert!(has(&models, "Second"));
                assert!(has(&models, "First"));
                press(&mut app, KeyCode::Enter);
                assert!(has(&screen(&mut app, 76, 24), checking));
                app.update(Msg::Reply(
                    Call::Instances(app.listing_generation),
                    Err("vault offline".into()),
                ));
                let failed = screen(&mut app, 76, 24);
                assert!(has(&failed, "vault offline"));
                assert!(has(&failed, retry));
                press(&mut app, KeyCode::Enter);
                app.update(Msg::Reply(
                    Call::Instances(app.listing_generation),
                    Ok(json!([])),
                ));
                app.update(Msg::Term(Event::Paste("synthetic-key".into())));
                let sign_in = screen(&mut app, 76, 24);
                assert!(has(&sign_in, prompt));
                assert!(has(&sign_in, "Second"));
                assert!(has(&sign_in, "••••"));
                assert!(!has(&sign_in, "synthetic-key"));
                assert!(app.editor.text().is_empty());
            });
        }
    }

    #[test]
    fn custom_provider_form_masks_the_key_in_both_languages() {
        for (lang, label, url, model, key) in [
            (
                crate::i18n::Lang::En,
                "Endpoint name",
                "HTTPS API base URL",
                "Model ID",
                "API key",
            ),
            (
                crate::i18n::Lang::Fr,
                "Nom de l’endpoint",
                "URL de base HTTPS",
                "Identifiant du modèle",
                "Clé d’API",
            ),
        ] {
            crate::i18n::with(lang, || {
                let (tx, _) = channel();
                let mut app = App::new(None, tx, settings());
                app.update(Msg::Reply(
                    Call::Engines,
                    Ok(json!([{
                        "id": "openai-compatible", "name": "OpenAI-compatible",
                        "api": true, "apiEndpoints": []
                    }])),
                ));
                type_text(&mut app, "/login");
                press(&mut app, KeyCode::Enter);
                press(&mut app, KeyCode::Enter);
                for (field, value) in [
                    (label, "Fixture endpoint"),
                    (url, "https://provider.example/v1"),
                    (model, ""),
                ] {
                    assert!(has(&screen(&mut app, 76, 24), field));
                    app.update(Msg::Term(Event::Paste(value.into())));
                    press(&mut app, KeyCode::Enter);
                }
                app.update(Msg::Term(Event::Paste("fixture-key".into())));
                let form = screen(&mut app, 42, 16);
                assert!(has(&form, key));
                assert!(has(&form, "••••"));
                assert!(!has(&form, "fixture-key"));
                assert!(app.editor.text().is_empty());
            });
        }
    }

    #[test]
    fn an_ended_sign_in_shows_its_error_and_how_to_leave_and_takes_no_input() {
        use super::dialog::{Dialog, SignIn, SignInKind};
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let sign_in = SignIn::new(
            "claude",
            "Claude Code",
            SignInKind::Browser {
                provider: "claude".into(),
            },
        );
        let attempt = sign_in.attempt;
        app.dialog = Some(Dialog::SignIn(sign_in));
        let rows = screen(&mut app, 100, 30).join("\n");
        assert!(rows.contains("entrée pour envoyer"), "{rows}");
        app.update(Msg::Reply(Call::Login(attempt), Err("code expiré".into())));
        type_text(&mut app, "abc");
        app.update(Msg::Term(Event::Paste("def".into())));
        let rows = screen(&mut app, 100, 30).join("\n");
        assert!(rows.contains("code expiré"), "{rows}");
        assert!(
            rows.contains("échap pour fermer · /login pour réessayer"),
            "{rows}"
        );
        assert!(!rows.contains("entrée pour envoyer"), "{rows}");
        assert!(!rows.contains("colle-le ici"), "{rows}");
        assert!(!rows.contains("abc") && !rows.contains("def"), "{rows}");
        let Some(Dialog::SignIn(sign_in)) = &app.dialog else {
            panic!("no sign-in box");
        };
        assert_eq!(sign_in.input, "");
    }

    /// A Claude sign-in box open on its own, with the page the harness gave, if any.
    fn claude_box(url: Option<&str>) -> App {
        use super::dialog::{Dialog, SignIn, SignInKind};
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let mut sign_in = SignIn::new(
            "claude",
            "Claude Code",
            SignInKind::Browser {
                provider: "claude".into(),
            },
        );
        sign_in.url = url.map(str::to_owned);
        app.dialog = Some(Dialog::SignIn(sign_in));
        app
    }

    #[test]
    fn an_ended_sign_in_waits_for_no_link_and_offers_none() {
        let mut waiting = claude_box(None);
        waiting.update(Msg::Reply(Call::Login(0), Err("refusée".into())));
        let rows = screen(&mut waiting, 100, 30).join("\n");
        assert!(rows.contains("refusée"), "{rows}");
        assert!(!rows.contains("en attente"), "{rows}");
        let url = "https://claude.ai/oauth/authorize?code=true";
        let mut linked = claude_box(Some(url));
        linked.update(Msg::Reply(Call::Login(0), Err("refusée".into())));
        let rows = screen(&mut linked, 100, 30).join("\n");
        assert!(
            !rows.contains("claude.ai") && !rows.contains("navigateur"),
            "{rows}"
        );
        assert!(linked.drawn.borrow().links.is_empty());
    }

    #[test]
    fn login_regression_retry_survives_a_long_error_in_ten_rows() {
        let mut app = claude_box(None);
        app.update(Msg::Reply(Call::Login(0), Err("refusée ".repeat(100))));
        let rows = screen(&mut app, 32, 10).join("\n");
        assert!(rows.contains("refusée") && rows.contains('…'), "{rows}");
        assert!(rows.contains("/login pour réessayer"), "{rows}");
    }

    #[test]
    fn a_narrow_ended_sign_in_says_login_whole() {
        let mut app = claude_box(None);
        app.update(Msg::Reply(Call::Login(0), Err("refusée".into())));
        let rows = screen(&mut app, 32, 30).join("\n");
        assert!(rows.contains("/login pour réessayer"), "{rows}");
    }

    #[test]
    fn a_sign_in_link_over_two_rows_is_one_link_under_the_mouse() {
        use super::dialog::{Dialog, SignIn, SignInKind};
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::style::Modifier;
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let mut sign_in = SignIn::new(
            "claude",
            "Claude Code",
            SignInKind::Browser {
                provider: "claude".into(),
            },
        );
        // As long as the one Claude Code gives: more than the box is wide.
        let url = "https://claude.ai/oauth/authorize?z-du5KIPDqoRUNso3xvRccVweoghi1dAllEIbSFOcf2xo";
        sign_in.url = Some(url.to_owned());
        app.dialog = Some(Dialog::SignIn(sign_in));
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "https://claude.ai").unwrap();
        let (tail_x, tail_y) = locate(&buffer, "SFOcf2xo").unwrap();
        assert_eq!(
            (tail_y, tail_x > x),
            (y + 1, true),
            "the link is on two rows"
        );
        let underlined = |buffer: &ratatui::buffer::Buffer, x: u16, y: u16| {
            buffer[(x, y)].modifier.contains(Modifier::UNDERLINED)
        };
        assert!(!underlined(&buffer, x, y));
        // The mouse over its second row: both rows are underlined, to their last letter.
        mouse(&mut app, MouseEventKind::Moved, tail_x, tail_y);
        let buffer = frame(&mut app, 100, 30);
        assert!(underlined(&buffer, x, y) && underlined(&buffer, x + 65, y));
        assert!(underlined(&buffer, x, tail_y) && underlined(&buffer, tail_x + 7, tail_y));
        assert!(!underlined(&buffer, tail_x + 8, tail_y));
        // ctrl+click on either row opens the whole address.
        app.update(Msg::Term(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: tail_x,
            row: tail_y,
            modifiers: KeyModifiers::CONTROL,
        })));
        assert_eq!(app.opened.as_deref(), Some(url));
        assert!(matches!(app.dialog, Some(Dialog::SignIn(_))));
        // Away from it nothing is underlined, and under another dialog nothing is a link.
        mouse(&mut app, MouseEventKind::Moved, 0, 0);
        assert!(!underlined(&frame(&mut app, 100, 30), x, y));
        app.dialog = Some(Dialog::Help(Default::default()));
        frame(&mut app, 100, 30);
        mouse(&mut app, MouseEventKind::Moved, tail_x, tail_y);
        assert!(app.hover.is_none());
    }

    #[test]
    fn the_wheel_scrolls_the_conversation_and_moves_in_a_list() {
        use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
        let wheel = |kind| {
            Msg::Term(Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }))
        };
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        for at in 0..30 {
            app.transcript.push(Item::Info(format!("ligne {at}")));
        }
        screen(&mut app, 80, 20);
        let expected = {
            let drawn = app.drawn.borrow();
            let (rows, height) = drawn.viewport.as_ref().unwrap();
            rows.anchor(rows.total - height - 3)
        };
        app.update(wheel(MouseEventKind::ScrollUp));
        app.update(wheel(MouseEventKind::ScrollUp));
        app.update(wheel(MouseEventKind::ScrollDown));
        assert_eq!(app.reading.anchor, expected);
        press(&mut app, KeyCode::Char('/'));
        app.update(wheel(MouseEventKind::ScrollDown));
        let Some(dialog::Dialog::Picker(picker)) = &app.dialog else {
            panic!("the palette closed");
        };
        assert_eq!(picker.selected, 1);
    }

    #[test]
    fn reading_stays_anchored_and_each_way_back_resumes_following() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.transcript.entries(&json!([
            { "role": "assistant", "content": [
                { "type": "tool_use", "name": "Read", "id": "r", "input": {} }
            ] },
            { "role": "tool", "content": [
                { "type": "tool_result", "toolUseId": "r", "status": "ok",
                  "output": "une ligne\ndeux lignes\ntrois lignes" }
            ] }
        ]));
        for at in 0..25 {
            app.transcript.push(Item::Info(format!("ligne {at:02}")));
        }
        screen(&mut app, 80, 20);
        press(&mut app, KeyCode::PageUp);
        let before = screen(&mut app, 80, 20);
        let anchor = app.reading.anchor;
        assert!(anchor.is_some());
        // The conversation's first rows, under the first row and its blank row.
        let top = &before[3..5];
        assert!(top.iter().any(|row| row.contains("ligne")));

        app.transcript.delta("text", "nouveau texte du modèle");
        app.transcript
            .advance(Instant::now() + Duration::from_secs(1));
        let buffer = frame(&mut app, 80, 20);
        let notice = "nouvelle activité · ↓ retour en bas";
        assert!(locate(&buffer, notice).is_some());
        let held = screen(&mut app, 60, 18);
        assert_eq!(&held[3..5], top);
        let control = |app: &mut App, code| {
            app.update(Msg::Term(Event::Key(KeyEvent::new(
                code,
                KeyModifiers::CONTROL,
            ))));
        };
        for _ in 0..2 {
            control(&mut app, KeyCode::Char('o'));
            assert_eq!(&screen(&mut app, 60, 18)[3..5], top);
            assert_eq!(app.reading.anchor, anchor);
        }
        let (x, y) = locate(&frame(&mut app, 60, 18), notice).unwrap();
        tap(&mut app, x, y);
        assert!(has(&screen(&mut app, 60, 18), "nouveau texte du modèle"));
        assert_eq!(app.reading.anchor, None);

        press(&mut app, KeyCode::PageUp);
        control(&mut app, KeyCode::End);
        assert_eq!(app.reading.anchor, None);
        press(&mut app, KeyCode::PageUp);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.reading.anchor, None);
        app.transcript.push(Item::Info("fin du flux".into()));
        assert!(has(&screen(&mut app, 60, 18), "fin du flux"));
    }

    #[test]
    fn a_long_output_previews_both_ends_and_can_be_read_in_full() {
        for click in [true, false] {
            let (tx, _rx) = channel();
            let mut app = App::new(None, tx, settings());
            let output = (1..=230)
                .map(|row| format!("sortie {row:03}\n"))
                .collect::<String>();
            app.transcript.entries(&json!([
                { "role": "assistant", "content": [
                    { "type": "tool_use", "name": "Read", "id": "r" }
                ] },
                { "role": "tool", "content": [
                    { "type": "tool_result", "toolUseId": "r", "status": "error",
                      "output": output, "error": "échec de lecture" }
                ] }
            ]));
            let (x, y) = locate(&frame(&mut app, 80, 36), "Read").unwrap();
            tap(&mut app, x, y);
            let preview = screen(&mut app, 80, 36);
            // As Grok: its first two lines and its last three around the count of the others.
            for label in [
                "sortie 001",
                "sortie 002",
                "… +225 lignes",
                "sortie 228",
                "sortie 230",
                "échec de lecture",
            ] {
                assert!(has(&preview, label), "{preview:#?}");
            }
            assert!(!has(&preview, "sortie 003") && !has(&preview, "sortie 110"));
            let (x, y) = locate(&frame(&mut app, 80, 36), "… +225 lignes").unwrap();
            assert_eq!(frame(&mut app, 80, 36)[(x, y)].fg, theme::HINT);
            assert_eq!(frame(&mut app, 80, 36)[(x, y)].bg, theme::PANEL);
            if click {
                let (x, y) = locate(&frame(&mut app, 80, 36), "… +225 lignes").unwrap();
                tap(&mut app, x, y);
            } else {
                app.update(Msg::Term(Event::Key(KeyEvent::new(
                    KeyCode::Char('O'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                ))));
            }
            let full = screen(&mut app, 80, 36);
            assert!(has(&full, "sortie 230") && has(&full, "échec de lecture"));
            for _ in 0..10 {
                press(&mut app, KeyCode::PageUp);
            }
            let middle = screen(&mut app, 80, 36);
            assert!(has(&middle, "sortie 120"));
            assert!(!has(&middle, "… +"));
        }
    }

    #[test]
    fn exploration_groups_only_consecutive_successes_and_opens_by_click_or_key() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.transcript.push(Item::User("explore".into()));
        for (id, name, status) in [
            ("a", "Read", Some("ok")),
            ("b", "Grep", Some("ok")),
            ("c", "List", Some("ok")),
            ("d", "Read", Some("ok")),
            ("e", "Read", Some("error")),
            ("f", "Grep", Some("ok")),
            ("g", "List", Some("ok")),
            ("h", "Read", None),
        ] {
            app.transcript.entries(&json!([{ "role": "assistant", "content": [
                { "type": "tool_use", "name": name, "id": id, "input": { "path": format!("fichier-{id}") } }
            ] }]));
            if let Some(status) = status {
                app.transcript
                    .entries(&json!([{ "role": "tool", "content": [
                    { "type": "tool_result", "toolUseId": id, "status": status }
                ] }]));
            }
        }
        let label = "◈ Exploré 1 dossier, 2 fichiers, 1 recherche ›";
        let closed = screen(&mut app, 90, 40);
        assert!(has(&closed, label));
        // The failure stands alone; the steps after it, the running one included, fold.
        assert!(has(&closed, "fichier-e"), "{closed:#?}");
        assert!(has(
            &closed,
            "◈ Exploré 1 dossier, 1 fichier, 1 recherche ›"
        ));
        for hidden in ["fichier-b", "fichier-f", "fichier-h"] {
            assert!(!has(&closed, hidden), "{closed:#?}");
        }

        let (x, y) = locate(&frame(&mut app, 90, 40), label).unwrap();
        tap(&mut app, x, y);
        assert!(has(&screen(&mut app, 90, 40), "fichier-b"));
        tap(&mut app, x, y);
        assert!(!has(&screen(&mut app, 90, 40), "fichier-b"));
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        ))));
        let all = screen(&mut app, 90, 70);
        assert!(has(&all, "fichier-b"), "{all:#?}");
    }

    #[test]
    fn find_highlights_wrapped_matches_and_restores_the_draft_and_reading() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.transcript
            .push(Item::User("une phrase de recherche ÉCHO Scénario".into()));
        for at in 0..25 {
            app.transcript.push(Item::Info(format!("ligne {at:02}")));
        }
        app.transcript.push(Item::Assistant {
            text: "**Écho** scénario, puis `écho scénario`.\n\n```text\nÉCHO Scénario\n```".into(),
            live: false,
        });
        app.editor.set("brouillon".into());
        press(&mut app, KeyCode::Left);
        screen(&mut app, 35, 18);
        press(&mut app, KeyCode::PageUp);
        let before = screen(&mut app, 35, 18);
        let reading = app.reading.anchor;

        press(&mut app, KeyCode::F(3));
        assert!(has(&screen(&mut app, 65, 18), "chercher dans la session…"));
        type_text(&mut app, "écho scénario");
        let first = frame(&mut app, 35, 18);
        let (x, y) = locate(&first, "ÉCHO").unwrap();
        assert_eq!(first[(x, y)].bg, theme::SELECTED_BG);
        let (x, y) = locate(&first, "Scénario").unwrap();
        assert_eq!(first[(x, y)].bg, theme::SELECTED_BG);
        assert!(has(&screen(&mut app, 35, 18), "1 sur 4"));
        press(&mut app, KeyCode::Enter);
        let second = frame(&mut app, 88, 18);
        let (x, y) = locate(&second, "Écho scénario").unwrap();
        assert_eq!(second[(x, y)].bg, theme::SELECTED_BG);
        let (x, y) = locate(&second, "écho scénario").unwrap();
        assert_eq!(second[(x, y)].bg, theme::SELECTION);
        assert!(has(&screen(&mut app, 88, 18), "2 sur 4"));

        for count in ["1 sur 4", "4 sur 4"] {
            app.update(Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::SHIFT,
            ))));
            assert!(has(&screen(&mut app, 35, 18), count));
        }
        press(&mut app, KeyCode::Char('z'));
        assert!(has(&screen(&mut app, 35, 18), "aucun résultat"));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.reading.anchor, reading);
        assert_eq!(app.editor.split(), ("brouillo", "n"));
        assert_eq!(screen(&mut app, 35, 18), before);

        app.editor.take();
        for command in ["/find", "/chercher"] {
            type_text(&mut app, command);
            press(&mut app, KeyCode::Enter);
            assert!(app.find.is_some(), "{command}");
            press(&mut app, KeyCode::Esc);
            assert!(app.editor.is_empty());
        }
    }

    #[test]
    fn copy_offers_the_last_finished_answer_or_explains_why_it_is_missing() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        type_text(&mut app, "/copy");
        press(&mut app, KeyCode::Enter);
        assert!(has(&screen(&mut app, 80, 20), "aucune réponse à copier"));
        assert!(app.copy.borrow().is_none());
        press(&mut app, KeyCode::Esc);

        app.transcript.push(Item::Assistant {
            text: "**Réponse achevée**\n\n- premier point".into(),
            live: false,
        });
        app.transcript.push(Item::User("continue".into()));
        app.transcript.begin_turn(Default::default());
        app.transcript.push(Item::Assistant {
            text: "Texte intermédiaire".into(),
            live: false,
        });
        app.transcript.delta("text", "Encore en cours");
        app.busy = true;
        type_text(&mut app, "/copier");
        press(&mut app, KeyCode::Enter);
        assert!(has(&screen(&mut app, 80, 20), "réponse entière"));
        assert!(app.copy.borrow().is_none());
        press(&mut app, KeyCode::Enter);
        assert!(app.dialog.is_none());
        assert_eq!(
            app.copy.borrow_mut().take().as_deref(),
            Some("**Réponse achevée**\n\n- premier point")
        );

        app.transcript.end_turn(
            super::transcript::Outcome::Stopped,
            Duration::from_secs(1),
            None,
            None,
        );
        app.busy = false;
        type_text(&mut app, "/copy");
        press(&mut app, KeyCode::Enter);
        assert!(has(&screen(&mut app, 80, 20), "réponse entière"));
        assert!(app.copy.borrow().is_none());
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.copy.borrow_mut().take().as_deref(),
            Some("**Réponse achevée**\n\n- premier point")
        );
    }

    #[test]
    fn a_click_on_a_block_s_button_copies_it_and_says_so() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.task = Some("t".into());
        app.transcript.push(Item::User("montre".into()));
        app.transcript.push(Item::Assistant {
            text: "Voici :\n\n```python\nprint(1)\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |".into(),
            live: false,
        });
        let buffer = frame(&mut app, 100, 30);
        // The code's footer, its button in `HINT`.
        let (x, y) = locate(&buffer, "[Copier]").unwrap();
        assert!(locate(&buffer, "◇ python").is_some_and(|(_, row)| row == y));
        assert_eq!(buffer[(x, y)].fg, theme::HINT);
        tap(&mut app, x + 2, y);
        assert_eq!(app.copy.borrow_mut().take().as_deref(), Some("print(1)"));
        assert!(has(&screen(&mut app, 100, 30), "copié"));
        // The table's: as CSV.
        let (x, y) = locate(&frame(&mut app, 100, 30), "[Copier CSV]").unwrap();
        tap(&mut app, x, y);
        assert_eq!(app.copy.borrow_mut().take().as_deref(), Some("a,b\n1,2"));
        // Beside the buttons, a click copies nothing.
        tap(&mut app, x - 2, y);
        assert!(app.copy.borrow().is_none());
        crate::i18n::with(crate::i18n::Lang::En, || {
            let shown = screen(&mut app, 100, 30);
            assert!(has(&shown, "◇ python   [Copy]"), "{shown:#?}");
            assert!(has(
                &shown,
                "◇ table   [Copy TSV]   [Copy CSV]   [Copy Markdown]"
            ));
        });
    }

    #[test]
    fn a_message_shows_its_time_unless_the_setting_hides_it() {
        use chrono::{Local, TimeZone};
        let at = Local::now()
            .date_naive()
            .and_hms_opt(9, 5, 0)
            .and_then(|at| Local.from_local_datetime(&at).single())
            .unwrap();
        for shown in [None, Some(true), Some(false)] {
            let (tx, _rx) = channel();
            let mut settings = settings();
            settings.chrome.timestamps = shown;
            let mut app = App::new(None, tx, settings);
            app.task = Some("t".into());
            app.transcript.push(Item::User("salut".into()));
            app.transcript.entries(&json!([
                { "role": "user", "tsMs": at.timestamp_millis(), "content": [{ "type": "text", "text": "salut" }] },
            ]));
            let buffer = frame(&mut app, 100, 30);
            let time = locate(&buffer, "09:05");
            assert_eq!(time.is_some(), shown != Some(false), "{shown:?}");
            if let Some((x, y)) = time {
                assert_eq!(buffer[(x, y)].fg, theme::HINT);
                assert_eq!(buffer[(x, y)].bg, theme::SURFACE);
                // At the right of the block, two columns from its edge.
                assert_eq!(buffer[(x + 5, y)].bg, theme::SURFACE);
                crate::i18n::with(crate::i18n::Lang::En, || {
                    assert!(locate(&frame(&mut app, 100, 30), "9:05 AM").is_some());
                });
            }
        }
    }

    #[test]
    fn copy_offers_the_original_markdown_and_each_bare_fenced_block() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        let answer = "**Exemples**\n\n````markdown\n- exemple\n```sh\nprintf test\n```\n````\n\n~~~rust\nfn main() {\n    println!(\"salut\");\n}\n~~~";
        app.transcript.push(Item::Assistant {
            text: answer.into(),
            live: false,
        });
        for (down, expected) in [
            (0, answer),
            (1, "- exemple\n```sh\nprintf test\n```"),
            (2, "fn main() {\n    println!(\"salut\");\n}"),
        ] {
            type_text(&mut app, "/copier");
            press(&mut app, KeyCode::Enter);
            assert!(app.copy.borrow().is_none());
            let shown = screen(&mut app, 90, 30);
            for label in [
                "Copier dans le presse-papiers",
                "réponse entière",
                "markdown",
                "- exemple",
                "rust",
                "fn main() {",
            ] {
                assert!(has(&shown, label), "{shown:#?}");
            }
            for _ in 0..down {
                press(&mut app, KeyCode::Down);
            }
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.copy.borrow_mut().take().as_deref(), Some(expected));
        }
        crate::i18n::with(crate::i18n::Lang::En, || {
            type_text(&mut app, "/copy");
            press(&mut app, KeyCode::Enter);
            let shown = screen(&mut app, 90, 30);
            assert!(has(&shown, "Copy to clipboard") && has(&shown, "whole answer"));
            press(&mut app, KeyCode::Esc);
            assert!(app.dialog.is_none());
            assert!(app.copy.borrow().is_none());
        });
    }

    #[test]
    fn a_mention_of_a_known_skill_is_blue_in_the_input() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.update(Msg::Reply(
            Call::Catalog(app.catalog_asked),
            Ok(
                json!({ "skills": [], "agents": [{ "name": "codex-review", "description": "Revue",
                        "engine": "codex", "access": "read" }] }),
            ),
        ));
        app.editor.set("vois $codex-review et $autre".into());
        let (x, y) = find(&mut app, "$codex-review");
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        assert_eq!(buffer[(x, y)].fg, theme::BLUE);
        assert_eq!(buffer[(x + 12, y)].fg, theme::BLUE);
        // An unknown name stays text.
        let (x, y) = find(&mut app, "$autre");
        assert_ne!(buffer[(x, y)].fg, theme::BLUE);
    }

    #[test]
    fn the_sidebar_says_a_partial_sandbox_and_its_reason_in_the_language_of_the_moment() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let reason = "Linux : confinement partiel (Landlock et seccomp, sans espaces de noms). \
                      Cause : kernel.apparmor_restrict_unprivileged_userns=1 refuse les espaces \
                      de noms. Perdu : 1) la vue du système de fichiers ; 2) le réseau isolé ; \
                      3) les processus isolés ; 4) le reste";
        app.update(Msg::Reply(
            app::Call::Status,
            Ok(json!({ "sandbox": "landlock", "sandboxReason": reason })),
        ));
        // The side panel comes with a session.
        type_text(&mut app, "ajoute un test");
        press(&mut app, KeyCode::Enter);
        let french = screen(&mut app, 140, 40);
        assert!(has(&french, "sandbox landlock (confinement"), "{french:#?}");
        assert!(has(&french, "partiel)"), "{french:#?}");
        assert!(has(&french, "Linux : confinement partiel"), "{french:#?}");
        assert!(has(&french, "en entier : /doctor"), "{french:#?}");
        // Said again in the language picked since, from the status as received.
        let english = crate::i18n::with(crate::i18n::Lang::En, || screen(&mut app, 140, 40));
        assert!(has(&english, "(partial"), "{english:#?}");
        assert!(has(&english, "all of it: /doctor"), "{english:#?}");
    }

    #[test]
    fn without_the_sidebar_the_status_line_keeps_the_update_once_the_footer_moved_on() {
        use crate::upgrade::Event;
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        crate::i18n::with(crate::i18n::Lang::En, || {
            // The home screen, no session: no sidebar.
            app.update(Msg::Update(Event::Available("harness 0.3.1+abc".into())));
            for _ in 0..30 {
                app.update(Msg::Tick);
            }
            let shown = screen(&mut app, 100, 30);
            assert!(!has(&shown, "update available"), "{shown:#?}");
            assert!(
                has(&shown, "update: harness 0.3.1+abc · /update"),
                "{shown:#?}"
            );
            app.update(Msg::Update(Event::Installing("harness 0.3.1+abc".into())));
            app.update(Msg::Update(Event::Installed(Ok(
                crate::upgrade::Upgraded {
                    lines: vec!["harness 0.3.1+abc (v0.3.1) installed".into()],
                    installed: vec!["harness 0.3.1+abc".into()],
                },
            ))));
            for _ in 0..30 {
                app.update(Msg::Tick);
            }
            let shown = screen(&mut app, 100, 30);
            assert!(has(&shown, "restart orcli to use it"), "{shown:#?}");
            // In a session under 110 columns, no sidebar: the status line says it.
            type_text(&mut app, "ajoute un test");
            press(&mut app, KeyCode::Enter);
            app.busy = false;
            let shown = screen(&mut app, 100, 30);
            assert!(has(&shown, "restart orcli to use it"), "{shown:#?}");
        });
    }

    #[test]
    fn an_update_is_named_in_the_sidebar_until_it_is_installed() {
        use crate::upgrade::Event;
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        type_text(&mut app, "ajoute un test");
        press(&mut app, KeyCode::Enter);
        crate::i18n::with(crate::i18n::Lang::En, || {
            app.update(Msg::Update(Event::Available("orcli 0.2.0".into())));
            let shown = screen(&mut app, 140, 40);
            assert!(has(&shown, "update: orcli 0.2.0 · /update"), "{shown:#?}");
            app.update(Msg::Update(Event::Installing("orcli 0.2.0".into())));
            assert!(has(&screen(&mut app, 140, 40), "updating orcli 0.2.0…"));
            app.update(Msg::Update(Event::Installed(Ok(
                crate::upgrade::Upgraded {
                    lines: vec!["orcli 0.1.0 → 0.2.0".into()],
                    installed: vec!["orcli 0.2.0".into()],
                },
            ))));
            let shown = screen(&mut app, 140, 40);
            // In the sidebar's 40 columns, over two rows; the toast says what the install did.
            assert!(has(&shown, "orcli 0.2.0 installed · restart"), "{shown:#?}");
            assert!(has(&shown, "orcli to use it"), "{shown:#?}");
            assert!(has(&shown, "✓ orcli 0.1.0 → 0.2.0"), "{shown:#?}");
            // An update that installed nothing (a source build told to rebuild) keeps no
            // restart reminder.
            app.update(Msg::Update(Event::Installed(Ok(
                crate::upgrade::Upgraded {
                    lines: vec!["orcli 0.1.0 is built from the sources".into()],
                    installed: Vec::new(),
                },
            ))));
            let shown = screen(&mut app, 140, 40);
            assert!(!has(&shown, "installed · restart"), "{shown:#?}");
            assert!(
                has(&shown, "✓ orcli 0.1.0 is built from the sources"),
                "{shown:#?}"
            );
            // A failed install says why and drops the notice.
            app.update(Msg::Update(Event::Installed(Err("offline".into()))));
            let shown = screen(&mut app, 140, 40);
            assert!(has(&shown, "update failed: offline"), "{shown:#?}");
            assert!(!has(&shown, "installed · restart"), "{shown:#?}");
        });
    }

    #[test]
    fn the_changed_files_stop_above_a_tall_sandbox_foot() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let reason = "Linux : confinement partiel (Landlock et seccomp, sans espaces de noms). \
                      Cause : les espaces de noms sont refusés. Perdu : la vue du système de \
                      fichiers, le réseau isolé, les processus isolés et le reste encore";
        app.update(Msg::Reply(
            app::Call::Status,
            Ok(json!({ "sandbox": "landlock", "sandboxReason": reason })),
        ));
        type_text(&mut app, "ajoute un test");
        press(&mut app, KeyCode::Enter);
        app.changes = (0..40)
            .map(|at| Change {
                status: "M".into(),
                path: format!("src/fichier{at}.rs"),
                add: 1,
                del: 0,
            })
            .collect();
        let rows = screen(&mut app, 140, 40);
        // The tail of the list stays whole above the foot, which stays whole too.
        let at = |text: &str| rows.iter().position(|row| row.contains(text));
        let (more, apply) = (at(" de plus"), at("/appliquer pour les reporter"));
        let (harness, doctor) = (at("harness "), at("en entier : /doctor"));
        assert!(
            more.is_some() && apply.is_some() && doctor.is_some(),
            "{rows:#?}"
        );
        assert!(apply < harness, "{rows:#?}");
    }

    #[test]
    fn at_80_columns_the_footer_shows_the_reason_then_ready() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(Msg::Reply(
            Call::Engines,
            Ok(
                json!([{ "id": "claude", "name": "Claude Code", "accounts": true,
                "provider": "claude" }]),
            ),
        ));
        let generation = app.logins["claude"].generation;
        app.update(Msg::Reply(
            Call::Account(0, generation),
            Ok(json!({ "connected": false, "error": "délai dépassé" })),
        ));
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter);
        let failed = screen(&mut app, 80, 24);
        assert!(footer_row(&failed).contains("délai dépassé"), "{failed:#?}");
        // Changed meanwhile, then read again: signed in, and the footer says Enter sends
        // it, whole.
        type_text(&mut app, " !");
        let generation = app.logins["claude"].generation;
        app.update(Msg::Reply(
            Call::Account(0, generation),
            Ok(json!({ "connected": true })),
        ));
        let ready = screen(&mut app, 80, 24);
        assert!(
            footer_row(&ready).contains("prêt : appuie sur entrée"),
            "{ready:#?}"
        );
    }

    #[test]
    fn fork_selects_an_earlier_checkpoint_and_prefills_its_prompt() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.task = Some("desk-source".into());
        type_text(&mut app, "/bifurquer");
        press(&mut app, KeyCode::Enter);
        app.update(Msg::Reply(
            app::Call::ForkPoints("desk-source".into()),
            Ok(json!([
                { "kind": "checkpoint.created", "turn": 2, "payload": { "commit": "2222222" } },
                { "kind": "turn.started", "turn": 2, "payload": { "consigne": "suite" } },
                { "kind": "checkpoint.created", "turn": 1, "payload": { "commit": "1111111" } },
                { "kind": "turn.started", "turn": 1, "payload": { "truncated": "…" } }
            ])),
        ));
        app.update(Msg::Reply(
            app::Call::ForkPrompts("desk-source".into()),
            Ok(json!([
                { "role": "user", "turn": 1, "content": [{ "type": "text", "text": "revoir\nceci" }] }
            ])),
        ));
        let rows = screen(&mut app, 100, 25);
        assert!(has(&rows, "Dernier checkpoint"));
        assert!(rows
            .iter()
            .any(|row| row.contains("Tour 1") && row.contains("revoir")));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        let call = app
            .sent
            .borrow()
            .iter()
            .find(|(method, _)| *method == "harness_fork_task")
            .map(|(_, params)| params.clone())
            .unwrap();
        assert_eq!(call["checkpoint"], "1");
        assert_eq!(call["taskId"], "desk-source");
        let id = call["forkId"].as_str().unwrap();
        let past = sessions::read(
            &json!([{
                "taskId": id, "payload": { "repo": ".", "engine": "codex" }
            }]),
            &json!([]),
        )
        .remove(0);
        app.update(Msg::Reply(
            app::Call::Forked(
                "desk-source".into(),
                Box::new(past),
                Some("revoir\nceci".into()),
            ),
            Ok(json!({ "taskId": id, "repo": ".", "worktree": true })),
        ));
        assert_eq!(app.task.as_deref(), Some(id));
        assert_eq!(app.editor.text(), "revoir\nceci");
    }

    #[test]
    fn the_agent_dialog_follows_only_the_selected_agent_and_escape_returns_to_the_list() {
        let mut app = App::new(None, channel().0, settings());
        app.task = Some("desk-agents".into());
        let entries = |content| {
            Msg::Daemon(Incoming::Event(json!({
                "type": "entries", "taskId": "desk-agents", "entries": [
                    { "role": "system", "content": content }
                ]
            })))
        };
        app.update(entries(json!([
            { "type": "agent", "agentId": "one", "step": "started", "title": "Lecture",
              "engine": "codex", "text": "Lire les fichiers" },
            { "type": "agent", "agentId": "two", "step": "started", "title": "Vérification",
              "engine": "claude", "text": "Observer le résultat" }
        ])));
        type_text(&mut app, "/agents");
        press(&mut app, KeyCode::Enter);
        let rows = screen(&mut app, 100, 25);
        assert!(has(&rows, "Lecture · codex"));
        assert!(has(&rows, "Vérification · claude"));
        assert!(has(&rows, "en cours · démarré"));
        press(&mut app, KeyCode::Enter);
        app.update(entries(json!([
            { "type": "agent", "agentId": "two", "step": "output", "text": "Autre sortie" },
            { "type": "agent", "agentId": "one", "step": "output", "text": "Première ligne\nDeuxième ligne" },
            { "type": "agent", "agentId": "one", "step": "finished", "ok": true, "text": "Lecture finie" }
        ])));
        let rows = screen(&mut app, 100, 25);
        let body = &rows[6..21];
        assert!(has(body, "Première ligne") && has(body, "Deuxième ligne"));
        assert!(has(body, "Lecture finie") && !has(body, "Autre sortie"));
        app.reduced_motion = true;
        app.busy = true;
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "delta", "taskId": "desk-agents", "kind": "text", "text": "Suite immédiate"
        }))));
        assert!(!app.revealing());
        let still = screen(&mut app, 100, 25);
        app.update(Msg::Tick);
        assert_eq!(app.motion_tick(), 0);
        assert_eq!(screen(&mut app, 100, 25), still);
        app.busy = false;
        press(&mut app, KeyCode::Esc);
        let rows = screen(&mut app, 100, 25);
        assert!(has(&rows, "Sous-agents de la session") && has(&rows, "terminé"));
        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
    }

    #[test]
    fn turn_undo_and_redo_reload_the_conversation_and_restore_the_draft() {
        let mut app = App::new(None, channel().0, settings());
        let task = "desk-edit";
        app.task = Some(task.into());
        let command = |app: &mut App, name: &str| {
            type_text(app, name);
            press(app, KeyCode::Enter);
        };
        command(&mut app, "/annuler");
        assert!(has(&screen(&mut app, 100, 24), "harness est trop ancien"));
        press(&mut app, KeyCode::Esc);
        assert!(!app
            .sent
            .borrow()
            .iter()
            .any(|(name, _)| *name == "harness_undo_turn"));
        // The slash menu's listing has completed before the checkpoint edits below.
        app.update(Msg::Reply(Call::McpPrompts(task.into(), 1), Ok(json!([]))));

        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "turnEditProtocol": 1 })),
        ));
        let prompt = "Écris le fichier essai.txt";
        let entries = json!([
            { "role": "user", "content": [{ "type": "text", "text": prompt }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "Fichier créé." }] }
        ]);
        let before = json!({ "state": "ready", "truncated": false,
            "files": [{ "path": "essai.txt", "status": "A", "add": 1, "del": 0 }] });
        app.update(Msg::Reply(
            Call::Transcript(task.into()),
            Ok(entries.clone()),
        ));
        app.update(Msg::Reply(
            Call::Changes(task.into(), None),
            Ok(before.clone()),
        ));
        command(&mut app, "/annuler");
        let rows = screen(&mut app, 110, 24);
        assert!(has(&rows, "état d’avant ce tour") && has(&rows, "noyau redémarre"));
        press(&mut app, KeyCode::Esc);
        assert!(!app
            .sent
            .borrow()
            .iter()
            .any(|(name, _)| *name == "harness_undo_turn"));
        command(&mut app, "/undo");
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &("harness_undo_turn", json!({ "taskId": task }))
        );

        let changed = |seq, reverted| {
            Msg::Daemon(Incoming::Event(json!({
                "type": "transcriptChanged", "taskId": task, "turn": 1, "seq": seq, "reverted": reverted
            })))
        };
        app.update(changed(40, true));
        assert_eq!(app.sent.borrow().last().unwrap().0, "harness_transcript");
        app.update(Msg::Reply(
            Call::EditedTranscript(task.into(), 40, true),
            Ok(json!([])),
        ));
        assert_eq!(app.sent.borrow().last().unwrap().0, "harness_changes");
        app.update(Msg::Reply(
            Call::EditedChanges(task.into(), 40, true, json!([])),
            Ok(json!({ "state": "ready", "truncated": false, "files": [] })),
        ));
        app.update(Msg::Reply(
            Call::TurnEdit(task.into(), false),
            Ok(json!({"turn": 1, "prompt": prompt})),
        ));
        assert_eq!(app.editor.text(), prompt);
        let rows = screen(&mut app, 130, 24);
        assert!(
            has(&rows, "1 tour annulé") && has(&rows, "fichiers restaurés : essai.txt"),
            "{}",
            rows.join("\n")
        );
        assert!(!has(&rows, "Fichier créé."));
        assert!(app.changes.is_empty());

        // Run redo from the palette with the returned prompt still in the composer.
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL,
        ))));
        type_text(&mut app, "rétablir");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.sent.borrow().last().unwrap().0, "harness_redo_turn");
        app.update(Msg::Reply(
            Call::TurnEdit(task.into(), true),
            Ok(json!({"turn": 1, "prompt": prompt})),
        ));
        app.update(changed(42, false));
        app.update(Msg::Reply(
            Call::EditedTranscript(task.into(), 42, false),
            Ok(entries.clone()),
        ));
        app.update(Msg::Reply(
            Call::EditedChanges(task.into(), 42, false, entries),
            Ok(before),
        ));
        assert!(app.editor.is_empty());
        let rows = screen(&mut app, 110, 24);
        assert!(has(&rows, prompt) && has(&rows, "Fichier créé.") && has(&rows, "1 tour rétabli"));

        app.busy = true;
        command(&mut app, "/undo");
        assert!(matches!(app.dialog, Some(dialog::Dialog::Confirm { .. })));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.sent.borrow().last().unwrap().0, "harness_undo_turn");
        let reason = "l’agent travaille encore : attends la fin du tour pour modifier un tour";
        app.update(Msg::Reply(
            Call::TurnEdit(task.into(), false),
            Err(reason.into()),
        ));
        assert_eq!(app.flash_text(), Some(reason));
        assert!(app.busy);
        command(&mut app, "/retablir");
        assert!(matches!(app.dialog, Some(dialog::Dialog::Confirm { .. })));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.sent.borrow().last().unwrap().0, "harness_redo_turn");
        let reason = "aucun tour à rétablir";
        app.update(Msg::Reply(
            Call::TurnEdit(task.into(), true),
            Err(reason.into()),
        ));
        assert_eq!(app.flash_text(), Some(reason));
    }

    #[test]
    fn manual_compaction_follows_daemon_status_and_shows_its_folded_notice() {
        let mut app = App::new(None, channel().0, settings());
        let task = "desk-manual";
        app.task = Some(task.into());
        let submit = |app: &mut App, command| {
            type_text(app, command);
            press(app, KeyCode::Enter);
        };
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "compactionProtocol": 0 })),
        ));
        submit(&mut app, "/compacter");
        assert!(has(&screen(&mut app, 100, 24), "harness est trop ancien"));
        press(&mut app, KeyCode::Esc);
        assert!(!app
            .sent
            .borrow()
            .iter()
            .any(|(name, _)| *name == "harness_compact"));
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "compactionProtocol": 1 })),
        ));
        app.busy = true;
        submit(&mut app, "/compact");
        assert!(has(&screen(&mut app, 100, 24), "Exécuter /compact"));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.sent.borrow().last().unwrap().0, "harness_compact");
        let reason = "la compaction exige une session inactive";
        app.update(Msg::Reply(Call::Compact(task.into()), Err(reason.into())));
        assert_eq!(app.flash_text(), Some(reason));
        assert!(app.busy);
        app.busy = false;
        submit(&mut app, "/compacter");
        assert!(has(&screen(&mut app, 100, 24), "Exécuter /compact"));
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &("harness_compact", json!({ "taskId": task }))
        );
        let status = |state| {
            Msg::Daemon(Incoming::Event(json!({
                "type": "status", "taskId": task, "state": state, "error": null
            })))
        };
        app.update(status("running"));
        assert!(has(&screen(&mut app, 120, 26), "compaction du contexte ·"));
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "entries", "taskId": task, "entries": [
                { "seq": 25, "role": "system", "content": [
                    { "type": "notice", "kind": "runtime.compacted", "text": "Résumé enregistré." }
                ] }
            ]
        }))));
        app.update(status("idle"));
        app.update(Msg::Reply(Call::Compact(task.into()), Ok(json!(null))));
        let rows = screen(&mut app, 120, 26);
        assert!(has(&rows, "contexte compacté"));
        assert!(!has(&rows, "compaction du contexte ·"));
        assert_eq!(app.turns, 0);
    }

    #[test]
    fn compactions_fold_the_journaled_summary_and_show_available_token_counts() {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        let mut app = App::new(None, channel().0, settings());
        app.task = Some("desk-compact".into());
        app.update(Msg::Daemon(crate::daemon::Incoming::Event(json!({
            "type": "entries", "taskId": "desk-compact", "entries": [
                { "seq": 10, "role": "system", "content": [
                    { "type": "notice", "kind": "runtime.compaction_started", "text": "Compaction du contexte en cours…" }
                ] },
                { "seq": 11, "role": "system", "content": [
                    { "type": "notice", "kind": "runtime.compacted", "text": "Contexte résumé ; historique conservé." }
                ] },
                { "seq": 20, "role": "system", "content": [
                    { "type": "notice", "kind": "engine.claude.compacted", "text": "Contexte compacté par Claude Code." }
                ] }
            ]
        }))));
        app.update(Msg::Reply(
            Call::Compactions("desk-compact".into()),
            Ok(json!([
                { "seq": 20, "payload": { "preTokens": 18000, "postTokens": 6000 } },
                { "seq": 11, "payload": { "summary": "Décisions et prochaines étapes" } }
            ])),
        ));
        let rows = screen(&mut app, 100, 24);
        assert!(has(&rows, "contexte compacté · 18000 → 6000 jetons"));
        assert!(!has(&rows, "Décisions et prochaines étapes"));
        assert!(!has(&rows, "historique conservé") && !has(&rows, "en cours"));
        let (row, _) = app.drawn.borrow().opens[0];
        click(&mut app, 5, row);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 5, row);
        assert!(has(
            &screen(&mut app, 100, 24),
            "Décisions et prochaines étapes"
        ));
    }

    #[test]
    fn task_diff_shows_numbered_changes_and_moves_to_the_binary_file() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.task = Some("desk-diff".into());
        type_text(&mut app, "/diff");
        press(&mut app, KeyCode::Enter);
        app.update(Msg::Reply(
            app::Call::Diff("desk-diff".into()),
            Ok(json!({
                "state": "ready", "truncated": true, "files": [
                    { "path": "main.rs", "add": 3, "del": 1, "binary": false, "lines": [
                        { "a": 32, "b": null, "kind": "-", "text": "old()" },
                        { "a": null, "b": 32, "kind": "+", "text": "new()" }
                    ]},
                    { "path": "image.png", "add": 0, "del": 0, "binary": true, "lines": [] }
                ]
            })),
        ));
        let rows = screen(&mut app, 120, 24);
        assert!(has(&rows, "2 lignes modifiées omises"));
        assert!(has(&rows, "main.rs  +3 −1"));
        assert!(has(&rows, "32 + new()"));
        press(&mut app, KeyCode::Down);
        assert!(has(&screen(&mut app, 120, 24), "fichier binaire"));
        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
    }

    #[test]
    fn task_diff_recolours_its_cached_patch_and_accepts_a_remapped_hunk_key() {
        let mut settings = settings();
        settings.chrome.keys.insert(
            "diff_next_hunk".into(),
            keymap::override_key("diff_next_hunk", "f8").unwrap(),
        );
        let mut app = App::new(None, channel().0, settings);
        app.task = Some("desk-diff".into());
        type_text(&mut app, "/diff");
        press(&mut app, KeyCode::Enter);
        let mut lines = vec![
            json!({ "a": 1, "b": null, "kind": "-", "text": "fn earlier() {}" }),
            json!({ "a": null, "b": 1, "kind": "+", "text": "fn replacement() {}" }),
        ];
        lines.extend(
            (2..25).map(|row| json!({ "a": row, "b": row, "kind": " ", "text": "// context" })),
        );
        lines.extend(
            (100..125)
                .map(|row| json!({ "a": row, "b": row, "kind": " ", "text": "// later hunk" })),
        );
        app.update(Msg::Reply(
            Call::Diff("desk-diff".into()),
            Ok(json!({
                "state": "ready", "truncated": false, "files": [
                    { "path": "main.rs", "add": 1, "del": 1, "binary": false, "lines": lines }
                ]
            })),
        ));
        let dark = frame(&mut app, 120, 25);
        let earlier = locate(&dark, "earlier").unwrap();
        let replacement = locate(&dark, "replacement").unwrap();
        assert_eq!(dark[earlier].bg, theme::DIFF_REMOVED);
        assert_eq!(dark[replacement].bg, theme::DIFF_ADDED);
        app.settings.chrome.theme = Some(theme::Preference::Light);
        let light = frame(&mut app, 120, 25);
        theme::with(theme::Palette::Light, || {
            assert_eq!(light[earlier].bg, theme::color(theme::DIFF_REMOVED));
            assert_eq!(light[replacement].bg, theme::color(theme::DIFF_ADDED));
        });
        assert_ne!(dark[replacement].fg, light[replacement].fg);
        press(&mut app, KeyCode::Char(']'));
        let rows = screen(&mut app, 120, 25);
        assert!(has(&rows, "replacement") && has(&rows, "F8 bloc suivant"));
        press(&mut app, KeyCode::F(8));
        let rows = screen(&mut app, 120, 25);
        assert!(!has(&rows, "replacement") && has(&rows, "later hunk"));
    }

    #[test]
    fn a_long_title_still_leaves_the_changed_files_a_row() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let reason = "Linux : confinement partiel (Landlock et seccomp, sans espaces de noms). \
                      Cause : les espaces de noms sont refusés. Perdu : la vue du système de \
                      fichiers, le réseau isolé, les processus isolés et le reste encore";
        app.update(Msg::Reply(
            app::Call::Status,
            Ok(json!({ "sandbox": "landlock", "sandboxReason": reason })),
        ));
        type_text(
            &mut app,
            "ajoute un test qui vérifie le panneau latéral en entier",
        );
        press(&mut app, KeyCode::Enter);
        app.changes = (0..40)
            .map(|at| Change {
                status: "M".into(),
                path: format!("src/fichier{at}.rs"),
                add: 1,
                del: 0,
            })
            .collect();
        let rows = screen(&mut app, 120, 24);
        let at = |text: &str| rows.iter().position(|row| row.contains(text));
        let harness = at("harness ").expect("the foot");
        let heading = at("Changements").expect("the heading of the changed files");
        let listed = at("src/fichier")
            .or(at(" de plus"))
            .expect("a changed file or the counter");
        assert!(heading < listed && listed < harness, "{rows:#?}");
    }

    #[test]
    fn a_three_row_title_gives_up_a_row_to_the_changed_files() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let reason = "Linux : confinement partiel (Landlock et seccomp, sans espaces de noms). \
                      Cause : les espaces de noms sont refusés. Perdu : la vue du système de \
                      fichiers, le réseau isolé, les processus isolés et le reste encore";
        app.update(Msg::Reply(
            app::Call::Status,
            Ok(json!({ "sandbox": "landlock", "sandboxReason": reason })),
        ));
        type_text(
            &mut app,
            "ajoute un test qui vérifie le panneau latéral en entier, avec un titre assez long pour trois lignes",
        );
        press(&mut app, KeyCode::Enter);
        app.changes = (0..40)
            .map(|at| Change {
                status: "M".into(),
                path: format!("src/fichier{at}.rs"),
                add: 1,
                del: 0,
            })
            .collect();
        let rows = screen(&mut app, 120, 24);
        let at = |text: &str| rows.iter().position(|row| row.contains(text));
        let harness = at("harness ").expect("the foot");
        let heading = at("Changements").expect("the heading of the changed files");
        let listed = at("src/fichier")
            .or(at(" de plus"))
            .expect("a changed file or the counter");
        assert!(heading < listed && listed < harness, "{rows:#?}");
    }

    /// The ChatGPT sign-in box open, Codex read signed out; its attempt.
    fn chatgpt_box(app: &mut App) -> u32 {
        app.update(Msg::Reply(
            Call::Engines,
            Ok(json!([{ "id": "codex", "name": "Codex", "accounts": true,
                "provider": "chatgpt" }])),
        ));
        app.editor.set("/connexion".into());
        press(app, KeyCode::Enter);
        press(app, KeyCode::Enter);
        let generation = app.logins["codex"].generation;
        app.update(Msg::Reply(
            Call::Account(0, generation),
            Ok(json!({ "connected": false })),
        ));
        let listed = app.listing_generation;
        app.update(Msg::Reply(Call::Instances(listed), Ok(json!([]))));
        match &app.dialog {
            Some(dialog::Dialog::SignIn(sign_in)) => sign_in.attempt,
            _ => panic!("no sign-in box"),
        }
    }

    /// On Linux, from its opening, the box waits for the code: no browser said, and the
    /// page the harness gives first is no link to click.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_chatgpt_box_waits_for_its_code_without_a_browser() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        let attempt = chatgpt_box(&mut app);
        let rows = screen(&mut app, 100, 30).join("\n");
        assert!(rows.contains("en attente du code de connexion…"), "{rows}");
        assert!(!rows.contains("navigateur"), "{rows}");
        let page = "https://auth.openai.com/codex/device";
        app.update(Msg::Reply(Call::LoginUrl(attempt), Ok(json!(page))));
        let rows = screen(&mut app, 100, 30).join("\n");
        assert!(
            !rows.contains("navigateur") && !rows.contains("ctrl+clic"),
            "{rows}"
        );
        assert!(app.drawn.borrow().links.is_empty());
    }

    #[test]
    fn a_device_code_read_that_fails_keeps_the_code_and_a_sign_in_error_wins() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        let attempt = chatgpt_box(&mut app);
        let code = json!({ "url": "https://auth.openai.com/codex/device", "code": "ABCD-1234" });
        app.update(Msg::Reply(Call::LoginDeviceCode(attempt), Ok(code)));
        // A failed read, then an answer that is no page and code: the code stays.
        app.update(Msg::Reply(
            Call::LoginDeviceCode(attempt),
            Err("délai dépassé".into()),
        ));
        app.update(Msg::Reply(
            Call::LoginDeviceCode(attempt),
            Ok(json!({ "url": 3 })),
        ));
        let rows = screen(&mut app, 100, 30).join("\n");
        assert!(
            rows.contains("  ABCD-1234") && !rows.contains("Code accepté"),
            "{rows}"
        );
        // The code goes, then the sign-in fails: its error, not « Code accepté ».
        app.update(Msg::Reply(
            Call::LoginDeviceCode(attempt),
            Ok(serde_json::Value::Null),
        ));
        app.update(Msg::Reply(
            app::Call::Login(attempt),
            Err("code expiré".into()),
        ));
        let rows = screen(&mut app, 100, 30).join("\n");
        assert!(
            rows.contains("code expiré") && !rows.contains("Code accepté"),
            "{rows}"
        );
    }

    #[test]
    fn a_device_code_sign_in_says_where_to_go_and_the_code_no_browser() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(Msg::Reply(
            Call::Engines,
            Ok(json!([{ "id": "codex", "name": "Codex", "accounts": true,
                "provider": "chatgpt" }])),
        ));
        app.editor.set("/connexion".into());
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        let generation = app.logins["codex"].generation;
        app.update(Msg::Reply(
            Call::Account(0, generation),
            Ok(json!({ "connected": false })),
        ));
        let listed = app.listing_generation;
        app.update(Msg::Reply(Call::Instances(listed), Ok(json!([]))));
        let attempt = match &app.dialog {
            Some(dialog::Dialog::SignIn(sign_in)) => sign_in.attempt,
            _ => panic!("no sign-in box"),
        };
        app.update(Msg::Reply(
            Call::LoginDeviceCode(attempt),
            Ok(json!({ "url": "https://auth.openai.com/codex/device", "code": "ABCD-1234" })),
        ));
        let rows = screen(&mut app, 100, 30).join("\n");
        assert!(
            rows.contains("Ouvre https://auth.openai.com/codex/device et saisis le code"),
            "{rows}"
        );
        assert!(rows.contains("  ABCD-1234"), "{rows}");
        assert!(rows.contains("ctrl+y copie le code"), "{rows}");
        assert!(!rows.contains("navigateur"), "{rows}");
        // Accepted: the code goes, the box says the sign-in goes on.
        app.update(Msg::Reply(
            Call::LoginDeviceCode(attempt),
            Ok(serde_json::Value::Null),
        ));
        let rows = screen(&mut app, 100, 30).join("\n");
        assert!(
            !rows.contains("ABCD-1234") && rows.contains("Code accepté"),
            "{rows}"
        );
    }

    #[test]
    fn the_sidebar_names_the_detached_worktree_and_copies_its_full_path() {
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.task = Some("desk-test".to_owned());
        app.transcript.push(Item::User("test".into()));
        app.update(Msg::Reply(Call::Worktree("desk-test".into()), Ok(json!([
            {"payload": {"worktree": "/fixture/data/worktrees/desk-test", "base": "925cea3d9d3", "branch": "main"}}
        ]))));
        let rows = screen(&mut app, 130, 32);
        assert!(has(&rows, "worktree isolé, détaché"));
        assert!(has(&rows, "main @ 925cea3"));
        crate::i18n::with(crate::i18n::Lang::En, || {
            let rows = screen(&mut app, 130, 32);
            assert!(has(&rows, "isolated worktree, detached"));
        });
        let area = app.drawn.borrow().worktree_path.as_ref().unwrap().0;
        click(&mut app, area.x, area.y);
        assert_eq!(
            app.copy.take().as_deref(),
            Some("/fixture/data/worktrees/desk-test")
        );
    }

    #[test]
    fn a_low_terminal_elides_the_changed_files_rather_than_cover_them() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        let reason = "Linux : confinement partiel (Landlock et seccomp, sans espaces de noms). \
                      Cause : les espaces de noms sont refusés. Perdu : la vue du système de \
                      fichiers, le réseau isolé, les processus isolés et le reste encore";
        app.update(Msg::Reply(
            app::Call::Status,
            Ok(json!({ "sandbox": "landlock", "sandboxReason": reason })),
        ));
        type_text(&mut app, "ajoute un test");
        press(&mut app, KeyCode::Enter);
        app.changes = (0..40)
            .map(|at| Change {
                status: "M".into(),
                path: format!("src/fichier{at}.rs"),
                add: 1,
                del: 0,
            })
            .collect();
        let rows = screen(&mut app, 120, 24);
        let at = |text: &str| rows.iter().position(|row| row.contains(text));
        let harness = at("harness ").expect("the foot");
        // The changed files keep their heading and a row above the foot: a path, or
        // the counter; the reason shrinks to make room, the rest in /doctor.
        let heading = at("Changements").expect("the heading of the changed files");
        let listed = at("src/fichier")
            .or(at(" de plus"))
            .expect("a changed file or the counter");
        assert!(heading < listed && listed < harness, "{rows:#?}");
        if let Some(apply) = at("/appliquer") {
            assert!(apply < harness, "{rows:#?}");
        }
        assert!(at("sandbox landlock (confinement").is_some(), "{rows:#?}");
    }

    #[test]
    fn a_session_shows_the_conversation_the_status_and_the_sidebar() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        type_text(&mut app, "ajoute un test");
        press(&mut app, KeyCode::Enter);
        let task = app.task.clone().unwrap();
        for event in [
            json!({ "type": "status", "taskId": task, "state": "running" }),
            json!({ "type": "entries", "taskId": task, "seq": 1, "entries": [
                { "role": "assistant", "content": [
                    { "type": "text", "text": "Je regarde." },
                    { "type": "tool_use", "id": "t1", "name": "run_code", "input": { "code": "print(1)" } },
                ] },
                { "role": "tool", "content": [
                    { "type": "tool_result", "toolUseId": "t1", "status": "ok", "output": "1" },
                ] },
            ] }),
        ] {
            app.update(Msg::Daemon(Incoming::Event(event)));
        }
        app.changes = vec![Change {
            status: "M".into(),
            path: "src/lib.rs".into(),
            add: 4,
            del: 1,
        }];
        let wide = screen(&mut app, 130, 30);
        assert!(has(&wide, " ajoute un test "), "{wide:#?}");
        assert!(has(&wide, "◆ ChatGPT"), "{wide:#?}");
        assert!(has(&wide, "◆ print(1)"));
        assert!(has(&wide, "ChatGPT travaille"));
        // A blank row parts the status line from the composer.
        let at = wide
            .iter()
            .position(|row| row.contains("ChatGPT travaille"))
            .unwrap();
        assert!(
            !wide[at + 1].contains('─') && wide[at + 2].contains('╭'),
            "{wide:#?}"
        );
        // On its right, as Grok's: the turn's time and `[stop]`.
        assert!(wide[at].contains(" s [arrêt]  │"), "{}", wide[at]);
        // Before a turn shows anything, the status line says what it waits for.
        for (phase, said) in [
            (app::Phase::Preparing, "préparation de la session"),
            (app::Phase::Starting, "démarrage de ChatGPT"),
            (app::Phase::Model, "ChatGPT attend le modèle"),
        ] {
            app.phase = Some(phase);
            let waiting = screen(&mut app, 130, 30);
            assert!(has(&waiting, said), "{waiting:#?}");
            assert!(!has(&waiting, "ChatGPT travaille"));
        }
        // A bar says how far it got: the session ready, the engine starting, the model to
        // come.
        app.phase = Some(app::Phase::Starting);
        let waiting = screen(&mut app, 130, 30);
        assert!(
            has(&waiting, "━━━━━━━━──── démarrage de ChatGPT"),
            "{waiting:#?}"
        );
        let buffer = frame(&mut app, 130, 30);
        let (x, y) = locate(&buffer, "━━━━━━━━────").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::TEXT);
        assert_eq!(buffer[(x + 11, y)].fg, theme::FAINT);
        app.phase = None;
        assert!(has(&wide, "État     en cours"));
        assert!(has(&wide, "M src/lib.rs +4 −1"));
        let buffer = frame(&mut app, 130, 30);
        let (x, y) = locate(&buffer, "+4 −1").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::GREEN);
        assert_eq!(buffer[(x + 3, y)].fg, theme::RED);
        assert!(has(&wide, "/appliquer pour les reporter"));
        // Nothing read from the journal yet: the context is not known.
        let heading = wide
            .iter()
            .position(|row| row.ends_with("Contexte"))
            .unwrap();
        assert!(wide[heading + 1].ends_with("…"), "{wide:#?}");
        assert!(!has(&wide, "restants") && has(&wide, "0,00 $ dépensés"));
        assert!(has(&wide, "Outils utilisés  0"));
        // The turn ends: the journal says what it spent.
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "status", "taskId": task, "state": "idle" }),
        )));
        app.update(Msg::Reply(
            Call::Activity(task.clone()),
            Ok(json!([
                { "kind": "engine.codex.usage", "seq": 5, "payload": { "tokenUsage": {
                    "last": { "totalTokens": 12345 }, "modelContextWindow": 200000 } } },
                { "kind": "budget.usage", "seq": 6, "payload": { "usd": 0.1234 } },
                { "kind": "tool.requested", "seq": 3, "payload": { "name": "run_code" } },
            ])),
        ));
        let after = screen(&mut app, 130, 30);
        assert!(has(&after, "12 345 / 200 k jetons utilisés"), "{after:#?}");
        assert!(after
            .iter()
            .any(|row| row.contains("Contexte ") && row.ends_with("94 % restants")));
        assert!(has(&after, "0,12 $ dépensés"));
        assert!(has(&after, "Outils utilisés  1") && !has(&after, "Tours"));
        crate::i18n::with(crate::i18n::Lang::En, || {
            let english = screen(&mut app, 130, 30);
            assert!(has(&english, "Context") && has(&english, "12,345 / 200k tokens used"));
            assert!(english
                .iter()
                .any(|row| row.contains("Context ") && row.ends_with("94% left")));
            assert!(has(&english, "$0.12 spent"));
            assert!(has(&english, "Tools Used  1"), "{english:#?}");
        });
        // The folder and sidebar toggle stay on the first row. Context moves to the border.
        // Under a blank row, two columns in, as Grok's.
        assert!(
            after[0].trim_end_matches('│').trim().is_empty(),
            "{after:#?}"
        );
        assert!(after[1].starts_with("  /projets/demo"), "{after:#?}");
        assert!(
            after[1].contains("[Panneau]  │") && !after[1].contains("200 k"),
            "{}",
            after[1]
        );
        crate::i18n::with(crate::i18n::Lang::En, || {
            let english = screen(&mut app, 130, 30);
            assert!(
                english[1].contains("[Sidebar]") && !english[1].contains("200k"),
                "{}",
                english[1]
            );
        });
        // Without the sidebar, the context is still on the composer.
        let narrow = screen(&mut app, 80, 30);
        assert!(has(&narrow, "◆ print(1)") && !has(&narrow, "Changements"));
        assert!(
            narrow[1].ends_with("[Panneau]") && !narrow[1].contains("200 k"),
            "{}",
            narrow[1]
        );
        assert!(has(&narrow, "╰─ Contexte 12 k / 200 k · 94 % restants"));
        assert!(screen(&mut app, 34, 30)[1].ends_with("[Panneau]"));
        // Too narrow for both: the folder keeps the row.
        let tight = screen(&mut app, 24, 30);
        assert_eq!(tight[1], "  /projets/demo");
    }

    #[test]
    fn the_status_line_names_the_step_running_and_stop_stops_the_turn() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.settings.chrome.status_line = Some(vec![chrome::StatusItem::Context]);
        app.settings.chrome.composer_context = Some(false);
        app.update(engines());
        type_text(&mut app, "lance les tests");
        press(&mut app, KeyCode::Enter);
        let task = app.task.clone().unwrap();
        app.phase = None;
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "entries", "taskId": task,
            "seq": 1, "entries": [{ "role": "assistant", "content": [
                { "type": "tool_use", "id": "t1", "name": "run_code",
                  "input": { "code": "!cargo test" } },
            ] }] }),
        )));
        // What the engine reported it sent since the turn began.
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "activity", "taskId": task,
            "seq": 4, "kind": "engine.codex.usage", "payload": { "tokenUsage": {
                "last": { "totalTokens":64000, "outputTokens": 2860 }, "modelContextWindow":256000 } } }),
        )));
        let running = screen(&mut app, 100, 24);
        let at = running
            .iter()
            .position(|row| row.contains("python en cours"))
            .unwrap_or_else(|| panic!("{running:#?}"));
        assert!(running[at].contains("cargo test 0,0 s"), "{}", running[at]);
        assert!(
            running[at].contains("Contexte 75 % restants"),
            "{}",
            running[at]
        );
        assert!(screen(&mut app, 109, 24)[at].contains("Contexte 64 k / 256 k · 75 % restants"));
        assert!(
            running[at].ends_with(" s ⇣2,86 k [arrêt]"),
            "{}",
            running[at]
        );
        crate::i18n::with(crate::i18n::Lang::En, || {
            let english = screen(&mut app, 100, 24);
            // The transcript names the step too; the status line is the one with `[stop]`.
            let row = english
                .iter()
                .find(|row| row.contains("Running python") && row.contains("[stop]"));
            assert!(
                row.is_some_and(|row| row.ends_with("s ⇣2.86k [stop]")),
                "{english:#?}"
            );
            assert!(
                has(&english, "Esc:interrupt  │  Ctrl+o:tools"),
                "{english:#?}"
            );
        });
        // A click on `[stop]` stops the turn, as esc does.
        tap(&mut app, running[at].chars().count() as u16 - 2, at as u16);
        assert!(!app.busy);
        assert!(app
            .sent
            .borrow()
            .iter()
            .any(|(method, _)| *method == "harness_stop"));
    }

    #[test]
    fn configured_keys_drive_commands_editing_and_on_screen_hints() {
        let (tx, _) = channel();
        let mut settings = settings();
        for (action, chord) in [
            ("commands", "f2"),
            ("submit", "f4"),
            ("undo", "f6"),
            ("clear_draft", ""),
        ] {
            settings.chrome.keys.insert(
                action.to_owned(),
                keymap::override_key(action, chord).unwrap(),
            );
        }
        let mut app = App::new(None, tx, settings);
        let home = screen(&mut app, 100, 25);
        assert!(has(&home, "F2:commandes"), "{home:#?}");
        let send = home.iter().find(|row| row.contains("Envoyer")).unwrap();
        assert!(send.trim_end_matches(['│', ' ']).ends_with("F4"), "{send}");
        let ctrl = |app: &mut App, ch| {
            app.update(Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::CONTROL,
            ))));
        };
        ctrl(&mut app, 'p');
        assert!(app.dialog.is_none());
        press(&mut app, KeyCode::F(2));
        assert!(matches!(app.dialog, Some(dialog::Dialog::Picker(_))));
        press(&mut app, KeyCode::Esc);
        type_text(&mut app, "brouillon");
        ctrl(&mut app, 'u');
        assert_eq!(app.editor.text(), "brouillon");
        press(&mut app, KeyCode::F(6));
        assert!(app.editor.is_empty());
        type_text(&mut app, "/help");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.dialog, Some(dialog::Dialog::Picker(_))));
        press(&mut app, KeyCode::F(4));
        assert!(matches!(app.dialog, Some(dialog::Dialog::Help(_))));
        // The help searches its keys: the configured one, and the one left unbound.
        type_text(&mut app, "/(undo)");
        let help = screen(&mut app, 100, 60);
        assert!(help
            .iter()
            .any(|row| row.contains("F6") && row.contains("Annuler la saisie")));
        press(&mut app, KeyCode::Esc);
        type_text(&mut app, "/clear_draft");
        let help = screen(&mut app, 100, 60);
        assert!(help
            .iter()
            .any(|row| row.contains("sans raccourci") && row.contains("Effacer la saisie")));
    }

    #[test]
    fn review_and_file_ranges_follow_configured_keys_in_the_light_theme() {
        let mut settings = settings();
        settings.chrome.theme = Some(theme::Preference::Light);
        settings.chrome.reduced_motion = Some(true);
        for (action, chord) in [
            ("review", "f6"),
            ("file_range", "f7"),
            ("submit", "f8"),
            ("cancel", "f9"),
        ] {
            settings.chrome.keys.insert(
                action.to_owned(),
                keymap::override_key(action, chord).unwrap(),
            );
        }
        let mut app = App::new(None, channel().0, settings);
        press(&mut app, KeyCode::F(6));
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::F(8));
        let review = screen(&mut app, 100, 25);
        assert!(has(&review, "Consignes personnalisées"));
        assert!(has(&review, "F8 lancer la revue") && has(&review, "F9 retour"));
        app.update(Msg::Tick);
        assert_eq!(screen(&mut app, 100, 25), review);
        press(&mut app, KeyCode::F(9));
        press(&mut app, KeyCode::F(9));
        assert!(app.dialog.is_none());

        press(&mut app, KeyCode::F(7));
        assert!(app.editor.is_empty());
        type_text(&mut app, "Lire @");
        app.update(Msg::Reply(
            app::Call::Files(app.settings.folder.clone(), String::new()),
            Ok(json!(["notes.md"])),
        ));
        press(&mut app, KeyCode::F(8));
        press(&mut app, KeyCode::F(7));
        type_text(&mut app, "10-20");
        assert_eq!(app.editor.text(), "Lire @notes.md#10-20");
    }

    #[test]
    fn the_theme_picker_recolours_the_transcript_and_reduced_motion_shows_the_delta_at_once() {
        let (tx, _) = channel();
        let mut settings = settings();
        settings.chrome.reduced_motion = Some(true);
        let mut app = App::new(None, tx, settings);
        app.task = Some("session".into());
        app.transcript.push(Item::User("message à colorer".into()));
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "delta", "taskId": "session", "kind": "text",
            "text": "texte reçu sans animation\n\n```rust\nfn main() {}\n```"
        }))));
        assert!(!app.revealing());
        let dark = frame(&mut app, 100, 25);
        let (x, y) = locate(&dark, "message à colorer").unwrap();
        assert_eq!(dark[(x, y)].bg, theme::SURFACE);
        assert!(locate(&dark, "texte reçu sans animation").is_some());
        type_text(&mut app, "/theme");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.palette(), theme::Palette::Light);
        let light = frame(&mut app, 100, 25);
        assert_eq!(
            light[(x, y)].bg,
            theme::with(theme::Palette::Light, || theme::color(theme::SURFACE))
        );
        assert_ne!(light[(x, y)].fg, dark[(x, y)].fg);
    }

    #[test]
    fn the_sidebar_preference_survives_launch_and_the_narrow_overlay_preserves_the_draft() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("last.json");
        let session = || {
            let (tx, _) = channel();
            let mut app = App::new(
                None,
                tx,
                Settings {
                    last: Some(path.clone()),
                    ..settings()
                },
            );
            app.transcript.push(Item::User("salut".into()));
            app
        };
        let mut app = session();
        let toggle = |app: &mut App| {
            app.update(Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Char('b'),
                KeyModifiers::CONTROL,
            ))));
        };
        assert!(has(&screen(&mut app, 120, 25), "Contexte"));
        toggle(&mut app);
        assert!(!has(&screen(&mut app, 120, 25), "Contexte"));
        let mut next = session();
        assert!(!has(&screen(&mut next, 120, 25), "Contexte"));
        type_text(&mut next, "brouillon");
        assert!(!has(&screen(&mut next, 80, 25), "Contexte"));
        toggle(&mut next);
        assert!(has(&screen(&mut next, 80, 25), "Contexte"));
        press(&mut next, KeyCode::Esc);
        assert!(!has(&screen(&mut next, 80, 25), "Contexte"));
        assert_eq!(next.editor.text(), "brouillon");
        assert!(!has(&screen(&mut next, 120, 25), "Contexte"));
    }

    #[test]
    fn full_card_details_are_capability_gated_and_keep_the_answer_selected() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.transcript.push(Item::User("salut".into()));
        let input = "print(1)\n".repeat(8) + "print(9)";
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "card", "card": { "id": "c1", "input": { "code": input } }
        }))));
        assert!(!has(&screen(&mut app, 100, 30), "détails complets"));
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "cardPayloadProtocol": 1 })),
        ));
        assert!(app
            .sent
            .borrow()
            .iter()
            .any(|(method, params)| *method == "harness_card_payload" && params["cardId"] == "c1"));
        let preview = screen(&mut app, 100, 30);
        assert!(has(&preview, "ctrl+f détails complets"));
        assert!(!has(&preview, "print(9)"));
        press(&mut app, KeyCode::Right);
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL,
        ))));
        app.update(Msg::Reply(
            Call::CardPayload("c1".into()),
            Ok(json!({
                "payload": json!({ "code": input }).to_string(), "truncated": true
            })),
        ));
        let details = screen(&mut app, 100, 30);
        assert!(has(&details, "Contenu tronqué"));
        assert!(has(&details, "print(9)"));
        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
        assert_eq!(app.card_selected, 1);
        assert_eq!(app.cards.len(), 1);
    }

    #[test]
    fn a_shell_card_asks_its_summary_and_shows_its_command_highlighted() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.transcript.push(Item::User("salut".into()));
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "card", "card": {
                "id": "c1", "name": "Bash", "summary": "Lancer pytest",
                "input": { "command": "python3 -c 'import calc'\npytest -q" },
            }
        }))));
        let rows = screen(&mut app, 100, 30);
        assert!(has(&rows, "┃  ›  Lancer pytest"), "{rows:#?}");
        // The command alone, as Grok's: no JSON, its first line behind │, the next behind ┆.
        assert!(has(&rows, "┃  │ python3 -c 'import calc'"), "{rows:#?}");
        assert!(has(&rows, "┃  ┆ pytest -q"), "{rows:#?}");
        assert!(
            !has(&rows, "{\"command\"") && !has(&rows, "Bash ·"),
            "{rows:#?}"
        );
        // One blank row under the answers, then the footer.
        let deny = rows.iter().position(|row| row.contains("(n)")).unwrap();
        assert_eq!(rows[deny + 1].trim(), "┃");
        assert!(rows[deny + 2].is_empty(), "{rows:#?}");
        assert!(rows[deny + 3].trim().starts_with("1–2:"), "{rows:#?}");
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "│ python3").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::HINT);
        assert_eq!(buffer[(x + 2, y)].fg, theme::BLUE);
        assert_eq!(buffer[(x + 2, y)].bg, theme::SURFACE);
        // A refusal not chosen is all HINT, as Grok's `No, reject`.
        let (x, y) = locate(&buffer, "Refuser (n)").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::HINT);
        let (x, y) = locate(&buffer, "Autoriser (o)").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::STRONG);
        // A string array is the same command, its words joined.
        let words = json!({ "command": ["ls", "-la"] });
        let (command, language) = view::card_input(&words);
        assert_eq!((command.as_str(), language), ("ls -la", "sh"));

        let host = json!({
            "argv": ["/usr/bin/ls", "-l", "two words", "a'b", ""],
            "cwd": "/fixture", "reason": "Inspect the project"
        });
        let (command, language) = view::card_input(&host);
        assert_eq!(
            (command.as_str(), language),
            ("/usr/bin/ls -l 'two words' 'a'\\''b' ''", "sh")
        );
        app.cards.clear();
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "card", "card": {
                "id": "c2", "name": "command.once", "kind": "host_call", "input": host
            }
        }))));
        let rows = screen(&mut app, 100, 30);
        assert!(has(&rows, "Dossier : /fixture"));
        assert!(has(&rows, "Motif : Inspect the project"));
    }

    #[test]
    fn a_write_card_shows_the_numbered_patch_with_the_rest_in_details() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.transcript.push(Item::User("salut".into()));
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({
                "cardPayloadProtocol": 1, "cardWriteDiffProtocol": 1
            })),
        ));
        let input = json!({ "path": "notes.txt", "text": "nouveau\n" });
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "card", "card": { "id": "c1", "input": input }
        }))));
        let diff = "--- before\n+++ after\n@@ -12,1 +12,8 @@\n-ancien\n+nouveau\n".to_owned()
            + &"+autre\n".repeat(6)
            + "+dernière ligne";
        app.update(Msg::Reply(
            Call::CardPayload("c1".into()),
            Ok(json!({
                "payload": input.to_string(), "truncated": false,
                "writeDiff": { "status": "text", "diff": diff, "truncated": false }
            })),
        ));
        let preview = screen(&mut app, 100, 30);
        assert!(has(&preview, "Destination : notes.txt"));
        // As the conversation draws an edit: no headers, the line numbers instead of signs.
        assert!(has(&preview, "12     ancien"), "{preview:?}");
        assert!(has(&preview, "   12  nouveau"), "{preview:?}");
        for header in ["--- before", "+++ after", "@@"] {
            assert!(!has(&preview, header), "{header}: {preview:?}");
        }
        assert!(!has(&preview, "dernière ligne"));
        // An added line on its background to the card's right edge, its number green.
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "12  nouveau").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::GREEN);
        let last_of = |bg| {
            (0..100u16)
                .rev()
                .find(|&x| buffer[(x, y)].bg == bg)
                .unwrap()
        };
        // Two columns of the card's surface after it, as Grok's.
        assert_eq!(last_of(theme::DIFF_ADDED) + 2, last_of(theme::SURFACE));
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL,
        ))));
        assert!(has(&screen(&mut app, 100, 30), "19  dernière ligne"));
        press(&mut app, KeyCode::Esc);
        for (status, label) in [
            ("binary", "Fichier binaire"),
            ("unavailable", "Diff indisponible"),
        ] {
            app.update(Msg::Reply(Call::CardPayload("c1".into()), Ok(json!({
                "payload": input.to_string(), "truncated": false, "writeDiff": { "status": status }
            }))));
            assert!(has(&screen(&mut app, 100, 30), label));
        }
    }

    #[test]
    fn denial_note_can_be_cancelled_or_submitted_without_losing_a_refused_answer() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.transcript.push(Item::User("salut".into()));
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "denialNoteProtocol": 1 })),
        ));
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "card", "card": { "id": "c1", "input": {} }
        }))));
        let note_key = || {
            Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Char('n'),
                KeyModifiers::CONTROL,
            )))
        };
        assert!(has(
            &screen(&mut app, 100, 30),
            "Ctrl+n:refuser avec une note"
        ));
        app.update(note_key());
        assert!(has(&screen(&mut app, 100, 30), "Dis au modèle pourquoi"));
        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
        assert_eq!(app.cards.len(), 1);
        app.update(note_key());
        type_text(&mut app, "Utilise un fichier temporaire.");
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_answer",
                json!({
                    "cardId": "c1", "decision": "deny", "scope": "once", "note": "Utilise un fichier temporaire."
                })
            )
        );
        app.update(Msg::Reply(
            Call::CardAnswer("c1".into()),
            Err("Carte encore en attente".into()),
        ));
        assert!(has(&screen(&mut app, 100, 30), "Carte encore en attente"));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_answer",
                json!({
                    "cardId": "c1", "decision": "deny", "scope": "once"
                })
            )
        );
    }

    #[test]
    fn project_grants_name_the_tool_and_revocation_uses_the_canonical_project() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.transcript.push(Item::User("salut".into()));
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({
                "cardPayloadProtocol": 1, "projectRuleProtocol": 1
            })),
        ));
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "card", "card": { "id": "c1", "input": {} }
        }))));
        app.update(Msg::Reply(
            Call::CardPayload("c1".into()),
            Ok(json!({
                "payload": "{}", "truncated": false,
                "projectRule": { "tool": "read", "server": "docs", "endpointSha256": "digest" }
            })),
        ));
        let card = screen(&mut app, 100, 30);
        assert!(has(
            &card,
            "┃  3 (○) Toujours pour ce projet : read sur docs (p)"
        ));
        assert!(has(
            &card,
            "1–3:répondre  │  Tab:option suivante  │  p:ce projet"
        ));
        // A digit past the answers chooses nothing; the rule's own digit saves it.
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.cards.len(), 1);
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_answer",
                json!({
                    "cardId": "c1", "decision": "allow", "scope": "project"
                })
            )
        );
        app.update(Msg::Reply(Call::CardAnswer("c1".into()), Ok(json!(null))));
        type_text(&mut app, "/regles");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.sent.borrow().last().unwrap().0, "harness_project_trust");
        app.update(Msg::Reply(
            Call::RulesProject(1),
            Ok(json!({"project": "/canonical/project"})),
        ));
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_project_rules",
                json!({
                    "project": "/canonical/project"
                })
            )
        );
        app.update(Msg::Reply(
            Call::Rules(1, "/canonical/project".into()),
            Ok(json!([
                { "id": "r1", "tool": "read", "server": "docs", "endpointSha256": "digest" }
            ])),
        ));
        press(&mut app, KeyCode::Enter);
        assert!(has(
            &screen(&mut app, 100, 30),
            "Révoquer la règle du projet ?"
        ));
        assert!(has(&screen(&mut app, 100, 30), "read sur docs"));
        assert_eq!(app.sent.borrow().last().unwrap().0, "harness_project_rules");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_project_rule_revoke",
                json!({
                    "project": "/canonical/project", "ruleId": "r1"
                })
            )
        );
        app.update(Msg::Reply(
            Call::RuleRevoked(1, "r1".into()),
            Ok(json!(true)),
        ));
        assert!(has(&screen(&mut app, 100, 30), "aucune règle de projet"));
    }

    /// A shell command run after a message that went to the top: its step goes to the top
    /// in turn, its output under it, instead of past the bottom behind `new activity`.
    #[test]
    fn a_shell_command_after_a_snapped_message_shows_its_output() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "userShellProtocol": 1 })),
        ));
        app.task = Some("desk-test".to_owned());
        app.transcript.push(Item::User("réponds".into()));
        app.reading.snap = Some(app.transcript.items.len() - 1);
        // An answer shorter than the page: the prompt holds the top (a longer one is followed, #192).
        let answer: Vec<String> = (1..=5).map(|n| format!("ligne {n}")).collect();
        app.transcript
            .entries(&json!([{ "role": "assistant", "content": [
            { "type": "text", "text": answer.join("\n\n") },
        ] }]));
        screen(&mut app, 100, 30);
        assert!(app.reading.snapped);
        type_text(&mut app, "!printf SHELL_OUT");
        press(&mut app, KeyCode::Enter);
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "entries", "taskId": "desk-test", "entries": [
                { "role": "user", "content": [{ "type": "tool_use", "id": "user-shell-1",
                  "name": "user_shell", "input": { "command": "printf SHELL_OUT" }, "executor": "harness" }] },
                { "role": "tool", "content": [{ "type": "tool_result", "toolUseId": "user-shell-1",
                  "status": "ok", "output": "SHELL_OUT" }] }
            ]
        }))));
        app.update(Msg::Reply(
            Call::UserShell("desk-test".into()),
            Ok(json!({ "status": "ok", "output": "SHELL_OUT", "error": null, "exitCode": 0 })),
        ));
        let view = screen(&mut app, 100, 30);
        assert!(has(&view, "SHELL_OUT"), "{view:#?}");
        assert!(!has(&view, "nouvelle activité"), "{view:#?}");
    }

    #[test]
    fn shell_mode_sends_literal_commands_and_displays_only_projected_output() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.task = Some("desk-test".to_owned());
        press(&mut app, KeyCode::Char('!'));
        assert_eq!(app.editor.text(), "!");
        press(&mut app, KeyCode::Backspace);
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "userShellProtocol": 1 })),
        ));
        press(&mut app, KeyCode::Char('!'));
        assert!(has(&screen(&mut app, 100, 30), "! Shell"));
        press(&mut app, KeyCode::Backspace);
        assert!(!app.shell_mode);
        type_text(&mut app, "!printf $SHELL");
        app.busy = true;
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_user_shell",
                json!({
                    "taskId": "desk-test", "command": "printf $SHELL"
                })
            )
        );
        app.update(Msg::Reply(
            Call::UserShell("desk-test".into()),
            Err("Attends la fin du tour.".into()),
        ));
        assert_eq!(app.flash_text(), Some("Attends la fin du tour."));
        assert_eq!(app.editor.text(), "printf $SHELL");
        app.busy = false;
        press(&mut app, KeyCode::Enter);
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "entries", "taskId": "desk-test", "entries": [
                { "role": "user", "content": [{ "type": "tool_use", "id": "user-shell-3",
                  "name": "user_shell", "input": { "command": "printf $SHELL" }, "executor": "harness" }] },
                { "role": "tool", "content": [{ "type": "tool_result", "toolUseId": "user-shell-3",
                  "status": "ok", "output": "/bin/sh" }] }
            ]
        }))));
        app.update(Msg::Reply(
            Call::UserShell("desk-test".into()),
            Ok(json!({
                "status": "ok", "output": "/bin/sh", "error": null, "exitCode": 0
            })),
        ));
        let view = screen(&mut app, 100, 30);
        assert!(has(&view, "/bin/sh"), "{view:?}");
        assert!(!app.shell_mode && app.editor.is_empty());
        assert_eq!(
            app.transcript
                .items
                .iter()
                .filter(|item| matches!(item, Item::Tool(_)))
                .count(),
            1
        );
        assert_eq!(app.turns, 0);
    }

    #[test]
    fn only_the_confirmed_running_subagent_receives_the_stop_request() {
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.task = Some("desk-test".to_owned());
        app.busy = true;
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "agentInterruptProtocol": 1 })),
        ));
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "entries", "taskId": "desk-test", "seq": 25, "entries": [
                { "role": "system", "turn": 7, "content": [{ "type": "agent", "step": "started",
                  "agentId": "a1", "title": "Lecture", "engine": "codex" }] },
                { "role": "system", "turn": 7, "content": [{ "type": "agent", "step": "started",
                  "agentId": "a2", "title": "Analyse", "engine": "codex" }] }
            ]
        }))));
        type_text(&mut app, "/agents");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Down);
        assert!(has(&screen(&mut app, 100, 30), "Ctrl+x arrêter"));
        let stop = || {
            Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::CONTROL,
            )))
        };
        app.update(stop());
        assert!(has(&screen(&mut app, 100, 30), "Arrêter Analyse"));
        press(&mut app, KeyCode::Esc);
        assert!(!app
            .sent
            .borrow()
            .iter()
            .any(|(method, _)| *method == "harness_interrupt_agent"));
        app.update(stop());
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.sent.borrow().last().unwrap(),
            &(
                "harness_interrupt_agent",
                json!({
                    "taskId": "desk-test", "expectedTurn": 7, "agentId": "a2"
                })
            )
        );
        app.update(Msg::Reply(
            Call::AgentInterrupted("desk-test".into()),
            Ok(json!({
                "status": "interrupted", "reason": null
            })),
        ));
        assert_eq!(app.flash_text(), Some("Arrêt demandé."));
        assert!(app.agent_interrupt_target("a2").is_some());
        app.update(Msg::Daemon(Incoming::Event(json!({
            "type": "entries", "taskId": "desk-test", "seq": 26, "entries": [
                { "role": "system", "turn": 7, "content": [{ "type": "agent", "step": "finished",
                  "agentId": "a2", "title": "Analyse", "engine": "codex", "ok": false }] }
            ]
        }))));
        assert!(app.agent_interrupt_target("a2").is_none());
        assert!(app.agent_interrupt_target("a1").is_some());
        assert!(app.busy);
    }

    #[test]
    fn codex_projected_checklists_fill_and_clear_the_shared_task_list() {
        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.task = Some("desk-test".to_owned());
        let update = |seq: u64, todos: serde_json::Value| {
            let id = format!("codex-todo-{seq}");
            Msg::Daemon(Incoming::Event(json!({
                "type": "entries", "taskId": "desk-test", "seq": seq, "entries": [
                    { "role": "assistant", "turn": 4, "content": [{ "type": "tool_use", "id": id,
                      "name": "TodoWrite", "input": { "todos": todos }, "executor": "engine" }] },
                    { "role": "tool", "turn": 4, "content": [{ "type": "tool_result", "toolUseId": id, "status": "ok" }] }
                ]
            })))
        };
        let todos = json!([
            { "content": "Lire", "activeForm": "Lecture", "status": "completed" },
            { "content": "Vérifier", "activeForm": "Vérification en cours", "status": "in_progress" },
            { "content": "Rendre", "activeForm": "Rendu", "status": "pending" }
        ]);
        app.update(update(30, todos.clone()));
        assert!(app.transcript.todos.is_empty());
        app.update(Msg::Reply(
            Call::Status,
            Ok(json!({ "codexChecklistProtocol": 1 })),
        ));
        app.update(update(31, todos.clone()));
        let view = screen(&mut app, 130, 32);
        assert!(has(&view, "Tâches  1/3"), "{view:?}");
        assert!(has(&view, "◆ tâches 1/3"), "{view:?}");
        assert!(has(&view, "Vérification en cours"));
        assert!(has(&view, "Rendre"));
        app.update(update(32, json!([])));
        assert!(app.transcript.todos.is_empty());
        app.update(update(31, todos));
        assert!(app.transcript.todos.is_empty());
        assert!(!has(&screen(&mut app, 130, 32), "Tâches  1/3"));
    }

    #[test]
    fn a_card_takes_the_place_of_the_input_and_the_palette_opens_over_the_screen() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.transcript.push(Item::User("salut".into()));
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "card", "card": {
            "id": "c1", "name": "run_code", "summary": "Exécuter 1 ligne de Python",
            "input": { "code": "print(1)" }, "groupable": true,
        } }),
        )));
        let screen_with_card = screen(&mut app, 100, 30);
        // Its summary is its question, as Grok's; the tool's name is the step's.
        assert!(
            has(&screen_with_card, "›  Exécuter 1 ligne de Python"),
            "{screen_with_card:#?}"
        );
        assert!(!has(&screen_with_card, "run_code ·"));
        // The answers the daemon offers, as radios numbered from 1, the first chosen.
        for row in [
            "┃  1 (●) Autoriser (o)",
            "┃  2 (○) Tout le tour (t)",
            "┃  3 (○) Toute la tâche (T)",
            "┃  4 (○) Refuser (n)",
            "┃  │ print(1)",
        ] {
            assert!(has(&screen_with_card, row), "{row}: {screen_with_card:#?}");
        }
        assert!(!has(&screen_with_card, "Demande quelque chose…"));
        assert_eq!(
            footer_row(&screen_with_card).trim(),
            "1–4:répondre  │  Tab:option suivante  │  Échap:refuser"
        );
        press(&mut app, KeyCode::Char('n'));
        app.acknowledge_card();
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL,
        ))));
        type_text(&mut app, "mot");
        let palette = screen(&mut app, 100, 30);
        assert!(
            has(&palette, "┌─ Commandes ─") && has(&palette, "│   chercher : mot"),
            "{palette:#?}"
        );
        assert!(has(&palette, "◆ Changer de moteur") && !has(&palette, "Quitter"));
        assert!(has(
            &palette,
            "↑/↓ naviguer  |  Entrée choisir  |  Échap fermer"
        ));
        // A slash typed in the input opens the commands as a menu against it, above: the
        // slash stays in the input, and the conversation is not covered by a dialog.
        press(&mut app, KeyCode::Esc);
        type_text(&mut app, "/mo");
        let menu = screen(&mut app, 100, 30);
        let at = |text: &str| menu.iter().position(|row| row.contains(text)).unwrap();
        assert!(has(&menu, "│ ❯ /mo"), "{menu:#?}");
        // Between two rules, the count of matches on the first, each argument hinted.
        assert!(
            has(&menu, "/engine [moteur]   Changer de moteur"),
            "{menu:#?}"
        );
        assert!(
            has(&menu, "❯ /model [modèle]    Changer de modèle"),
            "{menu:#?}"
        );
        assert!(menu[at("❯ /model") - 1].ends_with("─3─"), "{menu:#?}");
        assert!(
            at("❯ /model") < at("│ ❯ /mo ") && !has(&menu, "/mode [mode]"),
            "{menu:#?}"
        );
        // The footer says the menu's keys.
        assert_eq!(
            footer_row(&menu).trim(),
            "↑↓:déplacer  │  Tab:compléter  │  Entrée:choisir  │  Échap:fermer"
        );
        assert!(
            !has(&menu, "Commandes") && !has(&menu, "filtrer"),
            "{menu:#?}"
        );
        assert!(has(&menu, "❯ salut"), "{menu:#?}");
    }

    /// The frame `app` draws on a terminal `columns` × `rows`.
    fn frame(app: &mut App, columns: u16, rows: u16) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
        terminal.draw(|frame| view::draw(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    /// Where `text` is in `buffer`: its first cell.
    fn locate(buffer: &ratatui::buffer::Buffer, text: &str) -> Option<(u16, u16)> {
        let area = buffer.area;
        (0..area.height).find_map(|y| {
            let cells: Vec<&str> = (0..area.width).map(|x| buffer[(x, y)].symbol()).collect();
            let row: String = cells.concat();
            let at = row.find(text)?;
            // The column of the cell, not the byte.
            let column = row[..at].chars().count();
            Some((column as u16, y))
        })
    }

    /// A press and a release of the left button on the same cell.
    fn tap(app: &mut App, column: u16, row: u16) {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};
        mouse(app, MouseEventKind::Down(MouseButton::Left), column, row);
        mouse(app, MouseEventKind::Up(MouseButton::Left), column, row);
    }

    /// A session of `engine` whose turn reasoned, ran a tool and answered.
    fn a_turn(engine: (&str, &str)) -> App {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(Msg::Reply(
            Call::Engines,
            Ok(json!([{ "id": engine.0, "name": engine.1 }])),
        ));
        type_text(&mut app, "vérifie");
        press(&mut app, KeyCode::Enter);
        let task = app.task.clone().unwrap();
        for event in [
            json!({ "type": "status", "taskId": task, "state": "running" }),
            json!({ "type": "delta", "taskId": task, "kind": "reasoning", "text": "Je lis d'abord.\nPuis je teste." }),
            json!({ "type": "entries", "taskId": task, "entries": [
                { "role": "assistant", "content": [
                    { "type": "reasoning", "text": "Je lis d'abord.\nPuis je teste." },
                    { "type": "tool_use", "id": "t1", "name": "run_code", "input": { "code": "print(40 + 2)" } },
                ] },
                { "role": "tool", "content": [
                    { "type": "tool_result", "toolUseId": "t1", "status": "ok", "output": "42" },
                ] },
                { "role": "assistant", "content": [{ "type": "text", "text": "C'est 42." }] },
            ] }),
            json!({ "type": "status", "taskId": task, "state": "idle" }),
        ] {
            app.update(Msg::Daemon(Incoming::Event(event)));
        }
        app
    }

    /// The rows of the frame's corners in column `x`, by glyph, in `FOCUS`.
    fn frame_marks(buffer: &ratatui::buffer::Buffer, x: u16) -> Vec<(u16, String)> {
        (0..buffer.area.height)
            .filter(|&y| buffer[(x, y)].fg == theme::FOCUS)
            .filter(|&y| ["┌", "┐", "└", "┘", "│"].contains(&buffer[(x, y)].symbol()))
            .map(|y| (y, buffer[(x, y)].symbol().to_owned()))
            .collect()
    }

    #[test]
    fn tab_focuses_the_conversation_item_by_item_inside_a_frame() {
        let mut app = a_turn(("codex", "Codex"));
        let footer = |app: &mut App| footer_row(&screen(app, 100, 30)).trim().to_owned();
        screen(&mut app, 100, 30);
        assert!(!app.composer_idle);
        press(&mut app, KeyCode::Tab);
        // The last item on screen, the answer, framed one column outside the conversation:
        // columns 1 and 98, as Grok's.
        let answer = app
            .transcript
            .items
            .iter()
            .rposition(|item| matches!(item, Item::Assistant { .. }))
            .unwrap();
        assert_eq!(app.focused, Some(transcript::Target::Item(answer)));
        assert!(app.composer_idle);
        let buffer = frame(&mut app, 100, 30);
        let (_, y) = locate(&buffer, "C'est 42.").unwrap();
        let left = frame_marks(&buffer, 1);
        assert_eq!(left.first(), Some(&(y - 1, "┌".to_owned())), "{left:?}");
        assert!(left.contains(&(y, "│".to_owned())), "{left:?}");
        assert_eq!(left.last().map(|mark| mark.1.as_str()), Some("└"));
        let right = frame_marks(&buffer, 98);
        assert_eq!(right.first(), Some(&(y - 1, "┐".to_owned())), "{right:?}");
        assert_eq!(right.last().map(|mark| mark.1.as_str()), Some("┘"));
        // The composer dims, and the footer says the keys of the focus.
        let (x, prompt) = locate(&buffer, "❯ Demande").unwrap();
        assert_eq!(buffer[(x, prompt)].fg, theme::FOCUS);
        assert_eq!(
            footer(&mut app),
            "Espace:saisie  │  Entrée:ouvrir  │  Ctrl+l:citer  │  ↑↓:déplacer  │  Ctrl+o:outils"
        );
        // Up goes to the step, then to the reasoning; `j` comes back down.
        press(&mut app, KeyCode::Up);
        let step = app
            .transcript
            .items
            .iter()
            .position(|item| matches!(item, Item::Tool(_)))
            .unwrap();
        assert_eq!(app.focused, Some(transcript::Target::Item(step)));
        let buffer = frame(&mut app, 100, 30);
        let (_, y) = locate(&buffer, "◆ print(40 + 2)").unwrap();
        assert!(frame_marks(&buffer, 1).contains(&(y, "│".to_owned())));
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.focused, Some(transcript::Target::Item(0)));
        // The first stays the first.
        press(&mut app, KeyCode::Up);
        assert_eq!(app.focused, Some(transcript::Target::Item(0)));
        press(&mut app, KeyCode::Char('j'));
        assert_ne!(app.focused, Some(transcript::Target::Item(0)));
        // Enter on a step opens it, as ctrl+o does for one; again closes it.
        app.focused = Some(transcript::Target::Item(step));
        let closed = screen(&mut app, 100, 30);
        press(&mut app, KeyCode::Enter);
        let opened = screen(&mut app, 100, 30);
        let rows = |shown: &[String]| shown.iter().filter(|row| !row.trim().is_empty()).count();
        assert!(rows(&opened) > rows(&closed), "{opened:#?}");
        press(&mut app, KeyCode::Enter);
        assert_eq!(screen(&mut app, 100, 30), closed);
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert_eq!(
                footer(&mut app),
                "Space:prompt  │  Enter:open  │  Ctrl+l:quote  │  ↑↓:move  │  Ctrl+o:tools"
            );
        });
        // Space gives the focus back; the frame goes.
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.focused, None);
        assert!(!app.composer_idle);
        assert!(frame_marks(&frame(&mut app, 100, 30), 1).is_empty());
        // Esc too, Tab again, and text typed goes to the composer.
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.focused, None);
        press(&mut app, KeyCode::Tab);
        assert!(app.focused.is_some());
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focused, None);
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "s");
        assert_eq!((app.focused, app.editor.text()), (None, "s"));
        // With a draft, Tab is not the focus.
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focused, None);
    }

    #[test]
    fn the_focus_key_can_be_moved_and_tab_still_completes_a_menu() {
        let (tx, _rx) = channel();
        let mut settings = settings();
        settings.chrome.keys.insert(
            "focus_conversation".into(),
            keymap::override_key("focus_conversation", "f6").unwrap(),
        );
        let mut app = App::new(None, tx, settings);
        app.update(engines());
        app.task = Some("desk".into());
        app.transcript.push(Item::User("salut".into()));
        screen(&mut app, 100, 30);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focused, None);
        press(&mut app, KeyCode::F(6));
        assert_eq!(app.focused, Some(transcript::Target::Item(0)));
        press(&mut app, KeyCode::Esc);
        // A `/` menu open: Tab completes the command, as before.
        type_text(&mut app, "/aid");
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focused, None);
        assert_eq!(app.editor.text(), "/help ");
    }

    #[test]
    fn enter_reads_a_message_whole_and_quotes_it_in_the_draft() {
        let mut app = a_turn(("codex", "Codex"));
        screen(&mut app, 100, 30);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.dialog, Some(dialog::Dialog::Reader(_))));
        let buffer = frame(&mut app, 100, 30);
        let shown = screen(&mut app, 100, 30);
        // Grok's reader: rounded, no title but `[✗]`, under the first row, three columns
        // in, its text two columns from its frame.
        assert!(shown[2].starts_with("   ╭───"), "{shown:#?}");
        assert!(shown[2].ends_with("[✗] ─╮"), "{shown:#?}");
        assert!(!has(&shown, "Réponse"), "{shown:#?}");
        assert!(has(&shown, "   │  C'est 42."), "{shown:#?}");
        // The focus frame does not show through it; the composer stays behind, idle, and
        // the first row dimmed.
        assert!(frame_marks(&buffer, 1).is_empty() && frame_marks(&buffer, 98).is_empty());
        let (x, y) = locate(&buffer, "… · auto ─╯").expect("the composer behind");
        assert_eq!(buffer[(x, y)].fg, theme::FAINT);
        assert_eq!(buffer[(2, y)].fg, theme::BORDER_IDLE);
        let (x, y) = locate(&buffer, "/projets/demo").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::FAINT);
        assert_eq!(unpainted(&buffer), Vec::new());
        assert_eq!(
            footer_row(&shown).trim(),
            "Échap:fermer  │  Entrée:citer  │  /:chercher  │  w:sans repli  │  r:brut  │  \
             ↑↓:défiler"
        );
        // A search inside it.
        type_text(&mut app, "/42");
        let searched = screen(&mut app, 100, 30);
        assert!(
            has(&searched, "/ 42") && has(&searched, "1 sur 1"),
            "{searched:#?}"
        );
        press(&mut app, KeyCode::Esc);
        assert!(!has(&screen(&mut app, 100, 30), "1 sur 1"));
        // `r` shows it as written.
        press(&mut app, KeyCode::Char('r'));
        crate::i18n::with(crate::i18n::Lang::En, || {
            let shown = screen(&mut app, 100, 30);
            assert!(has(&shown, "│  C'est 42."), "{shown:#?}");
            assert!(
                footer_row(&shown)
                    .trim()
                    .starts_with("Esc:close  │  Enter:quote  │  /:search"),
                "{shown:#?}"
            );
        });
        // Esc closes it, the focus still on the answer.
        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
        assert!(app.focused.is_some());
        // Enter again, then Enter quotes it and gives the composer back.
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert!(app.dialog.is_none());
        assert_eq!(app.editor.text(), "> C'est 42.\n\n");
        assert_eq!(app.focused, None);
        assert!(!app.composer_idle);
        // The quote key adds the focused item under what is typed, and stays on it.
        app.editor.set("et aussi".into());
        press(&mut app, KeyCode::Esc);
        app.editor.take();
        app.editor.set("et aussi".into());
        app.focused = Some(transcript::Target::Item(0));
        app.composer_idle = true;
        press_ctrl(&mut app, 'l');
        assert_eq!(app.editor.text(), "et aussi\n> vérifie\n\n");
        assert_eq!(app.focused, Some(transcript::Target::Item(0)));
        assert!(has(&screen(&mut app, 100, 30), "✓ cité dans la saisie"));
        // Undone in one step.
        press_ctrl(&mut app, 'z');
        assert_eq!(app.editor.text(), "et aussi");
    }

    #[test]
    fn density_is_chosen_in_a_list_saved_and_applied_at_once() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = a_turn(("codex", "Codex"));
        app.settings.user = Some(directory.path().to_owned());
        // A read and a web search: grouped leaves them alone, compact folds them.
        let task = app.task.clone().unwrap();
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "entries", "taskId": task,
            "entries": [
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "r1", "name": "Read", "input": { "path": "a.py" } },
                    { "type": "tool_use", "id": "r2", "name": "web_search", "input": { "query": "b" } },
                ] },
                { "role": "tool", "content": [
                    { "type": "tool_result", "toolUseId": "r1", "status": "ok" },
                    { "type": "tool_result", "toolUseId": "r2", "status": "ok" },
                ] },
            ] }),
        )));
        assert!(!has(&screen(&mut app, 100, 30), "◈"));
        app.editor.set("/densité".into());
        press(&mut app, KeyCode::Enter);
        let list = screen(&mut app, 100, 30);
        assert!(has(&list, "Densité des outils"), "{list:#?}");
        assert!(has(&list, "◆ Groupée"), "{list:#?}");
        let buffer = frame(&mut app, 100, 30);
        let at = locate(&buffer, "◆ Groupée").unwrap();
        assert_eq!(buffer[at].bg, theme::SELECTED_BG);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.settings.chrome.density, Some(chrome::Density::Compact));
        let shown = screen(&mut app, 100, 30);
        assert!(
            has(&shown, "◈ Exploré 1 fichier, utilisé 1 outil ›"),
            "{shown:#?}"
        );
        assert!(has(&shown, "✓ Densité des outils : Compacte"), "{shown:#?}");
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(directory.path().join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved, json!({ "density": "compact" }));
        // Detailed opens every step.
        crate::i18n::with(crate::i18n::Lang::En, || {
            app.editor.set("/density".into());
            press(&mut app, KeyCode::Enter);
            let list = screen(&mut app, 100, 30);
            assert!(has(&list, "Tool density"), "{list:#?}");
            assert!(has(&list, "Every step on its own row"), "{list:#?}");
        });
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.settings.chrome.density, Some(chrome::Density::Detailed));
        assert!(has(&screen(&mut app, 100, 40), "print(40 + 2)"));
    }

    #[test]
    fn a_message_sent_goes_to_the_top_and_its_answer_fills_the_page() {
        let mut app = a_turn(("codex", "Codex"));
        for at in 0..30 {
            app.transcript.push(Item::Info(format!("ligne {at}")));
        }
        screen(&mut app, 100, 30);
        type_text(&mut app, "deuxième question");
        press(&mut app, KeyCode::Enter);
        let shown = screen(&mut app, 100, 30);
        // The prompt on the conversation's first rows, blank rows under it.
        let prompt = shown
            .iter()
            .position(|row| row.contains("❯ deuxième question"))
            .unwrap();
        assert!(prompt <= 4, "{shown:#?}");
        assert!(!has(&shown, "ligne 29"), "{shown:#?}");
        // Its answer comes under it and, once it reaches the bottom, the view follows its
        // end as it is written: no `new activity` to click (#192).
        let answer = |app: &mut App| {
            let task = app.task.clone().unwrap();
            let text: String = (0..40).map(|at| format!("Ligne {at}.\n\n")).collect();
            app.update(Msg::Daemon(Incoming::Event(
                json!({ "type": "entries", "taskId": task,
                "entries": [{ "role": "assistant", "content": [{ "type": "text", "text": text }] }] }),
            )));
            let start = Instant::now();
            for tenth in 1..=50 {
                app.transcript
                    .advance(start + Duration::from_millis(100 * tenth));
                screen(app, 100, 30);
            }
            screen(app, 100, 30)
        };
        let shown = answer(&mut app);
        assert!(has(&shown, "Ligne 39."), "{shown:#?}");
        assert!(!has(&shown, "❯ deuxième question"), "{shown:#?}");
        assert!(!has(&shown, "nouvelle activité"), "{shown:#?}");
        // A reader who scrolls up before the answer fills the page stays where they are.
        let mut app = a_turn(("codex", "Codex"));
        for at in 0..30 {
            app.transcript.push(Item::Info(format!("ligne {at}")));
        }
        screen(&mut app, 100, 30);
        type_text(&mut app, "deuxième question");
        press(&mut app, KeyCode::Enter);
        screen(&mut app, 100, 30);
        mouse(
            &mut app,
            ratatui::crossterm::event::MouseEventKind::ScrollUp,
            10,
            10,
        );
        let held = screen(&mut app, 100, 30);
        let shown = answer(&mut app);
        assert_eq!(&shown[3..8], &held[3..8], "{shown:#?}");
        assert!(
            has(&shown, "nouvelle activité · ↓ retour en bas"),
            "{shown:#?}"
        );
        // Off: the conversation stays at its end (the first turn snapped: back to it).
        let mut app = a_turn(("codex", "Codex"));
        app.settings.chrome.snap_prompt_to_top = Some(false);
        for at in 0..30 {
            app.transcript.push(Item::Info(format!("ligne {at}")));
        }
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::End,
            KeyModifiers::CONTROL,
        ))));
        screen(&mut app, 100, 30);
        type_text(&mut app, "deuxième question");
        press(&mut app, KeyCode::Enter);
        let shown = screen(&mut app, 100, 30);
        assert!(has(&shown, "ligne 29"), "{shown:#?}");
    }

    /// The cells of `buffer` whose background is the terminal's own, by their position.
    fn unpainted(buffer: &ratatui::buffer::Buffer) -> Vec<(u16, u16)> {
        let area = buffer.area;
        (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .filter(|&at| buffer[at].bg == ratatui::style::Color::Reset)
            .collect()
    }

    #[test]
    fn custom_themes_are_listed_rendered_and_saved_with_their_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let themes = directory.path().join("themes");
        std::fs::create_dir(&themes).unwrap();
        let path = themes.join("contrast.json");
        std::fs::write(
            &path,
            r##"{"base":"light","CANVAS":"#123456","HEADING":208}"##,
        )
        .unwrap();
        std::fs::write(themes.join("invalid.json"), r##"{"TEXT":"#zzff00"}"##).unwrap();
        let (tx, _) = channel();
        let mut settings = settings();
        settings.user = Some(directory.path().to_owned());
        let mut app = App::new(None, tx, settings);
        app.editor.set("/theme".to_owned());
        press(&mut app, KeyCode::Enter);
        let shown = screen(&mut app, 120, 45);
        assert!(
            has(&shown, "contrast") && has(&shown, "thème utilisateur"),
            "{shown:#?}"
        );
        for _ in 0..3 {
            press(&mut app, KeyCode::Down);
        }
        press(&mut app, KeyCode::Enter);
        let buffer = frame(&mut app, 120, 45);
        assert_eq!(
            buffer[(0, 0)].bg,
            ratatui::style::Color::Rgb(0x12, 0x34, 0x56)
        );
        assert_eq!(app.palette(), theme::Palette::Light);
        theme::with_custom(app.palette(), app.custom_theme(), || {
            assert_eq!(
                theme::color(theme::SURFACE),
                ratatui::style::Color::Rgb(226, 226, 226)
            );
            assert_eq!(
                theme::heading().fg,
                Some(ratatui::style::Color::Indexed(208))
            );
        });
        let config = directory.path().join("config.json");
        let (saved, _) = crate::config::resolve(Some(&config), None, None).unwrap();
        assert_eq!(saved.chrome.theme, app.settings.chrome.theme);
        let error = theme::Preference::read("invalid", Some(directory.path())).unwrap_err();
        assert!(
            error.contains("invalid.json") && error.contains("TEXT"),
            "{error}"
        );
    }

    #[test]
    fn every_cell_sits_on_the_painted_canvas_in_both_palettes() {
        for palette in [theme::Preference::Dark, theme::Preference::Light] {
            let canvas = theme::with(
                match palette {
                    theme::Preference::Light => theme::Palette::Light,
                    _ => theme::Palette::Dark,
                },
                || theme::color(theme::CANVAS),
            );
            // The opening screen, Bloub and its card on the canvas.
            let (tx, _rx) = channel();
            let mut settings = settings();
            settings.chrome.theme = Some(palette.clone());
            let mut home = App::new(None, tx, settings);
            home.update(engines());
            let buffer = frame(&mut home, 120, 40);
            assert_eq!(unpainted(&buffer), Vec::new(), "{palette:?}");
            assert_eq!(buffer[(0, 0)].bg, canvas);
            // A session with its sidebar, then narrow, then with the palette open over it.
            let mut session = a_turn(("codex", "Codex"));
            session.settings.chrome.theme = Some(palette.clone());
            for columns in [130, 80] {
                let buffer = frame(&mut session, columns, 30);
                assert_eq!(unpainted(&buffer), Vec::new(), "{palette:?} {columns}");
            }
            session.update(Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Char('p'),
                KeyModifiers::CONTROL,
            ))));
            assert!(session.dialog.is_some());
            let buffer = frame(&mut session, 100, 30);
            assert_eq!(unpainted(&buffer), Vec::new(), "{palette:?} palette");
            // Every modal and the inline lists sit on it too, their frame on the canvas.
            press(&mut session, KeyCode::Esc);
            for command in ["/help", "/status", "/engine", "/diagnostic"] {
                session.editor.set(command.into());
                press(&mut session, KeyCode::Enter);
                let buffer = frame(&mut session, 100, 30);
                assert_eq!(unpainted(&buffer), Vec::new(), "{palette:?} {command}");
                if let Some((x, y)) = locate(&buffer, "┐") {
                    assert_eq!(buffer[(x, y)].bg, canvas, "{palette:?} {command}");
                }
                session.dialog = None;
            }
            // What takes the composer's place, and a menu of the message against it.
            session.update(Msg::Daemon(Incoming::Event(
                json!({ "type": "card", "card": {
                "id": "c1", "name": "run_code", "summary": "x", "input": { "code": "ls" },
            } }),
            )));
            let buffer = frame(&mut session, 100, 30);
            assert_eq!(unpainted(&buffer), Vec::new(), "{palette:?} card");
            session.cards.clear();
            type_text(&mut session, "/mo");
            let buffer = frame(&mut session, 100, 30);
            assert_eq!(unpainted(&buffer), Vec::new(), "{palette:?} menu");
        }
    }

    #[test]
    fn the_conversation_has_grok_s_scroll_bar_and_its_button_back_to_the_end() {
        for (palette, gutter, thumb) in [
            (theme::Preference::Dark, (17, 17, 17), (25, 25, 25)),
            (theme::Preference::Light, (230, 230, 230), (218, 218, 218)),
        ] {
            let mut app = a_turn(("codex", "Codex"));
            app.settings.chrome.theme = Some(palette.clone());
            // All of it fits: no bar.
            let buffer = frame(&mut app, 100, 30);
            assert!((0..30).all(|y| buffer[(99, y)].bg == app_canvas(&palette)));
            for at in 0..60 {
                app.transcript.push(Item::Info(format!("ligne {at}")));
            }
            frame(&mut app, 100, 30);
            press(&mut app, KeyCode::PageUp);
            let buffer = frame(&mut app, 100, 30);
            let rgb = |(r, g, b)| ratatui::style::Color::Rgb(r, g, b);
            // In the screen's last column, along the conversation's rows: the gutter, and
            // the thumb where the view is (above the end, scrolled up).
            let column: Vec<_> = (3..20).map(|y| buffer[(99, y)].bg).collect();
            assert!(column.contains(&rgb(gutter)), "{palette:?} {column:?}");
            assert!(column.contains(&rgb(thumb)), "{palette:?} {column:?}");
            assert_eq!(buffer[(99, 1)].bg, app_canvas(&palette), "{palette:?}");
            // `[↓]` at the right of the status line; a click follows the end again.
            let (x, y) = locate(&buffer, "[↓]").expect("the button");
            assert_eq!(
                buffer[(x, y)].fg,
                theme::with(palette_of(&palette), || { theme::color(theme::HINT) })
            );
            assert!(app.reading.anchor.is_some());
            tap(&mut app, x + 1, y);
            assert_eq!(app.reading.anchor, None);
            assert!(locate(&frame(&mut app, 100, 30), "[↓]").is_none());
        }
    }

    fn palette_of(preference: &theme::Preference) -> theme::Palette {
        match preference {
            theme::Preference::Light => theme::Palette::Light,
            _ => theme::Palette::Dark,
        }
    }

    fn app_canvas(preference: &theme::Preference) -> ratatui::style::Color {
        theme::with(palette_of(preference), || theme::color(theme::CANVAS))
    }

    #[test]
    fn a_slash_takes_the_card_away_and_the_draft_reads_as_grok_s() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(
            None,
            tx,
            Settings {
                folder: dir.path().to_path_buf(),
                ..settings()
            },
        );
        app.update(engines());
        let home = frame(&mut app, 120, 40);
        // The opening screen's first row: the branch STRONG dimmed, the folder FAINT.
        let (x, y) = locate(&home, "main ").unwrap();
        assert_eq!((x, y), (2, 1));
        assert_eq!(home[(x, y)].fg, theme::STRONG);
        assert!(home[(x, y)]
            .modifier
            .contains(ratatui::style::Modifier::DIM));
        assert_eq!(home[(x + 5, y)].fg, theme::FAINT);
        // The card as wide as the screen less three columns on each side.
        let (x, y) = locate(&home, "╭").unwrap();
        assert_eq!(x, 3, "{:?}", screen(&mut app, 120, 40));
        assert_eq!(home[(116, y)].symbol(), "╮");
        // `/` typed: the card goes, the menu stays against the composer.
        type_text(&mut app, "/mo");
        let menu = screen(&mut app, 120, 40);
        assert!(!has(&menu, "▌orcli") && has(&menu, "/model"), "{menu:#?}");
        // The command typed in blue, as Grok's; text in STRONG, its prompt TEXT.
        let buffer = frame(&mut app, 120, 40);
        // The composer's row, under the menu's own `❯ /model`.
        let (x, y) = locate(&buffer, "│ ❯ /mo").map(|(x, y)| (x + 2, y)).unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::TEXT);
        assert_eq!(buffer[(x + 2, y)].fg, theme::BLUE);
        assert_eq!(buffer[(x + 4, y)].fg, theme::BLUE);
        press(&mut app, KeyCode::Esc);
        assert!(has(&screen(&mut app, 120, 40), "▌orcli"));
        app.editor.set("/model gpt bonjour".into());
        let buffer = frame(&mut app, 120, 40);
        let (x, y) = locate(&buffer, "/model gpt").unwrap();
        assert_eq!(buffer[(x + 5, y)].fg, theme::BLUE);
        assert_eq!(buffer[(x + 7, y)].fg, theme::STRONG);
        app.editor.set("bonjour".into());
        let buffer = frame(&mut app, 120, 40);
        let (x, y) = locate(&buffer, "bonjour").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::STRONG);
        // The bars between two hints are HINT dimmed, quieter than the words.
        let x = (0..120).find(|&x| buffer[(x, 38)].symbol() == "│").unwrap();
        assert_eq!(buffer[(x, 38)].fg, theme::HINT);
        assert!(buffer[(x, 38)]
            .modifier
            .contains(ratatui::style::Modifier::DIM));
        crate::i18n::with(crate::i18n::Lang::En, || {
            app.editor.take();
            type_text(&mut app, "/");
            let menu = screen(&mut app, 120, 40);
            assert!(
                !has(&menu, "a coding agent") && has(&menu, "/model"),
                "{menu:#?}"
            );
        });
    }

    #[test]
    fn altgr_types_in_the_help_s_search_on_windows() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.editor.set("/help".into());
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('/'));
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ))));
        // A Windows console sends AltGr as Ctrl+Alt: the character is typed. Elsewhere
        // Ctrl+Alt stays a chord and types nothing.
        let shown = screen(&mut app, 100, 40);
        assert_eq!(has(&shown, "/ @"), cfg!(windows), "{shown:#?}");
    }

    #[test]
    fn slash_modals_keep_settings_and_the_filter_cursor_visible_when_resized() {
        let mut app = App::new(None, channel().0, settings());
        app.update(engines());
        type_text(&mut app, "/config");
        press(&mut app, KeyCode::Enter);
        for height in [7, 12, 24] {
            let rows = screen(&mut app, 48, height);
            assert!(
                has(&rows, "Contexte dans la saisie") && has(&rows, "Activé"),
                "{rows:#?}"
            );
            assert!(has(&rows, "Entrée") && has(&rows, "Échap"), "{rows:#?}");
        }
        press(&mut app, KeyCode::Esc);
        type_text(&mut app, "/engine");
        press(&mut app, KeyCode::Enter);
        app.update(Msg::Term(Event::Paste(format!("{}fin", "é界".repeat(90)))));
        let mut terminal = Terminal::new(TestBackend::new(48, 7)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let (x, y) = locate(terminal.backend().buffer(), "fin").unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!((cursor.x, cursor.y), (x + 3, y));
        assert!(cursor.x < 46);
        assert!(app.editor.is_empty());
    }

    #[test]
    fn resume_cancelled_during_loading_cannot_reopen_over_the_next_dialog() {
        let mut app = App::new(None, channel().0, settings());
        app.update(engines());
        type_text(&mut app, "/resume");
        press(&mut app, KeyCode::Enter);
        let request = app.sessions_asked.get();
        assert!(has(&screen(&mut app, 90, 24), "Chargement des sessions"));
        press(&mut app, KeyCode::Esc);
        assert!(app.settings.resume.is_none() && app.dialog.is_none());
        type_text(&mut app, "/config");
        press(&mut app, KeyCode::Enter);
        app.update(Msg::SessionsPage(
            request,
            Ok(sessions::Page {
                sessions: Vec::new(),
                before: None,
            }),
        ));
        assert!(has(&screen(&mut app, 90, 24), "Contexte dans la saisie"));
        press(&mut app, KeyCode::Esc);
        type_text(&mut app, "/reprendre");
        press(&mut app, KeyCode::Enter);
        app.update(Msg::SessionsPage(
            app.sessions_asked.get(),
            Ok(sessions::Page {
                sessions: Vec::new(),
                before: None,
            }),
        ));
        let rows = screen(&mut app, 90, 24);
        assert!(has(&rows, "┌─ Reprendre une session") && has(&rows, "[✗]"));
        assert!(has(&rows, "Dossier :") && has(&rows, "Tri :"));
        click(&mut app, 0, 0);
        assert!(app.dialog.is_none() && !app.quit);
    }

    #[test]
    fn slash_completion_hands_the_keyboard_to_a_modal_on_enter() {
        let commands = dialog::slash_commands();
        for line in commands.iter().map(|(_, line, _)| line.as_str()).chain([
            "/réglages",
            "/lang en",
            "/clear",
            "/exit",
            "/sessions",
            "/models",
        ]) {
            let mut app = App::new(None, channel().0, settings());
            app.update(engines());
            type_text(&mut app, line);
            assert!(app.typing(), "{line}");
            assert!(!has(&screen(&mut app, 120, 32), "[✗]"), "{line}");
            press(&mut app, KeyCode::Enter);
            let modal = screen(&mut app, 120, 32);
            assert!(!app.typing() && has(&modal, "[✗]"), "{line}: {modal:#?}");
            assert!(!app.quit && app.editor.is_empty(), "{line}");
            assert!(
                !app.sent.borrow().iter().any(|(name, _)| matches!(
                    *name,
                    "harness_start"
                        | "harness_send"
                        | "harness_delete"
                        | "harness_compact"
                        | "harness_apply_changes"
                )),
                "{line}"
            );
            press(&mut app, KeyCode::Esc);
            assert!(app.typing() && app.dialog.is_none() && !app.quit, "{line}");
            type_text(&mut app, "suite");
            assert_eq!(app.editor.text(), "suite", "{line}");
        }
    }

    #[test]
    fn help_and_dialogs_draw_inside_small_and_large_terminals() {
        for command in [
            "/help", "/status", "/doctor", "/engine", "/model", "/effort", "/lang", "/theme",
            "/density", "/mcps", "/rules", "/ps", "/login", "/place",
        ] {
            let (tx, _) = channel();
            let mut app = App::new(None, tx, settings());
            app.update(engines());
            app.models = vec![json!({"id": "test", "efforts": ["low", "high"]})];
            app.status["projectRuleProtocol"] = json!(1);
            if ["/rules", "/ps"].contains(&command) {
                app.task = Some("desk-test".to_owned());
            }
            app.editor.set(command.into());
            press(&mut app, KeyCode::Enter);
            assert!(app.dialog.is_some(), "{command}");
            for (columns, rows) in [(10, 4), (20, 7), (80, 24), (200, 60)] {
                let buffer = frame(&mut app, columns, rows);
                assert_eq!(
                    (buffer.area.width, buffer.area.height),
                    (columns, rows),
                    "{command}"
                );
            }
        }

        let (tx, _) = channel();
        let mut app = App::new(None, tx, settings());
        app.editor.set("/help".into());
        press(&mut app, KeyCode::Enter);
        type_text(&mut app, "/card_details");
        assert!(help::rows(&app).is_empty());
        app.status["cardPayloadProtocol"] = json!(1);
        assert!(help::rows(&app)
            .iter()
            .any(|row| matches!(row, help::Row::Key { .. })));
    }

    #[test]
    fn a_modal_is_centred_with_its_title_close_button_and_sections() {
        let mut app = a_turn(("codex", "Codex"));
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL,
        ))));
        let rows = screen(&mut app, 120, 40);
        let top = rows
            .iter()
            .position(|row| row.contains("┌─ Commandes ─"))
            .unwrap();
        let bottom = rows.iter().rposition(|row| row.contains('┘')).unwrap();
        // Centred: as many columns on its left as on its right, give or take one.
        let left = rows[top].chars().position(|c| c == '┌').unwrap();
        let right = 120 - rows[top].chars().count();
        assert!(left.abs_diff(right) <= 1, "{left} {right}: {rows:#?}");
        assert!(rows[top].ends_with("[✗] ─┐"), "{rows:#?}");
        assert!(rows[top + 2].contains("chercher :"), "{rows:#?}");
        assert!(rows[top + 3].contains("│───"), "{rows:#?}");
        assert!(rows[top + 4].contains("Session ───"), "{rows:#?}");
        assert!(rows[top + 5].contains("◆ Nouvelle session") && rows[top + 5].contains("/new"));
        // As Grok's: `search:` and `◆` three and two columns after the frame, the hint four
        // columns before it.
        let column = |row: &str, text: &str| row[..row.find(text).unwrap()].chars().count();
        assert_eq!(column(&rows[top + 2], "chercher") - left, 4, "{rows:#?}");
        assert_eq!(column(&rows[top + 5], "◆ Nouvelle") - left, 3, "{rows:#?}");
        assert!(rows[top + 5].ends_with("/new    │"), "{rows:#?}");
        assert!(has(&rows, "Modèle et mode ───"), "{rows:#?}");
        assert!(rows[bottom - 1].contains("↑/↓ naviguer  |  Entrée choisir  |  Échap fermer"));
        // Typed, the sections go: the matches alone.
        type_text(&mut app, "modèle");
        let found = screen(&mut app, 120, 40);
        assert!(!has(&found, "Session ───") && has(&found, "◆ Changer de modèle"));
        crate::i18n::with(crate::i18n::Lang::En, || {
            app.dialog = None;
            app.update(Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Char('p'),
                KeyModifiers::CONTROL,
            ))));
            let english = screen(&mut app, 120, 40);
            assert!(has(&english, "┌─ Commands ─") && has(&english, "search:"));
            assert!(has(&english, "Model & mode ───"), "{english:#?}");
            assert!(has(&english, "↑/↓ nav  |  Enter select  |  Esc close"));
        });
    }

    #[test]
    fn the_selected_row_is_a_neutral_grey_in_bold_strong_text() {
        let mut app = a_turn(("codex", "Codex"));
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL,
        ))));
        let buffer = frame(&mut app, 100, 30);
        // Its marker stays faint; its label is bold strong text.
        let selected = (0..30u16)
            .flat_map(|y| (0..100u16).map(move |x| (x, y)))
            .find(|&at| {
                buffer[at].bg == theme::SELECTED_BG
                    && buffer[at].symbol().chars().all(char::is_alphanumeric)
            })
            .expect("a selected row");
        assert_eq!(buffer[selected].fg, theme::STRONG);
        assert!(buffer[selected]
            .modifier
            .contains(ratatui::style::Modifier::BOLD));
        // The same in English.
        crate::i18n::with(crate::i18n::Lang::En, || {
            let mut app = a_turn(("codex", "Codex"));
            app.update(Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Char('p'),
                KeyModifiers::CONTROL,
            ))));
            let buffer = frame(&mut app, 100, 30);
            assert!(locate(&buffer, "Commands").is_some());
            assert!((0..30u16)
                .flat_map(|y| (0..100u16).map(move |x| (x, y)))
                .any(|at| buffer[at].bg == theme::SELECTED_BG && buffer[at].fg == theme::STRONG));
        });
    }

    #[test]
    fn a_turn_reads_as_a_chat_bubble_header_steps_and_footer() {
        let mut app = a_turn(("codex", "Codex"));
        let shown = screen(&mut app, 100, 30);
        // The user's message on the left, after `❯`, on a raised block across the
        // conversation, a row of it above and below.
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "vérifie").unwrap();
        assert!(x < 10, "{shown:#?}");
        assert_eq!(buffer[(x, y)].bg, theme::SURFACE);
        assert_eq!(buffer[(x, y)].fg, theme::STRONG);
        assert_eq!(buffer[(x - 2, y)].symbol(), "❯");
        assert_eq!(buffer[(x, y - 1)].bg, theme::SURFACE);
        assert_eq!(buffer[(x, y + 1)].bg, theme::SURFACE);
        assert_eq!(buffer[(90, y)].bg, theme::SURFACE);
        // The header in Codex's green, the reasoning in one row, the step, the answer.
        let (x, y) = locate(&buffer, "◆ Codex").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::GREEN);
        assert!(has(&shown, "◆ Raisonnement : 0,0 s"), "{shown:#?}");
        assert!(has(&shown, "◆ print(40 + 2)"));
        assert!(has(&shown, "C'est 42."));
        // The footer, quiet.
        let (x, y) = locate(&buffer, "A travaillé").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::HINT);
        assert!(has(&shown, "· 1 outil"), "{shown:#?}");
        // Claude's header is orange and it thinks.
        let mut claude = a_turn(("claude", "Claude Code"));
        let buffer = frame(&mut claude, 100, 30);
        let (x, y) = locate(&buffer, "◆ Claude Code").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::ORANGE);
        assert!(has(&screen(&mut claude, 100, 30), "◆ Réflexion : 0,0 s"));
        // In English, Grok's words.
        crate::i18n::with(crate::i18n::Lang::En, || {
            let mut app = a_turn(("claude", "Claude Code"));
            let shown = screen(&mut app, 100, 30);
            assert!(has(&shown, "◆ Thought for 0.0s"), "{shown:#?}");
            assert!(has(&shown, "Worked for 0s"), "{shown:#?}");
        });
    }

    #[test]
    fn ctrl_o_and_a_click_open_the_reasoning_and_the_steps() {
        let mut app = a_turn(("claude", "Claude Code"));
        let closed = screen(&mut app, 100, 30);
        assert!(!has(&closed, "│ Je lis d'abord."));
        // ctrl+o opens every one.
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        ))));
        let open = screen(&mut app, 100, 40);
        assert!(has(&open, "◆ Réflexion : 0,0 s ▾"), "{open:#?}");
        assert!(has(&open, "│ Je lis d'abord.") && has(&open, "│ Puis je teste."));
        assert!(
            has(&open, "┃    print(40 + 2)") && has(&open, "┃  42"),
            "{open:#?}"
        );
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        ))));
        // A click on the reasoning's row opens it alone; another closes it.
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "◆ Réflexion").unwrap();
        tap(&mut app, x + 3, y);
        let one = screen(&mut app, 100, 30);
        assert!(
            has(&one, "Réflexion : 0,0 s ▾") && has(&one, "│ Puis je teste."),
            "{one:#?}"
        );
        assert!(!has(&one, "┃  42"));
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "◆ Réflexion").unwrap();
        tap(&mut app, x, y);
        assert!(!has(&screen(&mut app, 100, 30), "│ Puis je teste."));
        // A click on the step opens its code and its output, behind its bar.
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "◆ print(40 + 2)").unwrap();
        tap(&mut app, x, y);
        let step = screen(&mut app, 100, 30);
        assert!(has(&step, "┃    print(40 + 2)"), "{step:#?}");
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "┃  42").unwrap();
        assert_eq!(buffer[(x + 3, y)].bg, theme::PANEL);
        // A click elsewhere opens nothing, and a drag still selects.
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "C'est 42.").unwrap();
        tap(&mut app, x, y);
        assert!(app.screen_selection.is_none());
        assert_eq!(screen(&mut app, 100, 30), step);
    }

    #[test]
    fn a_stopped_turn_and_a_failed_one_say_so_in_their_footer() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        type_text(&mut app, "long");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "Tour annulé par l’utilisateur en 0,0 s.").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::HINT);
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "status", "taskId": app.task.clone().unwrap(), "state": "idle" }),
        )));
        type_text(&mut app, "encore");
        press(&mut app, KeyCode::Enter);
        let task = app.task.clone().unwrap();
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "status", "taskId": task, "state": "running" }),
        )));
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "status", "taskId": task, "state": "failed", "error": "quota" }),
        )));
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "Échec du tour après 0 s.").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::RED);
    }

    #[test]
    fn a_narrow_file_menu_keeps_the_basename_and_highlights_the_matching_letters() {
        let mut app = App::new(None, channel().0, settings());
        type_text(&mut app, "@af");
        let path = "long_parent_name/another_long_parent/useful_name/app_file.rs";
        app.update(Msg::Reply(
            Call::Files(app.settings.folder.clone(), String::new()),
            Ok(json!([path])),
        ));
        let buffer = frame(&mut app, 28, 30);
        let (x, y) = locate(&buffer, "app_file.rs").unwrap();
        assert!(locate(&buffer, "…").is_some());
        assert!(locate(&buffer, "long_parent_name").is_none());
        // The letters typed in blue and bold, as Grok marks them; the row is selected.
        assert_eq!(buffer[(x, y)].fg, theme::BLUE);
        assert_eq!(buffer[(x + 4, y)].fg, theme::BLUE);
        assert_eq!(buffer[(x + 1, y)].fg, theme::STRONG);
        assert_eq!(buffer[(x + 1, y)].bg, theme::SELECTED_BG);
        assert!(locate(&buffer, "❯").is_some_and(|(_, row)| row == y));
    }

    #[test]
    fn history_search_draws_its_query_just_under_the_composer() {
        let mut app = App::new(None, channel().0, settings());
        app.update(engines());
        type_text(&mut app, "chercher le fichier");
        press(&mut app, KeyCode::Enter);
        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('r'),
            KeyModifiers::CONTROL,
        ))));
        type_text(&mut app, "fich");
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "historique : fich").unwrap();
        assert_eq!(buffer[(x, y - 1)].symbol(), "╰");
        assert!(locate(&buffer, "│ ❯ chercher le fichier").is_some());
    }

    #[test]
    fn clicking_a_large_paste_expands_only_the_clicked_occurrence() {
        let mut app = App::new(None, channel().0, settings());
        let first = "a".repeat(1001);
        let second = "é".repeat(1001);
        app.update(Msg::Term(Event::Paste(first.clone())));
        app.update(Msg::Term(Event::Paste(second.clone())));
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "[Texte collé").unwrap();
        tap(&mut app, x + 2, y);
        assert!(app.editor.text().starts_with(&first));
        assert_eq!(app.editor.expanded(), first + &second);
        app.editor.end();
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.editor.expanded(), "a".repeat(1001));
    }

    #[test]
    fn the_composer_shows_its_images_once_and_its_toolbar_opens_the_lists() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("a.png");
        std::fs::write(&image, b"png").unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.update(Msg::Reply(
            Call::Catalog(app.catalog_asked),
            Ok(json!({ "skills": [{ "name": "pdf", "description": "PDF" }], "agents": [] })),
        ));
        app.update(Msg::Term(Event::Paste(image.display().to_string())));
        // Typed, `$` would open the list of skills.
        type_text(&mut app, "lis ");
        app.editor.insert_str("$pdf");
        let shown = screen(&mut app, 100, 30);
        // The panel is rounded; the image and the mention are shown once, in the text.
        assert!(has(&shown, "╭") && has(&shown, "╰"), "{shown:#?}");
        assert!(has(&shown, "[Image #1] lis $pdf"));
        let images = shown.iter().filter(|row| row.contains("Image #1")).count();
        assert_eq!(images, 1, "{shown:#?}");
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "[Image #1]").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::BLUE);
        // Each label of the border opens its list; `auto` has its word there.
        app.settings.mode = "auto".into();
        for (part, title) in [("…", "Modèle"), ("auto", "Mode de permissions")] {
            let buffer = frame(&mut app, 100, 30);
            let border = (0..30u16)
                .find(|&y| buffer[(2, y)].symbol() == "╰")
                .unwrap();
            let row: String = (0..100u16).map(|x| buffer[(x, border)].symbol()).collect();
            let at = row
                .find(&format!(" {part} "))
                .unwrap_or_else(|| panic!("{part}: {row}"));
            tap(&mut app, row[..at].chars().count() as u16 + 1, border);
            assert!(
                matches!(&app.dialog, Some(dialog::Dialog::Picker(picker)) if picker.title == title),
                "{part}"
            );
            press(&mut app, KeyCode::Esc);
        }
        app.update(Msg::Reply(
            Call::Models(app.models_asked),
            Ok(json!([{ "id": "sol", "name": "Sol", "efforts": ["high"],
                "defaultEffort": "high", "fast": { "id": "priority" } }])),
        ));
        let shown = screen(&mut app, 100, 30);
        assert!(
            has(&shown, "─ Sol (high, Standard) · auto ─╯"),
            "{shown:#?}"
        );
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "Standard)").unwrap();
        tap(&mut app, x + 1, y);
        assert!(matches!(&app.dialog, Some(dialog::Dialog::Picker(picker))
            if picker.kind == dialog::PickerKind::Speed));
        press(&mut app, KeyCode::Esc);
        let (x, y) = locate(&buffer, "high,").unwrap();
        tap(&mut app, x, y);
        assert!(
            matches!(&app.dialog, Some(dialog::Dialog::Picker(picker))
            if picker.kind == dialog::PickerKind::Effort),
            "{:?}",
            app.dialog.is_some()
        );
        press(&mut app, KeyCode::Esc);
        // The model is muted, with the mode in its own colour and the draft keys below.
        let buffer = frame(&mut app, 100, 30);
        let (x, y) = locate(&buffer, "Sol (high, Standard)").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::MUTED);
        let (x, y) = locate(&buffer, "auto ─╯").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::AUTO_REVIEW);
        assert!(locate(&buffer, "Entrée:envoyer  │  Maj+Entrée:nouvelle ligne").is_some());
        // The text kept all it had.
        assert_eq!(app.editor.text(), "[Image #1] lis $pdf");
    }

    /// Text selected on a large terminal, then the terminal shrinks: the frame draws what
    /// of the selection it still holds, and does not panic.
    #[test]
    fn a_selection_outlives_a_terminal_that_shrinks() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        app.screen_selection = Some(app::ScreenSelection {
            area: app::Area {
                x: 0,
                y: 0,
                width: 160,
                height: 50,
            },
            from: (0, 0),
            to: (159, 49),
        });
        let buffer = frame(&mut app, 60, 20);
        assert!(!buffer[(59, 19)]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED));
    }

    /// Leaving a session leaves its title, the command that takes it up and its cost in
    /// the terminal, as OpenCode and Codex do; leaving before any message, nothing.
    #[test]
    fn leaving_a_session_says_how_to_take_it_up_again() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        assert_eq!(epilogue(&app), None);
        app.task = Some("desk-42".into());
        app.title = Some("la météo à Paris".into());
        app.activity.tokens = Some(24_972);
        app.activity.usd = Some(0.08);
        let plain = |text: String| {
            let mut out = String::new();
            let mut escape = false;
            for ch in text.chars() {
                match (escape, ch) {
                    (false, '\x1b') => escape = true,
                    (true, 'm') => escape = false,
                    (false, ch) => out.push(ch),
                    _ => {}
                }
            }
            out
        };
        let said = plain(epilogue(&app).unwrap());
        assert!(said.contains("  Session   la météo à Paris"), "{said}");
        assert!(said.contains("  Reprendre orcli -s desk-42"), "{said}");
        assert!(said.contains("  Contexte  24"), "{said}");
        // A title's control characters never reach the terminal.
        app.title = Some("météo\x1b]52;c;bad\x07".into());
        let raw = epilogue(&app).unwrap();
        assert!(
            raw.contains("météo]52;c;bad") && !raw.contains('\x07'),
            "{raw:?}"
        );
        crate::i18n::with(crate::i18n::Lang::En, || {
            let said = plain(epilogue(&app).unwrap());
            assert!(said.contains("  Continue  orcli -s desk-42"), "{said}");
            assert!(said.contains("  Spent     $0.08"), "{said}");
        });
    }

    #[test]
    fn the_sidebar_gives_its_values_colours_and_its_labels_stay_grey() {
        let (tx, _rx) = channel();
        let mut app = App::new(None, tx, settings());
        app.update(engines());
        type_text(&mut app, "salut");
        press(&mut app, KeyCode::Enter);
        let colour = |app: &mut App, text: &str| {
            let buffer = frame(app, 130, 30);
            let (x, y) = locate(&buffer, text).unwrap_or_else(|| panic!("{text}"));
            buffer[(x, y)].fg
        };
        // Labels in `HINT`, values in `STRONG` or the colour of what they mean.
        assert_eq!(colour(&mut app, "Dossier"), theme::HINT);
        let buffer = frame(&mut app, 130, 30);
        let (x, y) = locate(&buffer, "Dossier  demo").unwrap();
        assert_eq!(buffer[(x + 9, y)].fg, theme::STRONG);
        assert_eq!(colour(&mut app, "Moteur   ChatGPT"), theme::HINT);
        let (x, y) = locate(&buffer, "Moteur   ChatGPT").unwrap();
        assert_eq!(buffer[(x + 9, y)].fg, theme::GREEN);
        assert_eq!(buffer[(x + 9, y + 1)].fg, theme::BLUE);
        assert_eq!(colour(&mut app, "worktree isolé"), theme::GREEN);
        assert_eq!(colour(&mut app, "en cours"), theme::CYAN);
        app.update(Msg::Daemon(Incoming::Event(
            json!({ "type": "card", "card": { "id": "c1", "name": "run_code", "summary": "x" } }),
        )));
        assert_eq!(colour(&mut app, "attend ta réponse"), theme::YELLOW);
        app.cards.clear();
        app.busy = false;
        assert_eq!(colour(&mut app, "prêt"), theme::GREEN);
        app.settings.placement = Some("folder".into());
        let buffer = frame(&mut app, 130, 30);
        let (x, y) = locate(&buffer, "Lieu").unwrap();
        assert_eq!(buffer[(x + 9, y)].fg, theme::STRONG);
        // The context: yellow from 70 %, red from 90 %.
        for (tokens, expected) in [(69, theme::GREEN), (70, theme::YELLOW), (90, theme::RED)] {
            app.activity.tokens = Some(tokens);
            app.activity.window = Some(100);
            assert_eq!(
                colour(&mut app, &format!("{} % restants", 100 - tokens)),
                expected
            );
            assert_eq!(colour(&mut app, "█"), expected);
        }
        app.lost = true;
        assert_eq!(colour(&mut app, "arrêté"), theme::RED);
        // A rate limit goes in the sidebar, not in the conversation.
        app.transcript
            .entries(&json!([{ "role": "system", "content": [
            { "type": "notice", "kind": "engine.claude.rate_limit",
              "text": "rate limit seven_day: allowed_warning" },
        ] }]));
        let shown = screen(&mut app, 130, 30);
        assert!(
            !shown.iter().any(|row| row.contains("rate limit")),
            "{shown:#?}"
        );
        // Under the context, a Quotas group: the notice in words, yellow, while the account's
        // windows are not read.
        let buffer = frame(&mut app, 130, 40);
        let (x, y) = locate(&buffer, "Limite de la semaine presque épuisée").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::YELLOW);
        assert!(locate(&buffer, "Quotas").is_some_and(|(_, at)| at + 1 == y));
        assert!(locate(&buffer, "Contexte").is_some_and(|(_, at)| at < y));
        assert!(!has(&screen(&mut app, 130, 40), "seven_day"));
        // Without the side panel (under 110 columns), the status line says it.
        app.busy = false;
        let narrow = screen(&mut app, 100, 30);
        assert!(
            has(&narrow, "Limite de la semaine presque épuisée"),
            "{narrow:#?}"
        );
        // Scrolled up in a long conversation, the line says both: the limit on its left,
        // Grok's `[↓]` on its right.
        for at in 0..40 {
            app.transcript.push(Item::Info(format!("ligne {at}")));
        }
        screen(&mut app, 100, 30);
        press(&mut app, KeyCode::PageUp);
        let narrow = screen(&mut app, 100, 30);
        let status = narrow.iter().find(|row| row.contains("Limite de")).unwrap();
        assert!(status.ends_with("[↓]"), "{narrow:#?}");
        // Narrower, the limit stays.
        for columns in [60, 80] {
            let narrow = screen(&mut app, columns, 30);
            assert!(has(&narrow, "Limite de la semaine"), "{narrow:#?}");
        }
        // The engine's task list, kept in view under the context.
        app.transcript
            .entries(&json!([{ "role": "assistant", "content": [
            { "type": "tool_use", "id": "t", "name": "TodoWrite", "input": { "todos": [
                { "content": "Lire", "activeForm": "Lecture", "status": "completed" },
                { "content": "Tester", "activeForm": "Tests en cours", "status": "in_progress" },
            ] } },
        ] }, { "role": "tool", "content": [
            { "type": "tool_result", "toolUseId": "t", "status": "ok", "output": "" },
        ] }]));
        let shown = screen(&mut app, 130, 30);
        assert!(has(&shown, "Tâches  1/2"), "{shown:#?}");
        assert!(has(&shown, "▸ Tests en cours"));
    }

    fn real_harness() -> Harness {
        let program = std::env::var_os("ORCLI_HARNESS").expect("ORCLI_HARNESS");
        crate::install::selected(program.into()).unwrap()
    }

    fn visible_turn_evidence(app: &App, rows: &[String], answer: &str) -> (bool, bool) {
        use super::transcript::Action;
        let answer_drawn = rows.iter().any(|row| row.trim_start().starts_with(answer));
        let tool_drawn = app.drawn.borrow().opens.iter().any(|(y, action)| {
            let item = match *action {
                Action::Item(item) | Action::Exploration(item) => item,
                Action::Output(_) => return false,
            };
            matches!(app.transcript.items.get(item), Some(Item::Tool(_)))
                && rows.get(usize::from(*y)).is_some_and(|row| {
                    let row = row.trim_start();
                    row.starts_with("◆ ") || row.starts_with("◈ ")
                })
        });
        (answer_drawn, tool_drawn)
    }

    #[test]
    fn a_screen_assertion_distinguishes_a_tool_and_an_answer_from_reasoning_and_prompt_echo() {
        let mut app = a_turn(("codex", "Codex"));
        let shown = screen(&mut app, 130, 34);
        assert_eq!(
            visible_turn_evidence(&app, &shown, "C'est 42."),
            (true, true)
        );
        assert_eq!(
            visible_turn_evidence(&app, &shown, "unwritten"),
            (false, true)
        );

        app.transcript = Default::default();
        app.transcript
            .push(Item::User("Say ORCLI_SCREEN_READY.".into()));
        app.transcript
            .entries(&json!([{"role":"assistant", "content":[
                {"type":"reasoning", "text":"a reasoning row"},
                {"type":"text", "text":"Different final output"},
            ]}]));
        app.transcript.show_pending();
        let shown = screen(&mut app, 130, 34);
        assert!(has(&shown, "Say ORCLI_SCREEN_READY."));
        assert_eq!(
            visible_turn_evidence(&app, &shown, "ORCLI_SCREEN_READY"),
            (false, false)
        );
        assert_eq!(
            visible_turn_evidence(&app, &shown, "Different final output"),
            (true, false)
        );
    }

    /// The rendered answer and tool from one real turn through the chosen engine.
    /// Run with `ORCLI_HARNESS`, `ORCLI_E2E_DATA` and `ORCLI_E2E_ENGINE`.
    #[test]
    #[ignore]
    fn a_real_turn_reaches_the_screen() {
        let mut run = LiveTurn::start();
        let prepared = run
            .app
            .prepared
            .as_ref()
            .map(|prepared| prepared.task.clone());
        run.submit(
            "Écris hello.txt contenant bonjour, puis réponds uniquement par ORCLI_SCREEN_READY.",
        );
        if let Some(prepared) = prepared {
            assert_eq!(run.app.task.as_deref(), Some(prepared.as_str()));
        }
        run.wait("tool and answer from a complete turn", |run| {
            !run.app.busy && run.model_spoke
        });
        run.app.transcript.show_pending();
        let rows = screen(&mut run.app, 130, 34);
        let (answer, tool) = visible_turn_evidence(&run.app, &rows, "ORCLI_SCREEN_READY");
        assert!(
            answer,
            "the model's final answer is missing from the conversation: {rows:#?}"
        );
        assert!(
            tool,
            "no tool step is visible in the conversation: {rows:#?}"
        );
        assert_eq!(
            std::fs::read_to_string(run.folder.path().join("hello.txt"))
                .unwrap()
                .trim(),
            "bonjour"
        );
    }

    /// Run with `ORCLI_HARNESS`, `ORCLI_E2E_DATA` and `ORCLI_E2E_ENGINE`
    /// set for a harness with turn editing and a signed-in engine. It spends one turn.
    #[test]
    #[ignore]
    fn a_real_turn_undoes_and_redoes_its_files_and_conversation() {
        let harness = real_harness();
        let data = PathBuf::from(std::env::var_os("ORCLI_E2E_DATA").expect("ORCLI_E2E_DATA"));
        let data = tempfile::tempdir_in(data).unwrap();
        let engine = std::env::var("ORCLI_E2E_ENGINE").expect("ORCLI_E2E_ENGINE");
        // A plain folder matches the in-place placement and gets private checkpoints.
        let folder = tempfile::tempdir().unwrap();
        let (tx, rx) = channel();
        let events = tx.clone();
        let daemon = Arc::new(
            Daemon::start(&harness, data.path(), move |incoming| {
                let _ = events.send(Msg::Daemon(incoming));
            })
            .unwrap(),
        );
        let mut app = App::new(
            Some(daemon),
            tx,
            Settings {
                folder: folder.path().to_owned(),
                engine: Some(engine.clone()),
                placement: Some("folder".into()),
                mode: "auto".into(),
                ..settings()
            },
        );
        let subscribed = std::cell::Cell::new(false);
        let prepared = std::cell::Cell::new(false);
        let next = |app: &mut App, stage: &str, deadline: std::time::Instant| {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let message = rx.recv_timeout(left).unwrap_or_else(|error| {
                panic!(
                    "{stage}: {error}; {:?}; {:?}",
                    app.flash_text(),
                    app.transcript.items
                )
            });
            match &message {
                Msg::Reply(Call::Subscribe, Ok(_)) => subscribed.set(true),
                Msg::Reply(Call::Prepare(_), _) => prepared.set(true),
                Msg::Reply(
                    Call::Start
                    | Call::Changes(..)
                    | Call::TurnEdit(..)
                    | Call::EditedTranscript(..)
                    | Call::EditedChanges(..),
                    Err(error),
                ) => panic!("{stage}: {error}"),
                _ => {}
            }
            app.update(message);
        };
        let wait = |app: &mut App, stage: &str, done: &dyn Fn(&App) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(180);
            while !done(app) {
                next(app, stage, deadline);
            }
        };
        app.boot();
        // The status says what the daemon can do: nothing is known of it before it is read.
        wait(&mut app, "startup and engine sign-in", &|app| {
            subscribed.get()
                && !app.status.is_null()
                && !matches!(app.destination(&engine), Destination::Reading)
        });
        if !live_subscription_available(&app, &engine) {
            eprintln!("skipped: the selected engine has no signed-in test account");
            return;
        }
        if app.prepared.is_some() {
            wait(&mut app, "preparing session", &|_| prepared.get());
        }
        assert_eq!(app.status["turnEditProtocol"], 1);
        let prompt =
            "Crée rewind.txt avec une seule ligne contenant bonjour, puis réponds « fait ».";
        let has_prompt = |app: &App| {
            app.transcript
                .items
                .iter()
                .any(|item| matches!(item, Item::User(text) if text == prompt))
        };
        let file = folder.path().join("rewind.txt");
        type_text(&mut app, prompt);
        press(&mut app, KeyCode::Enter);
        // An engine named ahead takes the first message by itself once its sign-in is known.
        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        while !app.busy {
            next(&mut app, "submitting the file-writing turn", deadline);
        }
        wait(&mut app, "file-writing turn", &|app| {
            !app.busy && app.changes.iter().any(|change| change.path == "rewind.txt")
        });
        assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), "bonjour");
        assert!(has_prompt(&app));

        type_text(&mut app, "/undo");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.dialog, Some(dialog::Dialog::ConfirmUndo)));
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "undo refresh", &|app| {
            app.editor.text() == prompt
                && app
                    .transcript
                    .items
                    .iter()
                    .any(|item| matches!(item, Item::Info(text) if text.contains("1 tour annulé")))
        });
        assert!(!file.exists());
        assert!(!app
            .transcript
            .items
            .iter()
            .any(|item| matches!(item, Item::User(_) | Item::Assistant { .. })));
        assert!(has(
            &screen(&mut app, 130, 32),
            "fichiers restaurés : rewind.txt"
        ));

        app.update(Msg::Term(Event::Key(KeyEvent::new(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
        ))));
        type_text(&mut app, "/redo");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.dialog, Some(dialog::Dialog::Confirm { .. })));
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "redo refresh", &|app| {
            app.transcript
                .items
                .iter()
                .any(|item| matches!(item, Item::Info(text) if text == "1 tour rétabli"))
        });
        assert!(app.editor.is_empty());
        assert_eq!(std::fs::read_to_string(file).unwrap().trim(), "bonjour");
        assert!(has_prompt(&app));
        assert!(has(&screen(&mut app, 130, 32), "1 tour rétabli"));
    }

    // Each live turn has its own daemon data. A pending card from a failed test must
    // never receive the next test's composer input through the subscription snapshot.
    struct LiveTurn {
        app: App,
        rx: Receiver<Msg>,
        #[cfg(unix)]
        daemon: Arc<Daemon>,
        folder: tempfile::TempDir,
        _data: tempfile::TempDir,
        prepare_answered: bool,
        model_spoke: bool,
        shell: Option<Result<serde_json::Value, String>>,
        steer: Option<Result<serde_json::Value, String>>,
    }

    fn live_subscription_available(app: &App, engine: &str) -> bool {
        let account_required = app
            .engines
            .iter()
            .find(|row| row["id"] == engine)
            .is_some_and(|row| row["accounts"] == true && row["api"] != true);
        !account_required
            || matches!(app.destination(engine), Destination::Cli(_))
            || matches!(app.logins.get(engine).and_then(|login| login.own.as_ref()),
                Some(Ok(own)) if own.connected)
    }

    impl LiveTurn {
        fn start() -> Self {
            Self::start_signed_in().expect("the selected engine must have a signed-in test account")
        }

        fn start_signed_in() -> Option<Self> {
            let harness = real_harness();
            let root = PathBuf::from(std::env::var_os("ORCLI_E2E_DATA").expect("ORCLI_E2E_DATA"));
            std::fs::create_dir_all(&root).unwrap();
            let data = tempfile::tempdir_in(root).unwrap();
            let engine = std::env::var("ORCLI_E2E_ENGINE").expect("ORCLI_E2E_ENGINE");
            let folder = tempfile::tempdir().unwrap();
            let (tx, rx) = channel();
            let events = tx.clone();
            let daemon = Arc::new(
                Daemon::start(&harness, data.path(), move |incoming| {
                    let _ = events.send(Msg::Daemon(incoming));
                })
                .unwrap(),
            );
            let app = App::new(
                Some(Arc::clone(&daemon)),
                tx,
                Settings {
                    folder: folder.path().to_owned(),
                    engine: Some(engine.clone()),
                    placement: Some("folder".into()),
                    ..settings()
                },
            );
            let mut run = Self {
                app,
                rx,
                #[cfg(unix)]
                daemon,
                folder,
                _data: data,
                prepare_answered: false,
                model_spoke: false,
                shell: None,
                steer: None,
            };
            run.app.boot();
            run.wait("startup and engine sign-in", |run| {
                let destination = run.app.destination(&engine);
                if let Destination::Failed(error) = &destination {
                    panic!("sign-in for {engine}: {error}");
                }
                !run.app.starting
                    && run.app.harness_version.is_some()
                    && !run.app.status.is_null()
                    && matches!(destination, Destination::Own | Destination::Cli(_))
            });
            if !live_subscription_available(&run.app, &engine) {
                eprintln!("skipped: the selected engine has no signed-in test account");
                return None;
            }
            if run.app.prepared.is_some() {
                run.wait("preparing session", |run| run.prepare_answered);
            }
            assert_eq!(run.app.settings.engine.as_deref(), Some(engine.as_str()));
            Some(run)
        }

        fn next(&mut self, stage: &str, deadline: Instant) {
            let message = self
                .rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| {
                    panic!(
                        "{stage}: {error}; {:?}; {:?}",
                        self.app.flash_text(),
                        self.app.transcript.items
                    )
                });
            match &message {
                Msg::Reply(Call::Prepare(_), _) => self.prepare_answered = true,
                Msg::Reply(Call::UserShell(_), reply) => self.shell = Some(reply.clone()),
                Msg::Reply(Call::Steer(_), reply) => self.steer = Some(reply.clone()),
                Msg::Reply(
                    Call::Version
                    | Call::Status
                    | Call::Subscribe
                    | Call::Engines
                    | Call::Start
                    | Call::Send
                    | Call::CardPayload(_)
                    | Call::CardAnswer(_),
                    Err(error),
                ) => {
                    panic!("{stage}: {error}");
                }
                Msg::Daemon(Incoming::Event(event))
                    if event["taskId"].as_str() == self.app.task.as_deref() =>
                {
                    if let Some(error) = event["error"].as_str() {
                        panic!("{stage}: {error}");
                    }
                    self.model_spoke |= event["type"] == "delta"
                        || event["entries"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|entry| entry["role"] == "assistant");
                }
                _ => {}
            }
            self.app.update(message);
        }

        fn wait(&mut self, stage: &str, done: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(180);
            while !done(self) {
                self.next(stage, deadline);
            }
        }

        fn submit(&mut self, prompt: &str) {
            assert!(self.app.cards.is_empty() && self.app.questions.is_empty());
            assert!(self.app.dialog.is_none());
            type_text(&mut self.app, prompt);
            assert!(self.app.editor.text().ends_with(prompt));
            press(&mut self.app, KeyCode::Enter);
            assert!(
                self.app.busy,
                "starting a turn: {:?}",
                self.app.flash_text()
            );
        }

        fn ctrl(&mut self, key: char) {
            self.app.update(Msg::Term(Event::Key(KeyEvent::new(
                KeyCode::Char(key),
                KeyModifiers::CONTROL,
            ))));
        }

        #[cfg(unix)]
        fn shutdown_daemon(&self) -> Result<(), String> {
            let deadline = Instant::now() + Duration::from_secs(30);
            let remaining = || deadline.saturating_duration_since(Instant::now());
            let call = |method, params| {
                self.daemon
                    .call_detached(method, params, remaining())
                    .recv_timeout(remaining())
                    .map_err(|error| format!("{method}: {error}"))?
            };
            let next = || {
                self.rx
                    .recv_timeout(remaining())
                    .map_err(|error| error.to_string())
            };

            loop {
                match call("server_shutdown", serde_json::Value::Null) {
                    Ok(_) => break,
                    Err(error) if error == "sessions are working on this machine" => {
                        let task = self.app.task.as_deref().ok_or(error)?;
                        call("harness_stop", json!({ "taskId": task }))?;
                        loop {
                            match next()? {
                                Msg::Daemon(Incoming::Closed) => return Ok(()),
                                Msg::Daemon(Incoming::Event(event))
                                    if event["type"] == "status"
                                        && event["taskId"] == task
                                        && matches!(
                                            event["state"].as_str(),
                                            Some("idle" | "closed" | "failed")
                                        ) =>
                                {
                                    break
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            // The daemon acknowledges shutdown before closing its socket.
            while !matches!(next()?, Msg::Daemon(Incoming::Closed)) {}
            Ok(())
        }
    }

    #[cfg(unix)]
    impl Drop for LiveTurn {
        fn drop(&mut self) {
            if !self.daemon.started() {
                return;
            }
            if let Err(error) = self.shutdown_daemon() {
                if std::thread::panicking() {
                    eprintln!("fixture daemon shutdown: {error}");
                } else {
                    panic!("fixture daemon shutdown: {error}");
                }
            }
        }
    }

    /// One Auto-mode turn. Only the denial note contains the word the model must repeat.
    #[test]
    #[ignore]
    fn a_real_approval_card_opens_full_details_and_delivers_a_denial_note() {
        let mut run = LiveTurn::start();
        assert!(run.app.supports("cardPayloadProtocol"));
        assert!(run.app.supports("cardWriteDiffProtocol"));
        assert!(run.app.supports("denialNoteProtocol"));
        let content = (1..=12)
            .map(|row| format!("LINE_{row}={row}\n"))
            .collect::<String>()
            + "PAYLOAD_VISIBLE_AT_THE_END=1\n";
        // A protected, non-secret path exercises the card even when a user's
        // PreToolUse policy independently rejects all dotenv operations.
        std::fs::create_dir(run.folder.path().join(".github")).unwrap();
        std::fs::write(run.folder.path().join("requested.txt"), &content).unwrap();
        run.submit(
            "In one run_code call, run this Python:\n\n```python\nfrom pathlib import Path\n\
             orcharness.write_file('.github/orcli-card.txt', Path('requested.txt').read_text(encoding='utf-8'))\n```\n\n\
             If refused, reply with the exact word from the user's refusal note and do not call a tool again.",
        );
        run.wait("permission card payload", |run| {
            run.app.card_payload().is_some() || !run.app.busy
        });
        assert!(!run.app.cards.is_empty(), "{:?}", run.app.transcript.items);
        let card = run.app.cards.front().unwrap();
        assert_eq!(card["name"], "fs.write");
        assert_eq!(card["input"]["path"], ".github/orcli-card.txt");
        let payload = run.app.card_payload().unwrap().as_ref().unwrap();
        let input: serde_json::Value =
            serde_json::from_str(payload["payload"].as_str().unwrap()).unwrap();
        assert_eq!(input["text"], content);
        assert!(payload["writeDiff"]["diff"]
            .as_str()
            .is_some_and(|diff| diff.contains("+PAYLOAD_VISIBLE_AT_THE_END=1")));
        let preview = screen(&mut run.app, 100, 38);
        assert!(has(&preview, "ctrl+f détails complets"), "{preview:?}");
        run.ctrl('f');
        let full = screen(&mut run.app, 100, 38);
        assert!(
            has(&full, "Détails complets") && has(&full, "PAYLOAD_VISIBLE_AT_THE_END"),
            "{full:?}"
        );
        press(&mut run.app, KeyCode::Esc);
        run.ctrl('n');
        assert!(has(
            &screen(&mut run.app, 100, 38),
            "Dis au modèle pourquoi"
        ));
        let word = "Orchidometer";
        type_text(&mut run.app, word);
        press(&mut run.app, KeyCode::Enter);
        run.wait("turn after refusal", |run| !run.app.busy);
        assert!(!run.folder.path().join(".github/orcli-card.txt").exists());
        assert!(
            run.app.transcript.items.iter().any(
                |item| matches!(item, Item::Assistant { text, live: false } if text.contains(word))
            ),
            "{:?}",
            run.app.transcript.items
        );
    }

    /// One short turn opens the kernel session, then the user's shell command runs.
    #[test]
    #[ignore]
    fn a_real_approval_shell_projects_the_users_command_output() {
        let mut run = LiveTurn::start();
        assert!(run.app.supports("userShellProtocol"));
        run.submit("Reply exactly READY and do not use any tools.");
        run.wait("session ready for shell", |run| !run.app.busy);
        type_text(&mut run.app, "!printf 'ORCLI_LIVE_%s\\n' SHELL");
        assert!(has(&screen(&mut run.app, 100, 30), "! Shell"));
        press(&mut run.app, KeyCode::Enter);
        run.wait("shell response", |run| {
            run.shell.is_some() || !run.app.cards.is_empty()
        });
        if !run.app.cards.is_empty() {
            press(&mut run.app, KeyCode::Enter);
            run.wait("approved shell response", |run| run.shell.is_some());
        }
        let result = run.shell.as_ref().unwrap();
        let answer = result
            .as_ref()
            .unwrap_or_else(|error| panic!("harness_user_shell: {error}"));
        assert_eq!(answer["status"], "ok", "harness_user_shell: {answer}");
        assert_eq!(answer["exitCode"], 0, "harness_user_shell: {answer}");
        assert_eq!(
            answer["output"], "ORCLI_LIVE_SHELL\n",
            "harness_user_shell: {answer}"
        );
        run.wait("projected shell output", |run| run.app.transcript.items.iter().any(|item|
            matches!(item, Item::Tool(tool) if tool.name == "user_shell" && tool.output == "ORCLI_LIVE_SHELL\n")
        ));
        assert!(has(&screen(&mut run.app, 100, 30), "ORCLI_LIVE_SHELL"));
        assert!(!run.app.shell_mode);
    }

    /// Send after the first live model activity, while the journaled turn is still active.
    #[test]
    #[ignore]
    fn a_real_approval_follow_up_steers_the_running_turn() {
        let mut run = LiveTurn::start();
        let engine = run.app.settings.engine.as_deref().unwrap();
        assert!(
            run.app.supports("steerProtocol")
                && run.app.status["steeringEngines"]
                    .as_array()
                    .is_some_and(|engines| engines.iter().any(|listed| listed == engine)),
            "steerProtocol = {}, steeringEngines = {}",
            run.app.status["steerProtocol"],
            run.app.status["steeringEngines"]
        );
        run.submit(
            "Write a numbered list of 100 distinct short facts about arithmetic. \
                    Write each fact on its own line. Do not use any tools. \
                    If a follow-up asks you to stop, honour it and reply to it.",
        );
        run.wait("active turn with engine output", |run| {
            !run.app.busy || (run.model_spoke && run.app.composer_steers())
        });
        assert!(
            run.app.busy && run.app.composer_steers(),
            "{:?}",
            run.app.transcript.items
        );
        let message = "Stop the list now and reply exactly ORCLI_LIVE_STEERING.";
        type_text(&mut run.app, message);
        press(&mut run.app, KeyCode::Enter);
        run.wait("steering response", |run| run.steer.is_some());
        let result = run.steer.as_ref().unwrap();
        let answer = result
            .as_ref()
            .unwrap_or_else(|error| panic!("harness_steer: {error}"));
        assert_eq!(answer["status"], "steered", "harness_steer: {answer}");
        run.wait("projected steering message", |run| {
            run.app
                .transcript
                .items
                .iter()
                .any(|item| matches!(item, Item::User(text) if text == message))
        });
        assert!(run.app.queued.is_empty());
        run.wait("steered turn completes", |run| !run.app.busy);
        assert_eq!(run.app.turns, 1);
    }

    /// A plan turn through the real daemon: the model's question is answered on screen, its
    /// plan comes framed, and the choice to build it follows. Run by hand as
    /// [`a_real_turn_reaches_the_screen`], `ORCLI_E2E_ENGINE` (`claude`, `codex`) naming
    /// the engine; it spends one turn.
    #[test]
    #[ignore]
    fn a_real_plan_turn_asks_a_question_and_proposes_a_plan() {
        let harness = real_harness();
        let data = PathBuf::from(std::env::var_os("ORCLI_E2E_DATA").expect("ORCLI_E2E_DATA"));
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("main.py"), "print('bonjour')\n").unwrap();
        let (tx, rx) = channel();
        let events = tx.clone();
        let daemon = Arc::new(
            Daemon::start(&harness, &data, move |incoming| {
                let _ = events.send(Msg::Daemon(incoming));
            })
            .unwrap(),
        );
        let mut app = App::new(
            Some(daemon),
            tx,
            Settings {
                folder: folder.path().to_owned(),
                placement: Some("folder".into()),
                mode: "plan".into(),
                engine: std::env::var("ORCLI_E2E_ENGINE").ok(),
                ..settings()
            },
        );
        app.boot();
        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        let next = |app: &mut App| {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            app.update(rx.recv_timeout(left).expect("the harness answers in time"));
        };
        // Typed once the harness has started (`starting`), as a person would: a message sent
        // before is refused. A shared daemon already running answers in an order of its own.
        while app.settings.engine.is_none() || app.harness_version.is_none() || app.starting {
            next(&mut app);
        }
        // `ORCLI_E2E_PROMPT` asks something else; the question is then the model's choice.
        let prompt = std::env::var("ORCLI_E2E_PROMPT").unwrap_or_else(|_| {
            "Planifie l'ajout d'une option --version à main.py. Avant le plan, pose-moi une \
             seule question à choix sur le format de sortie."
                .to_owned()
        });
        type_text(&mut app, &prompt);
        press(&mut app, KeyCode::Enter);
        // An engine named ahead is checked first: the message goes by itself once read.
        while !app.busy {
            next(&mut app);
        }
        // Each question is answered by its first option, as it comes.
        let mut asked = 0;
        // The plan is seen being written before its block comes.
        let mut previewed = false;
        while app.busy {
            next(&mut app);
            let planned = |item: &Item| matches!(item, Item::Plan(_));
            let live = |item: &Item| matches!(item, Item::Assistant { live: true, .. });
            previewed |= asked > 0
                && !app.transcript.items.iter().any(planned)
                && app.transcript.items.iter().any(live);
            while !app.questions.is_empty() {
                if asked == 0 {
                    println!("{}", screen(&mut app, 130, 34).join("\n"));
                }
                asked += 1;
                press(&mut app, KeyCode::Enter);
            }
        }
        let _ = rx
            .recv_timeout(Duration::from_secs(5))
            .map(|message| app.update(message));
        println!("{}", screen(&mut app, 130, 50).join("\n"));
        assert!(asked >= 1, "the model asked nothing");
        assert!(previewed, "the plan came at once, not as it was written");
        let plans = app.transcript.items.iter();
        assert!(plans.filter(|item| matches!(item, Item::Plan(_))).count() == 1);
        assert!(app.plan_offer.is_some());
    }

    /// A pasted image reaches the model through the real daemon: run by hand as
    /// [`a_real_turn_reaches_the_screen`]. It spends one small turn.
    #[test]
    #[ignore]
    fn a_pasted_image_reaches_the_model() {
        // 32 × 32 pixels, all red.
        const RED_PNG: [u8; 96] = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 32, 0, 0, 0, 32,
            8, 2, 0, 0, 0, 252, 24, 237, 163, 0, 0, 0, 39, 73, 68, 65, 84, 120, 218, 237, 205, 177,
            9, 0, 0, 8, 192, 176, 254, 255, 180, 94, 225, 32, 4, 178, 167, 169, 83, 9, 4, 2, 129,
            64, 32, 16, 8, 4, 130, 47, 193, 2, 50, 195, 252, 46, 112, 253, 35, 61, 0, 0, 0, 0, 73,
            69, 78, 68, 174, 66, 96, 130,
        ];
        let pictures = tempfile::tempdir().unwrap();
        let image = pictures.path().join("carré rouge.png");
        std::fs::write(&image, RED_PNG).unwrap();
        let Some(mut run) = LiveTurn::start_signed_in() else {
            return;
        };
        // Pasted as a Windows terminal pastes a path with a space: quoted.
        run.app
            .update(Msg::Term(Event::Paste(format!("\"{}\"", image.display()))));
        assert_eq!(run.app.editor.text(), "[Image #1] ");
        run.submit("De quelle couleur est cette image ? Regarde-la, puis réponds en un seul mot.");
        {
            let sent = run.app.sent.borrow();
            let (_, start) = sent
                .iter()
                .find(|(method, _)| *method == "harness_start")
                .unwrap();
            assert_eq!(
                start["images"],
                json!([{
                    "name": "image-1.png",
                    "content": format!("data:image/png;base64,{}", paste::base64(&RED_PNG)),
                }])
            );
        }
        run.wait("image turn completes", |run| !run.app.busy);
        let answer = run
            .app
            .transcript
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Assistant { text, live: false } => Some(text.to_lowercase()),
                _ => None,
            })
            .collect::<String>();
        assert!(answer.contains("rouge"), "{answer}");
    }

    /// A session closed, then resumed by `orcli resume <id>`: its conversation is back on
    /// screen and its engine remembers it. Run by hand as [`a_real_turn_reaches_the_screen`];
    /// it spends two small turns.
    #[test]
    #[ignore]
    fn a_closed_session_is_resumed_with_its_memory() {
        let harness = real_harness();
        let data = PathBuf::from(std::env::var_os("ORCLI_E2E_DATA").expect("ORCLI_E2E_DATA"));
        let folder = tempfile::tempdir().unwrap();
        let (tx, rx) = channel();
        let events = tx.clone();
        let daemon = Arc::new(
            Daemon::start(&harness, &data, move |incoming| {
                let _ = events.send(Msg::Daemon(incoming));
            })
            .unwrap(),
        );
        let wait = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(180);
            while !done(app) {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                app.update(rx.recv_timeout(left).expect("the harness answers in time"));
            }
        };
        let session = |resume| Settings {
            folder: folder.path().to_owned(),
            placement: Some("folder".into()),
            mode: "auto".into(),
            resume,
            ..settings()
        };
        let mut first = App::new(Some(Arc::clone(&daemon)), tx.clone(), session(None));
        first.boot();
        wait(&mut first, &|app| app.settings.engine.is_some());
        type_text(
            &mut first,
            "Retiens le mot ananas. Réponds seulement ok, sans outil.",
        );
        press(&mut first, KeyCode::Enter);
        // The message goes by itself once the engine's sign-in is read.
        while !first.busy {
            first.update(
                rx.recv_timeout(Duration::from_secs(180))
                    .expect("the harness answers"),
            );
        }
        wait(&mut first, &|app| !app.busy);
        let task = first.task.clone().expect("a task");
        // `/nouveau` closes the task, as leaving orcli does; resumed once it is closed.
        type_text(&mut first, "/nouveau");
        press(&mut first, KeyCode::Enter);
        drop(first);
        let closed = |message: &Msg| {
            matches!(message, Msg::Daemon(Incoming::Event(event))
                if event["taskId"] == task.as_str() && event["state"] == "closed")
        };
        while !closed(
            &rx.recv_timeout(Duration::from_secs(60))
                .expect("the task closes"),
        ) {}

        let mut second = App::new(Some(daemon), tx, session(Some(Resume::Id(task.clone()))));
        second.boot();
        wait(&mut second, &|app| {
            app.task.as_deref() == Some(task.as_str()) && !app.transcript.is_empty()
        });
        assert!(
            second
                .transcript
                .items
                .iter()
                .any(|item| matches!(item, Item::User(text) if text.contains("ananas"))),
            "{:?}",
            second.transcript.items
        );
        type_text(
            &mut second,
            "Quel mot devais-tu retenir ? Un seul mot, sans outil.",
        );
        press(&mut second, KeyCode::Enter);
        wait(&mut second, &|app| !app.busy);
        println!("{}", screen(&mut second, 130, 24).join("\n"));
        let last = second
            .transcript
            .items
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::Assistant { text, .. } => Some(text.to_lowercase()),
                _ => None,
            });
        assert!(last.is_some_and(|text| text.contains("ananas")));
    }
}
