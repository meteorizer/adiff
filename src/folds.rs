//! What is on the screen when only differences are shown: the rows of all
//! hunks, with each run of equal rows between them folded into a single one.

use std::ops::Range;

use crate::diff::Alignment;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Slot {
    /// A row of the alignment.
    Row(usize),
    /// Rows that are hidden here.
    Fold(Range<usize>),
}

struct Shown {
    /// Where the first of the rows is on the screen.
    at: usize,
    rows: Range<usize>,
}

pub struct Folds {
    shown: Vec<Shown>,
    /// Rows of the alignment that hold real lines.
    body: usize,
    count: usize,
}

impl Folds {
    /// `pinned` is a row to show even if it is equal on both sides, so that a
    /// line does not vanish while it is being typed in.
    pub fn new(map: &Alignment, mut pinned: Option<usize>) -> Folds {
        let mut folds = Folds {
            shown: Vec::with_capacity(map.hunks().len() + 1),
            body: map.body(),
            count: 0,
        };
        for hunk in 0..map.hunks().len() {
            let rows = map.hunk_rows(hunk);
            if let Some(row) = pinned.take_if(|p| *p < rows.end)
                && row < rows.start
            {
                folds.show(row..row + 1);
            }
            folds.show(rows);
        }
        if let Some(row) = pinned {
            folds.show(row..row + 1);
        }
        folds.count += (folds.end() < folds.body) as usize;
        folds
    }

    fn end(&self) -> usize {
        self.shown.last().map_or(0, |s| s.rows.end)
    }

    fn show(&mut self, rows: Range<usize>) {
        self.count += (rows.start > self.end()) as usize;
        let at = self.count;
        self.count += rows.len();
        self.shown.push(Shown { at, rows });
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn slot(&self, at: usize) -> Slot {
        let next = self.shown.partition_point(|s| s.at <= at);
        let mut from = 0;
        if let Some(i) = next.checked_sub(1) {
            let shown = &self.shown[i];
            if at - shown.at < shown.rows.len() {
                return Slot::Row(shown.rows.start + at - shown.at);
            }
            from = shown.rows.end;
        }
        let to = self.shown.get(next).map_or(self.body, |s| s.rows.start);
        Slot::Fold(from..to.max(from))
    }

    /// Where a row is on the screen, or the fold that hides it.
    pub fn position(&self, row: usize) -> usize {
        let next = self.shown.partition_point(|s| s.rows.start <= row);
        let at = match next.checked_sub(1).map(|i| &self.shown[i]) {
            None => 0,
            Some(s) => s.at + (row - s.rows.start).min(s.rows.len()),
        };
        at.min(self.count.saturating_sub(1))
    }

    pub fn hides(&self, row: usize) -> bool {
        let next = self.shown.partition_point(|s| s.rows.start <= row);
        next == 0 || row >= self.shown[next - 1].rows.end
    }

    /// The line of a side shown closest to a hidden row, before it if `back`.
    /// Looks the other way if there is none.
    pub fn nearest_line(
        &self,
        map: &Alignment,
        side: usize,
        row: usize,
        back: bool,
    ) -> Option<usize> {
        let lines = |shown: &Shown| {
            let first = map.row(shown.rows.start);
            match first.hunk {
                Some(h) => Some(map.hunks()[h].lines(side)).filter(|l| !l.is_empty()),
                None => first.lines[side].map(|l| l..l + 1),
            }
        };
        let (before, after) = self
            .shown
            .split_at(self.shown.partition_point(|s| s.rows.start <= row));
        let before = || before.iter().rev().find_map(lines).map(|l| l.end - 1);
        let after = || after.iter().find_map(lines).map(|l| l.start);
        if back {
            before().or_else(after)
        } else {
            after().or_else(before)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{diff::Hunk, doc::Document, text::Codec};

    #[test]
    fn matches_a_plain_list_of_rows() {
        let doc = |lines: usize| Document::from_bytes("x\n".repeat(lines).as_bytes(), Codec::Utf8);
        let cases = [
            (vec![], 5, 5),
            (vec![Hunk::new(0..5, 0..3)], 5, 3),
            (vec![Hunk::new(0..1, 0..1), Hunk::new(4..4, 4..7)], 9, 12),
            (vec![Hunk::new(2..4, 2..3), Hunk::new(7..9, 6..6)], 9, 6),
        ];
        for (hunks, a, b) in cases {
            let docs = [&doc(a), &doc(b)];
            let map = Alignment::new(hunks, docs);
            for pinned in std::iter::once(None).chain((0..map.row_count()).map(Some)) {
                let folds = Folds::new(&map, pinned);
                let mut expected: Vec<Slot> = Vec::new();
                for row in 0..map.row_count() {
                    let shown = map.row(row).hunk.is_some() || pinned == Some(row);
                    assert_eq!(folds.hides(row), !shown);
                    match expected.last_mut() {
                        _ if shown => expected.push(Slot::Row(row)),
                        // The empty line after the last line break is no line.
                        _ if row >= map.body() => {}
                        Some(Slot::Fold(rows)) => rows.end = row + 1,
                        _ => expected.push(Slot::Fold(row..row + 1)),
                    }
                    if row < map.body() || shown {
                        assert_eq!(folds.position(row), expected.len() - 1);
                    }
                }
                let slots: Vec<_> = (0..folds.count()).map(|at| folds.slot(at)).collect();
                assert_eq!(slots, expected, "pinned {pinned:?}");
            }
        }
    }
}
