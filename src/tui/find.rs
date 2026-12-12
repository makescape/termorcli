//! Search visible text before it wraps, and map each hit back to the terminal cells it takes.
use ratatui::text::Span;
use std::ops::Range;
use unicode_width::UnicodeWidthChar;

pub struct Cells {
    pub row: usize,
    pub columns: Range<usize>,
}

pub type Hit = Vec<Cells>;

pub struct Matcher<'a> {
    pub needle: &'a str,
    pub hits: Vec<Hit>,
}

impl Matcher<'_> {
    /// The pieces contain the same characters as `text`, except for spaces lost at wrap points.
    pub fn record<'a>(
        &mut self,
        text: &str,
        pieces: impl IntoIterator<Item = (usize, usize, &'a str)>,
    ) {
        let folded = text.to_uppercase();
        let mut matches = folded.match_indices(self.needle).peekable();
        if matches.peek().is_none() {
            return;
        }
        let mut source = text.chars().peekable();
        let mut offset = 0;
        let mut hit = Vec::<Cells>::new();
        for (row, column, part) in pieces {
            let mut column = column;
            for ch in part.chars() {
                while source
                    .peek()
                    .is_some_and(|next| *next != ch && next.is_whitespace())
                {
                    offset += folded_len(source.next().unwrap());
                }
                let columns = column..column + ch.width().unwrap_or(0);
                column = columns.end;
                if source.peek() != Some(&ch) {
                    continue;
                }
                source.next();
                let end = offset + folded_len(ch);
                while let Some(&(start, found)) = matches.peek() {
                    let stop = start + found.len();
                    if start >= end {
                        break;
                    }
                    if stop > offset && !columns.is_empty() {
                        match hit.last_mut() {
                            Some(last) if last.row == row && last.columns.end == columns.start => {
                                last.columns.end = columns.end;
                            }
                            _ => hit.push(Cells {
                                row,
                                columns: columns.clone(),
                            }),
                        }
                    }
                    if stop > end {
                        break;
                    }
                    if !hit.is_empty() {
                        self.hits.push(std::mem::take(&mut hit));
                    }
                    matches.next();
                }
                offset = end;
            }
        }
        if !hit.is_empty() {
            self.hits.push(hit);
        }
    }
}

fn folded_len(ch: char) -> usize {
    ch.to_uppercase().map(char::len_utf8).sum()
}

pub fn pieces<'a>(
    spans: &'a [Span<'static>],
    row: usize,
    column: usize,
) -> impl Iterator<Item = (usize, usize, &'a str)> {
    spans.iter().scan(column, move |column, span| {
        let start = *column;
        *column += span.width();
        Some((row, start, span.content.as_ref()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_case_expansion_and_unicode_width_back_to_the_display_cells() {
        let spans = [Span::raw("ß 中 no"), Span::raw("te\u{301}")];
        let mut matcher = Matcher {
            needle: "NOTE\u{301}",
            hits: Vec::new(),
        };
        matcher.record("ß 中 note\u{301}", pieces(&spans, 3, 5));
        let hits: Vec<_> = matcher.hits[0]
            .iter()
            .map(|cells| (cells.row, cells.columns.clone()))
            .collect();
        assert_eq!(hits, [(3, 10..14)]);
    }

    #[test]
    fn a_match_spanning_lines_highlights_each_visible_piece() {
        let mut matcher = Matcher {
            needle: "GREEN TREE",
            hits: Vec::new(),
        };
        matcher.record("A green tree", [(2, 1, "A green"), (3, 1, "tree")]);
        let hits: Vec<_> = matcher.hits[0]
            .iter()
            .map(|cells| (cells.row, cells.columns.clone()))
            .collect();
        assert_eq!(hits, [(2, 3..8), (3, 1..5)]);
    }
}
