//! The text being typed: a buffer of several lines and its cursor. An `[Image #N]` is one
//! block: one key deletes it, the cursor crosses it whole and never stops inside.
use super::paste::{Image, JoinedImage};
use std::ffi::OsStr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Default)]
pub struct Editor {
    text: String,
    /// Collapsed text, in display order, bound to its exact occurrence in the draft.
    pastes: Vec<(Range<usize>, Collapsed)>,
    /// Byte index in `text`, always on a character boundary.
    cursor: usize,
    /// A placeholder selected with a click: the next Backspace, Delete or typed text
    /// replaces it, any other key forgets it.
    selection: Option<Range<usize>>,
    pub revision: u64,
}

#[derive(Clone)]
enum Collapsed {
    Paste(Arc<str>),
    File(Arc<str>),
    Image(Image),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct JoinedFile {
    pub range: Range<usize>,
    pub block: Arc<str>,
}

impl Editor {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
        self.selection = None;
        self.pastes.clear();
        self.changed();
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        self.selection = None;
        self.pastes.clear();
        self.changed();
        std::mem::take(&mut self.text)
    }

    /// Selects `range` (a placeholder), the cursor at its end.
    pub fn select(&mut self, range: Range<usize>) {
        self.cursor = range.end;
        self.selection = Some(range);
    }

    /// Selects from `anchor` to `head`, either way, widened to the placeholders it touches;
    /// the cursor at `head`. An empty one selects nothing.
    pub fn select_between(&mut self, anchor: usize, head: usize) {
        let (mut start, mut end) = (anchor.min(head), anchor.max(head));
        for range in self.blocks() {
            if range.start < end && start < range.end {
                start = start.min(range.start);
                end = end.max(range.end);
            }
        }
        self.cursor = head.clamp(start, end);
        self.out_of_blocks(head >= anchor);
        self.selection = (start < end).then_some(start..end);
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn selection(&self) -> Option<Range<usize>> {
        self.selection.clone()
    }

    pub fn forget_selection(&mut self) {
        self.selection = None;
    }

    /// Removes what is selected, the cursor where it was; false when nothing is.
    pub fn delete_selection(&mut self) -> bool {
        let Some(range) = self.selection.take() else {
            return false;
        };
        self.cursor = range.start;
        self.edit(range, "");
        true
    }

    /// The cursor at `at`, a byte index of the text; out of a placeholder it lands in.
    pub fn place(&mut self, at: usize) {
        self.selection = None;
        self.cursor = at.min(self.text.len());
        while !self.text.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
        self.out_of_blocks(true);
    }

    /// The text before the cursor and the text after it.
    pub fn split(&self) -> (&str, &str) {
        self.text.split_at(self.cursor)
    }

    /// Rewrites ordinary text without touching collapsed pastes or moving the cursor
    /// relative to the text on either side of it.
    pub(super) fn resolve_images(
        &mut self,
        mut resolve: impl FnMut(&str) -> (String, Vec<JoinedImage>),
    ) {
        let mut text = String::new();
        let mut blocks = Vec::new();
        let mut at = 0;
        let mut cursor = None;
        let mut append = |text: &mut String, blocks: &mut Vec<_>, slice: &str| {
            let (resolved, images) = resolve(slice);
            let start = text.len();
            text.push_str(&resolved);
            blocks.extend(images.into_iter().map(|JoinedImage { range, image }| {
                (
                    range.start + start..range.end + start,
                    Collapsed::Image(image),
                )
            }));
        };
        for (range, block) in self
            .pastes
            .drain(..)
            .map(|(range, block)| (range, Some(block)))
            .chain(std::iter::once((self.text.len()..self.text.len(), None)))
        {
            if cursor.is_none() && self.cursor <= range.start {
                append(&mut text, &mut blocks, &self.text[at..self.cursor]);
                cursor = Some(text.len());
                at = self.cursor;
            }
            append(&mut text, &mut blocks, &self.text[at..range.start]);
            at = range.end;
            if let Some(block) = block {
                let start = text.len();
                text.push_str(&self.text[range]);
                blocks.push((start..text.len(), block));
            }
        }
        if text != self.text {
            self.selection = None;
            self.changed();
        }
        self.cursor = cursor.unwrap_or(text.len());
        self.text = text;
        self.pastes = blocks;
    }

    pub fn blocks(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.pastes.iter().map(|(range, _)| range.clone())
    }

    pub(super) fn image_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.pastes
            .iter()
            .filter(|(_, block)| matches!(block, Collapsed::Image(_)))
            .map(|(range, _)| range.clone())
    }

    #[cfg(test)]
    pub(super) fn images(&self) -> Vec<Image> {
        self.pastes
            .iter()
            .filter_map(|(_, block)| match block {
                Collapsed::Image(image) => Some(image.clone()),
                _ => None,
            })
            .collect()
    }

    pub(super) fn insert_image(&mut self, image: Image) {
        let number = self.image_ranges().count() + 1;
        self.insert_collapsed(&format!("[Image #{number}]"), Collapsed::Image(image));
    }

    pub(super) fn number_images(&mut self) {
        let changes: Vec<_> = self
            .image_ranges()
            .enumerate()
            .filter_map(|(at, range)| {
                let label = format!("[Image #{}]", at + 1);
                (self.text[range.clone()] != label).then_some((range, label))
            })
            .collect();
        for (range, label) in changes.into_iter().rev() {
            let at = self
                .pastes
                .iter()
                .position(|(block, _)| *block == range)
                .expect("an image range belongs to its block");
            let (_, image) = self.pastes.remove(at);
            let end = range.start + label.len();
            if self.cursor >= range.end {
                self.cursor = self.cursor - range.len() + label.len();
            }
            self.edit(range.clone(), &label);
            self.pastes.insert(at, (range.start..end, image));
            self.selection = None;
        }
    }

    pub(super) fn insert_resolved(&mut self, text: &str, images: Vec<JoinedImage>) {
        let mut start = 0;
        for JoinedImage { range, image } in images {
            self.insert_verbatim(&text[start..range.start]);
            start = range.end;
            self.insert_collapsed(&text[range], Collapsed::Image(image));
        }
        self.insert_verbatim(&text[start..]);
    }

    pub fn collapse_paste(&mut self, text: &str) {
        let count = text.chars().count();
        let label = trf!(
            "[Pasted Content {count} chars]",
            "[Texte collé {count} caractères]"
        );
        self.insert_collapsed(&label, Collapsed::Paste(text.into()));
    }

    pub(super) fn join_file(&mut self, label: &str, block: Arc<str>) {
        self.insert_collapsed(label, Collapsed::File(block));
    }

    fn insert_collapsed(&mut self, label: &str, content: Collapsed) {
        let start = self.cursor;
        self.insert_str(label);
        let at = self
            .pastes
            .partition_point(|(range, _)| range.start < start);
        self.pastes.insert(at, (start..self.cursor, content));
    }

    pub fn expand_paste_at(&mut self, at: usize) -> bool {
        let Some(index) = self
            .pastes
            .iter()
            .position(|(range, item)| matches!(item, Collapsed::Paste(_)) && range.contains(&at))
        else {
            return false;
        };
        let (range, Collapsed::Paste(text)) = self.pastes.remove(index) else {
            unreachable!("only a paste can be expanded");
        };
        self.cursor = range.start + text.len();
        self.selection = None;
        self.edit(range, &text);
        true
    }

    pub fn expanded(&self) -> String {
        self.expanded_with_attachments().0
    }

    pub(super) fn has_files(&self) -> bool {
        self.pastes
            .iter()
            .any(|(_, item)| matches!(item, Collapsed::File(_)))
    }

    /// Draft text expands ordinary pastes. Joined files stay out of the text scanned for
    /// composer syntax, with their labels bound to the exact occurrence in the message.
    pub(super) fn expanded_with_attachments(&self) -> (String, Vec<JoinedFile>, Vec<JoinedImage>) {
        let mut text = String::new();
        let mut files = Vec::new();
        let mut images = Vec::new();
        let mut start = 0;
        for (range, content) in &self.pastes {
            text.push_str(&self.text[start..range.start]);
            match content {
                Collapsed::Paste(paste) => text.push_str(paste),
                Collapsed::File(block) => {
                    let at = text.len();
                    text.push_str(&self.text[range.clone()]);
                    files.push(JoinedFile {
                        range: at..text.len(),
                        block: block.clone(),
                    });
                }
                Collapsed::Image(image) => {
                    let at = text.len();
                    text.push_str(&self.text[range.clone()]);
                    images.push(JoinedImage {
                        range: at..text.len(),
                        image: image.clone(),
                    });
                }
            }
            start = range.end;
        }
        text.push_str(&self.text[start..]);
        (text, files, images)
    }

    fn edit(&mut self, range: Range<usize>, text: &str) {
        if self.text[range.clone()] != *text {
            self.changed();
        }
        self.pastes.retain_mut(|(block, _)| {
            if block.end <= range.start {
                true
            } else if block.start >= range.end {
                block.start = block.start - range.len() + text.len();
                block.end = block.end - range.len() + text.len();
                true
            } else {
                false
            }
        });
        self.text.replace_range(range, text);
    }

    fn changed(&mut self) {
        // A draft parked for history may come back, with its own revision.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.revision = NEXT.fetch_add(1, Ordering::Relaxed);
    }

    pub fn insert(&mut self, ch: char) {
        self.edit(self.cursor..self.cursor, ch.encode_utf8(&mut [0; 4]));
        self.cursor += ch.len_utf8();
    }

    /// Pasted text, its line ends made `\n`.
    pub fn insert_str(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.insert_verbatim(&text);
    }

    pub(super) fn insert_verbatim(&mut self, text: &str) {
        self.edit(self.cursor..self.cursor, text);
        self.cursor += text.len();
    }

    /// The placeholder that `inside` says of the cursor, if any.
    fn block(&self, inside: impl Fn(&Range<usize>, usize) -> bool) -> Option<Range<usize>> {
        self.blocks().find(|range| inside(range, self.cursor))
    }

    /// A cursor left inside a placeholder goes to its start, or to its end.
    fn out_of_blocks(&mut self, to_end: bool) {
        if let Some(range) = self.block(|range, at| range.start < at && at < range.end) {
            self.cursor = if to_end { range.end } else { range.start };
        }
    }

    fn before(&self) -> Option<char> {
        self.text[..self.cursor].chars().next_back()
    }

    fn after(&self) -> Option<char> {
        self.text[self.cursor..].chars().next()
    }

    pub fn left(&mut self) {
        if let Some(range) = self.block(|range, at| range.end == at) {
            self.cursor = range.start;
        } else if let Some(ch) = self.before() {
            self.cursor -= ch.len_utf8();
        }
    }

    pub fn right(&mut self) {
        if let Some(range) = self.block(|range, at| range.start == at) {
            self.cursor = range.end;
        } else if let Some(ch) = self.after() {
            self.cursor += ch.len_utf8();
        }
    }

    pub fn backspace(&mut self) {
        if let Some(range) = self.block(|range, at| range.start < at && at <= range.end) {
            self.cursor = range.start;
            self.edit(range, "");
        } else if let Some(ch) = self.before() {
            self.cursor -= ch.len_utf8();
            self.edit(self.cursor..self.cursor + ch.len_utf8(), "");
        }
    }

    pub fn delete(&mut self) {
        if let Some(range) = self.block(|range, at| range.start <= at && at < range.end) {
            self.cursor = range.start;
            self.edit(range, "");
        } else if let Some(ch) = self.after() {
            self.edit(self.cursor..self.cursor + ch.len_utf8(), "");
        }
    }

    pub fn word_left(&mut self) {
        while self.before().is_some_and(char::is_whitespace) {
            self.left();
        }
        while self.before().is_some_and(|ch| !ch.is_whitespace()) {
            self.left();
        }
        self.out_of_blocks(false);
    }

    pub fn word_right(&mut self) {
        while self.after().is_some_and(char::is_whitespace) {
            self.right();
        }
        while self.after().is_some_and(|ch| !ch.is_whitespace()) {
            self.right();
        }
        self.out_of_blocks(true);
    }

    pub fn delete_word(&mut self) {
        let end = self.cursor;
        self.word_left();
        self.edit(self.cursor..end, "");
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |at| self.cursor + at)
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }

    /// Normal mode rests on a character, or at the start of an empty line.
    pub fn vim_normal_cursor(&mut self) {
        if self.cursor == self.line_end() && self.cursor != self.line_start() {
            self.left();
        }
    }

    pub fn vim_horizontal(&mut self, right: bool) {
        if right && self.cursor < self.line_end() {
            self.right();
            self.vim_normal_cursor();
        } else if !right && self.cursor > self.line_start() {
            self.left();
        }
    }

    fn vim_class(ch: char) -> u8 {
        if ch.is_whitespace() {
            0
        } else if ch.is_alphanumeric() || ch == '_' {
            1
        } else {
            2
        }
    }

    pub fn vim_next_word(&mut self) {
        let class = self.after().map(Self::vim_class);
        while self
            .after()
            .is_some_and(|ch| Some(Self::vim_class(ch)) == class)
        {
            self.right();
        }
        while self.after().is_some_and(char::is_whitespace) {
            self.right();
        }
    }

    pub fn vim_previous_word(&mut self) {
        while self.before().is_some_and(char::is_whitespace) {
            self.left();
        }
        let class = self.before().map(Self::vim_class);
        while self
            .before()
            .is_some_and(|ch| Some(Self::vim_class(ch)) == class)
        {
            self.left();
        }
    }

    pub fn vim_word_end(&mut self) {
        self.right();
        while self.after().is_some_and(char::is_whitespace) {
            self.right();
        }
        let mut last = self.cursor;
        let class = self.after().map(Self::vim_class);
        while self
            .after()
            .is_some_and(|ch| Some(Self::vim_class(ch)) == class)
        {
            last = self.cursor;
            self.right();
        }
        self.cursor = last;
    }

    pub fn vim_delete_word(&mut self, change: bool) {
        let start = self.cursor;
        let line = self.line_end();
        if change && self.after().is_some_and(|ch| !ch.is_whitespace()) {
            let class = self.after().map(Self::vim_class);
            while self
                .after()
                .is_some_and(|ch| Some(Self::vim_class(ch)) == class)
            {
                self.right();
            }
        } else {
            self.vim_next_word();
        }
        let end = self.cursor.min(line);
        self.cursor = start;
        self.edit(start..end, "");
        if !change {
            self.vim_normal_cursor();
        }
    }

    pub fn vim_delete_line(&mut self) {
        let start = self.line_start();
        let end = self.line_end();
        let range = if end < self.text.len() {
            start..end + 1
        } else {
            start.saturating_sub(1)..end
        };
        self.cursor = range.start;
        self.edit(range, "");
        self.home();
    }

    pub fn kill_to_end(&mut self) -> Option<Self> {
        let start = self.cursor;
        let end = self.line_end();
        if start == end {
            return None;
        }
        let killed = Self {
            text: self.text[start..end].to_owned(),
            cursor: end - start,
            pastes: self
                .pastes
                .iter()
                .filter(|(range, _)| start <= range.start && range.end <= end)
                .map(|(range, text)| (range.start - start..range.end - start, text.clone()))
                .collect(),
            ..Self::default()
        };
        self.edit(start..end, "");
        Some(killed)
    }

    pub fn insert_fragment(&mut self, fragment: Self) {
        let start = self.cursor;
        self.edit(start..start, &fragment.text);
        self.cursor += fragment.text.len();
        let at = self
            .pastes
            .partition_point(|(range, _)| range.start < start);
        self.pastes.splice(
            at..at,
            fragment
                .pastes
                .into_iter()
                .map(|(range, text)| (range.start + start..range.end + start, text)),
        );
    }

    /// One screen row up or down. The cursor on a soft wrap belongs to the next row.
    pub fn vertical(&mut self, width: usize, down: bool) -> bool {
        let (rows, (row, column)) = self.layout(width);
        let next = if down {
            row.checked_add(1)
        } else {
            row.checked_sub(1)
        };
        let Some(next) = next.filter(|&row| row < rows.len()) else {
            return false;
        };
        let mut at = self.index_at(width, next, column);
        let starts = self.row_starts(width);
        if starts.get(next + 1) == Some(&at) && at > starts[next] {
            at = self.text[..at]
                .char_indices()
                .next_back()
                .map_or(at, |(at, _)| at);
        }
        self.cursor = at;
        self.out_of_blocks(down);
        true
    }

    /// Where each row of [`Editor::layout`] starts in the text, as a byte index.
    pub fn row_starts(&self, width: usize) -> Vec<usize> {
        let width = width.max(1);
        let mut starts = vec![0];
        let mut used = 0;
        for (at, ch) in self.text.char_indices() {
            if ch == '\n' {
                starts.push(at + 1);
                used = 0;
                continue;
            }
            let w = ch.width().unwrap_or(0);
            if used + w > width {
                starts.push(at);
                used = 0;
            }
            used += w;
        }
        // The empty row `layout` adds for a cursor at the end of a full row.
        if self.cursor == self.text.len() && used >= width {
            starts.push(self.text.len());
        }
        starts
    }

    /// The byte index under the cell `column` of row `row`, as [`Editor::layout`] lays the
    /// text out `width` columns wide: before the character there, else the row's end.
    pub fn index_at(&self, width: usize, row: usize, column: usize) -> usize {
        let width = width.max(1);
        let (mut current, mut used) = (0, 0);
        for (at, ch) in self.text.char_indices() {
            if ch == '\n' {
                if current == row {
                    return at;
                }
                current += 1;
                used = 0;
                continue;
            }
            let w = ch.width().unwrap_or(0);
            if used + w > width {
                if current == row {
                    return at;
                }
                current += 1;
                used = 0;
            }
            if current == row && column < used + w.max(1) {
                return at;
            }
            used += w;
        }
        self.text.len()
    }

    /// The rows the text takes in a box `width` columns wide, and the row and column of
    /// the cursor there. A long line continues on the next row.
    pub fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let width = width.max(1);
        let mut rows = Vec::new();
        let (mut row, mut used) = (String::new(), 0);
        let mut cursor = (0, 0);
        for (at, ch) in self.text.char_indices() {
            if ch == '\n' {
                if at == self.cursor {
                    cursor = (rows.len(), used);
                }
                rows.push(std::mem::take(&mut row));
                used = 0;
                continue;
            }
            let w = ch.width().unwrap_or(0);
            if used + w > width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            if at == self.cursor {
                cursor = (rows.len(), used);
            }
            row.push(ch);
            used += w;
        }
        if self.cursor == self.text.len() {
            if used >= width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            cursor = (rows.len(), used);
        }
        rows.push(row);
        (rows, cursor)
    }
}

/// Open a private temporary file on the caller's terminal, then read the saved draft.
pub fn edit_externally(editor: &OsStr, draft: &str) -> Result<String, String> {
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let path = std::env::temp_dir().join(super::app::new_task_id());
    let directory = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let directory = {
        use std::os::unix::fs::DirBuilderExt;
        let mut directory = directory;
        directory.mode(0o700);
        directory
    };
    directory.create(&path).map_err(|error| {
        trf!(
            "cannot prepare draft for the editor: {error}",
            "impossible de préparer le brouillon pour l’éditeur : {error}"
        )
    })?;
    let scratch = Scratch(path);
    let path = scratch.0.join("draft.txt");
    std::fs::write(&path, draft).map_err(|error| {
        trf!(
            "cannot write the draft: {error}",
            "impossible d’écrire le brouillon : {error}"
        )
    })?;
    let result = editor_command(editor, &path).status().map_err(|error| {
        trf!(
            "cannot open the editor: {error}",
            "impossible d’ouvrir l’éditeur : {error}"
        )
    })?;
    if !result.success() {
        return Err(trf!(
            "the editor failed ({result})",
            "l’éditeur a échoué ({result})"
        ));
    }
    std::fs::read_to_string(path).map_err(|error| {
        trf!(
            "cannot read the edited draft: {error}",
            "impossible de lire le brouillon modifié : {error}"
        )
    })
}

fn editor_command(editor: &OsStr, path: &Path) -> Command {
    if Path::new(editor).is_file() {
        let mut command = Command::new(editor);
        command.arg(path);
        return command;
    }
    // The user's editor setting may contain arguments. Pass the file independently.
    let editor = editor.to_string_lossy();
    #[cfg(unix)]
    {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!("exec {editor} \"$1\""))
            .arg("orcli")
            .arg(path);
        command
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("cmd.exe");
        command
            .args(["/D", "/S", "/C"])
            .raw_arg(windows_editor_line(&editor))
            .env("ORCLI_EDITOR_FILE", path);
        command
    }
}

#[cfg(any(windows, test))]
fn windows_editor_line(editor: &str) -> String {
    format!("\"{editor} \"%ORCLI_EDITOR_FILE%\"\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> Editor {
        let mut editor = Editor::default();
        editor.insert_str(text);
        editor
    }

    #[test]
    fn a_cell_names_its_character_wherever_the_row_wraps() {
        let mut editor = Editor::default();
        editor.set("abcdef\nxy".into());
        // Four columns wide: `abcd`, `ef`, `xy`.
        assert_eq!(editor.row_starts(4), [0, 4, 7]);
        assert_eq!(editor.index_at(4, 0, 2), 2);
        assert_eq!(editor.index_at(4, 1, 1), 5);
        // Past a row's end: that end.
        assert_eq!(editor.index_at(4, 1, 3), 6);
        assert_eq!(editor.index_at(4, 2, 9), 9);
        assert_eq!(editor.index_at(4, 7, 0), 9);
    }

    #[test]
    fn a_selection_is_replaced_by_what_comes_next() {
        let mut editor = Editor::default();
        editor.set("a ".into());
        editor.insert_image(Image::Png([1].into()));
        editor.insert_str(" b");
        editor.select(2..12);
        assert!(editor.delete_selection());
        assert_eq!((editor.text(), editor.split().0), ("a  b", "a "));
        assert!(!editor.delete_selection());
        // A click inside a placeholder never leaves the cursor in it.
        editor.take();
        editor.insert_image(Image::Png([1].into()));
        editor.place(3);
        assert_eq!(editor.split().0, "[Image #1]");
    }

    #[test]
    fn a_placeholder_is_one_block_for_keys() {
        let mut editor = Editor::default();
        editor.set("a ".into());
        editor.insert_image(Image::Png([1].into()));
        editor.insert_str(" b");
        // From the end: ` b` one by one, then the whole placeholder.
        editor.backspace();
        editor.backspace();
        assert_eq!(editor.text(), "a [Image #1]");
        editor.backspace();
        assert_eq!(editor.text(), "a ");
        editor.take();
        editor.insert_image(Image::Png([1].into()));
        editor.insert_image(Image::Png([2].into()));
        editor.home();
        editor.right();
        assert_eq!(editor.split().0, "[Image #1]");
        editor.delete();
        assert_eq!(editor.text(), "[Image #1]");
        editor.left();
        assert_eq!(editor.split(), ("", "[Image #1]"));
        // A word move never stops inside.
        editor.set("x ".into());
        editor.insert_image(Image::Png([1].into()));
        editor.insert_str(" y");
        editor.end();
        editor.word_left();
        editor.word_left();
        assert_eq!(editor.split().0, "x ");
        editor.delete_word();
        assert_eq!(editor.text(), "[Image #1] y");
    }

    #[test]
    fn typing_and_erasing_follow_the_cursor() {
        let mut editor = typed("héllo");
        editor.left();
        editor.left();
        editor.backspace();
        editor.insert('L');
        assert_eq!(editor.text(), "héLlo");
        editor.home();
        editor.delete();
        editor.end();
        editor.insert('!');
        assert_eq!(editor.text(), "éLlo!");
    }

    #[test]
    fn words_are_crossed_and_erased_whole() {
        let mut editor = typed("un deux  trois");
        editor.word_left();
        editor.word_left();
        editor.insert('X');
        assert_eq!(editor.text(), "un Xdeux  trois");
        editor.word_right();
        editor.delete_word();
        assert_eq!(editor.text(), "un   trois");
    }

    #[test]
    fn up_and_down_keep_the_column_and_stop_at_the_ends() {
        let mut editor = typed("abcdef\nxy\n123456");
        assert!(!editor.vertical(100, true));
        assert!(editor.vertical(100, false));
        editor.insert('|');
        assert_eq!(editor.text(), "abcdef\nxy|\n123456");
        assert!(editor.vertical(100, false));
        editor.insert('|');
        assert_eq!(editor.text(), "abc|def\nxy|\n123456");
        assert!(!editor.vertical(100, false));
    }

    #[test]
    fn a_long_line_continues_on_the_next_row_with_its_cursor() {
        let mut editor = typed("abcdefgh\nz");
        assert_eq!(
            editor.layout(4),
            (vec!["abcd".into(), "efgh".into(), "z".into()], (2, 1))
        );
        editor.vertical(100, false);
        editor.end();
        // At the end of a full row inside the text: just after its last character.
        assert_eq!(editor.layout(4).1, (1, 4));
        // At the end of the text: the start of a new row.
        assert_eq!(
            typed("abcd").layout(4),
            (vec!["abcd".into(), String::new()], (1, 0))
        );
        assert_eq!(Editor::default().layout(4), (vec![String::new()], (0, 0)));
    }

    #[test]
    fn pasted_line_ends_become_newlines() {
        assert_eq!(typed("a\r\nb\rc").text(), "a\nb\nc");
    }

    #[test]
    fn vertical_movement_uses_wrapped_columns() {
        let mut editor = typed("a日bcdé\n123456");
        editor.place(7);
        assert_eq!(editor.layout(4).1, (1, 2));
        assert!(editor.vertical(4, false));
        assert_eq!(editor.layout(4).1, (0, 1));
        assert!(!editor.vertical(4, false));
        assert!(editor.vertical(4, true));
        assert_eq!(editor.layout(4).1, (1, 1));
    }

    #[cfg(unix)]
    #[test]
    fn the_editor_receives_a_draft_path_with_spaces_and_quotes_as_one_argument() {
        let draft = Path::new("/fixture/work space/it's a draft.txt");
        let editor = OsStr::new("sh -c 'printf %s \"$1\"' sh");
        let output = editor_command(editor, draft).output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            draft.to_str().unwrap()
        );
    }

    #[test]
    fn the_windows_editor_uses_a_quoted_environment_argument() {
        assert_eq!(
            windows_editor_line(r#""C:\Editor Program\editor.exe" --wait"#),
            r#"""C:\Editor Program\editor.exe" --wait "%ORCLI_EDITOR_FILE%"""#
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_external_editor_returns_the_saved_draft_or_its_failure() {
        let ok = OsStr::new("sh -c 'printf \"new text\\n\" > \"$1\"' sh");
        assert_eq!(edit_externally(ok, "old text").unwrap(), "new text\n");
        let fail = OsStr::new("sh -c 'exit 7' sh");
        assert!(edit_externally(fail, "old text").unwrap_err().contains('7'));
    }
}
