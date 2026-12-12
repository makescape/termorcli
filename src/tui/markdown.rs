//! The model's answer, read as Markdown and drawn as lines: emphasis, inline code and links
//! inside a row of prose, then headings, lists, quotes, tables, rules and fenced code. A
//! table and a block of code end on a footer whose buttons copy them.
//!
//! It is read leniently, as the text comes while it is written: a mark without its pair
//! stays as it is, and a line that is none of the above is prose.
use super::find::{self, Matcher};
use super::theme::{self, FAINT, HINT, INLINE_CODE, LINK, MUTED, TEXT};
use super::wrap::{truncate, width as text_width, wrap_hanging};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

/// Reading width for user messages and web excerpts, and the default width of a code panel.
pub const MEASURE: usize = 100;
/// Columns before an answer's rows.
const INDENT: usize = 3;
/// Columns a table's column keeps when the table is too wide for the conversation.
const NARROWEST: usize = 6;

/// A part of a row that leads to a page: a click on it with ctrl held opens `url`.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    /// The row, counted from the first line of what was drawn.
    pub row: usize,
    /// Its columns in the row, `to` excluded.
    pub from: usize,
    pub to: usize,
    pub url: String,
}

/// A button of a block's footer (`[Copy]`): a click on it copies `copy` to the clipboard.
#[derive(Debug, Clone, PartialEq)]
pub struct Button {
    /// The row, counted from the first line of what was drawn.
    pub row: usize,
    /// Its columns in the row, `to` excluded.
    pub from: usize,
    pub to: usize,
    pub copy: String,
}

/// Columns between two parts of a block's footer.
const FOOTER_GAP: usize = 3;

/// The footer of a block, as Grok's: `◇ python   [Copy]`, the kind of block in `FAINT`, its
/// buttons in `HINT`, the last ones left out when the row is too narrow for them.
fn footer(
    kind: &str,
    buttons: Vec<(&str, String)>,
    width: usize,
    lines: &mut Vec<Line<'static>>,
    clicks: &mut Vec<Button>,
) {
    let row = lines.len();
    let label = truncate(&format!("◇ {kind}"), width.saturating_sub(INDENT));
    let mut used = INDENT + text_width(&label);
    let mut spans = vec![
        Span::raw(" ".repeat(INDENT)),
        Span::styled(label, theme::fg(FAINT)),
    ];
    for (name, copy) in buttons {
        let button = format!("[{name}]");
        let end = used + FOOTER_GAP + text_width(&button);
        if end > width {
            break;
        }
        spans.push(Span::raw(" ".repeat(FOOTER_GAP)));
        spans.push(Span::styled(button, theme::fg(HINT)));
        clicks.push(Button {
            row,
            from: used + FOOTER_GAP,
            to: end,
            copy,
        });
        used = end;
    }
    lines.push(Line::from(spans));
}

/// What a row of prose is made of: its text and how each piece is drawn.
type Spans = Vec<Span<'static>>;

/// The links of an answer in the order they come, each once: a link is drawn as its label
/// and its number, and its address is listed under the answer.
#[derive(Default)]
struct Links(Vec<String>);

impl Links {
    /// The number of `url`, from 1.
    fn number(&mut self, url: &str) -> usize {
        match self.0.iter().position(|known| known == url) {
            Some(at) => at + 1,
            None => {
                self.0.push(url.to_owned());
                self.0.len()
            }
        }
    }
}

/// Where `mark` closes after `from` in `chars`: its content is not empty and does not end
/// with a space.
fn closing(chars: &[char], from: usize, mark: &[char]) -> Option<usize> {
    let mut at = from + 1;
    while at + mark.len() <= chars.len() {
        if chars[at..at + mark.len()] == *mark && chars[at - 1] != ' ' {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// `text` as pieces drawn in `base`: `**bold**`, `*italic*`, `~~struck~~`, `inline code`
/// and `[label](address)`; a mark without its pair stays as text.
fn inline(text: &str, base: Style, links: &mut Links, spans: &mut Spans) {
    let chars: Vec<char> = text.chars().collect();
    let mut plain = String::new();
    let mut at = 0;
    let word = |ch: Option<&char>| ch.is_some_and(|ch| ch.is_alphanumeric());
    while at < chars.len() {
        let ch = chars[at];
        let next = chars.get(at + 1).copied();
        let flush = |plain: &mut String, spans: &mut Spans| {
            if !plain.is_empty() {
                spans.push(Span::styled(std::mem::take(plain), base));
            }
        };
        // A backslash before a mark: the mark is text.
        if ch == '\\' && next.is_some_and(|next| "*_`[]~\\".contains(next)) {
            plain.push(chars[at + 1]);
            at += 2;
            continue;
        }
        if ch == '`' {
            if let Some(end) = chars[at + 1..].iter().position(|ch| *ch == '`') {
                flush(&mut plain, spans);
                let code: String = chars[at + 1..at + 1 + end].iter().collect();
                spans.push(Span::styled(code, theme::bold(INLINE_CODE)));
                at += end + 2;
                continue;
            }
        }
        if ch == '[' {
            let label_end = chars[at + 1..].iter().position(|ch| *ch == ']');
            let link = label_end.and_then(|label_end| {
                let open = at + 1 + label_end + 1;
                (chars.get(open) == Some(&'(')).then_some(())?;
                let url_end = chars[open + 1..].iter().position(|ch| *ch == ')')?;
                Some((at + 1 + label_end, open + 1, open + 1 + url_end))
            });
            if let Some((label_end, url_from, url_end)) = link {
                let label: String = chars[at + 1..label_end].iter().collect();
                let url: String = chars[url_from..url_end].iter().collect();
                let url = url.split_whitespace().next().unwrap_or_default().to_owned();
                if !url.is_empty() {
                    flush(&mut plain, spans);
                    // An address as its own label needs no number: it is all there.
                    if label.trim().is_empty() || label.trim() == url {
                        spans.push(Span::styled(url, link_style(base)));
                    } else {
                        inline(&label, link_style(base), links, spans);
                        let number = links.number(&url);
                        spans.push(Span::styled(format!(" [{number}]"), theme::fg(FAINT)));
                    }
                    at = url_end + 1;
                    continue;
                }
            }
        }
        let double = (ch == '*' || ch == '_' || ch == '~') && next == Some(ch);
        if double && chars.get(at + 2).is_some_and(|ch| *ch != ' ') {
            if let Some(end) = closing(&chars, at + 2, &[ch, ch]) {
                flush(&mut plain, spans);
                let inner: String = chars[at + 2..end].iter().collect();
                let style = match ch {
                    '~' => base.add_modifier(Modifier::CROSSED_OUT),
                    _ => base.add_modifier(Modifier::BOLD),
                };
                inline(&inner, style, links, spans);
                at = end + 2;
                continue;
            }
        }
        // One `*` or `_`: italic, unless it stands alone (`2 * 3`) or inside a word
        // (`snake_case`).
        let before = at.checked_sub(1).and_then(|at| chars.get(at));
        let opens = (ch == '*' || (ch == '_' && !word(before)))
            && next.is_some_and(|next| next != ' ' && next != ch);
        if opens {
            let end = closing(&chars, at + 1, &[ch])
                .filter(|end| ch == '*' || !word(chars.get(*end + 1)));
            if let Some(end) = end {
                flush(&mut plain, spans);
                let inner: String = chars[at + 1..end].iter().collect();
                inline(&inner, base.add_modifier(Modifier::ITALIC), links, spans);
                at = end + 1;
                continue;
            }
        }
        plain.push(ch);
        at += 1;
    }
    if !plain.is_empty() {
        spans.push(Span::styled(plain, base));
    }
}

/// `spans` cut into rows at most `room` columns wide, at a space when there is one, each
/// piece keeping how it is drawn.
fn wrap_spans(spans: &[Span<'static>], room: usize) -> Vec<Spans> {
    let whole: String = spans.iter().map(|span| span.content.as_ref()).collect();
    let whole = whole.replace('\t', "    ");
    // Each character of the text with the style of its piece.
    let styled: Vec<(char, Style)> = spans
        .iter()
        .flat_map(|span| {
            let text = span.content.replace('\t', "    ");
            text.chars()
                .map(|ch| (ch, span.style))
                .collect::<Vec<(char, Style)>>()
        })
        .collect();
    let mut rows = Vec::new();
    let mut at = 0;
    // No hanging indentation: every character of a row is one of the text's.
    for row in wrap_hanging(&whole, room, false) {
        let mut out: Spans = Vec::new();
        for ch in row.chars() {
            // A row lost the spaces it was cut at: they are passed over.
            while at < styled.len() && styled[at].0 != ch {
                at += 1;
            }
            let style = styled.get(at).map_or(Style::new(), |(_, style)| *style);
            at += 1;
            match out.last_mut() {
                Some(last) if last.style == style => last.content.to_mut().push(ch),
                _ => out.push(Span::styled(ch.to_string(), style)),
            }
        }
        rows.push(out);
    }
    rows
}

fn spans_width(spans: &[Span<'static>]) -> usize {
    spans.iter().map(|span| text_width(&span.content)).sum()
}

/// Rows of prose: `first` before the first one, `rest` before those it wraps on.
fn prose(
    spans: &[Span<'static>],
    first: Spans,
    rest: Spans,
    room: usize,
    lines: &mut Vec<Line<'static>>,
    search: Option<&mut Matcher<'_>>,
) {
    let lead = spans_width(&first);
    let start = lines.len();
    for (at, row) in wrap_spans(spans, room.saturating_sub(lead).max(1))
        .into_iter()
        .enumerate()
    {
        let mut out = match at {
            0 => first.clone(),
            _ => rest.clone(),
        };
        out.extend(row);
        lines.push(Line::from(out));
    }
    if let Some(search) = search {
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        search.record(
            &text.replace('\t', "    "),
            lines[start..].iter().enumerate().flat_map(|(row, line)| {
                let prefix = if row == 0 { &first } else { &rest };
                find::pieces(
                    &line.spans[prefix.len()..],
                    start + row,
                    spans_width(prefix),
                )
            }),
        );
    }
}

/// The marker of a list item and what follows it: `- `, `* `, `+ `, `1. ` or `1) `.
fn list_item(row: &str) -> Option<(String, &str)> {
    let (mark, rest) = row.split_once(' ')?;
    let numbered = mark.len() > 1
        && mark.ends_with(['.', ')'])
        && mark[..mark.len() - 1].chars().all(|ch| ch.is_ascii_digit());
    match mark {
        "-" | "*" | "+" => Some(("•".to_owned(), rest.trim_start())),
        _ if numbered => Some((mark.replace(')', "."), rest.trim_start())),
        _ => None,
    }
}

/// The cells of a row of a table, without its outer bars.
fn cells(row: &str) -> Vec<&str> {
    let row = row.trim();
    let row = row.strip_prefix('|').unwrap_or(row);
    let row = row.strip_suffix('|').unwrap_or(row);
    row.split('|').map(str::trim).collect()
}

/// The row under a table's header: `|---|:--:|`.
fn is_rule_row(row: &str) -> bool {
    let row = row.trim();
    row.starts_with('|')
        && row.contains('-')
        && row.chars().all(|ch| matches!(ch, '|' | '-' | ':' | ' '))
}

/// How a column's cells sit in it.
#[derive(Clone, Copy, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

/// The alignment the rule row gives each column (`:--`, `:-:`, `--:`); a column it leaves
/// to the default is right-aligned when every cell under the header is a number.
fn alignments(rows: &[&str], columns: usize) -> Vec<Align> {
    let rule = rows.get(1).map(|row| cells(row)).unwrap_or_default();
    let number = |cell: &str| {
        let cell = cell.trim_start_matches(['-', '+', '−', '~', '≈']);
        cell.starts_with(|ch: char| ch.is_ascii_digit())
    };
    (0..columns)
        .map(|column| {
            let mark = rule.get(column).copied().unwrap_or_default();
            match (mark.starts_with(':'), mark.ends_with(':')) {
                (true, true) => Align::Center,
                (false, true) => Align::Right,
                (true, false) => Align::Left,
                (false, false) => {
                    let body: Vec<&str> = rows
                        .iter()
                        .skip(2)
                        .filter_map(|row| cells(row).get(column).copied())
                        .filter(|cell| !cell.is_empty())
                        .collect();
                    match !body.is_empty() && body.iter().all(|cell| number(cell)) {
                        true => Align::Right,
                        false => Align::Left,
                    }
                }
            }
        })
        .collect()
}

/// A table drawn as Grok's: a full grid in dim `HINT` (`┌┬┐`, `├┼┤` under the header and
/// between two rows, `└┴┘`), the header bold `TEXT`, numbers on the right. Its columns are as
/// wide as their widest cell, narrowed and their cells wrapped when the table is wider than
/// `room`. A footer follows whose buttons copy it as TSV, CSV or Markdown.
fn table(
    rows: &[&str],
    room: usize,
    links: &mut Links,
    lines: &mut Vec<Line<'static>>,
    mut search: Option<&mut Matcher<'_>>,
    clicks: &mut Vec<Button>,
) {
    let parsed: Vec<Vec<Spans>> = rows
        .iter()
        .enumerate()
        .filter(|(at, _)| *at != 1)
        .map(|(at, row)| {
            let base = match at {
                0 => theme::bold(TEXT),
                _ => theme::fg(TEXT),
            };
            cells(row)
                .into_iter()
                .map(|cell| {
                    let mut spans = Vec::new();
                    inline(cell, base, links, &mut spans);
                    spans
                })
                .collect()
        })
        .collect();
    let columns = parsed.iter().map(Vec::len).max().unwrap_or(0);
    if columns == 0 {
        return;
    }
    let align = alignments(rows, columns);
    let mut widths = vec![1; columns];
    for row in &parsed {
        for (at, cell) in row.iter().enumerate() {
            widths[at] = widths[at].max(spans_width(cell));
        }
    }
    // `│ ` before each cell, ` │` after the last, ` ` between a cell and the next bar.
    let most = room.saturating_sub(INDENT + 3 * columns + 1);
    while widths.iter().sum::<usize>() > most {
        let widest = (0..columns).max_by_key(|at| widths[*at]).unwrap_or(0);
        if widths[widest] <= NARROWEST {
            break;
        }
        widths[widest] -= 1;
    }
    let indent = " ".repeat(INDENT);
    let grid = theme::fg(HINT).add_modifier(Modifier::DIM);
    let rule = |left: &str, middle: &str, right: &str| {
        let parts: Vec<String> = widths.iter().map(|width| "─".repeat(width + 2)).collect();
        Line::styled(format!("{indent}{left}{}{right}", parts.join(middle)), grid)
    };
    let bar = |text: &'static str| Span::styled(text, grid);
    lines.push(rule("┌", "┬", "┐"));
    for (at, row) in parsed.iter().enumerate() {
        if at > 0 {
            lines.push(rule("├", "┼", "┤"));
        }
        let wrapped: Vec<Vec<Spans>> = (0..columns)
            .map(|column| match row.get(column) {
                Some(cell) => wrap_spans(cell, widths[column]),
                None => vec![Vec::new()],
            })
            .collect();
        let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
        let first = lines.len();
        let mut positions = search.as_ref().map(|_| vec![Vec::new(); columns]);
        for line in 0..height {
            let mut out = vec![Span::raw(indent.clone()), bar("│ ")];
            for (column, cell) in wrapped.iter().enumerate() {
                if column > 0 {
                    out.push(bar(" │ "));
                }
                let part = cell.get(line).cloned().unwrap_or_default();
                let free = widths[column].saturating_sub(spans_width(&part));
                let before = match align[column] {
                    Align::Left => 0,
                    Align::Center => free / 2,
                    Align::Right => free,
                };
                out.push(Span::raw(" ".repeat(before)));
                if let Some(positions) = &mut positions {
                    if let Some(spans) = cell.get(line) {
                        positions[column].push((line, spans_width(&out), spans));
                    }
                }
                out.extend(part);
                out.push(Span::raw(" ".repeat(free - before)));
            }
            out.push(bar(" │"));
            lines.push(Line::from(out));
        }
        if let (Some(search), Some(positions)) = (search.as_deref_mut(), positions) {
            for (cell, positions) in row.iter().zip(positions) {
                let text: String = cell.iter().map(|span| span.content.as_ref()).collect();
                search.record(
                    &text.replace('\t', "    "),
                    positions.into_iter().flat_map(|(line, column, spans)| {
                        find::pieces(spans, first + line, column)
                    }),
                );
            }
        }
    }
    lines.push(rule("└", "┴", "┘"));
    // What the buttons copy: the cells as they read, or the table as it was written.
    let text = |cell: &Spans| -> String { cell.iter().map(|span| span.content.as_ref()).collect() };
    let separated = |separator: &str, quote: fn(String) -> String| {
        parsed
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| quote(text(cell)))
                    .collect::<Vec<_>>()
                    .join(separator)
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let tsv = separated("\t", |cell| cell.replace(['\t', '\n'], " "));
    let csv = separated(",", |cell| match cell.contains([',', '"', '\n']) {
        true => format!("\"{}\"", cell.replace('"', "\"\"")),
        false => cell,
    });
    let markdown = rows
        .iter()
        .map(|row| row.trim())
        .collect::<Vec<_>>()
        .join("\n");
    footer(
        tr!("table", "tableau"),
        vec![
            (tr!("Copy TSV", "Copier TSV"), tsv),
            (tr!("Copy CSV", "Copier CSV"), csv),
            (tr!("Copy Markdown", "Copier Markdown"), markdown),
        ],
        room,
        lines,
        clicks,
    );
}

/// A link's label or host, as Grok draws it: `LINK`, underlined.
fn link_style(base: Style) -> Style {
    base.fg(theme::color(LINK))
        .add_modifier(Modifier::UNDERLINED)
}

/// An address under the answer: `[1] https://host/path`, the host in blue. It is whole
/// when the conversation is wide enough, so that the terminal opens it on a click.
fn link_row(number: usize, url: &str, width: usize) -> Line<'static> {
    let label = format!("{}[{number}] ", " ".repeat(INDENT));
    let shown = truncate(url, width.saturating_sub(text_width(&label)).max(8));
    let from = shown.find("://").map_or(0, |at| at + 3);
    let host_end = shown[from..].find('/').map_or(shown.len(), |at| from + at);
    Line::from(vec![
        Span::styled(label, theme::fg(FAINT)),
        Span::styled(shown[..from].to_owned(), theme::fg(FAINT)),
        Span::styled(shown[from..host_end].to_owned(), link_style(Style::new())),
        Span::styled(shown[host_end..].to_owned(), theme::fg(FAINT)),
    ])
}

/// The number a piece `[1]` gives a link, when `span` is one.
fn marker(span: &Span<'static>) -> Option<usize> {
    let inner = span.content.trim().strip_prefix('[')?.strip_suffix(']')?;
    (span.style.fg == Some(FAINT)).then(|| inner.parse().ok())?
}

/// Where the links of an answer's `body` are: each label with its number, the part of a
/// label that wrapped on the row above, and an address written as it is.
fn body_links(body: &[Line<'static>], urls: &[String]) -> Vec<Link> {
    let label = |span: &Span<'static>| span.style.fg == Some(theme::color(LINK));
    let mut found = Vec::new();
    // The link the row below starts with: the end of this row belongs to it.
    let mut below: Option<String> = None;
    for (row, line) in body.iter().enumerate().rev() {
        let mut starts_with: Option<String> = None;
        // Where the label being read started, and whether only marks came before it.
        let mut run: Option<(usize, bool)> = None;
        let (mut column, mut lead) = (0, true);
        let mut address = String::new();
        for span in &line.spans {
            let width = text_width(&span.content);
            let number = marker(span).filter(|number| (1..=urls.len()).contains(number));
            if label(span) {
                if run.is_none() {
                    run = Some((column, lead));
                    address.clear();
                }
                address.push_str(&span.content);
            } else if let Some(number) = number {
                let (from, first) = run.take().unwrap_or((column, lead));
                let url = urls[number - 1].clone();
                if first {
                    starts_with = Some(url.clone());
                }
                found.push(Link {
                    row,
                    from,
                    to: column + width,
                    url,
                });
            } else {
                // A label no number follows: an address written as its own label.
                if let Some((from, _)) = run.take() {
                    if address.starts_with("http://") || address.starts_with("https://") {
                        found.push(Link {
                            row,
                            from,
                            to: column,
                            url: address.trim().to_owned(),
                        });
                    }
                }
            }
            lead &= !span.content.chars().any(char::is_alphabetic) && column + width <= 12;
            column += width;
        }
        if let Some((from, first)) = run {
            match below.take() {
                Some(url) => {
                    if first {
                        starts_with = Some(url.clone());
                    }
                    found.push(Link {
                        row,
                        from,
                        to: column,
                        url,
                    });
                }
                None if address.starts_with("http://") || address.starts_with("https://") => {
                    found.push(Link {
                        row,
                        from,
                        to: column,
                        url: address.trim().to_owned(),
                    });
                }
                None => {}
            }
        }
        below = starts_with;
    }
    found.sort_by_key(|link| (link.row, link.from));
    found
}

struct Fence<'a> {
    marker: u8,
    count: usize,
    info: &'a str,
}

impl<'a> Fence<'a> {
    fn opening(line: &'a str) -> Option<Self> {
        let line = line.trim_start();
        let marker = *line.as_bytes().first()?;
        if !matches!(marker, b'`' | b'~') {
            return None;
        }
        let count = line.bytes().take_while(|&ch| ch == marker).count();
        let info = line[count..].trim();
        (count >= 3 && (marker != b'`' || !info.contains('`'))).then_some(Self {
            marker,
            count,
            info,
        })
    }

    fn end(&self, rows: &[&str]) -> usize {
        rows.iter()
            .position(|row| {
                let row = row.trim();
                row.len() >= self.count && row.bytes().all(|ch| ch == self.marker)
            })
            .unwrap_or(rows.len())
    }
}

pub fn fenced_blocks(markdown: &str) -> Vec<(&str, String)> {
    let rows: Vec<_> = markdown.lines().collect();
    let mut blocks = Vec::new();
    let mut at = 0;
    while let Some(row) = rows.get(at) {
        at += 1;
        if let Some(fence) = Fence::opening(row) {
            let end = at + fence.end(&rows[at..]);
            let language = fence.info.split_whitespace().next().unwrap_or_default();
            blocks.push((language, rows[at..end].join("\n")));
            at = end + 1;
        }
    }
    blocks
}

/// The model's answer within `width` columns: prose, code on panels, then the addresses of
/// its links. What leads to a page is returned, its rows
/// counted from the first line added.
#[cfg(test)]
pub fn answer(text: &str, width: usize, lines: &mut Vec<Line<'static>>) -> Vec<Link> {
    answer_with_find(text, width, lines, None, &mut Vec::new())
}

/// As [`answer`], recording what matches a search, and the buttons of its blocks' footers
/// in `clicks`, their rows counted from the first line added.
pub fn answer_with_find(
    text: &str,
    width: usize,
    lines: &mut Vec<Line<'static>>,
    mut search: Option<&mut Matcher<'_>>,
    clicks: &mut Vec<Button>,
) -> Vec<Link> {
    let first_click = clicks.len();
    let start = lines.len();
    let indent = || vec![Span::raw(" ".repeat(INDENT))];
    let mut links = Links::default();
    let rows: Vec<&str> = text.trim_end().split('\n').collect();
    let mut at = 0;
    while at < rows.len() {
        let raw = rows[at].trim_end_matches('\r');
        at += 1;
        let trimmed = raw.trim_start();
        // A fenced block, its language after the fence; one still being written (no
        // closing fence yet) is drawn as far as it goes.
        if let Some(fence) = Fence::opening(trimmed) {
            let end = at + fence.end(&rows[at..]);
            let code = &rows[at..end];
            super::code::block(fence.info, code, width, lines, search.as_deref_mut());
            let language = fence.info.split_whitespace().next().unwrap_or_default();
            let kind = match language {
                "" => tr!("code", "code"),
                language => language,
            };
            let copy = code
                .iter()
                .map(|row| row.trim_end_matches('\r'))
                .collect::<Vec<_>>()
                .join("\n");
            footer(
                kind,
                vec![(tr!("Copy", "Copier"), copy)],
                width,
                lines,
                clicks,
            );
            at = end + 1;
            continue;
        }
        if trimmed.starts_with('|') && rows.get(at).is_some_and(|next| is_rule_row(next)) {
            let start = at - 1;
            while at < rows.len() && rows[at].trim_start().starts_with('|') {
                at += 1;
            }
            table(
                &rows[start..at],
                width,
                &mut links,
                lines,
                search.as_deref_mut(),
                clicks,
            );
            continue;
        }
        let rule = trimmed.len() >= 3
            && ["-", "*", "_"]
                .iter()
                .any(|mark| trimmed.replace(' ', "").replace(mark, "").is_empty());
        if rule {
            lines.push(Line::styled(
                format!(
                    "{}{}",
                    " ".repeat(INDENT),
                    "─".repeat(width.saturating_sub(INDENT))
                ),
                theme::fg(FAINT),
            ));
            continue;
        }
        let mut spans = Vec::new();
        if trimmed.starts_with('#') {
            let title = trimmed.trim_start_matches('#').trim_start();
            inline(title, theme::heading(), &mut links, &mut spans);
            prose(
                &spans,
                indent(),
                indent(),
                width,
                lines,
                search.as_deref_mut(),
            );
        } else if let Some(quoted) = trimmed.strip_prefix('>') {
            inline(
                quoted.trim_start(),
                theme::fg(MUTED),
                &mut links,
                &mut spans,
            );
            let bar = vec![
                Span::raw(" ".repeat(INDENT)),
                Span::styled("│ ", theme::fg(FAINT)),
            ];
            prose(
                &spans,
                bar.clone(),
                bar,
                width,
                lines,
                search.as_deref_mut(),
            );
        } else if let Some((mark, rest)) = list_item(trimmed) {
            // A nested item keeps its depth; what wraps hangs under the item's text.
            let depth = INDENT + text_width(raw) - text_width(trimmed);
            inline(rest, theme::fg(TEXT), &mut links, &mut spans);
            let first = vec![
                Span::raw(" ".repeat(depth)),
                // The bullet or number in `HINT`, as Grok's.
                Span::styled(format!("{mark} "), theme::fg(HINT)),
            ];
            let rest = vec![Span::raw(" ".repeat(depth + text_width(&mark) + 1))];
            prose(&spans, first, rest, width, lines, search.as_deref_mut());
        } else {
            inline(raw, theme::fg(TEXT), &mut links, &mut spans);
            prose(
                &spans,
                indent(),
                indent(),
                width,
                lines,
                search.as_deref_mut(),
            );
        }
    }
    for click in &mut clicks[first_click..] {
        click.row -= start;
    }
    let mut found = body_links(&lines[start..], &links.0);
    if !links.0.is_empty() {
        lines.push(Line::default());
        for (at, url) in links.0.iter().enumerate() {
            let row = link_row(at + 1, url, width);
            found.push(Link {
                row: lines.len() - start,
                from: INDENT,
                to: row.width(),
                url: url.clone(),
            });
            lines.push(row);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawn(text: &str, width: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        answer(text, width, &mut lines);
        lines
    }

    fn rows(text: &str, width: usize) -> Vec<String> {
        drawn(text, width)
            .iter()
            .map(|line| {
                let row: String = line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                row.trim_end().to_owned()
            })
            .collect()
    }

    fn span<'a>(lines: &'a [Line<'static>], text: &str) -> &'a Span<'static> {
        lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.contains(text))
            .unwrap_or_else(|| panic!("no piece holds {text}"))
    }

    #[test]
    fn emphasis_loses_its_marks_and_a_mark_alone_stays() {
        let lines = drawn(
            "En **Suisse romande**, *peut-être* ~~jamais~~ : 2 * 3 et a_b_c **",
            80,
        );
        assert_eq!(
            rows(
                "En **Suisse romande**, *peut-être* ~~jamais~~ : 2 * 3 et a_b_c **",
                80
            ),
            ["   En Suisse romande, peut-être jamais : 2 * 3 et a_b_c **"]
        );
        let has = |text: &str, modifier| span(&lines, text).style.add_modifier.contains(modifier);
        assert!(has("Suisse romande", Modifier::BOLD));
        assert!(has("peut-être", Modifier::ITALIC));
        assert!(has("jamais", Modifier::CROSSED_OUT));
        assert!(!has("2 * 3", Modifier::BOLD));
        // Bold holds across the rows it wraps on.
        let wrapped = drawn("**un deux trois quatre**", 12);
        assert_eq!(wrapped.len(), 3);
        assert!(wrapped
            .iter()
            .all(|line| line.spans[1].style.add_modifier.contains(Modifier::BOLD)));
    }

    #[test]
    fn a_link_is_its_label_and_a_number_and_its_address_comes_under_the_answer() {
        let text = "Voir [Watson](https://www.watson.ch/fr/meteo) et [encore](https://www.watson.ch/fr/meteo), ou [MétéoSuisse](https://meteosuisse.ch).";
        assert_eq!(
            rows(text, 90),
            [
                "   Voir Watson [1] et encore [1], ou MétéoSuisse [2].",
                "",
                "   [1] https://www.watson.ch/fr/meteo",
                "   [2] https://meteosuisse.ch",
            ]
        );
        let lines = drawn(text, 90);
        assert_eq!(span(&lines, "Watson").style.fg, Some(LINK));
        assert_eq!(span(&lines, "www.watson.ch").style.fg, Some(LINK));
        assert_eq!(span(&lines, "/fr/meteo").style.fg, Some(FAINT));
        // Too narrow for the address: it is cut, its number stays.
        let narrow = rows(text, 25);
        assert!(
            narrow.contains(&"   [1] https://www.watso…".to_owned()),
            "{narrow:#?}"
        );
        // A bracket that is no link is text.
        assert_eq!(rows("un [x] et [y](", 40), ["   un [x] et [y]("]);
    }

    #[test]
    fn a_link_is_found_under_its_label_its_number_and_its_address() {
        let found = |text: &str, width: usize| {
            let mut lines = Vec::new();
            answer(text, width, &mut lines)
                .into_iter()
                .map(|link| (link.row, link.from, link.to, link.url))
                .collect::<Vec<_>>()
        };
        let watson = "https://www.watson.ch/fr".to_owned();
        // `   Voir Watson [1], puis https://a.ch ici.`, a blank row, `   [1] https://…`.
        assert_eq!(
            found(
                "Voir [Watson](https://www.watson.ch/fr), puis [https://a.ch](https://a.ch) ici.",
                80
            ),
            [
                (0, 8, 18, watson.clone()),
                (0, 25, 37, "https://a.ch".to_owned()),
                (2, 3, 31, watson.clone()),
            ]
        );
        // A label that wraps is the link on both rows; code in blue is not one.
        assert_eq!(
            found("`code` et [un deux trois](https://www.watson.ch/fr)", 17),
            [
                (0, 11, 13, watson.clone()),
                (1, 3, 17, watson.clone()),
                (3, 3, 17, watson),
            ]
        );
        assert!(found("du `code` et [1] sans lien", 80).is_empty());
        // An indented label that wraps keeps its style on every row: no row gains spaces
        // that are not the text's.
        let lines = drawn("  [abcdefghij klmnop](https://example.com)", 12);
        let label: Vec<&Span> = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .filter(|span| span.content.chars().any(|ch| ch.is_ascii_lowercase()))
            .filter(|span| !span.content.contains("example"))
            .collect();
        assert!(label.len() >= 2, "{lines:#?}");
        assert!(
            label.iter().all(|span| span.style.fg == Some(LINK)),
            "{lines:#?}"
        );
    }

    #[test]
    fn prose_uses_the_available_width_as_code_does() {
        let long = "mot ".repeat(80);
        let narrow = rows(&long, 80);
        assert!(narrow.len() > 4);
        assert!(narrow.iter().all(|row| text_width(row) <= 80));
        let wide = rows(&long, 300);
        assert_eq!(wide.len(), 2);
        assert!(text_width(&wide[0]) > 200 && text_width(&wide[0]) <= 300);
        let code = format!("```\n{}\n```", "x".repeat(200));
        assert!(drawn(&code, 300).iter().any(|line| line.width() > 200));
    }

    #[test]
    fn lists_quotes_and_rules_have_their_marks() {
        assert_eq!(
            rows(
                "- un deux trois quatre\n  * dedans\n2) deux\n> cité\n---",
                17
            ),
            [
                "   • un deux",
                "     trois quatre",
                "     • dedans",
                "   2. deux",
                "   │ cité",
                &format!("   {}", "─".repeat(14)),
            ]
        );
    }

    #[test]
    fn a_table_is_a_full_grid_with_a_bold_header_and_numbers_on_the_right() {
        let text = "| Lieu | Neige | Min |\n|---|:-:|---|\n| **Jura** | jeudi | -1 °C |\n| Plaine | non | 4 °C |";
        assert_eq!(
            rows(text, 60),
            [
                "   ┌────────┬───────┬───────┐",
                "   │ Lieu   │ Neige │   Min │",
                "   ├────────┼───────┼───────┤",
                "   │ Jura   │ jeudi │ -1 °C │",
                "   ├────────┼───────┼───────┤",
                "   │ Plaine │  non  │  4 °C │",
                "   └────────┴───────┴───────┘",
                "   ◇ tableau   [Copier TSV]   [Copier CSV]",
            ]
        );
        let lines = drawn(text, 60);
        let header = span(&lines, "Lieu").style;
        assert!(header.add_modifier.contains(Modifier::BOLD));
        assert_eq!(header.fg, Some(TEXT));
        // The grid is a dim `HINT`.
        let frame = lines
            .iter()
            .find(|line| line.to_string().contains('┌'))
            .unwrap();
        assert_eq!(frame.style.fg, Some(HINT));
        assert!(frame.style.add_modifier.contains(Modifier::DIM));
        // Too wide: the widest column narrows and its cells wrap, inside the grid.
        let wide = "| A | B |\n|---|---|\n| un deux trois quatre cinq | x |";
        let shown = rows(wide, 25);
        assert!(shown.iter().all(|row| text_width(row) <= 25), "{shown:#?}");
        assert_eq!(shown[3], format!("   │ {:<14} │ x │", "un deux trois"));
        assert_eq!(shown[4], format!("   │ {:<14} │   │", "quatre cinq"));
    }

    #[test]
    fn a_table_and_a_block_of_code_end_on_buttons_that_copy_them() {
        let text = "| a | b |\n|---|---|\n| 1, 2 | \"x\" |\n\n```python\nprint(1)\n```";
        let mut lines = Vec::new();
        let mut clicks = Vec::new();
        answer_with_find(text, 100, &mut lines, None, &mut clicks);
        let shown: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
        let table = shown
            .iter()
            .position(|row| row.contains("◇ tableau"))
            .unwrap();
        assert_eq!(
            shown[table].trim_end(),
            "   ◇ tableau   [Copier TSV]   [Copier CSV]   [Copier Markdown]"
        );
        let code = shown
            .iter()
            .position(|row| row.contains("◇ python"))
            .unwrap();
        assert_eq!(shown[code].trim_end(), "   ◇ python   [Copier]");
        assert_eq!(span(&lines, "◇ python").style.fg, Some(FAINT));
        assert_eq!(span(&lines, "[Copier]").style.fg, Some(HINT));
        let copies: Vec<(usize, &str)> = clicks
            .iter()
            .map(|button| (button.row, button.copy.as_str()))
            .collect();
        assert_eq!(
            copies,
            [
                (table, "a\tb\n1, 2\t\"x\""),
                (table, "a,b\n\"1, 2\",\"\"\"x\"\"\""),
                (table, "| a | b |\n|---|---|\n| 1, 2 | \"x\" |"),
                (code, "print(1)"),
            ]
        );
        // Each button is where it is drawn.
        let button = &clicks[3];
        let row: String = shown[code]
            .chars()
            .skip(button.from)
            .take(button.to - button.from)
            .collect();
        assert_eq!(row, "[Copier]");
        // Narrow, the last buttons are left out, then all of them.
        let narrow = rows(text, 30);
        assert!(
            narrow.contains(&"   ◇ tableau   [Copier TSV]".to_owned()),
            "{narrow:#?}"
        );
        assert!(rows(text, 14).contains(&"   ◇ tableau".to_owned()));
        crate::i18n::with(crate::i18n::Lang::En, || {
            assert!(rows(text, 100)
                .contains(&"   ◇ table   [Copy TSV]   [Copy CSV]   [Copy Markdown]".to_owned()));
        });
    }

    #[test]
    fn headings_lose_their_marks_and_inline_code_its_backticks() {
        let lines = drawn("## Comparaison\nAppelle `div` ici.", 60);
        assert_eq!(
            rows("## Comparaison\nAppelle `div` ici.", 60),
            ["   Comparaison", "   Appelle div ici."]
        );
        let heading = span(&lines, "Comparaison").style;
        assert_eq!(heading.fg, Some(theme::HEADING));
        assert!(heading.add_modifier.contains(Modifier::BOLD));
        let code = span(&lines, "div").style;
        assert_eq!(code.fg, Some(INLINE_CODE));
        assert!(code.add_modifier.contains(Modifier::BOLD));
        assert_eq!(code.bg, None);
    }
}
