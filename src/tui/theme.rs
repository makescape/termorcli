//! The colours and styles of the interface, Grok's own identity: a painted canvas, neutral
//! greys, Tokyo Night's hues for what carries a meaning, a grey selection. A background is
//! never set without its foreground, so either palette stays readable.
use ratatui::style::{Color, Modifier, Style};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Palette {
    #[default]
    Dark,
    Light,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Preference {
    Auto,
    Dark,
    Light,
    Custom(Arc<Custom>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Custom {
    pub name: String,
    pub base: Option<Palette>,
    colors: BTreeMap<String, Color>,
}

impl Preference {
    pub fn read(name: &str, user: Option<&Path>) -> Result<Self, String> {
        match name {
            "auto" => Ok(Self::Auto),
            "dark" => Ok(Self::Dark),
            "light" => Ok(Self::Light),
            _ => {
                if !valid_name(name) {
                    return Err(tr!("invalid theme name", "nom de thème invalide").to_owned());
                }
                let folder = user.ok_or_else(|| {
                    tr!(
                        "no user theme directory",
                        "dossier des thèmes utilisateur absent"
                    )
                    .to_owned()
                })?;
                Custom::read(name, folder).map(|theme| Self::Custom(Arc::new(theme)))
            }
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::Dark => "dark",
            Self::Light => "light",
            Self::Custom(theme) => &theme.name,
        }
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub fn names(user: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(user.join("themes"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_stem()?.to_str()?;
            (path.extension().is_some_and(|ext| ext == "json")
                && valid_name(name)
                && !["auto", "dark", "light"].contains(&name)
                && path.is_file())
            .then(|| name.to_owned())
        })
        .collect();
    names.sort();
    names
}

impl Custom {
    fn read(name: &str, user: &Path) -> Result<Self, String> {
        let path = user.join("themes").join(format!("{name}.json"));
        let invalid = |key: &str, why: &str| {
            let path = path.display();
            trf!("{path}: {key}: {why}", "{path} : {key} : {why}")
        };
        let text =
            std::fs::read_to_string(&path).map_err(|error| invalid("$", &error.to_string()))?;
        let file: Value =
            serde_json::from_str(&text).map_err(|error| invalid("$", &error.to_string()))?;
        let tokens = file
            .as_object()
            .ok_or_else(|| invalid("$", tr!("expected an object", "objet attendu")))?;
        let mut theme = Self {
            name: name.to_owned(),
            base: None,
            colors: BTreeMap::new(),
        };
        for (token, value) in tokens {
            if token == "base" {
                theme.base = match value.as_str() {
                    Some("auto") => None,
                    Some("dark") => Some(Palette::Dark),
                    Some("light") => Some(Palette::Light),
                    _ => {
                        return Err(invalid(
                            token,
                            tr!(
                                "expected auto, dark or light",
                                "auto, dark ou light attendus"
                            ),
                        ))
                    }
                };
                continue;
            }
            if !known_token(token) {
                return Err(invalid(
                    token,
                    tr!("unknown color token", "couleur inconnue"),
                ));
            }
            let color = read_color(value).ok_or_else(|| {
                invalid(
                    token,
                    tr!(
                        "expected #RRGGBB or a palette index from 0 to 255",
                        "#RRGGBB ou un indice de palette de 0 à 255 attendu"
                    ),
                )
            })?;
            theme.colors.insert(token.clone(), color);
        }
        Ok(theme)
    }
}

fn read_color(value: &Value) -> Option<Color> {
    if let Some(index) = value.as_u64().and_then(|index| u8::try_from(index).ok()) {
        return Some(Color::Indexed(index));
    }
    let hex = value.as_str()?.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = u32::from_str_radix(hex, 16).ok()?;
    Some(Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
}

thread_local! {
    static PALETTE: Cell<Palette> = const { Cell::new(Palette::Dark) };
    static CUSTOM: RefCell<Option<Arc<Custom>>> = const { RefCell::new(None) };
}

pub fn current() -> Palette {
    PALETTE.get()
}

#[cfg(test)]
pub fn with<R>(palette: Palette, draw: impl FnOnce() -> R) -> R {
    with_custom(palette, None, draw)
}

pub fn with_custom<R>(
    palette: Palette,
    custom: Option<Arc<Custom>>,
    draw: impl FnOnce() -> R,
) -> R {
    struct Restore(Palette, Option<Arc<Custom>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PALETTE.set(self.0);
            CUSTOM.set(self.1.take());
        }
    }
    let _restore = Restore(PALETTE.replace(palette), CUSTOM.replace(custom));
    draw()
}

fn chosen_color(name: &str) -> Option<Color> {
    CUSTOM.with_borrow(|theme| theme.as_ref()?.colors.get(name).copied())
}

// Each semantic colour has a dark and a light value. The dark colour is the token used
// by renderers and by the pixel art. Colours read from syntax themes are already resolved.
// The dark values are GrokNight as measured on screen; the light ones are GrokDay where it
// was measured (canvas, strong and body text, muted, hint, faint, warn, link, the composer's
// and the opening card's borders) and inferred from it
// elsewhere. Every dark value is unique: `color` tells the tokens apart by their value.
macro_rules! palette {
    ($($(#[$doc:meta])* $name:ident: ($dr:literal, $dg:literal, $db:literal), ($lr:literal, $lg:literal, $lb:literal);)*) => {
        $($(#[$doc])* pub const $name: Color = Color::Rgb($dr, $dg, $db);)*

        fn known_token(name: &str) -> bool {
            matches!(name, $(stringify!($name))|* | "HEADING")
        }

        pub fn color(token: Color) -> Color {
            let name = match token {
                $($name => stringify!($name),)*
                _ => return token,
            };
            if let Some(color) = chosen_color(name) {
                return color;
            }
            match current() {
                Palette::Dark => token,
                Palette::Light => match token {
                    $($name => Color::Rgb($lr, $lg, $lb),)*
                    other => other,
                },
            }
        }
    };
}

palette! {
    /// The painted background of the whole screen.
    CANVAS:      ( 20,  20,  20), (238, 238, 238);
    /// The gutter of a scroll bar, a shade under the canvas.
    SCROLL:      ( 17,  17,  17), (230, 230, 230);
    /// The thumb of the conversation's scroll bar, a shade over the canvas.
    SCROLL_THUMB: ( 25,  25,  25), (218, 218, 218);
    /// Raised: a user's message, menus, cards, dialogs, the lists against the composer.
    SURFACE:     ( 36,  36,  36), (226, 226, 226);
    /// The background of the selected row of a list and of the chosen radio.
    SELECTED_BG: ( 54,  54,  54), (212, 212, 212);
    /// Shell output and code blocks: a shade over the canvas, under the surface.
    PANEL:       ( 28,  28,  28), (232, 232, 232);
    /// Titles, values, a user's message, key labels in menus, the selected row's text.
    STRONG:      (225, 225, 225), ( 38,  38,  38);
    /// Body text of answers, paths.
    TEXT:        (200, 200, 200), ( 68,  68,  68);
    /// Secondary text.
    MUTED:       (120, 120, 120), ( 98,  98,  98);
    /// Descriptions, timestamps, the action words of key hints (`Esc:close`: the key is
    /// bold `TEXT`, `:close` and the `│` between two hints are `HINT`).
    HINT:        (108, 108, 108), (118, 118, 118);
    /// Placeholders, the branch, separators `·`, `$`.
    FAINT:       ( 88,  88,  88), (165, 165, 165);
    /// The composer's border while it has the focus.
    BORDER:      ( 80,  80,  88), (165, 165, 175);
    /// The composer's border while the focus is elsewhere.
    BORDER_IDLE: ( 50,  50,  55), (201, 201, 207);
    /// The border of a card or a dialog.
    BORDER_DIM:  ( 51,  51,  51), (205, 205, 205);
    /// The frame of the focused block.
    FOCUS:       ( 60,  60,  65), (189, 189, 197);
    /// `inline code` in prose, bold.
    INLINE_CODE: ( 58, 149, 171), ( 24, 110, 130);
    /// A link's label and host.
    LINK:        (122, 166, 218), ( 47, 100, 210);
    /// Grok's warn colour: warnings, announcements, a session waiting for an answer, a
    /// context over 70 %.
    YELLOW:      (224, 175, 104), (162, 118,  18);
    /// Risk and failure only.
    RED:         (247, 118, 142), (140,  67,  81);
    /// Done, added, Codex.
    GREEN:       (158, 206, 106), ( 56,  95,  13);
    /// What is named: models, headings, Grok.
    BLUE:        (122, 162, 247), ( 52,  84, 138);
    /// OpenCode.
    VIOLET:      (187, 154, 247), ( 90,  62, 142);
    /// Claude and other engines, a changed file.
    ORANGE:      (255, 158, 100), (150,  80,  39);
    /// Something under way: a running session.
    CYAN:        (125, 207, 255), ( 15,  75, 110);
    /// Plan mode: its word and the composer's border tint.
    PLAN:        (196, 169, 111), (128,  98,  30);
    PLAN_BORDER: (114, 100,  68), (196, 182, 146);
    /// Auto mode (Grok's auto-review): its word only; Grok leaves the border `BORDER`.
    AUTO_REVIEW: ( 97, 127, 190), ( 61,  90, 154);
    /// Yolo (bypass) mode's border tint: `RED` darkened as plan's is.
    BYPASS_BORDER: (143,  69,  82), (217, 154, 166);
    /// Text selected with the mouse, and the other matches of a search.
    SELECTION:   ( 51,  70, 124), (185, 198, 230);
    DIFF_ADDED:  (  6,  56,   6), (213, 237, 208);
    DIFF_REMOVED: ( 63,  14,  21), (245, 214, 219);
}

/// A markdown heading: `BLUE`, bold.
pub const HEADING: Color = BLUE;

pub fn heading() -> Style {
    Style::new()
        .fg(chosen_color("HEADING").unwrap_or_else(|| color(HEADING)))
        .add_modifier(Modifier::BOLD)
}

pub fn fg(token: Color) -> Style {
    Style::new().fg(color(token))
}

pub fn terminal_fg(token: Color) -> String {
    match color(token) {
        Color::Rgb(red, green, blue) => format!("\x1b[38;2;{red};{green};{blue}m"),
        Color::Indexed(index) => format!("\x1b[38;5;{index}m"),
        _ => String::new(),
    }
}

pub fn bold(color: Color) -> Style {
    fg(color).add_modifier(Modifier::BOLD)
}

/// Text on the painted canvas, its background set: for what clears the cells under it.
pub fn on_canvas(token: Color) -> Style {
    fg(token).bg(color(CANVAS))
}

/// Text on the raised surface of the input box, a user message or a dialog.
pub fn on_surface(token: Color) -> Style {
    fg(token).bg(color(SURFACE))
}

/// Text on the panel of a code block or of a command's output.
pub fn on_panel(token: Color) -> Style {
    fg(token).bg(color(PANEL))
}

/// The selected row of a list or the chosen answer of a card: neutral, as Grok's, strong
/// bold text on a lighter grey.
pub fn selected() -> Style {
    fg(STRONG)
        .bg(color(SELECTED_BG))
        .add_modifier(Modifier::BOLD)
}

/// The family of an engine, read from its id or its name: its colour and the word for
/// what its model does before it answers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    Codex,
    Claude,
    /// Grok, xAI, OpenRouter: their web steps stand out.
    Grok,
    OpenCode,
    #[default]
    Other,
}

impl Family {
    pub fn of(id: &str, name: &str) -> Self {
        let both = format!("{id} {name}").to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| both.contains(word));
        if has(&["opencode"]) {
            Self::OpenCode
        } else if has(&["codex", "openai", "gpt"]) {
            Self::Codex
        } else if has(&["claude", "anthropic"]) {
            Self::Claude
        } else if has(&["grok", "xai", "openrouter"]) {
            Self::Grok
        } else {
            Self::Other
        }
    }

    pub fn color(self) -> Color {
        match self {
            Self::Codex => GREEN,
            Self::Claude | Self::Other => ORANGE,
            Self::Grok => BLUE,
            Self::OpenCode => VIOLET,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_engine_s_family_is_read_from_its_id_or_its_name() {
        assert_eq!(Family::of("codex", "Codex"), Family::Codex);
        assert_eq!(Family::of("claude", "Claude Code"), Family::Claude);
        assert_eq!(Family::of("x", "Grok 5"), Family::Grok);
        assert_eq!(Family::of("openrouter", ""), Family::Grok);
        assert_eq!(Family::of("opencode", "OpenCode"), Family::OpenCode);
        assert_eq!(Family::of("mystery", ""), Family::Other);
        assert_eq!(Family::Codex.color(), GREEN);
        assert_eq!(Family::Claude.color(), ORANGE);
        assert_eq!(Family::Grok.color(), BLUE);
        assert_eq!(Family::OpenCode.color(), VIOLET);
        assert_eq!(Family::Other.color(), ORANGE);
    }

    #[test]
    fn the_selection_is_neutral_and_the_canvas_is_painted_in_both_palettes() {
        assert_eq!(selected().bg, Some(SELECTED_BG));
        assert_eq!(selected().fg, Some(STRONG));
        assert!(selected().add_modifier.contains(Modifier::BOLD));
        assert_eq!(CANVAS, Color::Rgb(0x14, 0x14, 0x14));
        with(Palette::Light, || {
            assert_eq!(color(CANVAS), Color::Rgb(0xEE, 0xEE, 0xEE));
            assert_eq!(color(STRONG), Color::Rgb(0x26, 0x26, 0x26));
            assert_eq!(selected().bg, Some(Color::Rgb(0xD4, 0xD4, 0xD4)));
            // An alias follows its token.
            assert_eq!(color(HEADING), color(BLUE));
            assert_eq!(color(YELLOW), Color::Rgb(0xA2, 0x76, 0x12));
            // Measured on GrokDay: the composer's border, the opening card's, body text.
            assert_eq!(color(BORDER), Color::Rgb(0xA5, 0xA5, 0xAF));
            assert_eq!(color(BORDER_DIM), Color::Rgb(0xCD, 0xCD, 0xCD));
            assert_eq!(color(TEXT), Color::Rgb(0x44, 0x44, 0x44));
        });
        // A colour that is not a token, as a syntax theme's, is left as it is.
        let other = Color::Rgb(1, 2, 3);
        with(Palette::Light, || assert_eq!(color(other), other));
    }
}
