//! Grok's chrome for what opens over the screen. A modal is a square frame centred on the
//! canvas, its title on its top border and `[✗]` at that border's right end, rules across
//! it and its keys centred on its last row (`↑/↓ nav  |  Enter select  |  Esc close`). What
//! takes the composer's place (a card, a question, the inline lists) says its keys in the
//! footer instead: `Key:action  │  Key:action`.
use super::keymap::{Action as KeyAction, Keys};
use super::theme::{self, FAINT, HINT, STRONG, TEXT};
use super::wrap::{truncate, width};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::Frame;
use std::cell::Cell;

thread_local! {
    /// Where the `[✗]` of the modal drawn in this frame is: a click there closes it.
    static CLOSE: Cell<Option<Rect>> = const { Cell::new(None) };
    static BOUNDS: Cell<Option<Rect>> = const { Cell::new(None) };
}

/// The close button of the frame being drawn, forgotten for the next one.
pub fn take_close() -> Option<Rect> {
    CLOSE.take()
}

pub fn remember_bounds(rect: Rect) {
    BOUNDS.set(Some(rect));
}

pub fn take_bounds() -> Option<Rect> {
    BOUNDS.take()
}

/// A key and what it does, as a keys row or a hint bar says them.
pub type Hint = (String, String);

/// The modal drawn: `inner` inside its borders, `body` with a column of margin each side.
pub struct Modal {
    pub inner: Rect,
    pub body: Rect,
}

const CLOSE_LABEL: &str = "[✗]";

/// A modal up to `most` columns wide and `height` rows high (borders included), centred
/// on `area` and kept within it, on the canvas.
pub fn open(frame: &mut Frame, area: Rect, most: u16, height: u16, title: &str) -> Modal {
    let box_width = area
        .width
        .saturating_sub(4)
        .min(most)
        .max(area.width.min(8));
    let height = height
        .min(area.height.saturating_sub(1))
        .max(area.height.min(3));
    let rect = Rect::new(
        area.x + area.width.saturating_sub(box_width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        box_width,
        height,
    )
    .intersection(area);
    framed(frame, rect, title, BorderType::Plain)
}

/// A modal over the whole of `rect`, placed by its caller (the MCP servers panel).
pub fn open_over(frame: &mut Frame, rect: Rect, title: &str) -> Modal {
    framed(frame, rect, title, BorderType::Plain)
}

/// The reader's frame, as Grok's: the whole of `rect`, its corners rounded and no title,
/// only `[✗]`.
pub fn open_reader(frame: &mut Frame, rect: Rect) -> Modal {
    framed(frame, rect, "", BorderType::Rounded)
}

/// The frame of a modal over `rect`, cleared to the canvas.
fn framed(frame: &mut Frame, rect: Rect, title: &str, border: BorderType) -> Modal {
    remember_bounds(rect);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(border)
        .border_style(theme::on_canvas(FAINT))
        .style(theme::on_canvas(TEXT));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    // `┌─ Title ──── [✗] ─┐`: the title from the third column, `[✗]` three from the end.
    let room = usize::from(rect.width).saturating_sub(4 + 2 + width(CLOSE_LABEL) + 3);
    if !title.is_empty() && room > 1 {
        let title = truncate(title, room);
        let label = Rect::new(rect.x + 2, rect.y, width(&title) as u16 + 2, 1);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" ", theme::on_canvas(FAINT)),
                Span::styled(title, theme::on_canvas(STRONG).add_modifier(Modifier::BOLD)),
                Span::styled(" ", theme::on_canvas(FAINT)),
            ])),
            label.intersection(rect),
        );
    }
    if rect.width >= 12 {
        let close = Rect::new(rect.right() - 7, rect.y, 5, 1);
        frame.render_widget(
            Paragraph::new(Line::styled(
                format!(" {CLOSE_LABEL} "),
                theme::on_canvas(FAINT),
            )),
            close,
        );
        CLOSE.set(Some(Rect::new(close.x + 1, close.y, 3, 1)));
    }
    Modal {
        inner,
        body: Rect {
            x: inner.x + 1,
            width: inner.width.saturating_sub(2),
            ..inner
        },
    }
}

/// A rule across the modal, from one border to the other, on row `y`.
pub fn rule(frame: &mut Frame, modal: &Modal, y: u16) {
    if (modal.inner.y..modal.inner.bottom()).contains(&y) {
        frame.render_widget(
            Paragraph::new(Line::styled(
                "─".repeat(usize::from(modal.inner.width)),
                theme::on_canvas(FAINT),
            )),
            Rect::new(modal.inner.x, y, modal.inner.width, 1),
        );
    }
}

/// A section's header of a modal: `Session ──────`, its title bold `HINT`.
pub fn section(title: &str, room: usize) -> Line<'static> {
    let title = truncate(title, room.saturating_sub(4));
    let rest = room.saturating_sub(width(&title) + 3);
    Line::from(vec![
        Span::styled(" ", theme::on_canvas(HINT)),
        Span::styled(title, theme::bold(HINT).bg(theme::color(theme::CANVAS))),
        Span::styled(format!(" {}", "─".repeat(rest)), theme::on_canvas(FAINT)),
    ])
}

/// The keys of a modal, centred on its last row: `↑/↓ nav  |  Enter select  |  Esc close`,
/// each key bold `TEXT`, what it does `HINT`. What does not fit in `room` is left out from
/// the end.
pub fn keys_row(hints: &[Hint], room: usize) -> Line<'static> {
    // Each key as Grok writes it, a choice of keys (`e/space/→`) key by key.
    let hints: Vec<Hint> = hints
        .iter()
        .map(|(key, what)| {
            let key = key.split('/').map(hint_key).collect::<Vec<_>>().join("/");
            (key, what.clone())
        })
        .collect();
    let hints = fit(&hints, room, 5, 1);
    let mut spans = Vec::new();
    for (at, (key, what)) in hints.iter().enumerate() {
        if at > 0 {
            spans.push(Span::styled("  |  ", theme::on_canvas(FAINT)));
        }
        spans.push(Span::styled(
            key.clone(),
            theme::on_canvas(TEXT).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {what}"), theme::on_canvas(HINT)));
    }
    Line::from(spans).centered()
}

/// A key as Grok writes it in a hint: each word of a chord with a capital, a single
/// character as it is (`Ctrl+c`, `Shift+Tab`, `Esc`, `F3`, `↑↓`).
pub fn hint_key(key: &str) -> String {
    key.split('+')
        .map(|part| {
            let mut chars = part.chars();
            match (chars.next(), part.chars().nth(1)) {
                (Some(first), Some(_)) => first.to_uppercase().chain(chars).collect(),
                _ => part.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// As many hints as `room` columns hold, the first ones first, with `between` columns
/// between two and `joint` between a key and what it does.
fn fit(hints: &[Hint], room: usize, between: usize, joint: usize) -> Vec<Hint> {
    let mut used = 0;
    let mut kept = Vec::new();
    for (key, what) in hints {
        let more = width(key) + joint + width(what) + if kept.is_empty() { 0 } else { between };
        if used + more > room {
            break;
        }
        used += more;
        kept.push((key.clone(), what.clone()));
    }
    kept
}

/// The keys bound to `actions`, each with what it does here; an unbound one is left out.
pub fn bound(keys: &Keys, actions: &[(KeyAction, &str)]) -> Vec<Hint> {
    actions
        .iter()
        .filter_map(|(action, what)| keys.label(*action).map(|key| (key, (*what).to_owned())))
        .collect()
}

/// `↑/↓` for the keys that move in a list, as bound.
pub fn nav(keys: &Keys) -> Option<String> {
    let up = keys.label(KeyAction::Up);
    let down = keys.label(KeyAction::Down);
    match (up, down) {
        (Some(up), Some(down)) => Some(format!("{up}/{down}")),
        (one, other) => one.or(other),
    }
}

/// The navigation hint, then the others.
pub fn with_nav(keys: &Keys, what: &str, rest: Vec<Hint>) -> Vec<Hint> {
    nav(keys)
        .map(|nav| (nav, what.to_owned()))
        .into_iter()
        .chain(rest)
        .collect()
}
