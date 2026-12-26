//! Places a line's characters on a monospace grid and wraps it.
//!
//! Every character takes 0, 1 or 2 cells (tabs fill up to the next stop), so
//! wrapping, hit testing and caret movement are plain arithmetic and never need
//! the font.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::text::{self, Codec, Decoded};

pub const TAB: usize = 4;

pub struct LineLayout {
    /// The line's text without its line break.
    pub decoded: Decoded,
    /// `(byte, column)` of each character plus the end; `None` = one byte per column.
    cells: Option<Vec<(u32, u32)>>,
    /// Byte offset at which each wrapped row starts.
    starts: Vec<u32>,
}

/// A stretch of text to draw at one column.
#[derive(Debug, PartialEq, Eq)]
pub struct Span {
    pub column: usize,
    pub text: String,
    /// Cells per character, or `None` if the text has to be drawn freely.
    pub advance: Option<usize>,
}

impl LineLayout {
    pub fn new(raw: &[u8], codec: Codec, wrap: Option<usize>) -> LineLayout {
        let decoded = Decoded::new(text::trim_eol(raw), codec);
        let text = &decoded.text;
        let cells = if text.bytes().all(|b| (0x20..0x7F).contains(&b)) {
            None
        } else {
            let mut column = 0;
            let mut cells = Vec::with_capacity(text.len() + 1);
            for (at, cluster) in text.grapheme_indices(true) {
                cells.push((at as u32, column as u32));
                column += match cluster {
                    "\t" => TAB - column % TAB,
                    "\u{FEFF}" => 0,
                    c if c.starts_with(char::is_control) => 1,
                    c => c.width().clamp(1, 2),
                };
            }
            cells.push((text.len() as u32, column as u32));
            Some(cells)
        };
        let mut layout = LineLayout {
            decoded,
            cells,
            starts: vec![0],
        };
        if let Some(columns) = wrap {
            layout.wrap(columns.max(2));
        }
        layout
    }

    fn wrap(&mut self, columns: usize) {
        if self.width() <= columns {
            return;
        }
        let text = self.decoded.text.as_bytes();
        let count = self.cells.as_ref().map_or(text.len(), |c| c.len() - 1);
        let cell = |i: usize| match &self.cells {
            None => (i, i),
            Some(c) => (c[i].0 as usize, c[i].1 as usize),
        };
        let mut row = 0;
        // The last place in this row where a break looks natural.
        let mut opportunity = None;
        for i in 0..count {
            let at = cell(i).0;
            if i > 0 {
                let before = text[cell(i - 1).0];
                // After a space, and between ideographs.
                if matches!(before, b' ' | b'\t') || (before >= 0xE3 && text[at] >= 0xE3) {
                    opportunity = Some(i);
                }
            }
            if cell(i + 1).1 - cell(row).1 > columns && i > row {
                row = opportunity.filter(|o| *o > row).unwrap_or(i);
                // An early break can leave more than a row behind it.
                if cell(i + 1).1 - cell(row).1 > columns {
                    row = i;
                }
                self.starts.push(cell(row).0 as u32);
                opportunity = None;
            }
        }
    }

    pub fn text(&self) -> &str {
        &self.decoded.text
    }

    pub fn width(&self) -> usize {
        self.column(self.text().len())
    }

    pub fn rows(&self) -> usize {
        self.starts.len()
    }

    pub fn row_range(&self, row: usize) -> Range<usize> {
        let end = self.starts.get(row + 1).map(|e| *e as usize);
        self.starts[row] as usize..end.unwrap_or(self.text().len())
    }

    pub fn row_of(&self, byte: usize) -> usize {
        self.starts.partition_point(|s| *s as usize <= byte) - 1
    }

    /// Column of a byte offset, counted from the start of the line.
    pub fn column(&self, byte: usize) -> usize {
        match &self.cells {
            None => byte,
            Some(c) => {
                c[c.partition_point(|c| (c.0 as usize) < byte)
                    .min(c.len() - 1)]
                .1 as usize
            }
        }
    }

    /// Byte offset closest to a column within a wrapped row.
    pub fn byte_at(&self, row: usize, column: f32) -> usize {
        let range = self.row_range(row);
        let column = column.max(0.) + self.column(range.start) as f32;
        let byte = match &self.cells {
            None => column.round() as usize,
            Some(c) => {
                let i = c.partition_point(|c| c.1 as f32 <= column).max(1) - 1;
                let next = c.get(i + 1).unwrap_or(&c[i]);
                let past_middle = column - c[i].1 as f32 > (next.1 - c[i].1) as f32 / 2.;
                if past_middle {
                    next.0 as usize
                } else {
                    c[i].0 as usize
                }
            }
        };
        // The end of a wrapped row is the start of the next one.
        let last = if row + 1 < self.rows() {
            self.previous(range.end)
        } else {
            range.end
        };
        byte.clamp(range.start, last)
    }

    pub fn previous(&self, byte: usize) -> usize {
        match &self.cells {
            None => byte.saturating_sub(1),
            Some(c) => c[c.partition_point(|c| (c.0 as usize) < byte).max(1) - 1].0 as usize,
        }
    }

    pub fn next(&self, byte: usize) -> usize {
        match &self.cells {
            None => (byte + 1).min(self.text().len()),
            Some(c) => c[c.partition_point(|c| c.0 as usize <= byte).min(c.len() - 1)].0 as usize,
        }
    }

    /// What to draw of a wrapped row between two columns of that row.
    pub fn spans(&self, row: usize, columns: Range<usize>) -> Vec<Span> {
        let range = self.row_range(row);
        let Some(cells) = &self.cells else {
            let start = (range.start + columns.start).min(range.end);
            let end = (range.start + columns.end).min(range.end);
            return vec![Span {
                column: start - range.start,
                text: self.text()[start..end].to_owned(),
                advance: Some(1),
            }];
        };
        let first = cells.partition_point(|c| (c.0 as usize) < range.start);
        let origin = cells[first].1 as usize;
        let skip = cells.partition_point(|c| (c.1 as usize) <= origin + columns.start);
        let mut out: Vec<Span> = Vec::new();
        for i in skip.saturating_sub(1).max(first)..cells.len() - 1 {
            let (at, column) = (cells[i].0 as usize, cells[i].1 as usize - origin);
            if at >= range.end || column >= columns.end {
                break;
            }
            let cluster = &self.text()[at..cells[i + 1].0 as usize];
            let width = cells[i + 1].1 as usize - cells[i].1 as usize;
            let mut chars = cluster.chars();
            let ch = chars.next().unwrap();
            if ch == '\t' || width == 0 {
                continue;
            }
            let single = chars.next().is_none();
            let shown = match ch {
                '\x7F' => '\u{2421}',
                c if (c as u32) < 0x20 => char::from_u32(0x2400 + c as u32).unwrap(),
                c => c,
            };
            // Only plain text and ideographs are sure to have regular advances.
            let advance = (single && shown == ch && (ch.is_ascii() || width == 2)).then_some(width);
            match out.last_mut() {
                Some(last)
                    if advance.is_some()
                        && last.advance == advance
                        && last.column + last.text.chars().count() * width == column =>
                {
                    last.text.push(ch)
                }
                _ => out.push(Span {
                    column,
                    text: if single {
                        shown.to_string()
                    } else {
                        cluster.to_owned()
                    },
                    advance,
                }),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str, columns: usize) -> Vec<String> {
        let l = LineLayout::new(text.as_bytes(), Codec::Utf8, Some(columns));
        (0..l.rows())
            .map(|r| l.text()[l.row_range(r)].to_owned())
            .collect()
    }

    #[test]
    fn wraps_at_words_and_inside_long_ones() {
        assert_eq!(rows("hello big world\r\n", 10), ["hello big ", "world"]);
        assert_eq!(rows("abcdefghijkl", 5), ["abcde", "fghij", "kl"]);
        assert_eq!(rows("ab abcdefghijkl", 5), ["ab ", "abcde", "fghij", "kl"]);
        assert_eq!(rows("가나다라마", 5), ["가나", "다라", "마"]);
        assert_eq!(rows("", 5), [""]);
    }

    #[test]
    fn wrapped_rows_always_fit() {
        for text in [
            "a\tb c가 나다\tx yyyyyyyyy zz",
            "x 가가가가가가가 y",
            "a b c d e f g h i j",
        ] {
            for columns in 2..20 {
                let l = LineLayout::new(text.as_bytes(), Codec::Utf8, Some(columns));
                let mut joined = String::new();
                for r in 0..l.rows() {
                    let range = l.row_range(r);
                    let width = l.column(range.end) - l.column(range.start);
                    assert!(width <= columns.max(TAB), "{text:?} {columns} {r}");
                    joined.push_str(&l.text()[range]);
                }
                assert_eq!(joined, text);
            }
        }
    }

    #[test]
    fn columns_and_bytes_agree() {
        let l = LineLayout::new("a\t한b".as_bytes(), Codec::Utf8, None);
        assert_eq!([0, 1, 2, 5, 6].map(|b| l.column(b)), [0, 1, 4, 6, 7]);
        assert_eq!(
            [0., 1.2, 3.9, 4.9, 5.1, 9.].map(|c| l.byte_at(0, c)),
            [0, 1, 2, 2, 5, 6]
        );
        assert_eq!(
            (l.next(2), l.previous(5), l.previous(0), l.next(6)),
            (5, 2, 0, 6)
        );
        let spans = l.spans(0, 0..80);
        assert_eq!(spans.len(), 3);
        assert_eq!((spans[1].column, spans[1].advance), (4, Some(2)));
        // Scrolled so far that the wide character is only half visible.
        assert_eq!(l.spans(0, 5..80)[0].text, "한");
    }
}
