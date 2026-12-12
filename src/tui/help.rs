//! The help, as Grok's keyboard shortcuts: a modal of the keymap's own table in groups
//! that open and close (`› Input (9)`, `▾ Essentials`), Essentials open at first, `/` to
//! search the keys and what they do, each key against the right edge.
use super::app::App;
use super::dialog::Dialog;
use super::keymap::{Action as KeyAction, Category};
use super::modal;
use super::theme::{self, FAINT, HINT, STRONG, TEXT};
use super::wrap::{truncate, width};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

/// The help's state: the groups open, the row selected, what is searched.
#[derive(Debug, Clone, PartialEq)]
pub struct Help {
    open: Vec<Category>,
    pub selected: usize,
    filter: String,
    searching: bool,
    scroll: usize,
}

impl Default for Help {
    fn default() -> Self {
        Self {
            open: vec![Category::Essentials],
            selected: 0,
            filter: String::new(),
            searching: false,
            scroll: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Group {
        category: Category,
        count: usize,
        open: bool,
    },
    Key {
        category: Category,
        keys: String,
        what: String,
    },
}

/// Every key the help knows, by group: the keymap's table, less what this harness does
/// not offer, and the characters that open the menus of the message. Each with what a
/// search finds it by beyond what is shown: its id in the configuration, `(undo)`.
fn entries(app: &App) -> Vec<(Category, String, String, String)> {
    let mut help: Vec<_> = app
        .keys
        .help(|action| {
            let protocol = match action {
                KeyAction::CardDetails => "cardPayloadProtocol",
                KeyAction::CardDenyNote => "denialNoteProtocol",
                KeyAction::CardAllowProject | KeyAction::Command("rules") => "projectRuleProtocol",
                KeyAction::ShellMode => "userShellProtocol",
                KeyAction::AgentInterrupt => "agentInterruptProtocol",
                _ => return true,
            };
            app.supports(protocol)
        })
        .map(|(category, keys, what, id)| (category, keys, what, format!("({id})")))
        .collect();
    help.extend(
        [
            (
                "/",
                tr!(
                    "Type a command at the start",
                    "Taper une commande au début de la saisie"
                ),
            ),
            (
                "$",
                tr!(
                    "Name a skill or an agent",
                    "Nommer une compétence ou un agent"
                ),
            ),
            (
                "@",
                tr!("Name a file or a folder", "Nommer un fichier ou un dossier"),
            ),
        ]
        .map(|(key, what)| {
            (
                Category::Input,
                key.to_owned(),
                what.to_owned(),
                String::new(),
            )
        }),
    );
    help.push((
        Category::Commands,
        "/goal".to_owned(),
        tr!(
            "Show or set a goal. Add pause, resume or clear to control it.",
            "Afficher ou définir un objectif. Ajoute pause, reprendre ou effacer pour le gérer."
        )
        .to_owned(),
        "(/objectif)".to_owned(),
    ));
    if app.supports("sideQuestionProtocol") {
        help.push((
            Category::Commands,
            "/btw <question>".to_owned(),
            tr!(
                "Ask about the session in a separate dialog",
                "Poser une question sur la session dans un dialogue à part"
            )
            .to_owned(),
            "(btw)".to_owned(),
        ));
    }
    help.extend(
        [
            (
                Category::Commands,
                "/vim",
                tr!("Toggle Vim in the composer", "Basculer Vim dans la saisie"),
            ),
            (
                Category::Input,
                "Esc / i a o",
                tr!(
                    "Vim: Normal mode / insert, append, open line",
                    "Vim : mode Normal / insérer, ajouter, ouvrir une ligne"
                ),
            ),
            (
                Category::Input,
                "h j k l / w b e / 0 $",
                tr!(
                    "Vim: move by row, word or line boundary",
                    "Vim : se déplacer par ligne, mot ou bord de ligne"
                ),
            ),
            (
                Category::Input,
                "x / dd dw cw / u",
                tr!(
                    "Vim: delete, change or undo",
                    "Vim : supprimer, remplacer ou annuler"
                ),
            ),
        ]
        .map(|(group, keys, what)| (group, keys.to_owned(), what.to_owned(), "(vim)".to_owned())),
    );
    help
}

/// The rows the help shows: each group with its count, and its keys when it is open.
/// While something is searched, the groups that match are open on their matches only.
pub fn rows(app: &App) -> Vec<Row> {
    let Some(Dialog::Help(help)) = &app.dialog else {
        return Vec::new();
    };
    let wanted = help.filter.to_lowercase();
    let entries = entries(app);
    let mut rows = Vec::new();
    for category in Category::ALL {
        let mine: Vec<_> = entries
            .iter()
            .filter(|(group, keys, what, id)| {
                *group == category
                    && (wanted.is_empty()
                        || keys.to_lowercase().contains(&wanted)
                        || what.to_lowercase().contains(&wanted)
                        || id.contains(&wanted))
            })
            .collect();
        if mine.is_empty() {
            continue;
        }
        let open = !wanted.is_empty() || help.open.contains(&category);
        rows.push(Row::Group {
            category,
            count: mine.len(),
            open,
        });
        if open {
            rows.extend(mine.into_iter().map(|(_, keys, what, _)| Row::Key {
                category,
                keys: keys.clone(),
                what: what.clone(),
            }));
        }
    }
    rows
}

/// A key in the help: `↑` `↓` move, `→` `e` `space` open a group, `←` closes it, enter
/// opens or closes it, `/` searches, esc ends a search, then closes.
pub fn key(app: &mut App, key: KeyEvent, action: Option<KeyAction>) {
    let rows = rows(app);
    let Some(Dialog::Help(help)) = &mut app.dialog else {
        return;
    };
    // AltGr reaches a Windows console as Ctrl+Alt: what it types is text.
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL) && !super::paste::altgr(&key);
    let group_of = |at: usize| match rows.get(at) {
        Some(Row::Group { category, .. } | Row::Key { category, .. }) => Some(*category),
        None => None,
    };
    let toggle = |help: &mut Help, category: Category, open: bool| {
        help.open.retain(|kept| *kept != category);
        if open {
            help.open.push(category);
        }
    };
    if help.searching && !ctrl {
        match key.code {
            KeyCode::Char(ch) => {
                help.filter.push(ch);
                help.selected = 0;
                return;
            }
            KeyCode::Backspace if help.filter.is_empty() => {
                help.searching = false;
                return;
            }
            KeyCode::Backspace => {
                help.filter.pop();
                help.selected = 0;
                return;
            }
            KeyCode::Enter => {
                help.searching = false;
                return;
            }
            _ => {}
        }
    }
    let last = rows.len().saturating_sub(1);
    match (action, key.code) {
        (Some(KeyAction::Cancel), _) if help.searching || !help.filter.is_empty() => {
            help.searching = false;
            help.filter.clear();
            help.selected = 0;
        }
        (Some(KeyAction::Cancel), _) => app.dialog = None,
        (Some(KeyAction::Up), _) => help.selected = help.selected.saturating_sub(1),
        (Some(KeyAction::Down), _) => help.selected = (help.selected + 1).min(last),
        (Some(KeyAction::PageUp), _) => help.selected = help.selected.saturating_sub(10),
        (Some(KeyAction::PageDown), _) => help.selected = (help.selected + 10).min(last),
        (_, KeyCode::Char('/')) if !ctrl => {
            help.searching = true;
        }
        (Some(KeyAction::Right), _) | (_, KeyCode::Char('e' | ' ')) if !ctrl => {
            if let Some(Row::Group { category, .. }) = rows.get(help.selected) {
                toggle(help, *category, true);
            }
        }
        (Some(KeyAction::Left), _) => {
            if let Some(category) = group_of(help.selected) {
                toggle(help, category, false);
                // On its group, which stays where it was.
                help.selected = rows
                    .iter()
                    .position(
                        |row| matches!(row, Row::Group { category: at, .. } if *at == category),
                    )
                    .unwrap_or(0);
            }
        }
        (Some(KeyAction::Submit), _) => {
            if let Some(Row::Group { category, open, .. }) = rows.get(help.selected) {
                toggle(help, *category, !open);
            }
        }
        _ => {}
    }
}

/// The help's modal: the search row, a rule, the groups and their keys scrolled to keep
/// the selected row in view, and its own keys at the bottom.
pub fn draw(frame: &mut Frame, area: Rect, app: &mut App) {
    let rows = rows(app);
    let keys = &app.keys;
    let mut hints = Vec::new();
    if let Some(nav) = modal::nav(keys) {
        hints.push((nav, tr!("nav", "naviguer").to_owned()));
    }
    let open = match keys.label(KeyAction::Right) {
        Some(right) => format!("e/{}/{right}", tr!("space", "espace")),
        None => format!("e/{}", tr!("space", "espace")),
    };
    hints.push((open, tr!("expand", "déplier").to_owned()));
    hints.extend(modal::bound(
        keys,
        &[(KeyAction::Left, tr!("collapse", "replier"))],
    ));
    hints.push(("/".to_owned(), tr!("search", "chercher").to_owned()));
    hints.extend(modal::bound(
        keys,
        &[(KeyAction::Cancel, tr!("close", "fermer"))],
    ));
    let height = area.height.saturating_sub(area.height / 6);
    let height = height.min(rows.len() as u16 + 8).max(8);
    let shown_modal = modal::open(
        frame,
        area,
        100,
        height,
        tr!("Keyboard shortcuts", "Raccourcis clavier"),
    );
    let inner = shown_modal.body;
    let room = usize::from(inner.width);
    let Some(Dialog::Help(help)) = &mut app.dialog else {
        return;
    };
    help.selected = help.selected.min(rows.len().saturating_sub(1));
    let shown = usize::from(inner.height.saturating_sub(5)).max(1);
    if help.selected < help.scroll {
        help.scroll = help.selected;
    } else if help.selected >= help.scroll + shown {
        help.scroll = help.selected + 1 - shown;
    }
    help.scroll = help.scroll.min(rows.len().saturating_sub(shown));
    let search = match (help.searching, help.filter.is_empty()) {
        (false, true) => Line::styled(
            tr!("  / to search", "  / pour chercher"),
            theme::on_canvas(FAINT),
        ),
        _ => Line::from(vec![
            Span::styled("  / ", theme::on_canvas(HINT)),
            Span::styled(help.filter.clone(), theme::on_canvas(TEXT)),
        ]),
    };
    let mut lines = vec![Line::default(), search, Line::default()];
    if rows.is_empty() {
        lines.push(Line::styled(
            tr!("  no key matches", "  aucune touche ne correspond"),
            theme::on_canvas(FAINT),
        ));
    }
    for (at, row) in rows.iter().enumerate().skip(help.scroll).take(shown) {
        let selected = at == help.selected;
        let bg = theme::color(match selected {
            true => theme::SELECTED_BG,
            false => theme::CANVAS,
        });
        let on = |token| theme::fg(token).bg(bg);
        let name = match selected {
            true => theme::selected(),
            false => theme::on_canvas(STRONG),
        };
        lines.push(match row {
            Row::Group {
                category,
                count,
                open,
            } => {
                let label = match open {
                    true => category.name().to_owned(),
                    false => format!("{} ({count})", category.name()),
                };
                let label = truncate(&label, room.saturating_sub(4));
                let gap = room.saturating_sub(width(&label) + 4);
                Line::from(vec![
                    Span::styled(if *open { " ▾ " } else { " › " }, on(FAINT)),
                    Span::styled(label, name),
                    Span::styled(" ".repeat(gap + 1), on(FAINT)),
                ])
            }
            Row::Key { keys, what, .. } => {
                let keys = truncate(keys, room / 2);
                let what = truncate(what, room.saturating_sub(width(&keys) + 9));
                let gap = room.saturating_sub(width(&what) + width(&keys) + 8);
                Line::from(vec![
                    Span::styled("   ◆ ", on(FAINT)),
                    Span::styled(what, name),
                    Span::styled(" ".repeat(gap + 1), on(FAINT)),
                    Span::styled(keys, on(HINT)),
                    Span::styled("  ", on(FAINT)),
                ])
            }
        });
    }
    let searching = help.searching;
    let cursor = width(&help.filter) as u16;
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            height: inner.height.saturating_sub(1),
            ..inner
        },
    );
    modal::rule(frame, &shown_modal, inner.y + 2);
    frame.render_widget(
        Paragraph::new(modal::keys_row(&hints, room)),
        Rect {
            y: inner.bottom().saturating_sub(1),
            height: 1,
            ..inner
        },
    );
    if searching {
        frame.set_cursor_position(Position::new(inner.x + 4 + cursor, inner.y + 1));
    }
}
