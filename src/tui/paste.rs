//! What reaches the input as a paste: a burst of keys told apart from typing, and the
//! file references in it. A path or `file://` URL of an image becomes `[Image #N]` and
//! is joined to the message; any other file reference is written as a plain path.
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::Span;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq)]
pub enum Image {
    Path(PathBuf),
    Png(std::sync::Arc<[u8]>),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct JoinedImage {
    pub range: Range<usize>,
    pub image: Image,
}

#[derive(Debug, PartialEq)]
pub enum Clipboard {
    Png(Vec<u8>),
    Text(String),
}

/// Read from the system on a worker thread. These commands must never read the TUI's stdin.
fn clipboard_output(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    (output.status.success() && !output.stdout.is_empty()).then_some(output.stdout)
}

pub fn clipboard() -> Option<Clipboard> {
    clipboard_from(std::env::consts::OS, clipboard_output)
}

fn clipboard_from(
    os: &str,
    mut run: impl FnMut(&str, &[&str]) -> Option<Vec<u8>>,
) -> Option<Clipboard> {
    let png = |bytes: Vec<u8>| bytes.starts_with(b"\x89PNG\r\n\x1a\n").then_some(bytes);
    let text = |bytes| String::from_utf8(bytes).ok().map(Clipboard::Text);

    match os {
        "linux" => run("wl-paste", &["--type", "image/png"])
            .and_then(png)
            .or_else(|| {
                run(
                    "xclip",
                    &["-selection", "clipboard", "-out", "-t", "image/png"],
                )
                .and_then(png)
            })
            .map(Clipboard::Png)
            .or_else(|| run("wl-paste", &["--no-newline", "--type", "text"]).and_then(text))
            .or_else(|| run("xclip", &["-selection", "clipboard", "-out"]).and_then(text)),

        "macos" => {
            // AppleScript exposes a PNG clipboard flavor as a hexadecimal data literal.
            let apple_png = |bytes: Vec<u8>| {
                let quoted = std::str::from_utf8(&bytes).ok()?.trim();
                let hex = quoted.strip_prefix("«data PNGf")?.strip_suffix('»')?;
                if !hex.is_ascii() || !hex.len().is_multiple_of(2) {
                    return None;
                }
                (0..hex.len())
                    .step_by(2)
                    .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).ok())
                    .collect::<Option<Vec<_>>>()
                    .and_then(png)
            };
            run("pngpaste", &["-"])
                .and_then(png)
                .or_else(|| {
                    run("osascript", &["-e", "the clipboard as «class PNGf»"]).and_then(apple_png)
                })
                .map(Clipboard::Png)
                .or_else(|| run("pbpaste", &[]).and_then(text))
        }

        "windows" => {
            // Windows Forms needs an STA thread. Write binary PNG directly to stdout.
            let mut powershell = |script| {
                run(
                    "powershell.exe",
                    &["-NoProfile", "-NonInteractive", "-STA", "-Command", script],
                )
            };
            powershell(concat!(
            "Add-Type -AssemblyName System.Windows.Forms; ",
            "$image = [Windows.Forms.Clipboard]::GetImage(); ",
            "if ($null -ne $image) { ",
            "$png = [IO.MemoryStream]::new(); ",
            "$image.Save($png, [Drawing.Imaging.ImageFormat]::Png); ",
            "$png.Position = 0; $png.CopyTo([Console]::OpenStandardOutput()) }"
        ))
        .and_then(png)
        .map(Clipboard::Png)
        .or_else(|| {
            powershell("[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); [Console]::Write((Get-Clipboard -Raw))")
                .and_then(text)
        })
        }
        _ => None,
    }
}

/// Keys read at once from which a burst is a paste, not typing. Windows hands a paste to
/// the console as keys, one by one, all already waiting.
const BURST: usize = 3;
/// How long a paste may pause between two of its chunks. Windows Terminal hands a long
/// paste over in chunks a few milliseconds apart; drawn between two, its first part would
/// flash on screen before it becomes `[Image #N]`.
pub const PASTE_GAP: std::time::Duration = std::time::Duration::from_millis(30);
/// How long a text key read alone waits for others. Windows Terminal may hand the first
/// characters of a paste over alone (`C:`): without this short look they were drawn as
/// typing before the rest came. Far under the time between two typed keys.
pub const FIRST_KEYS: std::time::Duration = std::time::Duration::from_millis(8);

/// Image formats the engines read.
const IMAGES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
];

/// AltGr reaches a Windows console as Ctrl+Alt: a character typed with it is text.
/// Elsewhere AltGr and Option give the character itself, and Ctrl+Alt stays a shortcut.
pub fn altgr(key: &KeyEvent) -> bool {
    cfg!(windows)
        && key
            .modifiers
            .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Windows hands a paste to the console as keys; the terminals of Linux and macOS send
/// it whole (bracketed paste), and a burst there may be typing over a slow link.
pub fn read_as_keys() -> bool {
    cfg!(windows)
}

/// The text a key adds when it is part of a paste, if any.
fn text_of(key: &KeyEvent) -> Option<char> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char(ch) if !ctrl || altgr(key) => Some(ch),
        KeyCode::Enter => Some('\n'),
        KeyCode::Tab => Some('\t'),
        _ => None,
    }
}

/// Whether the keys read so far are a paste rather than typing: a burst of text keys.
pub fn pasting(events: &[Event]) -> bool {
    let presses = events
        .iter()
        .filter(|event| matches!(event, Event::Key(key) if key.kind != KeyEventKind::Release && text_of(key).is_some()))
        .count();
    presses >= BURST
}

/// What waits for the reader, read at once: what came first and everything already there.
/// When that is a paste arriving as keys, the next chunks are waited for too, up to
/// [`PASTE_GAP`] of silence, so that the whole paste is one event.
pub fn read_batch(
    first: Event,
    mut waiting: impl FnMut(std::time::Duration) -> bool,
    mut read: impl FnMut() -> Option<Event>,
) -> Vec<Event> {
    let mut batch = vec![first];
    let mut drain = |batch: &mut Vec<Event>, wait| {
        let mut got = false;
        while waiting(wait) {
            match read() {
                Some(event) => batch.push(event),
                None => break,
            }
            got = true;
        }
        got
    };
    drain(&mut batch, std::time::Duration::ZERO);
    if !read_as_keys() {
        return batch;
    }
    // A few text keys alone may be the start of a paste: a short look for the rest.
    let only_text = batch.iter().all(|event| {
        matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release || text_of(key).is_some())
    });
    if only_text && !pasting(&batch) {
        drain(&mut batch, FIRST_KEYS);
    }
    if pasting(&batch) {
        while drain(&mut batch, PASTE_GAP) {}
    }
    batch
}

/// Events read in one go, a burst of text keys turned into one paste. A release is part of
/// the burst; anything else ends it. A short run stays keys: that is typing.
pub fn coalesce(events: Vec<Event>) -> Vec<Event> {
    let mut out = Vec::with_capacity(events.len());
    let mut run: Vec<Event> = Vec::new();
    let mut text = String::new();
    let flush = |run: &mut Vec<Event>, text: &mut String, out: &mut Vec<Event>| {
        let presses = text.chars().count();
        if presses >= BURST {
            out.push(Event::Paste(std::mem::take(text)));
            run.clear();
        } else {
            out.append(run);
            text.clear();
        }
    };
    for event in events {
        match &event {
            Event::Key(key) if key.kind == KeyEventKind::Release => run.push(event),
            Event::Key(key) => match text_of(key) {
                Some(ch) => {
                    text.push(ch);
                    run.push(event);
                }
                None => {
                    flush(&mut run, &mut text, &mut out);
                    out.push(event);
                }
            },
            _ => {
                flush(&mut run, &mut text, &mut out);
                out.push(event);
            }
        }
    }
    flush(&mut run, &mut text, &mut out);
    out
}

/// The media type of an image file, by its extension.
pub fn image_type(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    IMAGES
        .iter()
        .find(|(known, _)| *known == extension)
        .map(|(_, media)| *media)
}

/// `%XX` escapes of a URL decoded; an invalid one is kept as it is.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
            }
            (byte, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The path a pasted reference names: quotes off, a `file://` URL decoded, the
/// separators of the system. `None` for a URL of another scheme.
pub fn path_of(reference: &str) -> Option<PathBuf> {
    let unquoted = reference
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            reference
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(reference);
    let text = match unquoted.get(..7) {
        Some(scheme) if scheme.eq_ignore_ascii_case("file://") => {
            let rest = &unquoted[7..];
            // `file://localhost/…` and `file:///…` name this machine.
            let rest = rest.strip_prefix("localhost").unwrap_or(rest);
            let decoded = percent_decoded(rest);
            // `/C:/…` on Windows is `C:/…`.
            match decoded.as_bytes() {
                [b'/', drive, b':', ..] if cfg!(windows) && drive.is_ascii_alphabetic() => {
                    decoded[1..].to_owned()
                }
                _ => decoded,
            }
        }
        _ if unquoted.contains("://") => return None,
        _ => unquoted.to_owned(),
    };
    Some(PathBuf::from(if cfg!(windows) {
        text.replace('/', "\\")
    } else {
        text
    }))
}

/// Splits a paste into words and the spaces between them, a quoted word kept whole
/// with its quotes, and `\ ` kept inside a word outside Windows (a shell's escaped space).
fn words(text: &str) -> Vec<(bool, String)> {
    let mut parts = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&first) = chars.peek() {
        let mut part = String::new();
        if first.is_whitespace() {
            while let Some(ch) = chars.next_if(|ch| ch.is_whitespace()) {
                part.push(ch);
            }
            parts.push((true, part));
            continue;
        }
        let mut quote = None;
        while let Some(&ch) = chars.peek() {
            match quote {
                Some(open) if ch == open => quote = None,
                Some(_) => {}
                None if ch.is_whitespace() => break,
                None if part.is_empty() && (ch == '"' || ch == '\'') => quote = Some(ch),
                None => {}
            }
            part.push(ch);
            chars.next();
            if ch == '\\' && !cfg!(windows) && quote.is_none() {
                if let Some(space) = chars.next_if_eq(&' ') {
                    part.push(space);
                }
            }
        }
        parts.push((false, part));
    }
    parts
}

/// The byte ranges of the `[Image #N]` of `text`, in order, and their numbers. Each is one
/// block: the input deletes it and the cursor crosses it whole.
pub fn placeholders(text: &str) -> Vec<(Range<usize>, usize)> {
    const OPEN: &str = "[Image #";
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(OPEN) {
        let start = from + at;
        let digits = start + OPEN.len();
        let count = text[digits..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        let end = digits + count;
        match (
            count,
            text[end..].starts_with(']'),
            text[digits..end].parse(),
        ) {
            (1.., true, Ok(number)) => {
                found.push((start..end + 1, number));
                from = end + 1;
            }
            _ => from = start + 1,
        }
    }
    found
}

/// The byte ranges of the `$name` of `text` that name one of `names` (a skill or an agent):
/// a `$` at the start or after a space, then the name, then the end, a space or punctuation.
pub fn mentions(text: &str, names: &[String]) -> Vec<Range<usize>> {
    let name_char = |ch: char| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':');
    let mut found = Vec::new();
    for (at, ch) in text.char_indices() {
        let starts = at == 0 || text[..at].ends_with(char::is_whitespace);
        if ch != '$' || !starts {
            continue;
        }
        let rest = &text[at + 1..];
        let length = rest.find(|ch: char| !name_char(ch)).unwrap_or(rest.len());
        // A name ends on a letter or a digit: `$review.` is `$review` then a full stop.
        let name = rest[..length].trim_end_matches(['.', ':']);
        if !name.is_empty() && names.iter().any(|known| known == name) {
            found.push(at..at + 1 + name.len());
        }
    }
    found
}

/// The placeholders and the mentions of `text`, in order: what is drawn in blue.
pub fn tokens(text: &str, names: &[String]) -> Vec<Range<usize>> {
    let mut tokens: Vec<Range<usize>> = placeholders(text)
        .into_iter()
        .map(|(range, _)| range)
        .chain(mentions(text, names))
        .collect();
    tokens.sort_by_key(|range| range.start);
    tokens
}

/// `text` as spans, its placeholders and mentions in `image`, the rest in `base`.
pub fn spans(text: &str, base: Style, image: Style, names: &[String]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut at = 0;
    for range in tokens(text, names) {
        if range.start > at {
            spans.push(Span::styled(text[at..range.start].to_owned(), base));
        }
        spans.push(Span::styled(text[range.clone()].to_owned(), image));
        at = range.end;
    }
    if at < text.len() || spans.is_empty() {
        spans.push(Span::styled(text[at..].to_owned(), base));
    }
    spans
}

/// Whether `text` may name an image file: the cheap test before the disk is asked.
pub fn may_name_image(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    IMAGES
        .iter()
        .any(|(extension, _)| text.contains(&format!(".{extension}")))
}

/// The paste as it goes into the message: each word naming an image file becomes
/// `[Image #N]`, numbered after `first`, and each other file reference its plain path.
/// Returns the text and the images in their order.
pub fn resolve(text: &str, first: usize) -> (String, Vec<JoinedImage>) {
    resolve_words(text, first, false)
}

/// The images that `text` names, made `[Image #N]`; every other word is left as it is.
/// For what was typed, or pasted in pieces the terminal did not mark as a paste.
pub fn resolve_images(text: &str, first: usize) -> (String, Vec<JoinedImage>) {
    resolve_words(text, first, true)
}

fn resolve_words(text: &str, first: usize, images_only: bool) -> (String, Vec<JoinedImage>) {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut images = Vec::new();
    let mut out = String::with_capacity(text.len());
    for (space, word) in words(&text) {
        if space || (images_only && !may_name_image(&word)) {
            out.push_str(&word);
            continue;
        }
        let unescaped = if cfg!(windows) {
            word.clone()
        } else {
            word.replace("\\ ", " ")
        };
        let found = path_of(&unescaped).filter(|path| path.exists());
        match found {
            Some(path) if path.is_file() && image_type(&path).is_some() => {
                let start = out.len();
                out.push_str(&format!("[Image #{}]", first + images.len() + 1));
                images.push(JoinedImage {
                    range: start..out.len(),
                    image: Image::Path(path),
                });
            }
            Some(path) if !images_only => out.push_str(&path.display().to_string()),
            _ => out.push_str(&word),
        }
    }
    (out, images)
}

/// Whether a word of `text` is the path of an image that is not on this machine: copied
/// on another computer, the one an SSH session comes from for instance.
pub fn names_absent_image(text: &str) -> bool {
    words(text).into_iter().any(|(space, word)| {
        !space
            && word.contains(['/', '\\'])
            && path_of(&word).is_some_and(|path| image_type(&path).is_some() && !path.exists())
    })
}

/// Standard base64, for a `data:` URL.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = chunk.iter().enumerate().fold(0u32, |value, (at, byte)| {
            value | u32::from(*byte) << (16 - 8 * at)
        });
        for at in 0..4 {
            match at <= chunk.len() {
                true => out.push(ALPHABET[(value >> (18 - 6 * at) & 63) as usize] as char),
                false => out.push('='),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn chars(text: &str) -> Vec<Event> {
        text.chars()
            .map(|ch| key(KeyCode::Char(ch), KeyModifiers::NONE))
            .collect()
    }

    #[test]
    fn a_burst_of_keys_is_a_paste_with_its_line_ends() {
        let mut events = chars("C:");
        events.push(Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char(':'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )));
        events.extend(chars("a"));
        events.push(key(KeyCode::Enter, KeyModifiers::NONE));
        events.extend(chars("b"));
        assert_eq!(coalesce(events), [Event::Paste("C:a\nb".into())]);
    }

    /// `\` typed with AltGr, as a French keyboard gives it to a Windows console.
    #[cfg(windows)]
    #[test]
    fn an_altgr_character_belongs_to_the_paste_on_windows() {
        let mut events = chars("C:");
        events.push(key(
            KeyCode::Char('\\'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        events.extend(chars("a"));
        assert_eq!(coalesce(events), [Event::Paste("C:\\a".into())]);
        assert!(read_as_keys());
    }

    /// Elsewhere Ctrl+Alt is a shortcut, and a paste arrives whole.
    #[cfg(not(windows))]
    #[test]
    fn ctrl_alt_ends_a_burst_outside_windows() {
        let shortcut = key(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        let mut events = chars("abc");
        events.push(shortcut.clone());
        assert_eq!(coalesce(events), [Event::Paste("abc".into()), shortcut]);
        assert!(!read_as_keys());
    }

    /// A paste in two chunks with a pause between them is read as one.
    #[cfg(windows)]
    #[test]
    fn the_chunks_of_a_paste_are_read_together() {
        use std::collections::VecDeque;
        // `None`: the pause between two chunks.
        let queue: VecDeque<Option<Event>> = chars("C:\\a")
            .into_iter()
            .map(Some)
            .chain([None])
            .chain(chars(".png").into_iter().map(Some))
            .collect();
        let queue = std::cell::RefCell::new(queue);
        let first = queue.borrow_mut().pop_front().flatten().unwrap();
        let waits = std::cell::RefCell::new(Vec::new());
        let batch = read_batch(
            first,
            |wait| {
                waits.borrow_mut().push(wait);
                let mut queue = queue.borrow_mut();
                match queue.front() {
                    Some(Some(_)) => true,
                    // The pause: nothing now, the next chunk after it.
                    Some(None) if wait > std::time::Duration::ZERO => {
                        queue.pop_front();
                        true
                    }
                    _ => false,
                }
            },
            || queue.borrow_mut().pop_front().flatten(),
        );
        assert_eq!(coalesce(batch), [Event::Paste("C:\\a.png".into())]);
        assert!(waits.borrow().contains(&PASTE_GAP));
    }

    /// One key typed is sent at once: no wait for more.
    #[test]
    fn a_typed_key_is_not_held() {
        let waits = std::cell::RefCell::new(Vec::new());
        let batch = read_batch(
            key(KeyCode::Char('a'), KeyModifiers::NONE),
            |wait| {
                waits.borrow_mut().push(wait);
                false
            },
            || None,
        );
        assert_eq!(batch.len(), 1);
        // On Windows, a text key alone looks briefly for a paste behind it; nowhere longer.
        let zero = std::time::Duration::ZERO;
        match read_as_keys() {
            true => assert_eq!(*waits.borrow(), [zero, FIRST_KEYS]),
            false => assert_eq!(*waits.borrow(), [zero]),
        }
        // A shortcut is never held.
        waits.borrow_mut().clear();
        read_batch(
            key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            |wait| {
                waits.borrow_mut().push(wait);
                false
            },
            || None,
        );
        assert_eq!(*waits.borrow(), [zero]);
    }

    /// Windows Terminal handed `C:` alone, then the rest a moment later: one paste.
    #[cfg(windows)]
    #[test]
    fn a_paste_whose_first_keys_come_alone_is_read_whole() {
        let rest = std::cell::RefCell::new(chars("\\a.png"));
        let batch = read_batch(
            key(KeyCode::Char('C'), KeyModifiers::NONE),
            // Nothing at once: the rest only for whoever waits a little.
            |wait| wait > std::time::Duration::ZERO && !rest.borrow().is_empty(),
            || Some(rest.borrow_mut().remove(0)),
        );
        let mut batch = batch;
        batch.insert(1, key(KeyCode::Char(':'), KeyModifiers::NONE));
        assert_eq!(coalesce(batch), [Event::Paste("C:\\a.png".into())]);
    }

    #[test]
    fn typing_stays_keys() {
        let mut typed = chars("o");
        typed.push(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(coalesce(typed.clone()), typed);
        // A shortcut ends a burst and stays itself.
        let mut events = chars("abc");
        let ctrl_c = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        events.push(ctrl_c.clone());
        assert_eq!(coalesce(events), [Event::Paste("abc".into()), ctrl_c]);
    }

    #[test]
    fn a_reference_names_its_path_quoted_or_as_a_file_url() {
        let expected = |text: &str| Some(PathBuf::from(text));
        if cfg!(windows) {
            assert_eq!(
                path_of(r#""C:\Mes images\a.png""#),
                expected(r"C:\Mes images\a.png")
            );
            assert_eq!(
                path_of("file:///C:/Mes%20images/a.png"),
                expected(r"C:\Mes images\a.png")
            );
        } else {
            assert_eq!(path_of("'/tmp/a b.png'"), expected("/tmp/a b.png"));
            assert_eq!(path_of("file:///tmp/a%20b.png"), expected("/tmp/a b.png"));
        }
        assert_eq!(path_of("https://example.com/a.png"), None);
    }

    #[test]
    fn images_become_placeholders_and_other_files_plain_paths() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("capture écran.PNG");
        let note = dir.path().join("notes.txt");
        std::fs::write(&image, b"png").unwrap();
        std::fs::write(&note, b"txt").unwrap();
        let url = |path: &Path| {
            let text = path.display().to_string().replace('\\', "/");
            let text = text.replace(' ', "%20");
            match text.starts_with('/') {
                true => format!("file://{text}"),
                false => format!("file:///{text}"),
            }
        };
        let pasted = format!(
            "\"{}\" vois {} et https://example.com/x.png\r\nfin",
            image.display(),
            url(&note)
        );
        let (text, images) = resolve(&pasted, 2);
        assert_eq!(
            text,
            format!(
                "[Image #3] vois {} et https://example.com/x.png\nfin",
                note.display()
            )
        );
        assert_eq!(
            images,
            [JoinedImage {
                range: 0..10,
                image: Image::Path(image),
            }]
        );
        // A path that names nothing stays as it was pasted.
        assert_eq!(resolve("C:\\nulle\\part.png", 0).0, "C:\\nulle\\part.png");
    }

    #[test]
    fn mentions_are_known_names_after_a_dollar() {
        let names = vec!["codex-review".to_owned(), "plan".to_owned()];
        let text = "$codex-review puis $plan. et $inconnu, prix$plan $plan";
        let found: Vec<&str> = mentions(text, &names)
            .into_iter()
            .map(|range| &text[range])
            .collect();
        assert_eq!(found, ["$codex-review", "$plan", "$plan"]);
    }

    #[test]
    fn placeholders_are_found_with_their_numbers() {
        let text = "a [Image #1][Image #12] [Image #] [Image #3";
        let found: Vec<(&str, usize)> = placeholders(text)
            .into_iter()
            .map(|(range, number)| (&text[range], number))
            .collect();
        assert_eq!(found, [("[Image #1]", 1), ("[Image #12]", 12)]);
    }

    #[test]
    fn a_literal_placeholder_does_not_create_an_image_range() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("b.png");
        std::fs::write(&image, b"png").unwrap();
        let (text, images) = resolve_images(&format!("[Image #1] {}", image.display()), 1);
        assert_eq!(text, "[Image #1] [Image #2]");
        assert_eq!(
            images,
            [JoinedImage {
                range: 11..21,
                image: Image::Path(image)
            }]
        );
    }

    #[test]
    fn base64_pads_its_last_group() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
    }
}
#[test]
fn clipboard_probes_preserve_platform_arguments_and_fall_back_to_text() {
    let png = b"\x89PNG\r\n\x1a\nfixture";
    assert_eq!(
        clipboard_from("linux", |program, args| {
            assert_eq!((program, args), ("wl-paste", &["--type", "image/png"][..]));
            Some(png.to_vec())
        }),
        Some(Clipboard::Png(png.to_vec()))
    );
    for (os, expected) in [
        ("linux", vec!["wl-paste", "xclip", "wl-paste", "xclip"]),
        ("macos", vec!["pngpaste", "osascript", "pbpaste"]),
        ("windows", vec!["powershell.exe", "powershell.exe"]),
    ] {
        let mut programs = Vec::new();
        let content = clipboard_from(os, |program, args| {
            programs.push(program.to_owned());
            match (program, args) {
                ("xclip", ["-selection", "clipboard", "-out"]) | ("pbpaste", []) => {
                    Some(b"fixture text".to_vec())
                }
                (
                    "powershell.exe",
                    ["-NoProfile", "-NonInteractive", "-STA", "-Command", script],
                ) if script.contains("Get-Clipboard") => Some(b"fixture text".to_vec()),
                ("osascript", ["-e", "the clipboard as «class PNGf»"]) => {
                    Some(b"not PNG".to_vec())
                }
                _ => None,
            }
        });
        assert_eq!(programs, expected);
        assert_eq!(content, Some(Clipboard::Text("fixture text".into())));
    }
    assert_eq!(clipboard_from("linux", |_, _| None), None);
}
