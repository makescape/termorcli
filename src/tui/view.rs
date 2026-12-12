//! The screen: the opening view or the session (conversation, status line, input or
//! permission card, sidebar), a footer, and the dialog that may open over them.
use super::activity;
use super::app::{App, Area, Find, InputArea, LinkArea, Phase, UpdateNotice, BYPASS, PLAN};
use super::dialog::{
    self, Dialog, EndpointForm, EndpointStep, OpenRouterConnect, Picker, PickerKind, Report,
    SignIn, SignInKind,
};
use super::files;
use super::icon;
use super::keymap::{Action as KeyAction, Keys};
use super::modal;
use super::paste;
use super::sessions;
use super::theme::{
    self, BLUE, BORDER, BORDER_DIM, CYAN, FAINT, GREEN, HINT, LINK, MUTED, ORANGE, RED, STRONG,
    SURFACE, TEXT, YELLOW,
};
use super::transcript::{self, Item, SPINNER};
use super::wrap::{pad, truncate, width, wrap};
use crate::i18n;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;
use serde_json::Value;
use unicode_width::UnicodeWidthChar;

/// Rows of text the input shows before it scrolls.
const INPUT_ROWS: usize = 8;
/// Columns from which the session shows its sidebar.
pub(super) const WIDE: u16 = 110;
const SIDEBAR: u16 = 40;
/// Columns the diagnosis takes at most: its longest rows are paths and verdicts.
const REPORT_WIDTH: u16 = 100;
/// Messages in line shown above the status line; the rest are counted.
const QUEUE_SHOWN: usize = 3;

fn key_hints(keys: &Keys, hints: &[(KeyAction, &str)]) -> String {
    hints
        .iter()
        .filter_map(|(action, what)| keys.label(*action).map(|key| format!("{key} {what}")))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn vertical_keys(keys: &Keys) -> String {
    let up = keys.label(KeyAction::Up);
    let down = keys.label(KeyAction::Down);
    if (up.as_deref(), down.as_deref()) == (Some("↑"), Some("↓")) {
        "↑↓".to_owned()
    } else {
        up.into_iter().chain(down).collect::<Vec<_>>().join(" ")
    }
}

/// A hint of the hint bar: a key and what it does. Without a key, a plain word
/// (`2 queued`).
type Hint = (String, String);

fn hint(keys: &Keys, action: KeyAction, what: &str) -> Option<Hint> {
    keys.label(action)
        .map(|key| (modal::hint_key(&key), what.to_owned()))
}

/// `Key:action  │  Key:action`, as Grok's hints: the key bold `TEXT`, `:action` and the
/// bars between two hints `HINT`. The hints that do not fit in `room` are left out from
/// the last.
fn hint_bar(hints: &[Hint], room: usize) -> Line<'static> {
    const BAR: &str = "  │  ";
    let mut spans = Vec::new();
    let mut used = 0;
    for (key, what) in hints {
        let bar = if spans.is_empty() { 0 } else { width(BAR) };
        let wide = match key.is_empty() {
            true => width(what),
            false => width(key) + 1 + width(what),
        };
        if used + bar + wide > room {
            break;
        }
        used += bar + wide;
        if bar > 0 {
            // Quieter than the action words, as Grok's: `HINT` dimmed.
            spans.push(Span::styled(
                BAR,
                theme::fg(HINT).add_modifier(Modifier::DIM),
            ));
        }
        if key.is_empty() {
            spans.push(Span::styled(what.clone(), theme::fg(HINT)));
        } else {
            spans.push(Span::styled(key.clone(), theme::bold(TEXT)));
            spans.push(Span::styled(format!(":{what}"), theme::fg(HINT)));
        }
    }
    Line::from(spans)
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    *app.drawn.borrow_mut() = super::app::Drawn {
        columns: area.width,
        ..Default::default()
    };
    if area.width >= WIDE {
        app.sidebar_overlay = false;
    }
    let palette = app.palette();
    theme::with_custom(palette, app.custom_theme(), || {
        // The canvas is painted in both palettes, as Grok paints its own: every widget sits
        // on it, and no cell keeps the terminal's background.
        frame.render_widget(Block::new().style(theme::on_canvas(TEXT)), area);
        modal::take_close();
        modal::take_bounds();
        draw_screen(frame, app, area);
        app.drawn.borrow_mut().dialog = modal::take_bounds().map(|rect| Area {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        });
        app.drawn.borrow_mut().close = modal::take_close().map(|close| Area {
            x: close.x,
            y: close.y,
            width: close.width,
            height: close.height,
        });
        selection(frame, app);
    });
}

fn draw_screen(frame: &mut Frame, app: &mut App, area: Rect) {
    INPUT_SLOT.set(None);
    ASKED_HINTS.take();
    let custom_theme = app.custom_theme();
    if let Some(Dialog::Diff(viewer)) = &mut app.dialog {
        viewer.set_palette(theme::current(), custom_theme);
    }
    // Only the CLI's startup picker replaces the whole screen.
    if !app.sessions_modal {
        match &app.dialog {
            Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Session => {
                return sessions_screen(frame, area, app, picker);
            }
            Some(Dialog::Rename {
                picker: Some(picker),
                input,
                error,
                ..
            }) => {
                sessions_screen(frame, area, app, picker);
                line_input_box(
                    frame,
                    area,
                    input,
                    error.as_deref(),
                    &app.keys,
                    tr!("Rename session", "Renommer la session"),
                    tr!("save", "enregistrer"),
                );
                return;
            }
            _ => {}
        }
    }
    let home_screen = app.home() && !app.finding();
    // The docked sidebar takes the whole height at the right; the rest is Grok's column,
    // its footer included.
    let side = match !home_screen && area.width >= WIDE && !app.sidebar_hidden {
        true => SIDEBAR,
        false => 0,
    };
    let [column, aside] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(side)]).areas(area);
    // Grok's frame: a blank row above the first row, one between the composer and the
    // footer and one under the footer, while the terminal is tall enough to spare them.
    let spare = u16::from(roomy(area));
    let [_, main, _, bottom, _] = Layout::vertical([
        Constraint::Length(spare),
        Constraint::Min(0),
        Constraint::Length(spare),
        Constraint::Length(1),
        Constraint::Length(spare),
    ])
    .areas(column);
    if home_screen {
        home(frame, main, app);
    } else {
        session(frame, main, app, side > 0);
        if side > 0 {
            sidebar(frame, aside, app);
        }
    }
    if app.sidebar_overlay {
        let panel_width = main.width.min(SIDEBAR);
        let panel = Rect::new(main.right() - panel_width, main.y, panel_width, main.height);
        frame.render_widget(Clear, panel);
        frame.render_widget(Block::new().style(theme::on_surface(TEXT)), panel);
        sidebar(frame, panel, app);
        let close: Vec<Hint> = hint(&app.keys, KeyAction::Cancel, tr!("close", "fermer"))
            .into_iter()
            .collect();
        let bar = hint_bar(&close, usize::from(bottom.width.saturating_sub(1)));
        frame.render_widget(Paragraph::new(bar).right_aligned(), bottom);
        return;
    }
    footer(frame, bottom, app);
    match &app.dialog {
        // A menu the message opened is drawn with the input, above it.
        Some(Dialog::Picker(picker)) if picker.inline => {}
        Some(Dialog::Picker(picker)) if picker.kind == PickerKind::Session => {
            sessions_modal(frame, area, app, picker);
        }
        Some(Dialog::LoadingSessions) => notice_box(
            frame,
            area,
            dialog::command_title("resume"),
            tr!("Loading sessions…", "Chargement des sessions…"),
            &app.keys,
        ),
        Some(Dialog::CheckingLogin { name, .. }) => notice_box(
            frame,
            area,
            dialog::command_title("login"),
            &trf!(
                "Checking {name} sign-in…",
                "Vérification de la connexion à {name}…"
            ),
            &app.keys,
        ),
        Some(Dialog::Arguments(form)) => arguments_box(frame, area, form, &app.keys),
        Some(Dialog::Notice { title, message }) => {
            notice_box(frame, area, title, message, &app.keys)
        }
        Some(Dialog::Find) => {
            if let Some(find) = &app.find {
                find_modal(frame, area, find, &app.keys);
            }
        }
        // Only the permission control on the composer's border has a quick list.
        Some(Dialog::Picker(picker)) => match INPUT_SLOT.get().filter(|_| against_composer(picker))
        {
            Some(slot) => {
                menu(frame, slot, picker, &app.keys, true);
            }
            None => picker_box(frame, area, picker, app),
        },
        Some(Dialog::SignIn(sign_in)) => sign_in_box(
            frame,
            area,
            sign_in,
            app.hover.as_ref(),
            &app.drawn,
            &app.keys,
        ),
        Some(Dialog::Report(report)) => {
            let scroll = match report.shows_status() {
                true => status_box(frame, area, app),
                false => Some(report_box(frame, area, report, app)),
            };
            if let (Some(scroll), Some(Dialog::Report(report))) = (scroll, &mut app.dialog) {
                report.scroll = scroll;
            }
        }
        Some(Dialog::Diff(viewer)) => diff_box(frame, area, viewer, &app.keys),
        Some(Dialog::ConfirmUndo) => confirm_undo_box(frame, area, &app.keys),
        Some(Dialog::Agent { id, offset, .. }) => agent_box(frame, area, app, id, *offset),
        Some(Dialog::Rename {
            picker,
            input,
            error,
            ..
        }) => {
            if let Some(picker) = picker {
                sessions_modal(frame, area, app, picker);
            }
            line_input_box(
                frame,
                area,
                input,
                error.as_deref(),
                &app.keys,
                tr!("Rename session", "Renommer la session"),
                tr!("save", "enregistrer"),
            );
        }
        Some(Dialog::DenialNote { input, error, .. }) => line_input_box(
            frame,
            area,
            input,
            error.as_deref(),
            &app.keys,
            tr!("Tell the model why", "Dis au modèle pourquoi"),
            tr!("send", "envoyer"),
        ),
        Some(Dialog::PlanNote { input, error }) => line_input_box(
            frame,
            area,
            input,
            error.as_deref(),
            &app.keys,
            tr!(
                "Plan feedback (optional)",
                "Remarque sur le plan (facultative)"
            ),
            tr!("keep planning", "continuer à planifier"),
        ),
        Some(Dialog::Confirm { title, message, .. }) => {
            confirm_box(frame, area, title, message, &app.keys);
        }
        // Over the screen from under the first row to the composer; its line of `a` and
        // its confirmation of `x` over it.
        Some(Dialog::Mcp) => {
            let rows = super::mcp_panel::draw(frame, area, main, INPUT_SLOT.get(), app);
            app.drawn.borrow_mut().mcp_rows = rows
                .into_iter()
                .map(|(rect, sel)| {
                    let (x, y, width, height) = (rect.x, rect.y, rect.width, rect.height);
                    (
                        Area {
                            x,
                            y,
                            width,
                            height,
                        },
                        sel,
                    )
                })
                .collect();
            let panel = &app.mcps.panel;
            if let Some((input, error)) = &panel.adding {
                line_input_box(
                    frame,
                    area,
                    input,
                    error.as_deref(),
                    &app.keys,
                    tr!("Add an MCP server", "Ajouter un serveur MCP"),
                    tr!("add", "ajouter"),
                );
            } else if let Some((_, name)) = &panel.removing {
                let message = trf!(
                    "Remove {name} from the harness's own file?",
                    "Retirer {name} du fichier propre au harness ?"
                );
                let title = tr!("Remove an MCP server", "Retirer un serveur MCP");
                confirm_box(frame, area, title, &message, &app.keys);
            }
        }
        // Drawn below: it keeps its scroll within its rows.
        Some(Dialog::Help(_)) | Some(Dialog::Reader(_)) | None => {}
    }
    // The reader, as Grok's: over the screen from under the first row to the composer's
    // last row, three columns in on each side; the first row behind it dimmed, the composer
    // idle, and what is behind showing through its margins.
    if let Some(Dialog::Reader(reader)) = &mut app.dialog {
        let header = Rect {
            height: main.height.min(1),
            ..main
        };
        let buffer = frame.buffer_mut();
        for x in header.left()..header.right() {
            for y in header.top()..header.bottom() {
                buffer[(x, y)].set_fg(theme::color(FAINT));
            }
        }
        let over = Rect {
            x: main.x + (SIDE + 1).min(main.width / 2),
            y: main.y + 1,
            width: main.width.saturating_sub(2 * (SIDE + 1)),
            height: main.height.saturating_sub(2),
        }
        .intersection(main);
        super::reader::draw(frame, over, reader);
    }
    if matches!(app.dialog, Some(Dialog::Help(_))) {
        super::help::draw(frame, area, app);
    }
    if let Some(Dialog::Diff(viewer)) = &mut app.dialog {
        viewer.page = usize::from(area.height.saturating_sub(area.height / 5 + 9)).max(1);
    }
}

/// Rows from which the screen keeps Grok's blank rows: above the first row, under it,
/// between the composer and the footer, and under the footer.
const ROOMY: u16 = 16;

fn roomy(area: Rect) -> bool {
    area.height >= ROOMY
}

/// Columns of margin on each side of the screen's bands (first row, conversation,
/// composer, footer), as Grok's.
const SIDE: u16 = 2;

/// The columns of text an input box `outer` columns wide holds: its borders, its margins
/// and its prompt `❯ ` off.
fn input_text_width(outer: u16) -> usize {
    usize::from(outer.saturating_sub(6)).max(1)
}

/// Its rows of text and its two borders, as Grok's: what it runs with is on its border.
fn input_height(app: &App, outer: u16) -> u16 {
    let rows = app.editor.layout(input_text_width(outer)).0.len();
    rows.min(INPUT_ROWS) as u16 + 2 + u16::from(app.history_query().is_some())
}

/// A raised panel with a thick bar on its left: a card. Its rows two columns after the
/// bar, as Grok's, a blank row above and below them.
fn panel(frame: &mut Frame, area: Rect) -> Rect {
    let block = Block::new()
        .borders(Borders::LEFT)
        .border_type(BorderType::Thick)
        .border_style(theme::on_surface(TEXT))
        .style(theme::on_surface(TEXT));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    Rect {
        x: inner.x + 2,
        y: inner.y + 1,
        width: inner.width.saturating_sub(3),
        height: inner.height.saturating_sub(2),
    }
}

/// The composer, as Grok's: a rounded border on the canvas, the prompt `❯ ` before its text,
/// and what the next turn runs with on its bottom border (model, effort, speed, mode, each
/// a click away from its list), the border tinted by the mode.
fn input(frame: &mut Frame, mut area: Rect, app: &App) {
    if let Some(query) = app.history_query().filter(|_| area.height > 0) {
        area.height -= 1;
        let label = trf!("history: {query}", "historique : {query}");
        let row = Rect::new(area.x, area.bottom(), area.width, 1);
        frame.render_widget(
            Paragraph::new(truncate(&label, usize::from(row.width))).style(theme::fg(MUTED)),
            row,
        );
        if row.width > 0 {
            frame.set_cursor_position(Position::new(
                row.x + width(&label).min(usize::from(row.width - 1)) as u16,
                row.y,
            ));
        }
    }
    // Idle while the focus is on the conversation or the reader is open over it.
    let idle = app.composer_idle || matches!(app.dialog, Some(Dialog::Reader(_)));
    let (word, tint) = mode_look(&app.settings.mode, app.bash_harness);
    let border = if idle { theme::BORDER_IDLE } else { tint };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::on_canvas(border))
        .style(theme::on_canvas(if idle { MUTED } else { STRONG }));
    let inside = block.inner(area);
    frame.render_widget(block, area);
    // A column of margin and the prompt; rows that wrap stay under the text.
    let text = Rect {
        x: inside.x + 3,
        width: inside.width.saturating_sub(4),
        ..inside
    };
    let columns = input_text_width(area.width);
    let (rows, (row, column)) = app.editor.layout(columns);
    let shown = usize::from(text.height).max(1);
    let first = (row + 1).saturating_sub(shown);
    // Dimmer still while the focus is elsewhere, in the grey of a border, as Grok's.
    let placeholder = theme::fg(if idle { BORDER } else { FAINT });
    let lines: Vec<Line> = match app.editor.is_empty() {
        true if app.shell_mode => vec![Line::styled(
            tr!("Type a shell command…", "Saisis une commande shell…"),
            placeholder,
        )],
        true => vec![Line::styled(
            tr!("Ask anything…", "Demande quelque chose…"),
            placeholder,
        )],
        false => {
            let starts = app.editor.row_starts(columns);
            let selected = app.editor.selection();
            let names = app.mention_names();
            let mut blocks = app.editor.blocks().collect::<Vec<_>>();
            // A command typed at the start (`/`, `/mo`, `/model`) in blue, as Grok's.
            let text = app.editor.text();
            if text.starts_with('/') && !app.shell_mode {
                let end = text.find(char::is_whitespace).unwrap_or(text.len());
                blocks.push(0..end);
            }
            rows.iter()
                .enumerate()
                .skip(first)
                .take(shown)
                .map(|(at, row)| {
                    let start = starts.get(at).copied().unwrap_or_default();
                    input_row(row, start, selected.as_ref(), &names, &blocks)
                })
                .collect()
        }
    };
    frame.render_widget(Paragraph::new(lines), text);
    if inside.height > 0 && inside.width > 3 {
        let prompt = match (app.shell_mode, idle) {
            (true, _) => Span::styled("!", theme::bold(YELLOW)),
            (false, true) => Span::styled("❯", theme::fg(theme::FOCUS)),
            (false, false) => Span::styled("❯", theme::fg(TEXT)),
        };
        frame.render_widget(
            Paragraph::new(prompt),
            Rect::new(inside.x + 1, inside.y, 1, 1),
        );
    }
    // Where a click finds its character; not under a dialog, which draws over the input.
    if app.typing() {
        app.drawn.borrow_mut().input = Some(InputArea {
            x: text.x,
            y: text.y,
            width: text.width,
            height: text.height,
            first,
            columns,
        });
    }
    border_labels(frame, area, app, word, idle);
    if app.typing() {
        frame.set_cursor_position(Position::new(
            text.x + column as u16,
            text.y + (row - first) as u16,
        ));
    }
    if let Some(Dialog::Picker(picker)) = &app.dialog {
        // With not even a row above the input (a terminal a few rows high) it is not
        // drawn; its keys stay the footer's and Esc closes it.
        if picker.inline {
            menu(frame, area, picker, &app.keys, false);
        }
    }
}

/// The mode's word on the composer's border, in its colour, and the border's tint, as
/// Auto keeps the plain `BORDER` and shows its colored label.
fn mode_look(mode: &str, bash: bool) -> (Option<(String, Style)>, Color) {
    if bash {
        let (mode, style, border) = match mode {
            PLAN => ("plan", theme::fg(theme::PLAN), theme::PLAN_BORDER),
            BYPASS => ("yolo", theme::fg(MUTED), BORDER),
            _ => ("auto", theme::fg(theme::AUTO_REVIEW), BORDER),
        };
        return (Some((format!("{mode} · Bubblewrap"), style)), border);
    }
    match mode {
        // No card and no sandbox: said where the eye goes before each message.
        BYPASS => (
            Some(("⏵⏵ bypass permissions on".to_owned(), theme::bold(RED))),
            theme::BYPASS_BORDER,
        ),
        // Shift+tab's other side: the next turn changes nothing.
        PLAN => (
            Some(("plan".to_owned(), theme::fg(theme::PLAN))),
            theme::PLAN_BORDER,
        ),
        // Grok tints the border for plan only; auto-review keeps `BORDER`, its word in colour.
        "auto" => (
            Some(("auto".to_owned(), theme::fg(theme::AUTO_REVIEW))),
            BORDER,
        ),
        other => (Some((other.to_owned(), theme::fg(MUTED))), BORDER),
    }
}

/// The composer's bottom border: context after any Shell or Vim label on the left, and
/// `─ GPT-6.2-Sol (high, Fast) · plan ─╯`, each part a click away from its list.
/// When the border is too short, the speed goes first, then the effort, then the model
/// is cut; the mode's word stays.
fn border_labels(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    word: Option<(String, Style)>,
    idle: bool,
) {
    if area.height < 2 || area.width < 8 {
        return;
    }
    let y = area.bottom() - 1;
    let dim = |style: Style| if idle { theme::fg(FAINT) } else { style };
    let mut left = 0;
    let label = if app.shell_mode {
        Some((tr!("! Shell", "! Shell"), YELLOW))
    } else if app.settings.chrome.vim == Some(true) {
        Some(if app.vim_normal {
            (tr!("Normal", "Normal"), BLUE)
        } else {
            (tr!("Insert", "Insertion"), BLUE)
        })
    } else {
        None
    };
    if let Some((name, color)) = label {
        let label = format!(" {name} ");
        left = width(&label) + 1;
        frame.render_widget(
            Paragraph::new(Span::styled(label, theme::bold(color))),
            Rect::new(area.x + 2, y, area.width - 4, 1),
        );
    }
    // Inside `╰─` and `─╯`, a space each side, and the shell's label.
    let room = usize::from(area.width).saturating_sub(6 + left);
    let model = app.model_name();
    let parts = |effort: bool, speed: bool, model: &str| {
        let mut parts: Vec<(Span<'static>, Option<&'static str>)> = Vec::new();
        let separator = || (Span::styled(" · ", theme::fg(FAINT)), None);
        parts.push((
            Span::styled(model.to_owned(), dim(theme::fg(MUTED))),
            Some("model"),
        ));
        let effort = app.effort_name().filter(|_| effort);
        let speed = app.speed_name().filter(|_| speed);
        if effort.is_some() || speed.is_some() {
            parts.push((Span::styled(" (", dim(theme::fg(MUTED))), None));
            let both = effort.is_some() && speed.is_some();
            if let Some(effort) = effort {
                parts.push((Span::styled(effort, dim(theme::fg(MUTED))), Some("effort")));
            }
            if let Some(speed) = speed {
                if both {
                    parts.push((Span::styled(", ", dim(theme::fg(MUTED))), None));
                }
                parts.push((Span::styled(speed, dim(theme::fg(MUTED))), Some("speed")));
            }
            parts.push((Span::styled(")", dim(theme::fg(MUTED))), None));
        }
        if let Some((word, style)) = &word {
            parts.push(separator());
            parts.push((Span::styled(word.clone(), dim(*style)), Some("mode")));
        }
        parts
    };
    let wide = |parts: &[(Span, Option<&str>)]| parts.iter().map(|(span, _)| span.width()).sum();
    let mut chosen = [(true, true), (true, false), (false, false)]
        .into_iter()
        .map(|(effort, speed)| parts(effort, speed, &model))
        .find(|parts| wide(parts) <= room);
    if chosen.is_none() {
        // The model cut to what is left beside the mode's word.
        let word = word.as_ref().map_or(0, |(word, _)| width(word) + 3);
        let model = truncate(&model, room.saturating_sub(word));
        chosen = Some(parts(false, false, &model)).filter(|parts| wide(parts) <= room);
    }
    let Some(parts) = chosen.filter(|parts| !parts.is_empty()) else {
        return;
    };
    let label: usize = wide(&parts);
    if app.settings.chrome.show_composer_context() {
        // Keep a trailing space and one cell of the border before the model.
        let available = room.saturating_sub(label + 2);
        if let Some([mut prefix, mut remaining]) = context_label(&app.activity, " ", available) {
            prefix.style = dim(prefix.style);
            remaining.style = dim(remaining.style);
            let line = Line::from(vec![prefix, remaining, Span::raw(" ")]);
            let rect = Rect::new(area.x + 2 + left as u16, y, line.width() as u16, 1);
            frame.render_widget(Paragraph::new(line), rect);
        }
    }
    let mut x = area.right() - 3 - label as u16;
    let mut spans = vec![Span::styled(" ", theme::fg(FAINT))];
    for (span, command) in parts {
        let span_width = span.width() as u16;
        if let (Some(command), true) = (command, app.dialog.is_none()) {
            app.drawn.borrow_mut().toolbar.push((
                Area {
                    x,
                    y,
                    width: span_width,
                    height: 1,
                },
                command,
            ));
        }
        x += span_width;
        spans.push(span);
    }
    spans.push(Span::styled(" ", theme::fg(FAINT)));
    frame.render_widget(
        Paragraph::new(Line::from(spans)),
        Rect::new(area.right() - 4 - label as u16, y, label as u16 + 2, 1),
    );
}

/// Rows a menu shows at most, as Grok's: an entry whose description wraps takes several.
const MENU_ROWS: usize = 8;
/// Rows a description of a menu wraps to at most, the last one ending with `…`.
const MENU_HINT_ROWS: usize = 3;

/// Permission mode is a toolbar control. Every slash command opens a modal.
fn quick(kind: PickerKind) -> bool {
    kind == PickerKind::Mode
}

/// A row of a menu as wide as `room`, on `style`'s background to its end.
fn filled(mut spans: Vec<Span<'static>>, room: usize, style: Style) -> Line<'static> {
    let used: usize = spans.iter().map(Span::width).sum();
    if used < room {
        spans.push(Span::styled(" ".repeat(room - used), style));
    }
    Line::from(spans)
}

/// A rule of a menu, `─` in the surface's grey on the canvas, with `left` after its first
/// two cells and `right` before its last one.
fn menu_rule(left: Vec<Span<'static>>, right: Vec<Span<'static>>, room: usize) -> Line<'static> {
    let rule = theme::fg(SURFACE).bg(theme::color(theme::CANVAS));
    let used: usize = left.iter().chain(&right).map(Span::width).sum();
    let mut spans = vec![Span::styled("──", rule)];
    let (left, right) = match used + 3 <= room {
        true => (left, right),
        false => (Vec::new(), Vec::new()),
    };
    let used: usize = left.iter().chain(&right).map(Span::width).sum();
    spans.extend(left);
    spans.push(Span::styled(
        "─".repeat(room.saturating_sub(used + 3)),
        rule,
    ));
    spans.extend(right);
    spans.push(Span::styled("─", rule));
    Line::from(spans)
}

/// A menu against the input, as Grok shows its own: the menus a character typed in the
/// message opens (`/`, `$`, `@`) and the permission toolbar. Above the input, as wide
/// as it, between two rules, the number of
/// matches at the right end of the first (`i/N` for files). Each entry is `  name   what it
/// is` on the surface, the selected one `❯ name` in the selected style from its marker on;
/// a long description wraps to three rows, then `…`. A list longer than its rows has a
/// scroll track in its last column. A quick list names itself and its filter on its first
/// rule; its keys are the footer's. When the screen leaves fewer rows above the input
/// than the list wants, it shows fewer; with none, it says so: `false`, and the caller
/// opens it elsewhere.
fn menu(frame: &mut Frame, input: Rect, picker: &Picker, keys: &Keys, quick: bool) -> bool {
    // Its two rules and one entry at least, above the input.
    let most_rows = MENU_ROWS.min(usize::from(input.y).saturating_sub(2));
    if most_rows == 0 {
        return false;
    }
    let visible = picker.visible();
    let room = usize::from(input.width);
    // The entries' rows: rows that scroll leave two columns, a margin and the track.
    let rows_of = |room: usize| -> Vec<Vec<Line<'static>>> {
        visible
            .iter()
            .enumerate()
            .map(|(at, choice)| menu_entry(picker, choice, at == picker.selected, room))
            .collect()
    };
    let mut entries = rows_of(room);
    let total_rows: usize = entries.iter().map(Vec::len).sum();
    let scrolls = total_rows > most_rows && room > 12;
    let rows_room = if scrolls { room - 2 } else { room };
    if scrolls {
        entries = rows_of(rows_room);
    }
    // From the first entry that leaves the selected one in view, as many as fit.
    let mut first = 0;
    let rows_to = |from: usize, to: usize| entries[from..=to].iter().map(Vec::len).sum::<usize>();
    let selected = picker.selected.min(entries.len().saturating_sub(1));
    while !entries.is_empty() && first < selected && rows_to(first, selected) > most_rows {
        first += 1;
    }
    let mut lines: Vec<Line> = Vec::new();
    let mut shown = 0;
    for rows in entries.iter().skip(first) {
        if !lines.is_empty() && lines.len() + rows.len() > most_rows {
            break;
        }
        lines.extend(rows.iter().take(most_rows).cloned());
        shown += 1;
    }
    if scrolls {
        // Grok's track: the panel's grey, its thumb `FAINT`, by the entries in view.
        let count = entries.len().max(1);
        let height = lines.len();
        let thumb = (height * shown).div_ceil(count).clamp(1, height);
        let top = (height * first / count).min(height - thumb);
        for (row, line) in lines.iter_mut().enumerate() {
            let shade = match (top..top + thumb).contains(&row) {
                true => FAINT,
                false => theme::PANEL,
            };
            line.spans
                .push(Span::styled(" ", theme::on_surface(STRONG)));
            line.spans
                .push(Span::styled(" ", theme::fg(shade).bg(theme::color(shade))));
        }
    }
    if visible.is_empty() {
        let empty = match (picker.choices.is_empty(), picker.empty, picker.kind) {
            (true, Some(empty), _) => empty.to_owned(),
            (_, _, PickerKind::Command) => keys.label(KeyAction::Submit).map_or_else(
                || tr!("no command of that name", "aucune commande de ce nom").to_owned(),
                |key| {
                    trf!(
                        "no command of that name: {key} sends the line as a message",
                        "aucune commande de ce nom : {key} envoie la ligne comme un message"
                    )
                },
            ),
            _ => tr!("no result", "aucun résultat").to_owned(),
        };
        lines.push(filled(
            vec![Span::styled(
                format!("    {}", truncate(&empty, room.saturating_sub(6))),
                theme::on_surface(FAINT),
            )],
            room,
            theme::on_surface(FAINT),
        ));
    }
    let count = match picker.kind {
        PickerKind::File if !visible.is_empty() => {
            format!("{}/{}", selected + 1, visible.len())
        }
        _ => visible.len().to_string(),
    };
    let count = vec![Span::styled(count, theme::on_canvas(HINT))];
    let mut title = Vec::new();
    if quick {
        title.push(Span::styled(" ", theme::on_canvas(FAINT)));
        title.push(Span::styled(
            picker.title.to_owned(),
            theme::on_canvas(STRONG).add_modifier(Modifier::BOLD),
        ));
        title.push(Span::styled("  › ", theme::on_canvas(HINT)));
        title.push(match picker.filter.is_empty() {
            true => Span::styled(
                tr!("type to filter", "tape pour filtrer"),
                theme::on_canvas(FAINT),
            ),
            false => Span::styled(picker.filter.clone(), theme::on_canvas(TEXT)),
        });
        title.push(Span::styled(" ", theme::on_canvas(FAINT)));
    }
    let top = menu_rule(title.clone(), count, room);
    let bottom = menu_rule(Vec::new(), Vec::new(), room);
    let height = lines.len() as u16 + 2;
    let area = Rect {
        y: input.y - height,
        height,
        ..input
    };
    modal::remember_bounds(area);
    frame.render_widget(Clear, area);
    let mut all = vec![top];
    all.extend(lines);
    all.push(bottom);
    frame.render_widget(Paragraph::new(all), area);
    if quick {
        // After the filter, which follows the title and `›`.
        let before: usize = title.iter().take(3).map(Span::width).sum();
        let at = before + width(&picker.filter);
        if at + 3 < room {
            frame.set_cursor_position(Position::new(area.x + 2 + at as u16, area.y));
        }
    }
    true
}

/// An entry of a menu `room` columns wide: `  name   what it is` on the surface; selected,
/// `❯ name` in the selected style from its marker to the end of the row, the two columns
/// before it on the surface, as Grok's. A long description wraps to three rows.
fn menu_entry(
    picker: &Picker,
    choice: &dialog::Choice,
    selected: bool,
    room: usize,
) -> Vec<Line<'static>> {
    let visible = picker.visible();
    // Two columns of margin, the marker, then the names, ending on one column.
    let inside = room.saturating_sub(4 + 2);
    let argument = |choice: &dialog::Choice| match picker.kind {
        PickerKind::Command => dialog::slash_argument(&choice.id).unwrap_or_default(),
        _ => "",
    };
    let widest = visible
        .iter()
        .map(|choice| {
            let argument = argument(choice);
            let label = width(&choice.label) + if choice.favorite { 2 } else { 0 };
            label
                + if argument.is_empty() {
                    0
                } else {
                    width(argument) + 1
                }
        })
        .max()
        .unwrap_or(0)
        .min(inside / 2);
    let hint_room = inside.saturating_sub(widest + 3);
    let base = match selected {
        true => theme::selected(),
        false => theme::on_surface(STRONG),
    };
    let quiet = match selected {
        true => theme::fg(HINT).bg(theme::color(theme::SELECTED_BG)),
        false => theme::on_surface(HINT),
    };
    let marker = vec![
        Span::styled("  ", theme::on_surface(STRONG)),
        Span::styled(if selected { "❯ " } else { "  " }, base),
    ];
    if picker.kind == PickerKind::File {
        let row = file_row(picker, choice, selected, room.saturating_sub(4));
        let mut spans = marker;
        spans.extend(row.spans);
        return vec![filled(spans, room, base)];
    }
    let mut name = String::new();
    if choice.favorite {
        name.push_str("◆ ");
    }
    name.push_str(&choice.label);
    let name = truncate(&name, widest);
    let argument = truncate(argument(choice), widest.saturating_sub(width(&name) + 1));
    let mut head = marker;
    head.push(Span::styled(name.clone(), base));
    let mut used = width(&name);
    if !argument.is_empty() {
        head.push(Span::styled(
            format!(" {argument}"),
            theme::fg(HINT).bg(base.bg.unwrap_or(theme::color(SURFACE))),
        ));
        used += width(&argument) + 1;
    }
    head.push(Span::styled(
        " ".repeat(widest.saturating_sub(used) + 3),
        base,
    ));
    let mut hints = match hint_room >= 8 {
        true => wrap(&choice.hint, hint_room),
        false => Vec::new(),
    };
    if hints.len() > MENU_HINT_ROWS {
        hints.truncate(MENU_HINT_ROWS);
        let last = format!("{}…", hints[MENU_HINT_ROWS - 1]);
        hints[MENU_HINT_ROWS - 1] = truncate(&last, hint_room);
    }
    let mut lines = Vec::new();
    let mut hints = hints.into_iter();
    let mut first = head;
    if let Some(hint) = hints.next() {
        first.push(Span::styled(hint, quiet));
    }
    lines.push(filled(first, room, base));
    for hint in hints {
        lines.push(filled(
            vec![
                Span::styled("  ", theme::on_surface(STRONG)),
                Span::styled(" ".repeat(2 + widest + 3), base),
                Span::styled(hint, quiet),
            ],
            room,
            base,
        ));
    }
    lines
}

fn file_row(
    picker: &Picker,
    choice: &dialog::Choice,
    selected: bool,
    room: usize,
) -> Line<'static> {
    let path = choice.label.as_str();
    let path_room = room.saturating_sub(1);
    if path_room == 0 {
        return Line::default();
    }
    let show_hint = !choice.hint.is_empty() && width(path) + width(&choice.hint) + 2 <= path_room;
    let base = if selected {
        theme::selected()
    } else {
        theme::on_surface(STRONG)
    };
    let letters = files::matches_path(path, &picker.filter, &picker.file_folder)
        .map_or_else(Vec::new, |matched| matched.letters);
    let mut spans = Vec::new();
    let mut start = 0;
    if width(path) > path_room {
        spans.push(Span::styled("…", base));
        let mut left = path_room - 1;
        start = path.len();
        for (at, ch) in path.char_indices().rev() {
            let columns = ch.width().unwrap_or(0);
            if columns > left {
                break;
            }
            left -= columns;
            start = at;
        }
    }
    // The letters typed, in blue and bold, as Grok marks them.
    let matched = base.fg(theme::color(BLUE)).add_modifier(Modifier::BOLD);
    spans.extend(path[start..].char_indices().map(|(at, ch)| {
        Span::styled(
            ch.to_string(),
            if letters.binary_search(&(start + at)).is_ok() {
                matched
            } else {
                base
            },
        )
    }));
    if show_hint {
        let quiet = match selected {
            true => theme::fg(HINT).bg(theme::color(theme::SELECTED_BG)),
            false => theme::on_surface(HINT),
        };
        spans.push(Span::styled(format!("  {}", choice.hint), quiet));
    }
    Line::from(spans)
}

/// A row of the input: its placeholders in blue, the text selected with the mouse on the
/// selection's background, a placeholder selected alone reversed. `start`: where the row
/// starts in the text.
fn input_row(
    row: &str,
    start: usize,
    selected: Option<&std::ops::Range<usize>>,
    names: &[String],
    blocks: &[std::ops::Range<usize>],
) -> Line<'static> {
    let mentions = paste::mentions(row, names);
    let only_one = selected.is_some_and(|range| blocks.contains(range));
    let style_at = |at: usize| {
        // A placeholder or a `$name` of a skill or an agent: drawn in blue.
        let image = blocks.iter().any(|range| range.contains(&(start + at)))
            || mentions.iter().any(|range| range.contains(&at));
        let chosen = selected.is_some_and(|range| range.contains(&(start + at)));
        match (image, chosen) {
            (true, true) if only_one => Style::new()
                .fg(theme::color(SURFACE))
                .bg(theme::color(BLUE))
                .add_modifier(Modifier::BOLD),
            (true, true) => Style::new()
                .fg(theme::color(BLUE))
                .bg(theme::color(theme::SELECTION)),
            (false, true) => Style::new().bg(theme::color(theme::SELECTION)),
            (true, false) => theme::on_canvas(BLUE),
            (false, false) => Style::new(),
        }
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut current: Option<(Style, String)> = None;
    for (at, ch) in row.char_indices() {
        let style = style_at(at);
        match &mut current {
            Some((same, text)) if *same == style => text.push(ch),
            _ => {
                if let Some((style, text)) = current.take() {
                    spans.push(Span::styled(text, style));
                }
                current = Some((style, ch.to_string()));
            }
        }
    }
    if let Some((style, text)) = current {
        spans.push(Span::styled(text, style));
    }
    Line::from(spans)
}

/// The question a card asks, as Grok's: `›  ` then the question bold italic, and what
/// waits after it.
fn card_question(question: &str, more: String) -> Line<'static> {
    Line::from(vec![
        Span::styled("›  ", theme::on_surface(HINT)),
        Span::styled(
            question.to_owned(),
            theme::on_surface(TEXT).add_modifier(Modifier::BOLD | Modifier::ITALIC),
        ),
        Span::styled(more, theme::on_surface(MUTED)),
    ])
}

/// An answer of a card as a radio row, `N (●) Label` chosen or `N (○) Label`, its digit
/// first (none for an answer that has none), the chosen one in the selected style to the
/// end of the row. A refusal not chosen is all `HINT`, as Grok's `No, reject`.
fn radio_row(
    digit: Option<usize>,
    label: &str,
    chosen: bool,
    refusal: bool,
    room: usize,
) -> Vec<Line<'static>> {
    let digit = digit.map_or_else(|| "  ".to_owned(), |digit| format!("{digit} "));
    let (mark, base, mark_style) = match (chosen, refusal) {
        (true, _) => ("(●) ", theme::selected(), theme::selected()),
        (false, true) => ("(○) ", theme::on_surface(HINT), theme::on_surface(HINT)),
        (false, false) => ("(○) ", theme::on_surface(STRONG), theme::on_surface(HINT)),
    };
    let bg = base.bg.unwrap_or(theme::color(SURFACE));
    let hang = width(&digit) + width(mark);
    wrap(label, room.saturating_sub(hang).max(1))
        .into_iter()
        .enumerate()
        .map(|(at, piece)| {
            let head = match at {
                0 => vec![
                    Span::styled(digit.clone(), theme::fg(TEXT).bg(bg)),
                    Span::styled(mark, mark_style),
                ],
                _ => vec![Span::styled(" ".repeat(hang), base)],
            };
            let mut spans = head;
            spans.push(Span::styled(piece, base));
            filled(spans, room, base)
        })
        .collect()
}

/// A command or code of a card, as Grok shows it: its first line behind `│`, the next
/// ones behind `┆`, and `·` where a line too long for the card goes on (the bars `HINT`),
/// highlighted in `language` (plain `TEXT` when it is empty) on the surface.
fn card_code(code: &str, language: &str, room: usize) -> Vec<Line<'static>> {
    let lines: Vec<&str> = code.lines().collect();
    let room = room.saturating_sub(2).max(1);
    let mut rows = Vec::new();
    let highlighted = super::code::line_rows(&lines, language, TEXT, room, Some(SURFACE));
    for (line_at, pieces) in highlighted.into_iter().enumerate() {
        for (piece_at, spans) in pieces.into_iter().enumerate() {
            let bar = match (line_at, piece_at) {
                (_, 1..) => "· ",
                (0, 0) => "│ ",
                _ => "┆ ",
            };
            let mut row = vec![Span::styled(bar, theme::on_surface(HINT))];
            row.extend(spans);
            rows.push(Line::from(row));
        }
    }
    rows
}

/// What a card shows of its input, and the language to highlight it in: the code of a
/// cell (Python unless it says), a shell's command alone (a string, or its words joined),
/// else the input as JSON.
pub(super) fn card_input(input: &Value) -> (String, &str) {
    if let Some(code) = input.get("code").and_then(Value::as_str) {
        let language = input["language"].as_str().unwrap_or("python");
        return (code.to_owned(), language);
    }
    match input.get("command") {
        Some(Value::String(command)) => return (command.clone(), "sh"),
        Some(Value::Array(words)) if words.iter().all(Value::is_string) => {
            let words: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
            return (words.join(" "), "sh");
        }
        _ => {}
    }
    if let Some(words) = input["argv"]
        .as_array()
        .filter(|words| !words.is_empty() && words.iter().all(Value::is_string))
    {
        let command = words
            .iter()
            .filter_map(Value::as_str)
            .map(|word| {
                if !word.is_empty()
                    && word
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"/._-:=+,@%".contains(&byte))
                {
                    word.to_owned()
                } else {
                    format!("'{}'", word.replace('\'', "'\\''"))
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        return (command, "sh");
    }
    match input.is_null() {
        true => (String::new(), ""),
        false => (input.to_string(), ""),
    }
}

/// A permission card, in the composer's place, as Grok's approval: the summary of what is
/// asked as its question (`Permission requested` without one), its command or code right
/// under it, then the answers the daemon offers as radio rows numbered from 1 (a digit
/// chooses and answers); its keys go to the footer.
fn card_lines(card: &Value, room: usize, height: usize, app: &App) -> Vec<Line<'static>> {
    let text = |key: &str| card[key].as_str().unwrap_or_default();
    let more = match app.cards.len() {
        0 | 1 => String::new(),
        count => trf!("  ({count} waiting)", "  ({count} en attente)"),
    };
    let question = match (text("summary").trim(), text("name")) {
        ("", "") => tr!("Permission requested", "Autorisation demandée").to_owned(),
        ("", name) => trf!(
            "Permission requested: {name}",
            "Autorisation demandée : {name}"
        ),
        (summary, _) => summary.to_owned(),
    };
    let question = truncate(&question, room.saturating_sub(3 + width(&more)).max(1));
    let mut lines = vec![card_question(&question, more)];
    let (input, language) = card_input(&card["input"]);
    let payload = app.card_payload().and_then(|result| result.as_ref().ok());
    let daemon_cut = payload.is_some_and(|payload| {
        payload["truncated"] == true
            || payload["payload"]
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .is_some_and(|full| full != card["input"])
    });
    let diff = card_write_diff(app, payload);
    let code = if let Some(diff) = diff {
        lines.extend(card_destination(card, room));
        // Leave the hint, taint, answers and conversation visible on short terminals.
        let visible = height.saturating_sub(lines.len() + 9).min(8);
        let path = card["input"]["path"].as_str().unwrap_or_default();
        lines.extend(super::diff::approval_rows(diff, path, room, visible));
        Vec::new()
    } else {
        let code = card_code(input.trim_end(), language, room);
        lines.extend(code.iter().take(8).cloned());
        code
    };
    let details =
        app.supports("cardPayloadProtocol") && (code.len() > 8 || daemon_cut || diff.is_some());
    if let Some(key) = app.keys.label(KeyAction::CardDetails).filter(|_| details) {
        lines.push(Line::styled(
            trf!("┆ … {key} full details", "┆ … {key} détails complets"),
            theme::on_surface(FAINT),
        ));
    } else if code.len() > 8 {
        let left = code.len() - 8;
        lines.push(Line::styled(
            trf!("┆ … {left} more line(s)", "┆ … {left} ligne(s) de plus"),
            theme::on_surface(FAINT),
        ));
    }
    if card["input"]["argv"].is_array() {
        for (field, label) in [
            ("cwd", tr!("Directory", "Dossier")),
            ("reason", tr!("Reason", "Motif")),
        ] {
            if let Some(value) = card["input"][field]
                .as_str()
                .filter(|value| !value.is_empty())
            {
                let detail = trf!("{label}: {value}", "{label} : {value}");
                lines.extend(card_code(&detail, "", room));
            }
        }
    }
    if let Some(taint) = card["taint"].as_str() {
        lines.push(Line::styled(taint.to_owned(), theme::on_surface(RED)));
    }
    lines.push(Line::default());
    let choices = dialog::card_answers(card);
    for (at, (label, key, decision, _)) in choices.iter().enumerate() {
        let label = format!("{label} ({key})");
        lines.extend(radio_row(
            Some(at + 1),
            &label,
            at == app.card_selected,
            *decision == "deny",
            room,
        ));
    }
    let rule = app.card_project_rule();
    if let Some((tool, server)) = rule {
        let label = trf!(
            "Always for this project: {tool} on {server}",
            "Toujours pour ce projet : {tool} sur {server}"
        );
        let label = app
            .keys
            .label(KeyAction::CardAllowProject)
            .map_or_else(|| label.clone(), |key| format!("{label} ({key})"));
        lines.extend(radio_row(
            Some(choices.len() + 1),
            &label,
            app.card_selected == choices.len(),
            false,
            room,
        ));
    }
    let count = choices.len() + usize::from(rule.is_some());
    let mut hints = vec![(format!("1–{count}"), tr!("answer", "répondre").to_owned())];
    hints.extend(modal::bound(
        &app.keys,
        &[(KeyAction::Complete, tr!("next option", "option suivante"))],
    ));
    if app.supports("denialNoteProtocol") {
        hints.extend(modal::bound(
            &app.keys,
            &[(
                KeyAction::CardDenyNote,
                tr!("deny with a note", "refuser avec une note"),
            )],
        ));
    }
    if rule.is_some() {
        hints.extend(modal::bound(
            &app.keys,
            &[(
                KeyAction::CardAllowProject,
                tr!("this project", "ce projet"),
            )],
        ));
    }
    if details {
        hints.extend(modal::bound(
            &app.keys,
            &[(KeyAction::CardDetails, tr!("details", "détails"))],
        ));
    }
    hints.extend(modal::bound(
        &app.keys,
        &[(KeyAction::Cancel, tr!("deny", "refuser"))],
    ));
    ASKED_HINTS.set(hints);
    lines
}

fn card_write_diff<'a>(app: &App, payload: Option<&'a Value>) -> Option<&'a Value> {
    if app.supports("cardWriteDiffProtocol") {
        payload.and_then(|payload| payload.get("writeDiff"))
    } else {
        None
    }
}

fn card_destination(card: &Value, room: usize) -> impl Iterator<Item = Line<'static>> {
    let path = card["input"]["path"].as_str().unwrap_or_default();
    wrap(&trf!("Destination: {path}", "Destination : {path}"), room)
        .into_iter()
        .map(|line| Line::styled(line, theme::on_surface(TEXT)))
}

/// A list row of a card: its mark and label, then its hint in the room left, to the end of
/// the row; the selected one in the selected style.
fn choice_row(mark: &str, label: &str, hint: &str, selected: bool, room: usize) -> Line<'static> {
    let label = truncate(&format!("{mark}{label}"), room);
    let left = room.saturating_sub(width(&label) + 2);
    let (style, quiet) = match selected {
        true => (
            theme::selected(),
            theme::fg(HINT).bg(theme::color(theme::SELECTED_BG)),
        ),
        false => (theme::on_surface(STRONG), theme::on_surface(HINT)),
    };
    let mut spans = vec![Span::styled(label, style)];
    if left > 3 && !hint.is_empty() {
        spans.push(Span::styled(format!("  {}", truncate(hint, left)), quiet));
    }
    filled(spans, room, style)
}

/// A question of the model: its options, then the free answer, one question at a time.
fn question_lines(
    request: &Value,
    asking: &mut dialog::Asking,
    room: usize,
    waiting: usize,
    review_rows: usize,
    keys: &Keys,
) -> Vec<Line<'static>> {
    let list = dialog::question_list(request);
    let Some(question) = list.get(asking.at) else {
        let mut lines = vec![
            card_question(
                tr!("Review your answers", "Relis tes réponses"),
                String::new(),
            ),
            Line::default(),
        ];
        let mut rows = Vec::new();
        for (at, question) in list.iter().enumerate() {
            let answer = asking
                .draft(at)
                .map_or_else(Vec::new, |draft| draft.answer(question));
            let label = question["question"].as_str().unwrap_or_default();
            let answer = if answer.is_empty() {
                tr!("Unanswered", "Sans réponse").to_owned()
            } else {
                answer.join(", ")
            };
            rows.extend(wrap(&format!("{label} → {answer}"), room));
        }
        asking.review_scroll = asking
            .review_scroll
            .min(rows.len().saturating_sub(review_rows));
        lines.extend(
            rows.iter()
                .skip(asking.review_scroll)
                .take(review_rows)
                .map(|row| Line::styled(row.clone(), theme::on_surface(STRONG))),
        );
        lines.push(Line::default());
        let mut hints = Vec::new();
        if asking.confirm_blanks {
            lines.push(Line::styled(
                tr!("Unanswered questions", "Questions sans réponse"),
                theme::on_surface(YELLOW),
            ));
            hints.extend(modal::bound(
                keys,
                &[
                    (
                        KeyAction::Submit,
                        tr!("again to send", "à nouveau pour envoyer"),
                    ),
                    (KeyAction::QuestionPrevious, tr!("edit", "modifier")),
                ],
            ));
        } else {
            hints = modal::with_nav(
                keys,
                tr!("scroll", "défiler"),
                modal::bound(
                    keys,
                    &[
                        (KeyAction::Submit, tr!("send", "envoyer")),
                        (KeyAction::QuestionPrevious, tr!("edit", "modifier")),
                        (KeyAction::Cancel, tr!("skip", "passer")),
                    ],
                ),
            );
        }
        ASKED_HINTS.set(hints);
        return lines;
    };
    let empty = dialog::AnswerDraft::default();
    let draft = asking.draft(asking.at).unwrap_or(&empty);
    let text = |key: &str| question[key].as_str().unwrap_or_default();
    let (number, count) = (asking.at + 1, list.len());
    let mut title = match count {
        1 => tr!("Question", "Question").to_owned(),
        _ => trf!("Question {number}/{count}", "Question {number}/{count}"),
    };
    if !text("header").is_empty() {
        title.push_str(&format!(" · {}", text("header")));
    }
    let more = match waiting {
        0 | 1 => String::new(),
        count => trf!("  ({count} waiting)", "  ({count} en attente)"),
    };
    let mut lines = vec![card_question(&title, more), Line::default()];
    for line in wrap(text("question"), room) {
        lines.push(Line::styled(line, theme::on_surface(STRONG)));
    }
    lines.push(Line::default());
    let options = question["options"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let multi = question["multiSelect"].as_bool().unwrap_or(false);
    let selected = draft.selected.unwrap_or_default().min(options.len());
    let label_of = |option: &Value| option["label"].as_str().unwrap_or_default().to_owned();
    // The descriptions start on one column, while the labels leave them room.
    let widest = options.iter().map(|option| width(&label_of(option))).max();
    let widest = widest.unwrap_or(0).min(room / 2);
    for (at, option) in options.iter().enumerate() {
        let mark = match (multi, draft.checked.contains(&at), at == selected) {
            (false, _, true) => " (●) ",
            (false, _, false) => " (○) ",
            (true, true, _) => " [x] ",
            (true, false, _) => " [ ] ",
        };
        let label = pad(&label_of(option), widest + 1);
        let hint = option["description"].as_str().unwrap_or_default();
        lines.push(choice_row(mark, &label, hint, at == selected, room));
    }
    let other = format!("{}{}", tr!("Other: ", "Autre : "), draft.other);
    let cursor = if selected == options.len() {
        "▏"
    } else {
        " "
    };
    let mark = match (multi, selected == options.len()) {
        (true, _) => "     ",
        (false, true) => " (●) ",
        (false, false) => " (○) ",
    };
    lines.push(choice_row(
        mark,
        &format!("{other}{cursor}"),
        "",
        selected == options.len(),
        room,
    ));
    lines.push(Line::default());
    let mut hints = Vec::new();
    if let Some(nav) = modal::nav(keys) {
        hints.push((nav, tr!("choose", "choisir").to_owned()));
    }
    if multi {
        hints.extend(modal::bound(
            keys,
            &[(KeyAction::QuestionCheck, tr!("check", "cocher"))],
        ));
    }
    hints.push((
        tr!("text", "texte").to_owned(),
        tr!("your own answer", "ta propre réponse").to_owned(),
    ));
    hints.extend(modal::bound(
        keys,
        &[
            (KeyAction::Submit, tr!("confirm", "valider")),
            (KeyAction::Cancel, tr!("skip", "passer")),
        ],
    ));
    if count > 1 {
        hints.extend(modal::bound(
            keys,
            &[
                (KeyAction::QuestionNext, tr!("next", "suivante")),
                (KeyAction::QuestionPrevious, tr!("previous", "précédente")),
            ],
        ));
    }
    ASKED_HINTS.set(hints);
    lines
}

/// What to do with the plan a turn just ended on.
fn plan_lines(selected: usize, room: usize, app: &App) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(vec![
            Span::styled("›  ", theme::on_surface(HINT)),
            Span::styled(
                tr!("Plan ready", "Plan prêt"),
                theme::bold(theme::PLAN)
                    .bg(theme::color(SURFACE))
                    .add_modifier(Modifier::ITALIC),
            ),
        ]),
        Line::default(),
    ];
    let choices = app.plan_choices();
    // The hints start on one column.
    let widest = choices.iter().map(|(_, label, _)| width(label)).max();
    for (at, (_, label, hint)) in choices.into_iter().enumerate() {
        let label = pad(label, widest.unwrap_or(0) + 1);
        let mark = if at == selected { " (●) " } else { " (○) " };
        lines.push(choice_row(mark, &label, hint, at == selected, room));
    }
    lines.push(Line::default());
    let hints = modal::with_nav(
        &app.keys,
        tr!("choose", "choisir"),
        modal::bound(
            &app.keys,
            &[
                (KeyAction::Submit, tr!("confirm", "valider")),
                (
                    KeyAction::Cancel,
                    if app.identified_plan() {
                        tr!("dismiss", "fermer")
                    } else {
                        tr!("keep planning", "garder le plan")
                    },
                ),
            ],
        ),
    );
    let mut hints = hints;
    hints.push((
        tr!("text", "texte").to_owned(),
        tr!("refine the plan", "affiner le plan").to_owned(),
    ));
    ASKED_HINTS.set(hints);
    lines
}

fn conversation(frame: &mut Frame, area: Rect, app: &mut App) -> usize {
    let width = usize::from(area.width);
    app.transcript.set_tick(app.motion_tick());
    app.transcript
        .show_times(app.settings.chrome.timestamps != Some(false));
    app.transcript
        .set_density(app.settings.chrome.density.unwrap_or_default());
    let finding = app.finding();
    let query = app
        .find
        .as_ref()
        .filter(|_| finding)
        .map_or("", |find| find.editor.text());
    app.transcript.set_search(query);
    // Only the rows on screen are copied out of the transcript's lines.
    let rows = app.transcript.rows(width, app.expanded);
    let shown = usize::from(area.height);
    let most = rows.total.saturating_sub(shown);
    // A message just sent: its prompt at the top, what answers it under it.
    if let Some(item) = app.reading.snap.take() {
        app.reading.anchor = rows.top_of(item);
        app.reading.snapped = app.reading.anchor.is_some();
        app.reading.sent = app.reading.snapped;
    }
    let mut anchored = app.reading.anchor.and_then(|anchor| rows.row(anchor));
    // The answer under the prompt just sent reaches the bottom: from there the
    // conversation follows its end as it is written (#192).
    if app.reading.sent && anchored.is_some_and(|row| row < most) {
        app.follow_conversation();
        anchored = None;
    }
    let mut first = match anchored {
        Some(row) if app.reading.snapped => row.min(rows.total.saturating_sub(1)),
        Some(row) => row.min(most),
        None => most,
    };
    let focus = focused_unit(app, &rows);
    if let Some(unit) = focus
        .as_ref()
        .filter(|_| std::mem::take(&mut app.focus_seek))
    {
        // The item focused comes into view with its frame's rows; one taller than the
        // screen shows from its top.
        let top = unit.rows.start.saturating_sub(1);
        let bottom = unit.rows.end + 1;
        if top < first || bottom > first + shown {
            first = match top < first || bottom - top > shown {
                true => top,
                false => bottom - shown,
            }
            .min(most);
            (app.reading.snapped, app.reading.sent) = (false, false);
            app.reading.anchor = (first < most).then(|| rows.anchor(first)).flatten();
        }
    }
    let mut highlights = Vec::new();
    if let Some(find) = app.find.as_mut().filter(|_| finding) {
        highlights = app.transcript.hits(&rows);
        let total = highlights.len();
        let seek = find.seek || find.total == 0 || find.size != (width, shown);
        find.total = total;
        find.size = (width, shown);
        find.seek = false;
        let movement = std::mem::take(&mut find.movement);
        if total > 0 {
            let selected = find.selected.min(total - 1) as isize;
            find.selected = (selected + movement).rem_euclid(total as isize) as usize;
            if seek {
                let hit = &highlights[find.selected];
                let target = hit[0].row;
                let last = hit.last().unwrap().row;
                if target < first || last >= first + shown {
                    first = target.min(most);
                }
                app.reading.anchor = rows.anchor(first);
                app.reading.sent = false;
            }
        }
    }
    if first < most {
        app.reading.new_activity |=
            app.transcript
                .activity_below(&rows, first + shown, app.reading.revision);
    }
    app.reading.revision = app.transcript.revision;
    let window = app.transcript.window(&rows, first, shown);
    frame.render_widget(Paragraph::new(window.lines), area);
    scroll_bar(frame, area, rows.total, first, shown);
    // The focus frame is not drawn under a dialog: Grok's shows through its reader.
    if let Some(unit) = focus.filter(|_| app.dialog.is_none()) {
        focus_frame(frame, area, &unit.rows, first);
    }
    if let Some(find) = &app.find {
        let buffer = frame.buffer_mut();
        for (index, hit) in highlights.into_iter().enumerate() {
            let style = if index == find.selected {
                theme::selected()
            } else {
                Style::new()
                    .fg(theme::color(TEXT))
                    .bg(theme::color(theme::SELECTION))
            };
            for part in hit {
                if (first..first + shown).contains(&part.row) {
                    let y = area.y + (part.row - first) as u16;
                    for column in part.columns.take_while(|&column| column < width) {
                        buffer[(area.x + column as u16, y)].set_style(style);
                    }
                }
            }
        }
    }
    let links: Vec<LinkArea> = window
        .links
        .into_iter()
        .map(|link| LinkArea {
            row: area.y + link.row as u16,
            from: area.x + link.from.min(width) as u16,
            to: area.x + link.to.min(width) as u16,
            url: link.url,
        })
        .collect();
    let mut drawn = app.drawn.borrow_mut();
    // The link under the mouse, if it is still where it was: underlined, on every row
    // its label takes when the rows follow each other.
    if let Some(hover) = app.hover.as_ref().filter(|hover| links.contains(hover)) {
        let buffer = frame.buffer_mut();
        for link in links
            .iter()
            .filter(|link| link.url == hover.url && link.row.abs_diff(hover.row) <= 1)
        {
            for x in link.from..link.to {
                let cell = &mut buffer[(x, link.row)];
                cell.set_style(cell.style().add_modifier(Modifier::UNDERLINED));
            }
        }
        drawn.hovered = Some(hover.url.clone());
    }
    drawn.links = links;
    // The buttons of the blocks' footers: a click copies what they hold.
    drawn.buttons = window
        .buttons
        .into_iter()
        .filter(|button| button.from < width)
        .map(|button| {
            let area = Area {
                x: area.x + button.from as u16,
                y: area.y + button.row as u16,
                width: (button.to.min(width) - button.from) as u16,
                height: 1,
            };
            (area, button.copy)
        })
        .collect();
    // The rows a click opens or closes: a reasoning, a step.
    drawn.opens = window
        .actions
        .iter()
        .enumerate()
        .filter_map(|(row, item)| item.map(|item| (area.y + row as u16, item)))
        .collect();
    drawn.more_output = window.more_output;
    drawn.conversation = Some(Area {
        x: area.x,
        y: area.y,
        width: area.width,
        height: area.height,
    });
    drawn.viewport = Some((rows, shown));
    most.saturating_sub(first)
}

/// Grok's scroll bar, in the screen's margin right of the conversation (its last column
/// without the sidebar): a gutter in `SCROLL` along the conversation's rows and a thumb in
/// `SCROLL_THUMB` where the view is, while the conversation is taller than its rows; nothing
/// once it all fits.
fn scroll_bar(frame: &mut Frame, area: Rect, total: usize, first: usize, shown: usize) {
    let x = area.right() + SIDE - 1;
    if total <= shown || shown == 0 || x >= frame.area().right() {
        return;
    }
    let thumb = (shown * shown).div_ceil(total).clamp(1, shown);
    let top = (first * shown / total).min(shown - thumb);
    let buffer = frame.buffer_mut();
    for row in 0..shown {
        let shade = match (top..top + thumb).contains(&row) {
            true => theme::SCROLL_THUMB,
            false => theme::SCROLL,
        };
        let colour = theme::color(shade);
        buffer[(x, area.y + row as u16)]
            .set_symbol(" ")
            .set_fg(colour)
            .set_bg(colour);
    }
}

/// The item the keyboard focuses, as laid out in `rows`. One that is gone (the
/// conversation was read again, a group closed over it) gives the focus to the nearest
/// before it; none left, or a card or a question that waits, gives it back to the
/// composer.
fn focused_unit(app: &mut App, rows: &transcript::Rows) -> Option<transcript::Unit> {
    let focused = app.focused?;
    // A card or a question waits for an answer: the keys go back to it.
    if !app.cards.is_empty() || !app.questions.is_empty() {
        app.leave_focus();
        return None;
    }
    let units = app.transcript.units(rows);
    let unit = units
        .iter()
        .find(|unit| unit.target == focused)
        .or_else(|| {
            units
                .iter()
                .rev()
                .find(|unit| unit.target.item() <= focused.item())
        })
        .or(units.first())
        .cloned();
    match &unit {
        Some(unit) => app.focused = Some(unit.target),
        None => app.leave_focus(),
    }
    unit
}

/// Grok's focus frame: corners `┌ ┐` on the row above the item and `└ ┘` on the row
/// under it, `│` beside its rows, one column outside the conversation on each side, in
/// `FOCUS`. What falls outside the conversation's rows is left out.
fn focus_frame(frame: &mut Frame, area: Rect, rows: &std::ops::Range<usize>, first: usize) {
    if area.x == 0 || area.right() >= frame.area().right() {
        return;
    }
    let (left, right) = (area.x - 1, area.right());
    let style = theme::on_canvas(theme::FOCUS);
    let buffer = frame.buffer_mut();
    let shown = first..first + usize::from(area.height);
    let mut mark = |row: usize, glyphs: (&str, &str)| {
        if shown.contains(&row) {
            let y = area.y + (row - first) as u16;
            buffer[(left, y)].set_symbol(glyphs.0).set_style(style);
            buffer[(right, y)].set_symbol(glyphs.1).set_style(style);
        }
    };
    if let Some(above) = rows.start.checked_sub(1) {
        mark(above, ("┌", "┐"));
    }
    for row in rows.clone() {
        mark(row, ("│", "│"));
    }
    mark(rows.end, ("└", "┘"));
}

/// The conversation's cells selected with the mouse, on the selection's background; when the
/// selection has just ended, their text for the clipboard, one line a row.
fn selection(frame: &mut Frame, app: &mut App) {
    let Some(selection) = app.screen_selection else {
        return;
    };
    // A selection made before the terminal shrank keeps to what the frame still has.
    let area = Rect::new(
        selection.area.x,
        selection.area.y,
        selection.area.width,
        selection.area.height,
    )
    .intersection(frame.area());
    if app.dialog.is_some() {
        app.clear_screen_selection();
        return;
    }
    let current = app.drawn.borrow().conversation;
    let visible_area = current.map_or(Rect::default(), |r| Rect::new(r.x, r.y, r.width, r.height));
    let area = area.intersection(visible_area);
    let buffer = frame.buffer_mut();
    let snapshot = app.selection_frame.get_or_insert_with(|| {
        let mut snapshot = ratatui::buffer::Buffer::empty(area);
        for pos in area.positions() {
            snapshot[pos] = buffer[pos].clone();
        }
        snapshot
    });
    let mut rows = Vec::new();
    let visible = area.intersection(snapshot.area);
    for y in visible.rows().map(|line| line.y) {
        let mut row = String::new();
        let mut any = false;
        let end_of_text = (visible.x..visible.right())
            .rev()
            .find(|&x| !snapshot[(x, y)].symbol().trim().is_empty());
        let mut next = visible.x;
        for x in visible.x..visible.right() {
            let cell = &mut buffer[(x, y)];
            *cell = snapshot[(x, y)].clone();
            if selection.contains(x, y) {
                any = true;
                if x >= next {
                    row.push_str(cell.symbol());
                }
                if end_of_text.is_some_and(|last| x <= last) {
                    cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
                }
            }
            if x >= next {
                next = x.saturating_add(width(cell.symbol()).max(1) as u16);
            }
        }
        if any {
            rows.push(row.trim_end().to_owned());
        }
    }
    if app.copy_screen {
        app.copy_screen = false;
        let text = rows.join("\n");
        if !text.trim().is_empty() {
            app.drawn.borrow_mut().copy = Some(text);
        }
        if app.follow_after_copy {
            app.clear_screen_selection();
            app.follow_conversation();
        }
    }
}

/// The messages waiting for the turn to end, one line each, then how to send or edit them.
fn queue_lines(app: &App, room: usize) -> Vec<Line<'static>> {
    if app.queued.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<Line> = app
        .queued
        .iter()
        .take(QUEUE_SHOWN)
        .map(|message| {
            let text = &message.text;
            let first = text.lines().next().unwrap_or_default();
            let more = if text.lines().nth(1).is_some() {
                " …"
            } else {
                ""
            };
            let line = format!("  › {first}{more}");
            Line::styled(truncate(&line, room), theme::fg(MUTED))
        })
        .collect();
    if app.queued.len() > QUEUE_SHOWN {
        let more = app.queued.len() - QUEUE_SHOWN;
        lines.push(Line::styled(
            trf!("    … {more} more", "    … {more} de plus"),
            theme::fg(MUTED),
        ));
    }
    let hints: Vec<Hint> = [
        hint(
            &app.keys,
            KeyAction::Force,
            tr!("interrupt and send now", "interrompre et envoyer"),
        ),
        hint(&app.keys, KeyAction::Up, tr!("edit", "modifier")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !hints.is_empty() {
        let mut bar = hint_bar(&hints, room.saturating_sub(4));
        bar.spans.insert(0, Span::raw("    "));
        lines.push(bar);
    }
    lines
}

/// Cells of each of the three steps of the progress bar.
const STEP_CELLS: usize = 4;

/// The progress of a turn that has shown nothing yet, its three steps (the session, the
/// engine's start, the model) on a bar: the steps done in `TEXT`, a light running along
/// the current one, the steps to come `FAINT`.
fn phase_bar(phase: Phase, tick: Option<usize>) -> Vec<Span<'static>> {
    let current = match phase {
        Phase::Preparing => 0,
        Phase::Starting => 1,
        Phase::Model => 2,
    };
    let mut spans = Vec::new();
    for step in 0..3 {
        for cell in 0..STEP_CELLS {
            let style = match step.cmp(&current) {
                std::cmp::Ordering::Less => theme::fg(TEXT),
                std::cmp::Ordering::Equal if tick.is_some_and(|tick| cell == tick % STEP_CELLS) => {
                    theme::bold(STRONG)
                }
                std::cmp::Ordering::Equal if tick.is_none() => theme::fg(TEXT),
                std::cmp::Ordering::Equal => theme::fg(MUTED),
                std::cmp::Ordering::Greater => theme::fg(FAINT),
            };
            let glyph = match step.cmp(&current) {
                std::cmp::Ordering::Greater => "─",
                _ => "━",
            };
            spans.push(Span::styled(glyph, style));
        }
    }
    spans.push(Span::raw(" "));
    spans
}

/// What the running turn does now, as Grok's status line says it: the step running and
/// what it acts on, the reasoning, the answer being written; before any, what the turn
/// waits for (its phase); else the engine at work. With the time since it began, when
/// the conversation dates it.
fn doing_now(app: &App) -> (String, String, Option<std::time::Duration>) {
    let engine = app.engine_name();
    match app.phase {
        Some(Phase::Preparing) => {
            let words = tr!("preparing the session", "préparation de la session");
            return (words.to_owned(), String::new(), None);
        }
        Some(Phase::Starting) => {
            return (
                trf!("starting {engine}", "démarrage de {engine}"),
                String::new(),
                None,
            )
        }
        Some(Phase::Model) => {
            return (
                trf!(
                    "{engine} is waiting for the model",
                    "{engine} attend le modèle"
                ),
                String::new(),
                None,
            )
        }
        None => {}
    }
    for item in app.transcript.items.iter().rev() {
        match item {
            Item::User(_) => break,
            Item::Tool(tool) if tool.status.is_none() => {
                // A cell says its language, not its tool's name (#193).
                let name = match tool.name.as_str() {
                    transcript::RUN_CODE => "python",
                    name => name,
                };
                return (
                    trf!("Running {name}", "{name} en cours"),
                    tool.target.clone(),
                    tool.started.map(|at| at.elapsed()),
                );
            }
            Item::Reasoning(reasoning) if reasoning.thinking() => {
                let words = match reasoning.family {
                    theme::Family::Codex => tr!("Reasoning…", "Raisonnement…"),
                    _ => tr!("Thinking…", "Réflexion…"),
                };
                return (
                    words.to_owned(),
                    String::new(),
                    reasoning.since.map(|at| at.elapsed()),
                );
            }
            Item::Assistant { live: true, .. } => {
                return (
                    trf!("{engine} is writing", "{engine} écrit"),
                    String::new(),
                    None,
                )
            }
            _ => {}
        }
    }
    (
        trf!("{engine} is working", "{engine} travaille"),
        String::new(),
        None,
    )
}

/// The right of the status line, as Grok's: while a turn runs, its time and the tokens the
/// model sent (`⇣2.86k`) once its engine reported them; `[↓]` while the conversation goes
/// on under the view (a click follows its end again, as ctrl+end); then `[stop]`, which
/// stops the turn as esc does.
fn status_right(app: &App, below: usize) -> Vec<Span<'static>> {
    let back = (below > 0).then(|| Span::styled(FOLLOW_LABEL, theme::fg(HINT)));
    if !app.busy || !app.cards.is_empty() || !app.questions.is_empty() {
        return back.into_iter().collect();
    }
    let took = app.turn_started.map(|at| at.elapsed()).unwrap_or_default();
    let mut spans = vec![Span::styled(
        transcript::duration(took, true),
        theme::fg(HINT),
    )];
    if let Some(tokens) = app.turn_received() {
        spans.push(Span::styled(
            format!(" ⇣{}", short_count(tokens)),
            theme::fg(HINT),
        ));
    }
    spans.push(Span::raw(" "));
    spans.extend(back);
    spans.push(Span::styled(stop_label(), theme::fg(HINT)));
    spans
}

/// Grok's button back to the end of the conversation.
const FOLLOW_LABEL: &str = "[↓]";

fn stop_label() -> &'static str {
    tr!("[stop]", "[arrêt]")
}

fn remaining_context(used: u64, catalog_window: bool) -> (u64, Color, String) {
    let color = match used {
        90.. => RED,
        70.. => YELLOW,
        _ => GREEN,
    };
    let left = 100_u64.saturating_sub(used);
    let mut label = match left {
        1 => tr!("1% left", "1 % restant").to_owned(),
        _ => trf!("{left}% left", "{left} % restants"),
    };
    if catalog_window {
        label.insert(0, '≈');
    }
    (left, color, label)
}

/// The composer and the optional status item shorten or disappear as a unit.
fn context_label(
    activity: &activity::Activity,
    separator: &str,
    room: usize,
) -> Option<[Span<'static>; 2]> {
    let (_, color, remaining) = remaining_context(activity.percent()?, activity.catalog_window);
    let available = room.checked_sub(width(separator) + 1 + width(&remaining))?;
    let label = [tr!("Context", "Contexte"), "Ctx"]
        .into_iter()
        .find(|label| width(label) <= available)?;
    let mut prefix = format!("{separator}{label} ");
    let available = available - width(label);
    let counts = format!(
        "{} / {} · ",
        short_count(activity.tokens?),
        short_count(activity.window?)
    );
    if width(&counts) <= available {
        prefix.push_str(&counts);
    }
    Some([
        Span::styled(prefix, theme::fg(TEXT)),
        Span::styled(remaining, theme::bold(color)),
    ])
}

/// The status line's left side within `room` columns, its spinner a column in, as Grok's.
/// `sidebar`: the side panel is shown,
/// and says the engine's rate limit; without it, the status line says it while nothing
/// else is said there.
fn status_line(app: &App, sidebar: bool, room: usize) -> Line<'static> {
    use super::chrome::StatusItem::*;
    let mut line = turn_status_line(app, sidebar, room);
    let Some(items) = &app.settings.chrome.status_line else {
        return line;
    };
    let folder = app
        .worktree
        .as_ref()
        .map_or_else(|| app.settings.folder.as_path(), |tree| tree.path.as_path());
    let now = sessions::now_ms();
    let mut used = line.width();
    for item in items {
        if used + 2 >= room {
            break;
        }
        let separator = if used == 0 { " " } else { " · " };
        let value = match item {
            Engine => Some(app.engine_name()),
            Model => Some(session_model_name(app)),
            Effort => app.effort_name(),
            Mode => Some(app.settings.mode.clone()),
            Context => {
                if let Some(spans) = context_label(&app.activity, separator, room - used) {
                    used += spans.iter().map(Span::width).sum::<usize>();
                    line.spans.extend(spans);
                }
                continue;
            }
            Cost => app.activity.usd.map(activity::dollars),
            Branch => {
                if app.ssh_host().is_none() {
                    branch(folder)
                } else {
                    app.worktree.as_ref().and_then(|tree| tree.branch.clone())
                }
            }
            Folder => Some(folder.display().to_string()),
            Quota => super::status::status_quota(&app.quotas, now).or_else(|| {
                app.transcript
                    .limit
                    .as_deref()
                    .map(super::status::limit_words)
            }),
            Clock => transcript::clock(now),
        };
        let Some(value) = value.filter(|value| !value.is_empty() && value != "…") else {
            continue;
        };
        let value = super::chrome::safe_text(&value);
        let text = truncate(&format!("{separator}{value}"), room - used);
        used += width(&text);
        line.spans.push(Span::styled(text, theme::fg(TEXT)));
    }
    line
}

fn session_model_name(app: &App) -> String {
    app.running_claude_model()
        .map(super::app::claude_model_name)
        .unwrap_or_else(|| app.model_name())
}

fn turn_status_line(app: &App, sidebar: bool, room: usize) -> Line<'static> {
    if !app.cards.is_empty() || !app.questions.is_empty() {
        return Line::styled(
            tr!(" waiting for your answer", " en attente de ta réponse"),
            theme::fg(YELLOW),
        );
    }
    if app.shell_waiting() && !app.busy {
        return Line::styled(
            tr!(" shell command in progress…", " commande shell en cours…"),
            theme::fg(TEXT),
        );
    }
    if let Some(since) = app.compacting_since {
        let seconds = since.elapsed().as_secs();
        return Line::from(vec![
            Span::styled(
                format!(" {} ", SPINNER[app.motion_tick() % SPINNER.len()]),
                theme::fg(TEXT),
            ),
            Span::styled(
                trf!(
                    "compacting context · {seconds} s",
                    "compaction du contexte · {seconds} s"
                ),
                theme::fg(MUTED),
            ),
        ]);
    }
    if app.busy {
        let queued = match app.queued.len() {
            0 => String::new(),
            count => trf!(" · {count} queued", " · {count} en file"),
        };
        let mut spans = vec![Span::styled(
            format!(" {} ", SPINNER[app.motion_tick() % SPINNER.len()]),
            theme::fg(TEXT),
        )];
        if let Some(phase) = app.phase {
            spans.extend(phase_bar(phase, (!app.reduced_motion).then_some(app.tick)));
        }
        let (words, target, since) = doing_now(app);
        let seconds = since.map_or_else(String::new, |since| {
            format!(" {}", transcript::duration(since, true))
        });
        spans.push(Span::styled(words, theme::fg(TEXT)));
        // What the step acts on gives way first on a narrow line.
        let fixed: usize =
            spans.iter().map(Span::width).sum::<usize>() + width(&seconds) + width(&queued);
        if !target.is_empty() && fixed + 2 < room {
            let target = truncate(&target, room - fixed - 1);
            spans.push(Span::styled(format!(" {target}"), theme::fg(HINT)));
        }
        spans.push(Span::styled(seconds, theme::fg(HINT)));
        spans.push(Span::styled(queued, theme::fg(HINT)));
        return Line::from(spans);
    }
    // What is under the view is said by `[↓]` at the right.
    let mut spans = Vec::new();
    if let (Some(limit), false) = (&app.transcript.limit, sidebar) {
        let color = match limit.contains("rejected") {
            true => RED,
            false => YELLOW,
        };
        spans.push(Span::styled(
            truncate(&format!(" {}", super::status::limit_words(limit)), room),
            theme::fg(color),
        ));
    }
    // Without the sidebar the update stays said here, after the footer's word has gone.
    if let (Some((text, color)), false) = (update_notice(app), sidebar) {
        let left = room.saturating_sub(spans.iter().map(Span::width).sum::<usize>());
        if left > 2 {
            spans.push(Span::styled(
                truncate(&format!(" {text}"), left),
                theme::fg(color),
            ));
        }
    }
    Line::from(spans)
}

/// The update the background check found, being installed or installed, in its colour, as
/// OpenCode's update notice: in the sidebar's foot, or on the status line without the sidebar.
fn update_notice(app: &App) -> Option<(String, Color)> {
    app.update.as_ref().map(|notice| match notice {
        UpdateNotice::Available(what) => (
            trf!("update: {what} · /update", "mise à jour : {what} · /update"),
            YELLOW,
        ),
        UpdateNotice::Installing(what) => (
            match what {
                Some(what) => trf!("updating {what}…", "mise à jour de {what}…"),
                None => tr!("updating…", "mise à jour…").to_owned(),
            },
            CYAN,
        ),
        UpdateNotice::Installed(what) => (
            trf!(
                "{what} installed · restart orcli to use it",
                "{what} installé · relance orcli pour l’utiliser"
            ),
            GREEN,
        ),
    })
}

/// The status line: what the turn does on the left, its time, `[↓]` and `[stop]` on the
/// right, each button a click away.
fn status_row(frame: &mut Frame, area: Rect, app: &App, sidebar: bool, below: usize) {
    let right = status_right(app, below);
    let right_width: usize = right.iter().map(Span::width).sum();
    let room = usize::from(area.width).saturating_sub(right_width + 2);
    let left = status_line(app, sidebar, room);
    frame.render_widget(Paragraph::new(left), area);
    if right.is_empty() || right_width + 4 > usize::from(area.width) {
        return;
    }
    frame.render_widget(
        Paragraph::new(Line::from(right.clone())).right_aligned(),
        area,
    );
    if app.dialog.is_some() {
        return;
    }
    // The buttons from the right edge: `[stop]`, then `[↓]` before it.
    let mut x = area.right();
    for span in right.iter().rev() {
        let wide = span.width() as u16;
        x -= wide;
        let command = match span.content.as_ref() {
            FOLLOW_LABEL => "follow",
            label if label == stop_label() => "stop",
            _ => continue,
        };
        app.drawn.borrow_mut().toolbar.push((
            Area {
                x,
                y: area.y,
                width: wide,
                height: 1,
            },
            command,
        ));
    }
}

/// `29k`, `2.86k` (`2,86 k` in French), `256k`, `1.2M`: a count of tokens in three
/// figures at most, as Grok writes the context and what was received.
fn short_count(value: u64) -> String {
    let (number, decimals, unit) = match value {
        0..=999 => return value.to_string(),
        1_000..=9_999 => (value as f64 / 1e3, 2, "k"),
        10_000..=999_999 => (value as f64 / 1e3, 0, "k"),
        _ => (value as f64 / 1e6, 2, "M"),
    };
    let text = format!("{number:.decimals$}");
    let text = match text.contains('.') {
        true => text.trim_end_matches('0').trim_end_matches('.').to_owned(),
        false => text,
    };
    match i18n::lang() {
        i18n::Lang::En => format!("{text}{unit}"),
        i18n::Lang::Fr => format!("{} {unit}", text.replace('.', ",")),
    }
}

/// A folder as Grok shortens it: the home folder as `~`, every folder but the last two by
/// its first letter (`~/D/l/sandbox/orcharness`).
fn short_folder(folder: &std::path::Path) -> String {
    use std::path::Component;
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|home| !home.is_empty())
        .map(std::path::PathBuf::from);
    let (start, rest) = match home
        .as_deref()
        .and_then(|home| folder.strip_prefix(home).ok())
    {
        Some(rest) => ("~".to_owned(), rest),
        None => (String::new(), folder),
    };
    let mut parts: Vec<String> = Vec::new();
    let mut root = start;
    for component in rest.components() {
        match component {
            Component::Prefix(prefix) => root.push_str(&prefix.as_os_str().to_string_lossy()),
            Component::RootDir => root.push(std::path::MAIN_SEPARATOR),
            other => parts.push(other.as_os_str().to_string_lossy().into_owned()),
        }
    }
    let kept = parts.len().saturating_sub(2);
    for part in parts.iter_mut().take(kept) {
        // `.config` keeps its dot: `.c`.
        let letters = if part.starts_with('.') { 2 } else { 1 };
        *part = part.chars().take(letters).collect();
    }
    let separator = std::path::MAIN_SEPARATOR.to_string();
    match (root.as_str(), parts.is_empty()) {
        (_, true) => root,
        ("~", false) => format!("~{separator}{}", parts.join(&separator)),
        _ => format!("{root}{}", parts.join(&separator)),
    }
}

thread_local! {
    /// The branch last read and when, by folder: read again two seconds later at most.
    static BRANCH: std::cell::RefCell<Option<(std::path::PathBuf, std::time::Instant, Option<String>)>> =
        const { std::cell::RefCell::new(None) };
}

/// The Git branch of `folder`, or its short commit when detached; `None` outside a
/// repository. Read from `HEAD` (a worktree's `.git` file names its own), at most every two
/// seconds.
fn branch(folder: &std::path::Path) -> Option<String> {
    BRANCH.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((known, at, branch)) = cache.as_ref() {
            if known == folder && at.elapsed() < std::time::Duration::from_secs(2) {
                return branch.clone();
            }
        }
        let branch = read_branch(folder);
        *cache = Some((
            folder.to_path_buf(),
            std::time::Instant::now(),
            branch.clone(),
        ));
        branch
    })
}

fn read_branch(folder: &std::path::Path) -> Option<String> {
    for at in folder.ancestors() {
        let git = at.join(".git");
        let dir = if git.is_dir() {
            git
        } else if git.is_file() {
            let link = std::fs::read_to_string(&git).ok()?;
            at.join(link.trim().strip_prefix("gitdir:")?.trim())
        } else {
            continue;
        };
        let head = std::fs::read_to_string(dir.join("HEAD")).ok()?;
        let head = head.trim();
        return Some(match head.strip_prefix("ref: refs/heads/") {
            Some(branch) => branch.to_owned(),
            None => head.chars().take(7).collect(),
        });
    }
    None
}

/// The first row, as Grok's: the Git branch in `FAINT`, the folder shortened in `TEXT`
/// and `extra` after it. On the right sits the clickable `[Sidebar]` label when
/// `toggle`. The right side goes first when the row is short, then the left is cut.
fn top_row(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    extra: Vec<Span<'static>>,
    toggle: bool,
    home: bool,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let label = tr!("[Sidebar]", "[Panneau]");
    // On the opening screen, as Grok's: the branch `STRONG` dimmed and the folder `FAINT`;
    // in a session the branch `FAINT` and the folder `TEXT`.
    let (branch_style, folder_style) = match home {
        true => (
            theme::fg(STRONG).add_modifier(Modifier::DIM),
            theme::fg(FAINT),
        ),
        false => (theme::fg(FAINT), theme::fg(TEXT)),
    };
    let mut left = Vec::new();
    if let Some(host) = app.ssh_host() {
        left.push(Span::styled(format!("SSH {host} "), branch_style));
    } else if let Some(branch) = branch(&app.settings.folder) {
        left.push(Span::styled(format!("{branch} "), branch_style));
    }
    left.push(Span::styled(
        short_folder(&app.settings.folder),
        folder_style,
    ));
    left.extend(extra);
    let left_width: usize = left.iter().map(Span::width).sum();
    let columns = usize::from(area.width);
    // The right side keeps its place while the folder keeps 24 columns.
    let right_width = width(label);
    let show_toggle = toggle && right_width + 2 + left_width.min(24) <= columns;
    let room = if show_toggle {
        columns - right_width - 2
    } else {
        columns
    };
    let text: String = left.iter().map(|span| span.content.as_ref()).collect();
    let line = match left_width > room {
        // Too long: one span, cut, in the folder's colour.
        true => Line::styled(truncate(&text, room), theme::fg(TEXT)),
        false => Line::from(left),
    };
    frame.render_widget(Paragraph::new(line), area);
    if !show_toggle {
        return;
    }
    frame.render_widget(
        Paragraph::new(Span::styled(label, theme::fg(HINT))).right_aligned(),
        area,
    );
    if app.dialog.is_none() {
        let wide = right_width as u16;
        app.drawn.borrow_mut().toolbar.push((
            Area {
                x: area.right() - wide,
                y: area.y,
                width: wide,
                height: 1,
            },
            "sidebar",
        ));
    }
}

fn session(frame: &mut Frame, area: Rect, app: &mut App, sidebar: bool) {
    // The first row, a blank row (when the screen spares it), then the conversation.
    let under = 1 + u16::from(roomy(frame.area()));
    let header = Rect::new(
        area.x + SIDE,
        area.y,
        area.width.saturating_sub(2 * SIDE),
        area.height.min(1),
    );
    let area = Rect {
        x: area.x + SIDE,
        y: area.y + under.min(area.height),
        width: area.width.saturating_sub(2 * SIDE),
        height: area.height.saturating_sub(under),
    };
    let alone = match app.own_folder {
        Some(_) => vec![Span::styled(
            tr!(" · no project", " · sans projet"),
            theme::fg(FAINT),
        )],
        None => Vec::new(),
    };
    top_row(frame, header, app, alone, true, false);
    // What waits for an answer takes the place of the input, under the conversation: a
    // permission first, then a question of the model, then what to do with a plan.
    // The card's rows: its bar, two columns, then its text up to a column before its edge.
    let room = usize::from(area.width.saturating_sub(5)).max(1);
    let finding = app.finding();
    let queue = queue_lines(app, usize::from(area.width));
    let card = match (
        app.cards.front(),
        app.questions.front(),
        app.plan_offer.filter(|_| !finding),
    ) {
        (Some(card), _, _) => Some(card_lines(
            card,
            room,
            usize::from(area.height).saturating_sub(queue.len() + 5),
            app,
        )),
        (None, Some(request), _) => Some(question_lines(
            request,
            &mut app.asking,
            room,
            app.questions.len(),
            usize::from(area.height)
                .saturating_sub(queue.len() + 8)
                .max(1),
            &app.keys,
        )),
        (None, None, Some(selected)) => Some(plan_lines(selected, room, app)),
        (None, None, None) => None,
    };
    let low = match &card {
        Some(lines) => lines.len() as u16 + 2,
        None if finding && !matches!(app.dialog, Some(Dialog::Find)) => 3,
        None => input_height(app, area.width),
    };
    // A blank row between the status line and the composer, so that neither touches.
    let [talk, waiting, status, activity, bottom] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(queue.len() as u16),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(low),
    ])
    .areas(area);
    INPUT_SLOT.set(Some(bottom));
    let below = conversation(frame, talk, app);
    frame.render_widget(Paragraph::new(queue), waiting);
    status_row(frame, status, app, sidebar, below);
    toast(frame, activity, app);
    if below > 0 && app.reading.new_activity && activity.height > 0 {
        let label = tr!(
            "new activity · ↓ back to bottom",
            "nouvelle activité · ↓ retour en bas"
        );
        frame.render_widget(
            Paragraph::new(Line::styled(label, theme::fg(YELLOW))),
            activity,
        );
        app.drawn.borrow_mut().back_to_bottom = Some(Area {
            x: activity.x,
            y: activity.y,
            width: activity.width.min(width(label) as u16),
            height: 1,
        });
    }
    match card {
        Some(lines) => {
            let inner = panel(frame, bottom);
            frame.render_widget(Paragraph::new(lines), inner);
        }
        None => match &app.find {
            Some(find) if !matches!(app.dialog, Some(Dialog::Find)) => {
                find_box(frame, bottom, find)
            }
            _ => input(frame, bottom, app),
        },
    }
}

/// A confirmation (`✓ copied`), as Grok's: right-aligned on `row`, the row above the
/// composer, for as long as a footer message stays.
fn toast(frame: &mut Frame, row: Rect, app: &App) {
    let Some(text) = app.toast_text().filter(|_| row.height > 0) else {
        return;
    };
    let text = truncate(&format!("✓ {text}"), usize::from(row.width));
    frame.render_widget(
        Paragraph::new(Line::styled(text, theme::bold(TEXT)).right_aligned()),
        row,
    );
}

fn find_box(frame: &mut Frame, area: Rect, find: &Find) {
    let border = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::on_canvas(BORDER))
        .style(theme::on_canvas(TEXT));
    let inside = border.inner(area);
    frame.render_widget(border, area);
    find_field(frame, inside, find);
}

fn find_modal(frame: &mut Frame, area: Rect, find: &Find, keys: &Keys) {
    // Stay over the composer so the highlighted match remains visible.
    let width = area.width.saturating_sub(4).min(84).max(area.width.min(12));
    let height = area.height.min(5);
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.bottom() - height,
        width,
        height,
    );
    let body = modal::open_over(frame, rect, dialog::command_title("find")).body;
    let [field, hints] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(body);
    find_field(frame, field, find);
    let actions = modal::bound(
        keys,
        &[
            (KeyAction::Submit, tr!("next match", "résultat suivant")),
            (KeyAction::Cancel, tr!("close", "fermer")),
        ],
    );
    frame.render_widget(
        Paragraph::new(modal::keys_row(&actions, usize::from(hints.width))),
        hints,
    );
}

fn find_field(frame: &mut Frame, inside: Rect, find: &Find) {
    if inside.height == 0 || inside.width < 5 {
        return;
    }
    let count = if find.total == 0 {
        tr!("no match", "aucun résultat").to_owned()
    } else {
        let (at, total) = (find.selected + 1, find.total);
        trf!("{at} of {total}", "{at} sur {total}")
    };
    let count = truncate(&count, usize::from(inside.width / 2));
    let room = usize::from(inside.width) - width(&count) - 3;
    let (rows, (row, column)) = find.editor.layout(room);
    let field = if find.editor.is_empty() {
        tr!("find in session…", "chercher dans la session…").to_owned()
    } else {
        rows[row].clone()
    };
    let field_style = if find.editor.is_empty() { FAINT } else { TEXT };
    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            pad(&truncate(&field, room), room),
            theme::on_canvas(field_style),
        ),
        Span::styled(format!(" {count} "), theme::on_canvas(MUTED)),
    ]);
    frame.render_widget(Paragraph::new(line), inside);
    frame.set_cursor_position(Position::new(
        inside.x + 1 + column.min(room) as u16,
        inside.y,
    ));
}

fn home(frame: &mut Frame, area: Rect, app: &App) {
    // The branch, the folder and where the task will work, on the first row; a folder the
    // harness could not use is said there in red, one it refused as `no project`.
    let place = match app.settings.placement.as_deref() {
        Some("worktree") => tr!("isolated worktree", "worktree isolé"),
        Some(_) => tr!("in the folder itself", "dans le dossier lui-même"),
        None => "…",
    };
    let first = Rect::new(
        area.x + SIDE,
        area.y,
        area.width.saturating_sub(2 * SIDE),
        1,
    )
    .intersection(area);
    match (&app.folder_error, &app.own_folder) {
        (Some(error), _) => frame.render_widget(
            Paragraph::new(Line::styled(
                truncate(error, usize::from(first.width)),
                theme::fg(RED),
            )),
            first,
        ),
        // The launch folder refused: ` · no project` as a session says it, the harness's
        // reason in /status only.
        (None, Some(_)) => {
            let alone = Span::styled(tr!(" · no project", " · sans projet"), theme::fg(FAINT));
            top_row(frame, first, app, vec![alone], false, true);
        }
        (None, None) => {
            let place = Span::styled(format!(" · {place}"), theme::fg(FAINT));
            top_row(frame, first, app, vec![place], false, true);
        }
    }
    // The input at the bottom, as wide as the screen less its margins.
    let field_width = area.width.saturating_sub(2 * SIDE);
    let height = input_height(app, field_width);
    let field_top = area.bottom().saturating_sub(height).max(area.y + 1);
    let field = Rect::new(area.x + SIDE, field_top, field_width, height).intersection(area);
    INPUT_SLOT.set(Some(field));
    input(frame, field, app);
    // The row above the input keeps room for a toast. A menu of the message or a quick
    // list open against the input takes the card away, as Grok's does once `/` is typed.
    let above = field_top.saturating_sub(area.y + 2);
    // The MCP panel takes it away too: beside the panel, its sides would show.
    let menu_open = matches!(
        &app.dialog,
        Some(Dialog::Picker(picker)) if picker.inline || quick(picker.kind)
    ) || matches!(app.dialog, Some(Dialog::Mcp));
    if !menu_open {
        card(frame, Rect::new(area.x, area.y + 1, area.width, above), app);
    }
    if field_top > area.y + 1 {
        let row = Rect::new(field.x, field_top - 1, field.width.saturating_sub(1), 1);
        toast(frame, row, app);
    }
}

/// The opening screen's card, as Grok's: as wide as the screen less three columns on each
/// side, centred between the folder row and the input; Bloub on its left, then the name,
/// its version, its tagline and the keys that start something against its right edge.
/// Bloub goes first when the room is short, then the whole card.
fn card(frame: &mut Frame, area: Rect, app: &App) {
    let card_width = area.width.saturating_sub(6);
    let mut lines = vec![
        Line::from(vec![
            Span::styled("▌", theme::fg(STRONG)),
            Span::styled("orcli", theme::bold(STRONG)),
            Span::styled(format!("  {}", env!("CARGO_PKG_VERSION")), theme::fg(HINT)),
        ]),
        Line::styled(
            tr!(
                "a coding agent in your terminal",
                "un agent de code dans ton terminal"
            ),
            theme::fg(MUTED),
        ),
        Line::default(),
    ];
    let actions: Vec<(String, String)> = if app.shell_mode {
        app.keys
            .label(KeyAction::Cancel)
            .map(|key| (tr!("Leave shell", "Quitter le shell").to_owned(), key))
            .into_iter()
            .collect()
    } else {
        let key = |action, label: &str| app.keys.label(action).map(|key| (label.to_owned(), key));
        [
            key(KeyAction::Submit, tr!("Send", "Envoyer")),
            key(KeyAction::Newline, tr!("New line", "Nouvelle ligne")),
            Some((tr!("Commands", "Commandes").to_owned(), "/".to_owned())),
            Some((
                tr!("Resume a session", "Reprendre une session").to_owned(),
                tr!("/resume", "/reprendre").to_owned(),
            )),
            key(KeyAction::Interrupt, tr!("Quit", "Quitter")),
        ]
        .into_iter()
        .flatten()
        .collect()
    };
    // Under `--debug`, where every RPC line of this session is kept.
    let trace = crate::trace::path().map(|path| {
        let path = path.display();
        trf!("debug: trace in {path}", "debug : trace dans {path}")
    });
    // The update notice stays on the home screen, as OpenCode's does on its home.
    let update = update_notice(app);
    let text_rows = lines.len()
        + actions.len()
        + trace.as_ref().map_or(0, |_| 2)
        + update.as_ref().map_or(0, |_| 2);
    // Inside the border, a column of margin on each side and a row above and below.
    let inner_width = usize::from(card_width.saturating_sub(4));
    let icon_width = icon::SIZE + 3;
    let rows_with_icon = text_rows.max(usize::from(icon::ROWS)) as u16 + 4;
    let with_icon = inner_width >= icon_width + 30 && area.height >= rows_with_icon;
    let card_height = match with_icon {
        true => rows_with_icon,
        false => text_rows as u16 + 4,
    };
    if card_width < 24 || area.height < card_height {
        return;
    }
    let rect = Rect::new(
        area.x + (area.width - card_width) / 2,
        area.y + (area.height - card_height) / 2,
        card_width,
        card_height,
    );
    frame.render_widget(
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::fg(BORDER_DIM)),
        rect,
    );
    let mut inside = Rect::new(rect.x + 2, rect.y + 2, card_width - 4, card_height - 4);
    if with_icon {
        let place = Rect::new(inside.x, inside.y, icon::SIZE as u16, icon::ROWS);
        frame.render_widget(Paragraph::new(icon::lines(app.bloub_moves())), place);
        inside.x += icon_width as u16;
        inside.width -= icon_width as u16;
    }
    let room = usize::from(inside.width);
    for (label, key) in actions {
        let key = truncate(&key, room / 2);
        let label = truncate(&label, room.saturating_sub(width(&key) + 1));
        lines.push(Line::from(vec![
            Span::styled(pad(&label, room - width(&key)), theme::bold(STRONG)),
            Span::styled(key, theme::bold(TEXT)),
        ]));
    }
    if let Some(trace) = trace {
        lines.push(Line::default());
        lines.push(Line::styled(truncate(&trace, room), theme::fg(YELLOW)));
    }
    if let Some((text, color)) = update {
        lines.push(Line::default());
        lines.push(Line::styled(truncate(&text, room), theme::fg(color)));
    }
    frame.render_widget(Paragraph::new(lines), inside);
}

/// A label in `HINT` and its value in `color`.
fn pair(label: &str, value: &str, room: usize, color: Color) -> Line<'static> {
    Line::from(vec![
        Span::styled(pad(label, 9), theme::fg(HINT)),
        Span::styled(truncate(value, room.saturating_sub(9)), theme::fg(color)),
    ])
}

/// The sidebar gauge shows space left. The count below it is what the request used.
fn context_lines(app: &App, room: usize) -> Vec<Line<'static>> {
    let known = &app.activity;
    let value = |text: String, unit: String| {
        Line::from(vec![
            Span::styled(text, theme::fg(STRONG)),
            Span::styled(unit, theme::fg(HINT)),
        ])
    };
    let title = tr!("Context", "Contexte");
    let mut lines = vec![Line::styled(title, theme::bold(TEXT))];
    if let (Some(tokens), Some(window), Some(used)) = (known.tokens, known.window, known.percent())
    {
        let (left, color, remaining) = remaining_context(used, known.catalog_window);
        let title_room = room.saturating_sub(width(&remaining));
        if title_room > width(title) {
            lines[0] = Line::from(vec![
                Span::styled(pad(title, title_room), theme::bold(TEXT)),
                Span::styled(remaining, theme::bold(color)),
            ]);
        } else {
            lines.push(Line::styled(remaining, theme::bold(color)));
        }
        lines.push(Line::from(super::status::gauge(left as f64, room, color)));
        let counts = format!("{} / {}", activity::count(tokens), short_count(window));
        let unit = tr!(" tokens used", " jetons utilisés");
        lines.push(if width(&counts) + width(unit) <= room {
            value(counts, unit.to_owned())
        } else {
            Line::styled(counts, theme::fg(STRONG))
        });
    } else {
        lines.push(match known.tokens {
            Some(tokens) => {
                let count = activity::count(tokens);
                let unit = tr!(" tokens · limit unknown", " jetons · limite inconnue");
                let unit = truncate(unit, room.saturating_sub(width(&count)));
                value(count, unit)
            }
            None => Line::styled("…", theme::fg(HINT)),
        });
    }
    lines.extend([
        value(
            activity::dollars(known.usd.unwrap_or(0.0)),
            tr!(" spent", " dépensés").to_owned(),
        ),
        Line::from(vec![
            // Longer than the 9 columns of the other labels: two spaces, then the count.
            Span::styled(
                format!("{}  ", tr!("Tools Used", "Outils utilisés")),
                theme::fg(HINT),
            ),
            Span::styled(known.tools.unwrap_or(0).to_string(), theme::fg(STRONG)),
        ]),
    ]);
    lines
}

/// Rows of the side panel for why the sandbox confines partially.
const REASON_ROWS: usize = 5;

fn sidebar(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::new()
        .borders(Borders::LEFT)
        .border_style(theme::fg(BORDER_DIM));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let inner = Rect {
        x: inner.x + 2,
        y: inner.y + 1,
        width: inner.width.saturating_sub(3),
        height: inner.height.saturating_sub(1),
    };
    let room = usize::from(inner.width);
    let heading = |text: &str| Line::styled(text.to_owned(), theme::bold(TEXT));
    let title = wrap(
        app.title
            .as_deref()
            .unwrap_or(tr!("New session", "Nouvelle session")),
        room,
    );
    let mut lines: Vec<Line> = title
        .iter()
        .take(3)
        .map(|line| Line::styled(line.clone(), theme::bold(STRONG)))
        .collect();
    let folder = app.settings.folder.file_name().map_or_else(
        || app.settings.folder.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let asked = !app.cards.is_empty() || !app.questions.is_empty();
    let running = app.busy || app.compacting_since.is_some();
    let (state, state_color) = match (app.lost, asked, running) {
        (true, _, _) => (tr!("stopped", "arrêté"), RED),
        (_, true, _) => (tr!("waiting for you", "attend ta réponse"), YELLOW),
        (_, _, true) => (tr!("running", "en cours"), CYAN),
        _ => (tr!("ready", "prêt"), GREEN),
    };
    let (place, place_color) = match app.settings.placement.as_deref() {
        _ if app.own_folder.is_some() => (tr!("no project", "sans projet"), STRONG),
        Some("worktree") if app.worktree.is_some() => (
            tr!("isolated worktree, detached", "worktree isolé, détaché"),
            GREEN,
        ),
        Some("worktree") => (tr!("isolated worktree", "worktree isolé"), GREEN),
        Some(_) => (tr!("folder", "dossier"), STRONG),
        None => ("…", STRONG),
    };
    lines.extend([
        Line::default(),
        heading("Session"),
        pair(tr!("Folder", "Dossier"), &folder, room, STRONG),
        pair(
            tr!("Engine", "Moteur"),
            &app.engine_name(),
            room,
            app.family().color(),
        ),
        pair(tr!("Model", "Modèle"), &session_model_name(app), room, BLUE),
        pair(
            "Effort",
            &app.effort_name().unwrap_or_else(|| "…".to_owned()),
            room,
            BLUE,
        ),
        match app.settings.mode.as_str() {
            mode if app.bash_harness => {
                let label = if mode == BYPASS { "yolo" } else { mode };
                pair(
                    "Mode",
                    &format!("{label} · Bubblewrap"),
                    room,
                    theme::AUTO_REVIEW,
                )
            }
            BYPASS => Line::from(vec![
                Span::styled(pad("Mode", 9), theme::fg(HINT)),
                Span::styled(
                    truncate(
                        tr!("bypass (kernel unsandboxed)", "bypass (noyau hors sandbox)"),
                        room.saturating_sub(9),
                    ),
                    theme::bold(RED),
                ),
            ]),
            PLAN => Line::from(vec![
                Span::styled(pad("Mode", 9), theme::fg(HINT)),
                Span::styled(
                    truncate(tr!("plan", "plan"), room.saturating_sub(9)),
                    theme::fg(theme::PLAN),
                ),
            ]),
            "auto" => pair("Mode", "auto", room, theme::AUTO_REVIEW),
            mode => pair("Mode", mode, room, STRONG),
        },
        pair(tr!("Place", "Lieu"), place, room, place_color),
        pair(tr!("State", "État"), state, room, state_color),
    ]);
    if let Some(tree) = &app.worktree {
        let base: String = tree.base.chars().take(7).collect();
        let base = match tree.branch.as_deref() {
            Some(branch) => {
                let branch = truncate(branch, room.saturating_sub(12 + width(&base)));
                format!("{branch} @ {base}")
            }
            None => base,
        };
        lines.push(pair("Base", &base, room, STRONG));
        if lines.len() + 2 < usize::from(inner.height) {
            let path = truncate(&short_folder(&tree.path), room);
            app.drawn.borrow_mut().worktree_path = Some((
                Area {
                    x: inner.x,
                    y: inner.y + lines.len() as u16,
                    width: width(&path) as u16,
                    height: 1,
                },
                tree.path.to_string_lossy().into_owned(),
            ));
            lines.push(Line::styled(
                path,
                theme::fg(TEXT).add_modifier(Modifier::UNDERLINED),
            ));
        }
    }
    if !app.extra_directories.is_empty() {
        lines.push(heading(tr!(
            "Extra directories",
            "Dossiers supplémentaires"
        )));
        for path in &app.extra_directories {
            let path = super::chrome::safe_text(path);
            lines.extend(
                wrap(&path, room)
                    .into_iter()
                    .map(|line| Line::styled(line, theme::fg(TEXT))),
            );
        }
    }
    if let Some((objective, state)) = app.goal_summary() {
        lines.push(pair(tr!("Goal", "Objectif"), state, room, BLUE));
        lines.extend(
            wrap(objective, room)
                .into_iter()
                .take(3)
                .map(|line| Line::styled(line, theme::fg(TEXT))),
        );
    }
    lines.push(Line::default());
    lines.extend(context_lines(app, room));
    // The engine's last rate limit, under the context: the account's quota windows, the one
    // it named yellow on a warning, red once refused.
    if let Some(limit) = &app.transcript.limit {
        lines.push(Line::default());
        let now = sessions::now_ms();
        lines.extend(super::status::quota_lines(&app.quotas, limit, room, now));
    }
    // The engine's own task list, as Claude Code keeps it in view: the last one it set.
    let todos = &app.transcript.todos;
    if !todos.is_empty() {
        let done = todos
            .iter()
            .filter(|todo| todo.state == transcript::TodoState::Done)
            .count();
        lines.extend([
            Line::default(),
            Line::from(vec![
                Span::styled(tr!("Tasks", "Tâches").to_owned(), theme::bold(TEXT)),
                Span::styled(format!("  {done}/{}", todos.len()), theme::fg(FAINT)),
            ]),
        ]);
        lines.extend(todos.iter().map(|todo| transcript::todo_row(todo, 0, room)));
    }
    lines.extend([Line::default(), heading(tr!("Changes", "Changements"))]);
    if app.changes.is_empty() {
        lines.push(Line::styled(
            tr!("none yet", "aucun pour l’instant"),
            theme::fg(FAINT),
        ));
    }
    // A short panel: a three-row title gives up its last row, so that a changed file or
    // the counter keeps one above the smallest foot (harness, sandbox).
    if title.len() >= 3
        && !app.changes.is_empty()
        && lines.len() + 1 + 2 > usize::from(inner.height)
    {
        lines.remove(2);
        lines[1] = Line::styled(
            truncate(&format!("{} …", title[1]), room),
            theme::bold(STRONG),
        );
    }
    // The update notice, as OpenCode's, above the build it would replace.
    let notice = update_notice(app);
    let notice_rows: Vec<String> = notice
        .as_ref()
        .map(|(text, _)| wrap(text, room).into_iter().take(3).collect())
        .unwrap_or_default();
    let shown_notice = notice_rows.len();
    let mut about = notice_rows;
    about.push(truncate(
        &format!("harness {}", app.harness_version.as_deref().unwrap_or("…")),
        room,
    ));
    let sandbox = match app.status["sandbox"].is_string() {
        true => crate::doctor::sandbox_line(&app.status),
        false => "…".to_owned(),
    };
    // On one row when the panel is short: the sections above and a row of the changed
    // files come first, the foot never grows over them.
    let label = format!("sandbox {sandbox}");
    let rows_above = lines.len() + usize::from(!app.changes.is_empty());
    let room_below = usize::from(inner.height).saturating_sub(rows_above);
    let wrapped = wrap(&label, room);
    match about.len() + wrapped.len() > room_below {
        true => about.push(truncate(&label, room)),
        false => about.extend(wrapped),
    }
    // Why it confines partially: its first rows here, as many as the panel leaves
    // above the foot (the sections above and a row of the changed files first), all
    // of it in /doctor.
    if let Some(reason) = crate::doctor::sandbox_reason(&app.status) {
        let pointer = tr!("all of it: /doctor", "en entier : /doctor").to_owned();
        let reserved = lines.len() + about.len() + usize::from(!app.changes.is_empty());
        let fits = usize::from(inner.height)
            .saturating_sub(reserved)
            .min(REASON_ROWS + 1);
        let rows = wrap(&reason, room);
        if rows.len() <= fits {
            about.extend(rows);
        } else if fits > 0 {
            let kept = fits - 1;
            about.extend(rows[..kept.saturating_sub(1)].iter().cloned());
            if kept > 0 {
                about.push(truncate(&format!("{} …", rows[kept - 1]), room));
            }
            about.push(pointer);
        }
    }
    // The rows left above the foot of the panel, as tall as the sandbox and its reason
    // make it: the changed files, then « … more » when they do not all fit, then
    // « /apply ». What has no row left is not drawn, rather than drawn under the foot.
    let free = usize::from(inner.height).saturating_sub(lines.len() + about.len());
    // « /apply » only below a changed file or the counter, never in their place.
    let apply = !app.changes.is_empty()
        && app.settings.placement.as_deref() == Some("worktree")
        && free > 1;
    let git_note = apply && free > 3 && app.settings.mode != BYPASS && !app.bash_harness;
    let rows = free - usize::from(apply) - usize::from(git_note);
    let shown = match app.changes.len() <= rows {
        true => app.changes.len(),
        false => rows.saturating_sub(1),
    };
    for change in app.changes.iter().take(shown) {
        app.drawn.borrow_mut().changed_files.push((
            Area {
                x: inner.x,
                y: inner.y + lines.len() as u16,
                width: inner.width,
                height: 1,
            },
            change.path.clone(),
        ));
        let (added, removed) = (format!(" +{}", change.add), format!(" −{}", change.del));
        let counts = width(&added) + width(&removed);
        let color = match change.status.as_str() {
            "A" => GREEN,
            "D" => RED,
            _ => ORANGE,
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", change.status), theme::fg(color)),
            Span::styled(
                truncate(&change.path, room.saturating_sub(2 + counts)),
                theme::fg(TEXT),
            ),
            Span::styled(added, theme::fg(GREEN)),
            Span::styled(removed, theme::fg(RED)),
        ]));
    }
    if app.changes.len() > shown && rows > 0 {
        let more = app.changes.len() - shown;
        lines.push(Line::styled(
            trf!("… {more} more", "… {more} de plus"),
            theme::fg(FAINT),
        ));
    }
    if apply {
        lines.push(Line::styled(
            tr!("/apply to bring them over", "/appliquer pour les reporter"),
            theme::fg(FAINT),
        ));
    }
    if git_note {
        lines.push(Line::styled(
            tr!(
                "Isolated kernel cannot commit",
                "Le noyau isolé ne peut pas committer"
            ),
            theme::fg(FAINT),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
    let height = (about.len() as u16).min(inner.height);
    let foot = Rect {
        y: inner.y + inner.height.saturating_sub(height),
        height,
        ..inner
    };
    // Each row as wide as the panel: what the sections above left under it is covered.
    let about: Vec<Line> = about
        .into_iter()
        .enumerate()
        .map(|(at, row)| match (&notice, at < shown_notice) {
            (Some((_, color)), true) => Line::styled(pad(&row, room), theme::fg(*color)),
            _ => Line::styled(pad(&row, room), theme::fg(FAINT)),
        })
        .collect();
    frame.render_widget(Paragraph::new(about), foot);
}

/// The footer, as Grok's: the keys that matter in the state the screen is in, as
/// `Key:action  │  Key:action`. A message wins: a link's address under the mouse, a
/// second quit to confirm, then what the footer has to say (a confirmation is a toast).
fn footer(frame: &mut Frame, area: Rect, app: &App) {
    let area = Rect {
        x: area.x + SIDE,
        width: area.width.saturating_sub(2 * SIDE),
        ..area
    };
    let room = usize::from(area.width);
    let hovered = app.drawn.borrow().hovered.clone();
    let line = if app.screen_selection.is_some() && app.dialog.is_none() {
        hint_bar(
            &[
                ("^C".into(), tr!("copy", "copier").into()),
                (
                    "Enter".into(),
                    tr!("copy & follow", "copier et suivre").into(),
                ),
                ("Esc".into(), tr!("clear", "effacer").into()),
            ],
            room,
        )
    } else if let Some(url) = hovered {
        let text = trf!("ctrl+click opens {url}", "ctrl+clic ouvre {url}");
        Line::styled(truncate(&text, room), theme::fg(LINK))
    } else if app.quit_pending() {
        let key = app
            .keys
            .label(KeyAction::Interrupt)
            .map_or_else(String::new, |key| modal::hint_key(&key));
        let again = tr!("press again to quit", "appuie encore pour quitter");
        hint_bar(&[(key, again.to_owned())], room)
    } else if let Some(text) = app.flash_text().filter(|_| app.toast_text().is_none()) {
        Line::styled(truncate(text, room), theme::fg(STRONG))
    } else if says_its_keys(app) {
        // A modal says its own keys on its last row, as Grok's: the footer stays empty.
        Line::default()
    } else {
        hint_bar(&state_hints(app), room)
    };
    frame.render_widget(Paragraph::new(line), area);
}

/// Whether what is open says its own keys on its last row: a modal (a list of the palette,
/// the help, a report, a confirmation…), not a menu or a quick list against the composer,
/// nor the reader and the sign-in, whose keys are the footer's.
fn says_its_keys(app: &App) -> bool {
    match &app.dialog {
        Some(Dialog::Picker(picker)) => !picker.inline && !against_composer(picker),
        Some(Dialog::Reader(_) | Dialog::SignIn(_)) | None => false,
        Some(_) => true,
    }
}

/// A quick list the screen leaves room for above the composer (its two rules and a row):
/// drawn there, else as a modal.
fn against_composer(picker: &Picker) -> bool {
    quick(picker.kind) && INPUT_SLOT.get().is_some_and(|slot| slot.y >= 3)
}

/// The keys the footer offers, by what the screen is in: a menu or a dialog, a card, a
/// question, a plan to decide, a search, the shell, a running turn, a draft, or nothing
/// typed yet. Messages in line are counted first.
fn state_hints(app: &App) -> Vec<Hint> {
    let keys = &app.keys;
    let key = |action, what: &str| hint(keys, action, what);
    let arrows = vertical_keys(keys);
    let nav = |what: &str| (!arrows.is_empty()).then(|| (arrows.clone(), what.to_owned()));
    let mut hints: Vec<Option<Hint>> = Vec::new();
    let queued = app.queued.len();
    if queued > 0 {
        hints.push(Some((
            String::new(),
            trf!("{queued} queued", "{queued} en file"),
        )));
    }
    let close = tr!("close", "fermer");
    let choose = tr!("choose", "choisir");
    match &app.dialog {
        Some(Dialog::Picker(picker)) if picker.inline => {
            hints.extend([
                nav(tr!("move", "déplacer")),
                key(KeyAction::Complete, tr!("complete", "compléter")),
                key(KeyAction::Submit, choose),
                key(KeyAction::Cancel, close),
            ]);
            if matches!(picker.kind, PickerKind::File | PickerKind::Skill) {
                hints.push(key(KeyAction::ReopenMention, tr!("reopen", "rouvrir")));
            }
        }
        // A quick list says its keys here only, as Grok's (none on its rules).
        Some(Dialog::Picker(picker)) => {
            hints.extend([nav(tr!("move", "déplacer")), key(KeyAction::Submit, choose)]);
            let leave = match picker.back.is_some() {
                true => tr!("back", "retour"),
                false => close,
            };
            hints.push(key(KeyAction::Cancel, leave));
        }
        // The reader says its keys in the footer, as Grok's does.
        Some(Dialog::Reader(reader)) => {
            hints.extend(
                super::reader::hints(reader, keys)
                    .into_iter()
                    .map(|(key, what)| Some((modal::hint_key(&key), what))),
            );
            if !reader.search.as_ref().is_some_and(|search| search.typing) {
                hints.push(nav(tr!("scroll", "défiler")));
            }
        }
        Some(_) => hints.push(key(KeyAction::Cancel, close)),
        // The focus on the conversation, as Grok's scrollback: `Space:prompt  │  Enter:open
        // │  Ctrl+l:quote  │  ↑↓:move`.
        None if app.focused.is_some() => hints.extend([
            key(KeyAction::FocusPrompt, tr!("prompt", "saisie")),
            key(KeyAction::Submit, tr!("open", "ouvrir")),
            key(KeyAction::FocusQuote, tr!("quote", "citer")),
            nav(tr!("move", "déplacer")),
            key(KeyAction::Details, tr!("tools", "outils")),
        ]),
        // A card, a question or a plan says its own keys, drawn before the footer.
        None if !app.cards.is_empty()
            || !app.questions.is_empty()
            || (app.plan_offer.is_some() && !app.finding()) =>
        {
            hints.extend(
                ASKED_HINTS
                    .take()
                    .into_iter()
                    .map(|(key, what)| Some((modal::hint_key(&key), what))),
            );
        }
        None if app.find.is_some() => hints.extend([
            key(KeyAction::Submit, tr!("next match", "résultat suivant")),
            key(KeyAction::Cancel, close),
        ]),
        None if app.shell_mode => hints.extend([
            key(KeyAction::Submit, tr!("run", "exécuter")),
            key(KeyAction::Cancel, tr!("leave shell", "quitter le shell")),
        ]),
        None if app.busy || app.halting => {
            hints.push(key(KeyAction::Cancel, tr!("interrupt", "interrompre")));
            if !app.editor.is_empty() {
                let enter = match app.composer_steers() {
                    true => tr!("steer turn", "orienter le tour"),
                    false => tr!("queue", "mettre en file"),
                };
                hints.push(key(KeyAction::Submit, enter));
                hints.push(key(
                    KeyAction::Force,
                    tr!("interrupt and send", "interrompre et envoyer"),
                ));
            }
            hints.push(key(KeyAction::Details, tr!("tools", "outils")));
        }
        None if !app.editor.is_empty() => hints.extend([
            key(KeyAction::Submit, tr!("send", "envoyer")),
            key(KeyAction::Newline, tr!("new line", "nouvelle ligne")),
            key(KeyAction::Editor, tr!("editor", "éditeur")),
            key(KeyAction::Commands, tr!("commands", "commandes")),
        ]),
        None => hints.extend([
            key(KeyAction::CycleMode, "mode"),
            key(KeyAction::Commands, tr!("commands", "commandes")),
            key(KeyAction::Details, tr!("tools", "outils")),
            key(KeyAction::Interrupt, tr!("quit", "quitter")),
            // Last: it goes first when the row is short.
            (!app.transcript.is_empty())
                .then(|| key(KeyAction::FocusConversation, "conversation"))
                .flatten(),
        ]),
    }
    hints.into_iter().flatten().collect()
}

thread_local! {
    /// Where the input of this frame is (or the card in its place): a dialog opens there.
    static INPUT_SLOT: std::cell::Cell<Option<Rect>> = const { std::cell::Cell::new(None) };
    /// The keys of the card, question or plan drawn in the composer's place this frame: the
    /// footer says them, as Grok's footer says its approval's.
    static ASKED_HINTS: std::cell::Cell<Vec<Hint>> = const { std::cell::Cell::new(Vec::new()) };
}

/// A dialog's box: Grok's modal, centred on the canvas, up to `most` columns wide, its
/// title on its top border and `[✗]` at that border's end (`modal::open`). The rows
/// inside, a column of margin on each side.
fn overlay(frame: &mut Frame, area: Rect, most: u16, height: u16, title: &str) -> Rect {
    modal::open(frame, area, most, height, title).body
}

fn confirm_undo_box(frame: &mut Frame, area: Rect, keys: &Keys) {
    let inner = overlay(
        frame,
        area,
        66,
        8,
        tr!("Undo last turn", "Annuler le dernier tour"),
    );
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                tr!(
                    "The task’s files go back to their state before this turn and the kernel restarts.",
                    "Les fichiers de la tâche retrouvent leur état d’avant ce tour et le noyau redémarre."
                ),
                theme::on_canvas(TEXT),
            ),
            Line::default(),
            modal::keys_row(
                &modal::bound(keys, &[
                    (KeyAction::Submit, tr!("undo", "annuler le tour")),
                    (KeyAction::Cancel, tr!("cancel", "fermer")),
                ]),
                usize::from(inner.width),
            ),
        ])
        .wrap(ratatui::widgets::Wrap { trim: true }),
        inner,
    );
}

/// Keep the cursor and the last characters visible as the filter grows.
fn filter_tail(text: &str, room: usize) -> &str {
    let mut start = text.len();
    let mut left = room;
    for (at, ch) in text.char_indices().rev() {
        let Some(rest) = left.checked_sub(ch.width().unwrap_or(0)) else {
            break;
        };
        left = rest;
        start = at;
    }
    &text[start..]
}

/// A list in a modal: `search:` and what is typed, a rule, then `◆ label        hint` rows, in
/// sections for the palette when nothing is typed, and the keys at the bottom.
fn picker_box(frame: &mut Frame, area: Rect, picker: &Picker, app: &App) {
    let keys = &app.keys;
    let visible = picker.visible();
    // Each row as `Some(choice)`, or a section's header and the blank row before it.
    let mut rows: Vec<Result<usize, &'static str>> = Vec::new();
    let mut last_section = None;
    for (at, choice) in visible.iter().enumerate() {
        let section = match picker.kind {
            PickerKind::Command if picker.filter.is_empty() => {
                Some(dialog::palette_section(&choice.id))
            }
            PickerKind::OpenRouterModels
                if picker.filter.is_empty() && !picker.frontier.is_empty() =>
            {
                Some(if picker.frontier.contains(&choice.id) {
                    "Frontier"
                } else {
                    tr!("Other models", "Autres modèles")
                })
            }
            _ => None,
        };
        if let Some(section) = section.filter(|section| Some(*section) != last_section) {
            if !rows.is_empty() {
                rows.push(Err(""));
            }
            rows.push(Err(section));
            last_section = Some(section);
        }
        rows.push(Ok(at));
    }
    let reason = match &picker.openrouter {
        Some(OpenRouterConnect::Retry { reason, .. }) => Some(reason.as_str()),
        _ if picker.kind == PickerKind::Model => app.models_error.as_deref(),
        _ => None,
    };
    let message: Vec<_> = reason
        .into_iter()
        .flat_map(|reason| {
            let room = usize::from(area.width.min(84).saturating_sub(8)).max(1);
            wrap(reason, room)
        })
        .take(2)
        .map(|line| Line::styled(format!("  {line}"), theme::on_canvas(RED)))
        .collect();
    let compact = area.height < 11;
    let chrome = if compact { 4 } else { 7 };
    let margin = if compact { 1 } else { area.height / 5 };
    let most = area
        .height
        .saturating_sub(chrome + margin + message.len() as u16)
        .clamp(1, 22);
    let shown = rows.len().clamp(1, usize::from(most));
    let modal = modal::open(
        frame,
        area,
        84,
        shown as u16 + chrome + message.len() as u16,
        picker.title,
    );
    let inner = modal.body;
    let room = usize::from(inner.width);
    let search = tr!("search: ", "chercher : ");
    let typed = filter_tail(&picker.filter, room.saturating_sub(width(search) + 3));
    let filter = match picker.filter.is_empty() {
        true if picker.kind == PickerKind::ReviewCustom => {
            Span::styled(tr!("instructions…", "consignes…"), theme::on_canvas(FAINT))
        }
        true => Span::styled("", theme::on_canvas(FAINT)),
        false => Span::styled(typed, theme::on_canvas(TEXT)),
    };
    let search_line = Line::from(vec![
        Span::styled(format!("  {search}"), theme::on_canvas(HINT)),
        filter,
    ]);
    let mut lines = if compact {
        vec![search_line]
    } else {
        vec![Line::default(), search_line, Line::default()]
    };
    lines.extend(message);
    if visible.is_empty() && reason.is_none() {
        let empty = match (picker.choices.is_empty(), picker.empty) {
            (true, Some(empty)) => empty,
            _ => tr!("no result", "aucun résultat"),
        };
        lines.push(Line::styled(
            format!(" {}", truncate(empty, room.saturating_sub(1))),
            theme::on_canvas(FAINT),
        ));
    }
    // From the first row that leaves the selected one in view; its section's header too.
    let at = rows
        .iter()
        .position(|row| *row == Ok(picker.selected))
        .unwrap_or(0);
    let mut first = (at + 1).saturating_sub(shown);
    while first > 0 && first + shown > at + 1 && matches!(rows.get(first - 1), Some(Err(_))) {
        first -= 1;
    }
    let mut window: Vec<_> = rows.iter().skip(first).take(shown).collect();
    // A header the window ends on heads nothing in view.
    while window.len() > 1 && matches!(window.last(), Some(Err(_))) {
        window.pop();
    }
    for row in window {
        let choice = match row {
            Err("") => {
                lines.push(Line::default());
                continue;
            }
            Err(section) => {
                lines.push(modal::section(section, room));
                continue;
            }
            Ok(at) => (*at, visible[*at]),
        };
        let (at, choice) = choice;
        let hint_room = if matches!(picker.kind, PickerKind::Mode | PickerKind::Config) {
            room.saturating_sub(width(&choice.label) + 7)
        } else {
            room / 2
        };
        let hint = if picker.kind == PickerKind::Config && width(&choice.hint) > hint_room {
            let state = choice.hint.split(" · ").next().unwrap_or_default();
            truncate(state, room / 2)
        } else {
            truncate(&choice.hint, hint_room)
        };
        let label = truncate(&choice.label, room.saturating_sub(width(&hint) + 7));
        // Four columns between the hint and the frame, as Grok's.
        let gap = room.saturating_sub(width(&label) + width(&hint) + 6);
        let selected = at == picker.selected;
        let bg = theme::color(match selected {
            true => theme::SELECTED_BG,
            false => theme::CANVAS,
        });
        let main = match selected {
            true => theme::selected(),
            false => theme::on_canvas(STRONG),
        };
        let marker = if choice.favorite {
            Span::styled(" ★ ", theme::fg(YELLOW).bg(bg))
        } else {
            Span::styled(" ◆ ", theme::fg(FAINT).bg(bg))
        };
        lines.push(Line::from(vec![
            marker,
            Span::styled(format!("{label}{}", " ".repeat(gap)), main),
            Span::styled(format!("{hint}   "), theme::fg(HINT).bg(bg)),
        ]));
    }
    // What leaves the list: back to the palette for a list it opened.
    let review = matches!(
        picker.kind,
        PickerKind::ReviewCustom | PickerKind::ReviewBase | PickerKind::ReviewCommit
    );
    let mut hints = vec![
        (
            KeyAction::Submit,
            if review {
                tr!("review", "lancer la revue")
            } else {
                tr!("select", "choisir")
            },
        ),
        (
            KeyAction::Cancel,
            if picker.back.is_some() || review {
                tr!("back", "retour")
            } else {
                tr!("close", "fermer")
            },
        ),
    ];
    if matches!(
        picker.kind,
        PickerKind::Model | PickerKind::OpenRouterModels
    ) && visible
        .get(picker.selected)
        .is_some_and(|choice| !choice.id.is_empty())
    {
        hints.insert(1, (KeyAction::ModelFavorite, tr!("favorite", "favori")));
    }
    if picker.kind == PickerKind::Agents
        && picker
            .chosen()
            .is_some_and(|choice| app.agent_interrupt_target(&choice.id).is_some())
    {
        hints.insert(1, (KeyAction::AgentInterrupt, tr!("stop", "arrêter")));
    }
    let hints = modal::bound(keys, &hints);
    let hints = match picker.kind {
        PickerKind::ReviewCustom => hints,
        _ if room < 50 => hints,
        _ => modal::with_nav(keys, tr!("nav", "naviguer"), hints),
    };
    let body = Rect {
        height: inner.height.saturating_sub(1),
        ..inner
    };
    frame.render_widget(Paragraph::new(lines), body);
    if !compact {
        modal::rule(frame, &modal, inner.y + 2);
    }
    frame.render_widget(
        Paragraph::new(modal::keys_row(&hints, room)),
        Rect {
            y: inner.bottom().saturating_sub(1),
            height: 1,
            ..inner
        },
    );
    if room > width(search) + 2 && inner.height > 0 {
        frame.set_cursor_position(Position::new(
            inner.x + 2 + (width(search) + width(typed)) as u16,
            inner.y + u16::from(!compact),
        ));
    }
}

/// `label` among `options`, the chosen one marked.
fn options(label: &str, choices: &[&str], chosen: usize) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled(format!("{label} "), theme::fg(MUTED))];
    for (at, choice) in choices.iter().enumerate() {
        spans.push(match at == chosen {
            true => Span::styled(format!(" {choice} "), theme::selected()),
            false => Span::styled(format!(" {choice} "), theme::fg(MUTED)),
        });
    }
    spans.push(Span::raw("    "));
    spans
}

/// The whole terminal for `orcli resume`: the filters, what is typed, the sessions with
/// how long ago they ran, and the keys.
fn sessions_modal(frame: &mut Frame, area: Rect, app: &App, picker: &Picker) {
    let title = if picker.session_tree {
        tr!(
            "Resume a session · Fork tree",
            "Reprendre une session · Arbre des bifurcations"
        )
    } else {
        picker.title
    };
    let body = overlay(
        frame,
        area,
        120,
        area.height.saturating_sub(area.height / 6),
        title,
    );
    sessions_screen(frame, body, app, picker);
}

fn sessions_screen(frame: &mut Frame, area: Rect, app: &App, picker: &Picker) {
    let can_archive = app.daemon_session_metadata();
    let [head, list, foot] = Layout::vertical([
        Constraint::Length(if app.sessions_modal { 3 } else { 5 }),
        Constraint::Min(1),
        Constraint::Length(3),
    ])
    .areas(area);
    let mut filters = options(
        tr!("Folder:", "Dossier :"),
        &[tr!("this folder", "ce dossier"), tr!("all", "tous")],
        usize::from(app.sessions_all),
    );
    filters.extend(options(
        tr!("Sort:", "Tri :"),
        &[
            tr!("last message", "dernier message"),
            tr!("creation", "création"),
        ],
        usize::from(app.sessions_by_created),
    ));
    if can_archive {
        filters.extend(options(
            tr!("Show:", "Afficher :"),
            &[tr!("active", "actives"), tr!("archived", "archivées")],
            usize::from(app.sessions_archived),
        ));
    }
    let typed = match picker.filter.is_empty() {
        true => Span::styled(
            tr!("type to search…", "tape pour chercher…"),
            theme::fg(FAINT),
        ),
        false => Span::styled(picker.filter.clone(), theme::fg(TEXT)),
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("▌", theme::fg(STRONG)),
                Span::styled(
                    tr!("Resume a session", "Reprendre une session"),
                    theme::bold(TEXT),
                ),
                Span::styled(
                    if picker.session_tree {
                        tr!(" · Fork tree", " · Arbre des bifurcations")
                    } else {
                        ""
                    },
                    theme::fg(HINT),
                ),
            ]),
            Line::default(),
            Line::from(filters),
            Line::default(),
            Line::from(vec![Span::styled("› ", theme::fg(TEXT)), typed]),
        ])
        .scroll((if app.sessions_modal { 2 } else { 0 }, 0)),
        Rect {
            x: head.x + 1,
            width: head.width.saturating_sub(2),
            ..head
        },
    );
    frame.set_cursor_position(Position::new(
        (head.x + 3)
            .saturating_add(width(&picker.filter) as u16)
            .min(head.right().saturating_sub(1)),
        head.bottom().saturating_sub(1),
    ));

    let visible = picker.visible();
    let room = usize::from(list.width.saturating_sub(2));
    let rows = usize::from(list.height.saturating_sub(1)).max(1);
    let preview_state = app.session_preview.as_ref().and_then(|(id, preview)| {
        visible
            .get(picker.selected)
            .filter(|choice| &choice.id == id)
            .map(|_| preview)
    });
    let preview = preview_state.map_or_else(Vec::new, |preview| {
        let line = |text| Line::styled(text, theme::fg(MUTED));
        match preview {
            sessions::Preview::Loading => vec![line(
                tr!(
                    "  reading recent exchanges…",
                    "  lecture des échanges récents…"
                )
                .to_owned(),
            )],
            sessions::Preview::Loaded(exchanges) if exchanges.is_empty() => {
                vec![line(tr!("  no exchanges", "  aucun échange").to_owned())]
            }
            sessions::Preview::Loaded(exchanges) => exchanges
                .iter()
                .map(|(user, excerpt)| {
                    let role = if *user {
                        tr!("You", "Toi")
                    } else {
                        tr!("Assistant", "Assistant")
                    };
                    line(truncate(&format!("  {role}: {excerpt}"), room))
                })
                .collect(),
            sessions::Preview::Error(error) => {
                vec![Line::styled(truncate(error, room), theme::fg(RED))]
            }
        }
    });
    let preview_rows = preview.len().min(rows.saturating_sub(2));
    let status_rows = usize::from(app.sessions_loading)
        + usize::from(app.sessions_error.is_some())
        + usize::from(app.flash_text().is_some());
    let rows = rows.saturating_sub(preview_rows + status_rows).max(1);
    let now = sessions::now_ms();
    let mut lines = vec![Line::default()];
    if visible.is_empty() && status_rows == 0 {
        lines.push(Line::styled(
            match (app.sessions.is_empty(), app.sessions_all) {
                (true, false) => tr!(
                    " no session in this folder · tab for every folder",
                    " aucune session dans ce dossier · tab pour tous les dossiers"
                ),
                (true, true) => tr!(" no session to resume", " aucune session à reprendre"),
                (false, _) => tr!(" no session matches", " aucune session ne correspond"),
            },
            theme::fg(FAINT),
        ));
    }
    // Each session as `❯ title  ·  how long ago`, its folder at the right edge when all
    // are shown, then the first sentence of its last answer when a preview read it.
    let entries: Vec<Vec<Line>> = visible
        .iter()
        .enumerate()
        .map(|(at, choice)| {
            let past = app.sessions.iter().find(|past| past.id == choice.id);
            let at_ms = past.map_or(0, |past| match app.sessions_by_created {
                true => past.created_ms,
                false => past.at_ms,
            });
            let mut when = sessions::ago(at_ms, now);
            if picker.session_tree {
                if let Some(turn) = past.and_then(|past| past.origin.as_ref()?.turn) {
                    let origin = trf!("turn {turn}", "tour {turn}");
                    when = format!("{origin} · {when}");
                }
            }
            let folder = match app.sessions_all {
                true => choice.hint.clone(),
                false => String::new(),
            };
            let selected = at == picker.selected;
            let bg = theme::color(match selected {
                true => theme::SELECTED_BG,
                false => theme::CANVAS,
            });
            let (main, aside) = match selected {
                true => (theme::selected(), theme::fg(HINT).bg(bg)),
                false => (theme::on_canvas(TEXT), theme::on_canvas(HINT)),
            };
            let folder_room = width(&folder).min(room / 3);
            let folder = truncate(&folder, folder_room);
            let prefix = match choice.tree_depth {
                0 => String::new(),
                depth => format!(
                    "{}└ ",
                    "  ".repeat(depth.saturating_sub(1).min(room / 8).min(5))
                ),
            };
            let title_room = room.saturating_sub(width(&when) + folder_room + 11 + width(&prefix));
            let title = truncate(&choice.label, title_room);
            let used = 3 + width(&prefix) + width(&title) + 5 + width(&when) + width(&folder) + 1;
            let mut row = vec![
                Span::styled(if selected { " ❯ " } else { "   " }, main),
                Span::styled(prefix, aside),
                Span::styled(title, main),
                Span::styled("  ·  ", theme::fg(FAINT).bg(bg)),
                Span::styled(when, aside),
                Span::styled(" ".repeat(room.saturating_sub(used)), aside),
                Span::styled(folder, aside),
                Span::styled(" ", aside),
            ];
            row.retain(|span| !span.content.is_empty());
            let mut rows = vec![Line::from(row)];
            if let Some(outcome) = app.session_outcomes.get(&choice.id) {
                rows.push(Line::styled(
                    format!("   {}", truncate(outcome, room.saturating_sub(4))),
                    theme::on_canvas(HINT),
                ));
            }
            if selected {
                rows.extend(preview.iter().skip(preview.len() - preview_rows).cloned());
            }
            rows
        })
        .collect();
    // From the first session that leaves the selected one in view, as many as fit.
    let selected = picker.selected.min(entries.len().saturating_sub(1));
    let span = |from: usize| entries[from..=selected].iter().map(Vec::len).sum::<usize>();
    let mut first = 0;
    while first < selected && span(first) > rows + preview_rows {
        first += 1;
    }
    let mut taken = 0;
    for entry in entries.iter().skip(first) {
        if taken > 0 && taken + entry.len() > rows + preview_rows {
            break;
        }
        taken += entry.len();
        lines.extend(entry.iter().cloned());
    }
    if app.sessions_loading {
        lines.push(Line::styled(
            tr!(
                " reading older sessions…",
                " lecture des sessions précédentes…"
            ),
            theme::fg(FAINT),
        ));
    }
    if let Some(error) = &app.sessions_error {
        lines.push(Line::styled(truncate(error, room), theme::fg(RED)));
    }
    if let Some(message) = app.flash_text() {
        lines.push(Line::styled(truncate(message, room), theme::fg(STRONG)));
    }
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            x: list.x + 1,
            width: list.width.saturating_sub(2),
            ..list
        },
    );

    let count = match visible.len() {
        0 => "0 / 0".to_owned(),
        total => format!("{} / {total}", picker.selected + 1),
    };
    let bound = |actions: &[(KeyAction, &str)]| -> Vec<Hint> {
        actions
            .iter()
            .filter_map(|(action, what)| hint(&app.keys, *action, what))
            .collect()
    };
    let keys = bound(&[
        (KeyAction::Submit, tr!("resume", "reprendre")),
        (KeyAction::SessionPreview, tr!("preview", "aperçu")),
        (KeyAction::SessionRename, tr!("rename", "renommer")),
        (KeyAction::SessionFolders, tr!("folders", "dossiers")),
        (KeyAction::SessionSort, tr!("sort", "tri")),
        (KeyAction::Cancel, tr!("close", "fermer")),
        (KeyAction::Interrupt, tr!("quit", "quitter")),
    ]);
    let keys_room = usize::from(foot.width).saturating_sub(width(&count) + 4);
    // Grok's hint bars, after a column of margin.
    let bar = |hints: &[Hint], room: usize| {
        let mut bar = hint_bar(hints, room);
        bar.spans.insert(0, Span::raw(" "));
        bar
    };
    let mut keys = vec![
        Line::styled("─".repeat(usize::from(foot.width)), theme::fg(FAINT)),
        bar(&keys, keys_room),
    ];
    let mut kept = Vec::new();
    kept.push((KeyAction::SessionTree, tr!("fork tree", "bifurcations")));
    if can_archive {
        kept.extend([
            (
                KeyAction::SessionArchiveFilter,
                if app.sessions_archived {
                    tr!("show active", "voir les actives")
                } else {
                    tr!("show archived", "voir les archives")
                },
            ),
            (
                KeyAction::SessionArchiveToggle,
                if app.sessions_archived {
                    tr!("restore", "restaurer")
                } else {
                    tr!("archive", "archiver")
                },
            ),
        ]);
    }
    kept.push((KeyAction::SessionDelete, tr!("delete", "supprimer")));
    keys.push(bar(
        &bound(&kept),
        usize::from(foot.width).saturating_sub(1),
    ));
    frame.render_widget(Paragraph::new(keys), foot);
    frame.render_widget(
        Paragraph::new(Line::styled(format!("{count} "), theme::fg(FAINT)).right_aligned()),
        Rect {
            y: foot.y + 1,
            height: 1,
            ..foot
        },
    );
}

fn notice_box(frame: &mut Frame, area: Rect, title: &str, message: &str, keys: &Keys) {
    let room = usize::from(area.width.saturating_sub(8).clamp(1, 62));
    let lines: Vec<_> = wrap(message, room)
        .into_iter()
        .map(|line| Line::styled(line, theme::on_canvas(TEXT)))
        .collect();
    let body = overlay(
        frame,
        area,
        66,
        (lines.len() + 4).min(usize::from(area.height)) as u16,
        title,
    );
    let [message, hints] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(body);
    frame.render_widget(Paragraph::new(lines), message);
    let actions = modal::bound(keys, &[(KeyAction::Cancel, tr!("close", "fermer"))]);
    frame.render_widget(
        Paragraph::new(modal::keys_row(&actions, usize::from(body.width))),
        hints,
    );
}

fn arguments_box(frame: &mut Frame, area: Rect, form: &dialog::Arguments, keys: &Keys) {
    let command = form.command.as_str();
    let input = &form.input;
    let hint = if form.waiting.is_some() {
        tr!("Waiting for the harness…", "En attente du harness…")
    } else {
        form.error.as_deref().unwrap_or(&form.hint)
    };
    let error = form.error.is_some();
    let name = command
        .strip_prefix("custom:")
        .or_else(|| command.strip_prefix("mcp:"))
        .unwrap_or(command);
    let title = format!("/{name}");
    let room = usize::from(area.width.saturating_sub(8).clamp(1, 76));
    let help: Vec<_> = wrap(hint, room)
        .into_iter()
        .take(3)
        .map(|line| Line::styled(line, theme::on_canvas(if error { RED } else { HINT })))
        .collect();
    let (rows, (row, column)) = input.layout(room.saturating_sub(2).max(1));
    let height = rows.len().clamp(1, 4) + help.len() + 5;
    let body = overlay(frame, area, 80, height as u16, &title);
    let [text, help_area, hints] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(help.len() as u16 + 1),
        Constraint::Length(1),
    ])
    .areas(body);
    let first = (row + 1).saturating_sub(usize::from(text.height));
    let lines: Vec<_> = rows
        .into_iter()
        .enumerate()
        .skip(first)
        .map(|(index, line)| {
            let marker = if index == 0 { "› " } else { "  " };
            Line::styled(format!("{marker}{line}"), theme::on_canvas(TEXT))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), text);
    frame.render_widget(Paragraph::new(help), help_area);
    let submit = match command {
        "btw" => tr!("ask", "demander"),
        "add-dir" => tr!("add", "ajouter"),
        "export" => tr!("export", "exporter"),
        _ if command.starts_with("custom:") => tr!("insert draft", "insérer le brouillon"),
        _ if command.starts_with("mcp:") => tr!("send", "envoyer"),
        _ => tr!("confirm", "confirmer"),
    };
    let actions = if form.waiting.is_some() {
        modal::bound(keys, &[(KeyAction::Cancel, tr!("close", "fermer"))])
    } else {
        modal::bound(
            keys,
            &[
                (KeyAction::Submit, submit),
                (KeyAction::Cancel, tr!("cancel", "annuler")),
            ],
        )
    };
    frame.render_widget(
        Paragraph::new(modal::keys_row(&actions, usize::from(body.width))),
        hints,
    );
    if form.waiting.is_none() && text.height > 0 && text.width > 2 {
        frame.set_cursor_position(Position::new(
            (text.x + 2 + column as u16).min(text.right() - 1),
            text.y + (row - first) as u16,
        ));
    }
}

fn confirm_box(frame: &mut Frame, area: Rect, title: &str, message: &str, keys: &Keys) {
    let room = usize::from(area.width.saturating_sub(4).min(66).saturating_sub(4));
    let mut lines: Vec<_> = wrap(message, room)
        .into_iter()
        .map(|line| Line::styled(line, theme::on_canvas(TEXT)))
        .collect();
    let inner = overlay(
        frame,
        area,
        66,
        (lines.len() + 4).min(usize::from(area.height)) as u16,
        title,
    );
    let hint = modal::bound(
        keys,
        &[
            (KeyAction::Submit, tr!("confirm", "confirmer")),
            (KeyAction::Cancel, tr!("cancel", "annuler")),
        ],
    );
    lines.truncate(usize::from(inner.height.saturating_sub(2)));
    lines.push(Line::default());
    lines.push(modal::keys_row(&hint, usize::from(inner.width)));
    frame.render_widget(Paragraph::new(lines), inner);
}

fn line_input_box(
    frame: &mut Frame,
    area: Rect,
    input: &super::editor::Editor,
    error: Option<&str>,
    keys: &Keys,
    title: &str,
    submit: &str,
) {
    let inner = overlay(frame, area, 66, 6, title);
    let room = usize::from(inner.width.saturating_sub(2));
    let before = input.split().0;
    let skip = width(before).saturating_sub(room.saturating_sub(1));
    let mut skipped = 0;
    let start = input
        .text()
        .char_indices()
        .find_map(|(at, ch)| {
            if skipped >= skip {
                return Some(at);
            }
            skipped += ch.width().unwrap_or(0);
            None
        })
        .unwrap_or(input.text().len());
    let shown = truncate(&input.text()[start..], room);
    let cursor = width(before).saturating_sub(skipped) as u16;
    let lines = vec![
        Line::from(vec![
            Span::styled("› ", theme::on_canvas(TEXT)),
            Span::styled(shown, theme::on_canvas(TEXT)),
        ]),
        Line::styled(
            truncate(error.unwrap_or_default(), room),
            theme::on_canvas(RED),
        ),
        modal::keys_row(
            &modal::bound(
                keys,
                &[
                    (KeyAction::Submit, submit),
                    (KeyAction::Cancel, tr!("cancel", "annuler")),
                ],
            ),
            usize::from(inner.width),
        ),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
    if room > 0 {
        frame.set_cursor_position(Position::new(inner.x + 2 + cursor, inner.y));
    }
}

fn sign_in_box(
    frame: &mut Frame,
    area: Rect,
    sign_in: &SignIn,
    hover: Option<&LinkArea>,
    drawn: &std::cell::RefCell<super::app::Drawn>,
    keys: &Keys,
) {
    // The rows the link takes, as `(row among the lines, columns)`.
    let mut link_rows: Vec<(usize, usize)> = Vec::new();
    let room = usize::from(area.width.saturating_sub(8).min(66)).max(1);
    let say = |text: &str, colour| -> Vec<Line<'static>> {
        wrap(text, room)
            .into_iter()
            .map(|line| Line::styled(line, theme::on_canvas(colour)))
            .collect()
    };
    let mut lines = Vec::new();
    let copy_key = keys.label(KeyAction::Yank);
    let prompt = match &sign_in.kind {
        // A sign-in that ended: nothing to wait for, open or type any more; its error and
        // how to leave or try again.
        SignInKind::Browser { .. } | SignInKind::Mcp if sign_in.ended => None,
        // A sign-in by device code: no browser opens, the page is opened
        // by hand on any device and the code typed there, the code alone on its row.
        SignInKind::Browser { .. } if sign_in.device.is_some() => {
            if let Some(device) = &sign_in.device {
                let (url, code) = (&device.url, &device.code);
                lines.extend(say(
                    &trf!(
                        "Open {url} and type the code {code}",
                        "Ouvre {url} et saisis le code {code}"
                    ),
                    TEXT,
                ));
                lines.push(Line::default());
                lines.push(Line::styled(
                    format!("  {code}"),
                    theme::on_canvas(STRONG).add_modifier(Modifier::BOLD),
                ));
                lines.push(Line::default());
                let completion = tr!(
                    "the sign-in ends here by itself",
                    "la connexion se termine ici d’elle-même"
                );
                let hint = copy_key.as_ref().map_or_else(
                    || completion.to_owned(),
                    |key| {
                        trf!(
                            "{key} copies the code · {completion}",
                            "{key} copie le code · {completion}"
                        )
                    },
                );
                lines.extend(say(&hint, MUTED));
            }
            None
        }
        // Accepted, unless the sign-in failed since: its error, below, has the last word.
        SignInKind::Browser { .. } if sign_in.device_done && sign_in.error.is_none() => {
            lines.extend(say(
                tr!(
                    "Code accepted: signing in…",
                    "Code accepté : connexion en cours…"
                ),
                TEXT,
            ));
            None
        }
        // A device code is expected and not there yet: no browser to speak of, and
        // no page offered to click.
        SignInKind::Browser { .. } if sign_in.device_expected || sign_in.device_done => {
            if sign_in.error.is_none() {
                lines.extend(say(
                    tr!(
                        "waiting for the sign-in code…",
                        "en attente du code de connexion…"
                    ),
                    FAINT,
                ));
            }
            None
        }
        SignInKind::Browser { .. } | SignInKind::Mcp => {
            lines.extend(say(
                tr!(
                    "A page opens in your browser to sign in.",
                    "Une page s’ouvre dans ton navigateur pour te connecter."
                ),
                TEXT,
            ));
            match &sign_in.url {
                None => lines.extend(say(
                    tr!("waiting for its link…", "en attente de son lien…"),
                    FAINT,
                )),
                // The link whole, cut at the width of the box: ctrl+y copies it in one piece.
                Some(url) => {
                    let hint = copy_key.as_ref().map_or_else(
                        || {
                            tr!(
                                "If it did not open: ctrl+click opens it:",
                                "Si elle ne s’est pas ouverte : ctrl+clic l’ouvre :"
                            )
                            .to_owned()
                        },
                        |key| {
                            trf!(
                            "If it did not open: ctrl+click opens it, {key} copies it:",
                            "Si elle ne s’est pas ouverte : ctrl+clic l’ouvre, {key} la copie :"
                        )
                        },
                    );
                    lines.extend(say(&hint, MUTED));
                    let chars: Vec<char> = url.chars().collect();
                    for piece in chars.chunks(room).take(8) {
                        link_rows.push((lines.len(), piece.len()));
                        let piece: String = piece.iter().collect();
                        lines.push(Line::styled(piece, theme::on_canvas(LINK)));
                    }
                }
            }
            match &sign_in.kind {
                // Claude may end on a page that gives a code to paste back.
                SignInKind::Browser { provider } => (provider == "claude").then(|| {
                    tr!(
                        "If the page gives a code, paste it here:",
                        "Si la page donne un code, colle-le ici :"
                    )
                }),
                // A browser that cannot come back to the harness's machine (SSH) lands on
                // an address that ends the sign-in once pasted.
                _ => sign_in.url.is_some().then(|| {
                    tr!(
                        "If the browser cannot come back here, paste the address it landed on:",
                        "Si le navigateur ne peut pas revenir ici, colle l’adresse où il a abouti :"
                    )
                }),
            }
        }
        SignInKind::ApiKey {
            endpoint_name,
            model,
            ..
        } => {
            if let Some(model) = model {
                lines.extend(say(&trf!("Model: {}", "Modèle : {}", model.label), TEXT));
            }
            lines.extend(say(
                &trf!(
                    "Paste your {endpoint_name} API key. The harness keeps it in its vault; it is never shown.",
                    "Colle ta clé d’API {endpoint_name}. Le harness la garde dans son coffre ; elle n’est jamais affichée."
                ),
                TEXT,
            ));
            Some(tr!("Key:", "Clé :"))
        }
        SignInKind::Endpoint(_) if sign_in.ended => None,
        SignInKind::Endpoint(form) => match &form.step {
            EndpointStep::Label => Some(tr!("Endpoint name", "Nom de l’endpoint")),
            EndpointStep::Url => {
                lines.extend(say(
                    tr!(
                        "For example, https://provider.example/v1",
                        "Par exemple, https://fournisseur.example/v1"
                    ),
                    MUTED,
                ));
                Some(tr!("HTTPS API base URL", "URL de base HTTPS de l’API"))
            }
            EndpointStep::Model => Some(tr!(
                "Model ID (leave blank to discover models)",
                "Identifiant du modèle (vide pour découvrir les modèles)"
            )),
            EndpointStep::Key => {
                lines.extend(say(
                    tr!(
                        "The harness keeps the key in its vault.",
                        "Le harness garde la clé dans son coffre."
                    ),
                    TEXT,
                ));
                Some(tr!("API key", "Clé d’API"))
            }
            EndpointStep::Catalog(_) => None,
        },
    };
    let mut cursor = None;
    if let Some(prompt) = prompt {
        lines.push(Line::default());
        lines.extend(say(prompt, MUTED));
        let shown = match &sign_in.kind {
            SignInKind::ApiKey { .. }
            | SignInKind::Endpoint(EndpointForm {
                step: EndpointStep::Key,
                ..
            }) => "•".repeat(sign_in.input.chars().count()),
            SignInKind::Endpoint(_) => sign_in
                .input
                .chars()
                .filter(|ch| !ch.is_control())
                .collect(),
            SignInKind::Browser { .. } | SignInKind::Mcp => sign_in.input.clone(),
        };
        let shown = truncate(&shown, room.saturating_sub(3));
        cursor = Some((lines.len(), 2 + width(&shown)));
        lines.push(Line::from(vec![
            Span::styled("› ", theme::on_canvas(TEXT)),
            Span::styled(shown, theme::on_canvas(TEXT)),
        ]));
    }
    let endpoint_catalog = matches!(
        &sign_in.kind,
        SignInKind::Endpoint(EndpointForm {
            step: EndpointStep::Catalog(_),
            ..
        })
    );
    if sign_in.saving {
        let status = if endpoint_catalog {
            tr!(
                "Loading endpoint models…",
                "Chargement des modèles de l’endpoint…"
            )
        } else {
            tr!("saving…", "enregistrement…")
        };
        lines.extend(say(status, FAINT));
    }
    if let Some(error) = &sign_in.error {
        lines.extend(say(error, RED));
    }
    lines.push(Line::default());
    // Wrapped at its spaces so `/connect` stays whole on a narrow terminal.
    let mut hints = Vec::new();
    if endpoint_catalog && !sign_in.saving {
        hints.push((KeyAction::Submit, tr!("retry", "réessayer")));
    } else if prompt.is_some() && !sign_in.ended {
        hints.push((KeyAction::Submit, tr!("to send", "pour envoyer")));
    }
    let cancel = if sign_in.ended {
        tr!("to close", "pour fermer")
    } else {
        tr!("to cancel", "pour annuler")
    };
    hints.push((KeyAction::Cancel, cancel));
    let keys = key_hints(keys, &hints);
    let retry =
        (sign_in.ended && !matches!(sign_in.kind, SignInKind::Endpoint(_))).then(|| match sign_in
            .kind
        {
            SignInKind::Mcp => tr!("/mcps to try again", "/mcps pour réessayer").to_owned(),
            _ => tr!("/connect to try again", "/connect pour réessayer").to_owned(),
        });
    let hint = (!keys.is_empty())
        .then_some(keys)
        .into_iter()
        .chain(retry)
        .collect::<Vec<_>>()
        .join(" · ");
    let hints = say(&hint, FAINT);
    let title = if matches!(sign_in.kind, SignInKind::Endpoint(_)) {
        tr!("OpenAI-compatible endpoint", "Endpoint compatible OpenAI").to_owned()
    } else {
        trf!("Sign in to {}", "Connexion à {}", sign_in.name)
    };
    let height = (lines.len() + hints.len() + 2).min(u16::MAX as usize) as u16;
    let inner = overlay(frame, area, 70, height, &title);
    if sign_in.ended && lines.len() + hints.len() > usize::from(inner.height) {
        let available = usize::from(inner.height).saturating_sub(hints.len());
        lines.truncate(available);
        if let Some(last) = lines.last_mut() {
            *last = Line::styled("…", theme::on_canvas(RED));
        }
    }
    lines.extend(hints);
    frame.render_widget(Paragraph::new(lines), inner);
    // The link is one link over every row it takes: the terminal, which sees rows, would
    // open only the piece under the mouse. Nothing behind the box is a link meanwhile.
    let links: Vec<LinkArea> = match &sign_in.url {
        Some(url) => link_rows
            .iter()
            .map(|(row, columns)| LinkArea {
                row: inner.y + *row as u16,
                from: inner.x,
                to: inner.x + (*columns as u16).min(inner.width),
                url: url.clone(),
            })
            .filter(|link| link.row < inner.y + inner.height)
            .collect(),
        None => Vec::new(),
    };
    if hover.is_some_and(|hover| links.contains(hover)) {
        let buffer = frame.buffer_mut();
        for link in &links {
            for x in link.from..link.to {
                let cell = &mut buffer[(x, link.row)];
                cell.set_style(cell.style().add_modifier(Modifier::UNDERLINED));
            }
        }
    }
    let mut drawn = drawn.borrow_mut();
    drawn.links = links;
    drawn.hovered = None;
    drop(drawn);
    if let Some((row, column)) = cursor {
        frame.set_cursor_position(Position::new(inner.x + column as u16, inner.y + row as u16));
    }
}

fn agent_box(frame: &mut Frame, area: Rect, app: &App, id: &str, offset: Option<usize>) {
    let steps = app
        .transcript
        .agent_steps()
        .filter(|step| step.id == id)
        .collect::<Vec<_>>();
    let Some(first) = steps.first() else { return };
    let finished = steps
        .iter()
        .rev()
        .copied()
        .find(|step| step.step == "finished");
    let height = area.height.saturating_sub(area.height / 5 + 2);
    let title = truncate(
        &first.name,
        usize::from(area.width.saturating_sub(12)).min(90),
    );
    let inner = overlay(frame, area, REPORT_WIDTH, height, &title);
    let [header, body, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(inner);
    let color = match finished.map(|step| step.ok) {
        Some(Some(false)) => RED,
        Some(_) => GREEN,
        None => TEXT,
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(&first.engine, theme::on_canvas(BLUE)),
            Span::styled("  ", theme::on_canvas(MUTED)),
            Span::styled(transcript::agent_state(finished), theme::on_canvas(color)),
        ])),
        header,
    );
    let room = usize::from(body.width);
    let mut lines = Vec::new();
    for step in steps {
        lines.push(Line::styled(
            transcript::agent_step_label(step).to_owned(),
            theme::on_canvas(MUTED),
        ));
        lines.extend(
            wrap(&step.text, room.saturating_sub(2))
                .into_iter()
                .map(|line| Line::styled(format!("  {line}"), theme::on_canvas(TEXT))),
        );
    }
    let page = usize::from(body.height);
    let last = lines.len().saturating_sub(page);
    let first = offset.unwrap_or(last).min(last);
    app.drawn.borrow_mut().agent_scroll = (first, last, page);
    frame.render_widget(
        Paragraph::new(lines.into_iter().skip(first).take(page).collect::<Vec<_>>()),
        body,
    );
    let hints = modal::with_nav(
        &app.keys,
        tr!("scroll", "défiler"),
        modal::bound(
            &app.keys,
            &[
                (KeyAction::End, tr!("follow", "suivre")),
                (KeyAction::Cancel, tr!("back", "retour")),
            ],
        ),
    );
    frame.render_widget(Paragraph::new(modal::keys_row(&hints, room)), keys);
}

fn diff_box(frame: &mut Frame, area: Rect, viewer: &super::diff::Viewer, bindings: &Keys) {
    let height = area.height.saturating_sub(area.height / 5 + 2);
    let inner = overlay(
        frame,
        area,
        140,
        height,
        tr!("Task changes", "Changements de la tâche"),
    );
    let [scope, status, body, keys] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(2),
    ])
    .areas(inner);
    let label = tr!(
        "Changes since the task started, excluding the folder’s uncommitted work.",
        "Changements depuis le début de la tâche, hors modifications non validées du dossier."
    );
    frame.render_widget(
        Paragraph::new(label)
            .wrap(ratatui::widgets::Wrap { trim: true })
            .style(theme::on_canvas(MUTED)),
        scope,
    );
    let hints = modal::with_nav(
        bindings,
        tr!("file", "fichier"),
        modal::bound(
            bindings,
            &[
                (
                    KeyAction::DiffPreviousHunk,
                    tr!("previous hunk", "bloc précédent"),
                ),
                (KeyAction::DiffNextHunk, tr!("next hunk", "bloc suivant")),
                (KeyAction::PageUp, tr!("scroll up", "défiler vers le haut")),
                (
                    KeyAction::PageDown,
                    tr!("scroll down", "défiler vers le bas"),
                ),
                (KeyAction::Cancel, tr!("close", "fermer")),
            ],
        ),
    );
    // Two rows of keys when one does not hold them all.
    let room = usize::from(keys.width);
    let first = modal::keys_row(&hints, room);
    let shown = first
        .spans
        .iter()
        .filter(|span| span.content == "  |  ")
        .count()
        + 1;
    let rest = modal::keys_row(&hints[shown.min(hints.len())..], room);
    frame.render_widget(Paragraph::new(vec![first, rest]), keys);
    let changes = match &viewer.answer {
        Some(Ok(changes)) if changes.state == "folderMissing" => Err((
            tr!(
                "the task folder is missing",
                "le dossier de la tâche a disparu"
            ),
            RED,
        )),
        Some(Ok(changes)) if changes.state == "starting" => {
            Err((tr!("the task is starting…", "la tâche démarre…"), FAINT))
        }
        Some(Ok(changes)) if changes.files.is_empty() => Err((
            tr!("no changes to show", "aucun changement à afficher"),
            FAINT,
        )),
        Some(Ok(changes)) => Ok(changes),
        Some(Err(error)) => Err((error.as_str(), RED)),
        None => Err((tr!("reading changes…", "lecture des changements…"), FAINT)),
    };
    let changes = match changes {
        Ok(changes) => changes,
        Err((message, color)) => {
            frame.render_widget(Paragraph::new(message).style(theme::on_canvas(color)), body);
            return;
        }
    };
    if changes.truncated {
        let omitted = changes.omitted_changes();
        let message = if omitted == 0 {
            tr!(
                "truncated: context lines omitted",
                "diff tronqué : lignes de contexte omises"
            )
            .to_owned()
        } else {
            trf!(
                "truncated: {omitted} changed lines omitted",
                "diff tronqué : {omitted} lignes modifiées omises"
            )
        };
        frame.render_widget(
            Paragraph::new(message).style(theme::on_canvas(YELLOW)),
            status,
        );
    }
    let [files, _, patch] = Layout::horizontal([
        Constraint::Length((body.width / 3).min(42)),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(body);
    let start = viewer
        .selected
        .saturating_sub(usize::from(files.height.saturating_sub(1)));
    let rows = changes
        .files
        .iter()
        .enumerate()
        .skip(start)
        .take(usize::from(files.height))
        .map(|(index, file)| {
            let counts = format!("+{} −{}", file.add, file.del);
            let room = usize::from(files.width);
            let label = truncate(&file.path, room.saturating_sub(width(&counts) + 2));
            choice_row("", &label, &counts, index == viewer.selected, room)
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(rows), files);
    let Some(file) = changes.files.get(viewer.selected) else {
        return;
    };
    let rows = if file.binary {
        vec![Line::styled(
            tr!("binary file", "fichier binaire"),
            theme::on_canvas(MUTED),
        )]
    } else if viewer.patch.is_empty() {
        vec![Line::styled(
            tr!("no patch lines", "aucune ligne de diff"),
            theme::on_canvas(MUTED),
        )]
    } else {
        let shown = usize::from(patch.height);
        let start = viewer.scroll.min(viewer.patch.len().saturating_sub(shown));
        viewer
            .patch
            .iter()
            .skip(start)
            .take(shown)
            .cloned()
            .collect()
    };
    frame.render_widget(Paragraph::new(rows), patch);
}

/// The diagnosis or session status, as tall as the terminal allows and scrollable.
fn report_box(frame: &mut Frame, area: Rect, report: &Report, app: &App) -> usize {
    // The width `overlay` leaves inside its box: its borders and a column each side.
    let room = usize::from(
        area.width
            .saturating_sub(4)
            .min(REPORT_WIDTH)
            .saturating_sub(4),
    );
    if report.card.is_some() {
        return scrollable_report(
            frame,
            area,
            tr!("Full details", "Détails complets"),
            card_payload_lines(app, room),
            report.scroll,
            &app.keys,
        );
    }
    if let Some(side) = &report.side_question {
        let (text, color) = match &side.answer {
            Some(Ok(answer)) => (answer.as_str(), TEXT),
            Some(Err(error)) => (*error, RED),
            None => (
                tr!(
                    "Waiting for the side answer…",
                    "En attente de la réponse à part…"
                ),
                MUTED,
            ),
        };
        let text: String = text
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .collect();
        let rows = text
            .lines()
            .flat_map(|line| wrap(line, room.max(1)))
            .map(|line| Line::styled(line, theme::on_canvas(color)))
            .collect();
        return scrollable_report(
            frame,
            area,
            tr!("Side question", "Question à part"),
            rows,
            report.scroll,
            &app.keys,
        );
    }
    let (title, text) = match (&report.command, &report.answers) {
        (Some(command), _) => (command.kind.title(), command.lines()),
        (_, Some(answers)) => {
            let head: Vec<(String, String)> = crate::trace::path()
                .map(|path| ("trace".to_owned(), path.display().to_string()))
                .into_iter()
                .collect();
            (
                tr!("Diagnosis", "Diagnostic"),
                crate::doctor::render(answers, &head),
            )
        }
        _ => (
            tr!("Diagnosis", "Diagnostic"),
            vec![tr!("asking the harness…", "interrogation du harness…").to_owned()],
        ),
    };
    let usable = format!("{}{}", crate::doctor::VERDICT, tr!("usable", "utilisable"));
    // Each line of the report with its style, then wrapped: what goes on to a next row
    // keeps the style and stays under its value.
    let mut rows: Vec<Line> = Vec::new();
    for line in &text {
        let trimmed = line.trim_start();
        let indented = line.len() > trimmed.len();
        let style = match trimmed.starts_with(crate::doctor::VERDICT) {
            // Usable, or usable on its CLI's login (« utilisable : connecté via … »).
            true if trimmed.starts_with(&usable) => theme::on_canvas(GREEN),
            true => theme::on_canvas(RED),
            // An engine's name, or the terminal's, the head of its block.
            false
                if !indented
                    && (trimmed.ends_with(')') || trimmed == crate::doctor::terminal_heading()) =>
            {
                theme::on_canvas(TEXT).add_modifier(Modifier::BOLD)
            }
            // What to do about what the terminal block found.
            false if trimmed.starts_with(crate::doctor::fix_mark()) => theme::on_canvas(YELLOW),
            false => theme::on_canvas(TEXT),
        };
        let hang = if indented { 4 } else { 0 };
        for (at, row) in wrap(line, room.saturating_sub(hang))
            .into_iter()
            .enumerate()
        {
            let row = match at {
                0 => row,
                _ => format!("{}{}", " ".repeat(hang), row.trim_start()),
            };
            rows.push(Line::styled(row, style));
        }
    }
    scrollable_report(frame, area, title, rows, report.scroll, &app.keys)
}

/// `/status`, as Grok's `/context`: a modal whose first row is its tabs, a rule, the open
/// tab scrolled within the rows left, and its keys. The first row shown, kept within the
/// text, for the next key.
fn status_box(frame: &mut Frame, area: Rect, app: &App) -> Option<usize> {
    let Some(Dialog::Report(report)) = &app.dialog else {
        return None;
    };
    let status = report.status.as_ref().filter(|_| report.shows_status())?;
    let height = area.height.saturating_sub(area.height / 6).max(8);
    let modal = modal::open(frame, area, REPORT_WIDTH, height, "");
    let inner = modal.body;
    let room = usize::from(inner.width.saturating_sub(1)).max(1);
    let rows = status.rows(app, sessions::now_ms(), room);
    // The tabs and the rule under them, then a blank row and the keys.
    let shown = usize::from(inner.height.saturating_sub(4)).max(1);
    let scroll = report.scroll.min(rows.len().saturating_sub(shown));
    let mut lines: Vec<Line> = rows.into_iter().skip(scroll).take(shown).collect();
    lines.resize(shown, Line::default());
    let keys = &app.keys;
    let sides = [KeyAction::Left, KeyAction::Right].map(|side| keys.label(side));
    let sides = match (sides[0].as_deref(), sides[1].as_deref()) {
        (Some("←"), Some("→")) => Some("←→".to_owned()),
        _ => None,
    };
    let switch: Vec<String> = keys
        .label(KeyAction::Complete)
        .into_iter()
        .chain(sides)
        .collect();
    let mut hints = Vec::new();
    if !switch.is_empty() {
        hints.push((switch.join("/"), tr!("tabs", "onglets").to_owned()));
    }
    if let Some(nav) = modal::nav(keys) {
        hints.push((nav, tr!("scroll", "défiler").to_owned()));
    }
    if status.on_stats() {
        hints.extend(modal::bound(
            keys,
            &[(KeyAction::Submit, tr!("period", "période"))],
        ));
    }
    hints.extend(modal::bound(
        keys,
        &[(KeyAction::Cancel, tr!("close", "fermer"))],
    ));
    frame.render_widget(Paragraph::new(status.tabs()), Rect { height: 1, ..inner });
    modal::rule(frame, &modal, inner.y + 1);
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            x: inner.x + 1,
            y: inner.y + 2,
            width: inner.width.saturating_sub(1),
            height: shown as u16,
        },
    );
    frame.render_widget(
        Paragraph::new(modal::keys_row(&hints, usize::from(inner.width))),
        Rect {
            y: inner.bottom().saturating_sub(1),
            height: 1,
            ..inner
        },
    );
    Some(scroll)
}

fn card_payload_lines(app: &App, room: usize) -> Vec<Line<'static>> {
    let payload = match app.card_payload() {
        None => {
            return vec![Line::styled(
                tr!("asking the harness…", "interrogation du harness…"),
                theme::on_canvas(MUTED),
            )]
        }
        Some(Err(error)) => {
            return wrap(error, room)
                .into_iter()
                .map(|line| Line::styled(line, theme::on_canvas(RED)))
                .collect()
        }
        Some(Ok(payload)) => payload,
    };
    let mut rows = Vec::new();
    if let Some(diff) = card_write_diff(app, Some(payload)) {
        let card = app.cards.front();
        if let Some(card) = card {
            rows.extend(card_destination(card, room));
        }
        let path = card.and_then(|card| card["input"]["path"].as_str());
        rows.extend(super::diff::approval_rows(
            diff,
            path.unwrap_or_default(),
            room,
            usize::MAX,
        ));
        rows.push(Line::default());
    }
    if payload["truncated"] == true {
        rows.push(Line::styled(
            tr!(
                "Payload truncated by the harness.",
                "Contenu tronqué par le harness."
            ),
            theme::on_canvas(YELLOW),
        ));
    }
    let raw = payload["payload"].as_str().unwrap_or_default();
    let mut input = serde_json::from_str::<Value>(raw).ok();
    if let Some(fields) = input.as_mut().and_then(Value::as_object_mut) {
        for (field, default) in [("code", "python"), ("command", "sh")] {
            if let Some(text) = fields.get(field).and_then(Value::as_str).map(str::to_owned) {
                fields.remove(field);
                let language = fields
                    .get("language")
                    .and_then(Value::as_str)
                    .unwrap_or(default);
                let label = match field {
                    "code" => tr!("Code", "Code"),
                    _ => tr!("Command", "Commande"),
                };
                super::code::panel(
                    label,
                    language,
                    &text.lines().collect::<Vec<_>>(),
                    room,
                    0,
                    TEXT,
                    &mut rows,
                );
            }
        }
    }
    if let Some(input) =
        input.filter(|input| !input.as_object().is_some_and(serde_json::Map::is_empty))
    {
        let formatted = serde_json::to_string_pretty(&input).unwrap_or_default();
        super::code::panel(
            tr!("Input", "Entrée"),
            "json",
            &formatted.lines().collect::<Vec<_>>(),
            room,
            0,
            TEXT,
            &mut rows,
        );
    } else if rows.is_empty() || payload["truncated"] == true {
        super::code::panel(
            tr!("Input", "Entrée"),
            "json",
            &raw.lines().collect::<Vec<_>>(),
            room,
            0,
            TEXT,
            &mut rows,
        );
    }
    rows
}

fn scrollable_report(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    rows: Vec<Line<'static>>,
    offset: usize,
    keys: &Keys,
) -> usize {
    // From a fifth of the way down to two rows above the footer, borders and keys aside.
    let most = area.height.saturating_sub(area.height / 5 + 2);
    let height = most.min(rows.len().min(usize::from(u16::MAX) - 4) as u16 + 4);
    let inner = overlay(frame, area, REPORT_WIDTH, height, title);
    let shown = usize::from(inner.height.saturating_sub(2));
    let scroll = offset.min(rows.len().saturating_sub(shown));
    let mut lines: Vec<Line> = rows.into_iter().skip(scroll).take(shown).collect();
    lines.resize(shown, Line::default());
    lines.push(Line::default());
    let hints = modal::with_nav(
        keys,
        tr!("scroll", "défiler"),
        modal::bound(keys, &[(KeyAction::Cancel, tr!("close", "fermer"))]),
    );
    lines.push(modal::keys_row(&hints, usize::from(inner.width)));
    frame.render_widget(Paragraph::new(lines), inner);
    scroll
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Lang};

    #[test]
    fn keys_are_written_as_grok_writes_them() {
        assert_eq!(modal::hint_key("ctrl+c"), "Ctrl+c");
        assert_eq!(modal::hint_key("shift+tab"), "Shift+Tab");
        assert_eq!(modal::hint_key("maj+entrée"), "Maj+Entrée");
        assert_eq!(modal::hint_key("esc"), "Esc");
        assert_eq!(modal::hint_key("↑↓"), "↑↓");
        assert_eq!(modal::hint_key("F3"), "F3");
        let hints = [
            ("Esc".to_owned(), "close".to_owned()),
            (String::new(), "2 queued".to_owned()),
        ];
        let text = |line: Line| {
            line.spans
                .iter()
                .map(|span| span.content.clone())
                .collect::<String>()
        };
        assert_eq!(text(hint_bar(&hints, 40)), "Esc:close  │  2 queued");
        assert_eq!(text(hint_bar(&hints, 12)), "Esc:close");
    }

    #[test]
    fn counts_and_folders_are_short_as_grok_s() {
        let short = |value| with(Lang::En, || short_count(value));
        assert_eq!(short(950), "950");
        assert_eq!(short(1_300), "1.3k");
        assert_eq!(short(2_860), "2.86k");
        assert_eq!(short(29_400), "29k");
        assert_eq!(short(256_000), "256k");
        assert_eq!(short(1_250_000), "1.25M");
        assert_eq!(with(Lang::Fr, || short_count(2_860)), "2,86 k");
        let separator = std::path::MAIN_SEPARATOR;
        let folder: std::path::PathBuf = ["/", "tmp", "grok-rea", "demo"].iter().collect();
        let expected = format!("{separator}t{separator}grok-rea{separator}demo");
        if !cfg!(windows) {
            assert_eq!(short_folder(&folder), expected);
            let config: std::path::PathBuf = ["/", "srv", ".config", "a", "b"].iter().collect();
            assert_eq!(short_folder(&config), "/s/.c/a/b");
            assert_eq!(short_folder(std::path::Path::new("/")), "/");
        }
    }

    #[test]
    fn the_branch_is_read_from_head_in_a_repository_or_a_worktree() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_branch(dir.path()), None);
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(read_branch(&repo.join("deep/er")).as_deref(), Some("main"));
        // Detached: the short commit.
        std::fs::write(repo.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(read_branch(&repo).as_deref(), Some("0123456"));
        // A worktree's `.git` is a file naming its own folder.
        let own = repo.join(".git/worktrees/wt");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("HEAD"), "ref: refs/heads/feature\n").unwrap();
        let worktree = dir.path().join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", own.display()),
        )
        .unwrap();
        assert_eq!(read_branch(&worktree).as_deref(), Some("feature"));
    }
}
