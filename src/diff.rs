//! Two-level line diff, and the alignment of both files that results from it.
//!
//! First the files' content-defined blocks are compared by hash, which skips
//! everything that is identical. Only the gaps that remain are compared line by
//! line, in parallel and in windows of bounded size.

use std::{
    collections::{HashMap, HashSet},
    hash::{BuildHasherDefault, Hasher},
    ops::Range,
    sync::atomic::Ordering::Relaxed,
};

use anyhow::Result;
use imara_diff::{Algorithm, Diff, InternedInput};
use rayon::prelude::*;
use xxhash_rust::xxh3::{xxh3_64, xxh3_64_with_seed};

use crate::{
    doc::{Change, Document},
    load::Progress,
    pair::{self, Joint, Joints},
    text::{self, Codec},
};

/// Lines per side that are diffed at once. Bounds memory for huge gaps.
const WINDOW: usize = 1 << 18;
/// Unchanged lines around an edit that take part in the diff after it.
const CONTEXT: usize = 32;
/// Beyond this an edit does not re-diff the surrounding hunk.
const LOCAL_LIMIT: usize = 40_000;

pub fn chain(hash: u64, line: u64) -> u64 {
    (hash.rotate_left(23) ^ line).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// Differences that do not count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ignore {
    /// CRLF or LF.
    pub eol: bool,
    /// Any white space, line endings included.
    pub spaces: bool,
}

impl Ignore {
    pub fn line_ends(self) -> bool {
        self.eol || self.spaces
    }
}

pub struct LineHasher {
    codec: Codec,
    ignore: Ignore,
    scratch: Vec<u8>,
}

impl LineHasher {
    pub fn new(codec: Codec, ignore: Ignore) -> Self {
        LineHasher {
            codec,
            ignore,
            scratch: Vec::new(),
        }
    }

    /// The hash that decides equality, and one that ignores indentation and
    /// line ends, which block boundaries are derived from.
    pub fn hash(&mut self, line: &[u8]) -> (u64, u64) {
        if self.codec != Codec::Utf8 && !line.is_ascii() {
            // Compare text, not bytes, when the two files' encodings differ.
            let encoding = match self.codec {
                Codec::EucKr => encoding_rs::EUC_KR,
                _ => encoding_rs::WINDOWS_1252,
            };
            let (text, broken) = encoding.decode_without_bom_handling(line);
            if !broken {
                return self.hash_utf8(text.as_bytes());
            }
        }
        self.hash_utf8(line)
    }

    fn hash_utf8(&mut self, line: &[u8]) -> (u64, u64) {
        let rest = line.trim_ascii_start();
        let lead = &line[..line.len() - rest.len()];
        let core = rest.trim_ascii_end();
        let trail = &rest[core.len()..];
        let core_hash = xxh3_64(core);
        if self.ignore.spaces {
            if !core.iter().any(u8::is_ascii_whitespace) {
                return (core_hash, core_hash);
            }
            self.scratch.clear();
            self.scratch
                .extend(core.iter().filter(|b| !b.is_ascii_whitespace()));
            return (xxh3_64(&self.scratch), core_hash);
        }
        // The line break of a blank line is part of its leading white space.
        let (mut lead, mut trail) = (lead, trail);
        let end = if core.is_empty() {
            &mut lead
        } else {
            &mut trail
        };
        if self.ignore.eol
            && let Some(spaces) = end.strip_suffix(b"\r\n")
        {
            self.scratch.clear();
            self.scratch.extend_from_slice(spaces);
            self.scratch.push(b'\n');
            *end = &self.scratch;
        }
        let mut hash = core_hash;
        if !lead.is_empty() {
            hash ^= xxh3_64_with_seed(lead, 1);
        }
        if trail != b"\n" {
            hash ^= xxh3_64_with_seed(trail, 2).rotate_left(1);
        }
        (hash, core_hash)
    }
}

/// Lines `a` of the left file are replaced by lines `b` of the right one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hunk {
    start: [u32; 2],
    end: [u32; 2],
}

impl Hunk {
    pub fn new(a: Range<usize>, b: Range<usize>) -> Hunk {
        Hunk {
            start: [a.start as u32, b.start as u32],
            end: [a.end as u32, b.end as u32],
        }
    }

    pub fn lines(&self, side: usize) -> Range<usize> {
        self.start[side] as usize..self.end[side] as usize
    }

    pub fn height(&self) -> usize {
        self.lines(0).len().max(self.lines(1).len())
    }
}

/// Hashes the blocks of a document as they are now.
fn hash_blocks(doc: &Document, ignore: Ignore, progress: &Progress) -> Result<Vec<u64>> {
    doc.blocks()
        .par_iter()
        .with_min_len(16)
        .map_init(
            || LineHasher::new(doc.codec, ignore),
            |hasher, block| {
                progress.check()?;
                let bytes = block.piece.bytes();
                progress.done.fetch_add(bytes.len() as u64, Relaxed);
                Ok(text::lines(bytes, doc.codec).fold(0, |h, l| chain(h, hasher.hash(l).0)))
            },
        )
        .collect()
}

/// Compares two documents. `known` are the block hashes from indexing, which
/// can be passed on while a document is unedited and whitespace matters.
pub fn compare(
    docs: [&Document; 2],
    known: [Option<Vec<u64>>; 2],
    ignore: Ignore,
    progress: &Progress,
) -> Result<Vec<Hunk>> {
    let [known_a, known_b] = known;
    let hashes = |doc, known: Option<Vec<u64>>| match known {
        Some(h) if ignore == Ignore::default() => Ok(h),
        _ => hash_blocks(doc, ignore, progress),
    };
    let a = hashes(docs[0], known_a)?;
    let b = hashes(docs[1], known_b)?;

    let first_line = |doc: &Document| {
        let mut starts = Vec::with_capacity(doc.blocks().len() + 1);
        starts.push(0);
        for block in doc.blocks() {
            starts.push(starts.last().unwrap() + block.lines as usize);
        }
        starts
    };
    let starts = [first_line(docs[0]), first_line(docs[1])];
    let gaps = diff_tokens(&a, &b);
    let hunks: Vec<Vec<Hunk>> = gaps
        .into_par_iter()
        .map(|gap| {
            let line = |side: usize| {
                let blocks = gap.lines(side);
                starts[side][blocks.start]..starts[side][blocks.end]
            };
            diff_lines(docs, [line(0), line(1)], ignore, progress)
        })
        .collect::<Result<_>>()?;
    Ok(join(hunks.into_iter().flatten()))
}

/// Merges hunks that touch each other.
fn join(hunks: impl Iterator<Item = Hunk>) -> Vec<Hunk> {
    let mut out: Vec<Hunk> = Vec::new();
    for hunk in hunks {
        match out.last_mut() {
            Some(last) if last.end == hunk.start => last.end = hunk.end,
            _ => out.push(hunk),
        }
    }
    out
}

fn diff_tokens(a: &[u64], b: &[u64]) -> Vec<Hunk> {
    let mut out = Vec::new();
    diff_range(a, b, [0, 0], true, &mut out);
    join(out.into_iter())
}

/// Appends the hunks between `a` and `b`, which start at `base`.
///
/// Histogram diff gives the most readable result but takes quadratic time when
/// changes are spread all over a long input. So long inputs are first cut at
/// lines that occur exactly once on both sides (as patience diff does).
fn diff_range(a: &[u64], b: &[u64], base: [usize; 2], anchor: bool, out: &mut Vec<Hunk>) {
    const DIRECT: usize = 1 << 10;
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[prefix..], &b[prefix..]);
    let suffix = (a.iter().rev())
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a, b) = (&a[..a.len() - suffix], &b[..b.len() - suffix]);
    let base = base.map(|n| n + prefix);
    let hunk = |x: Range<usize>, y: Range<usize>| {
        Hunk::new(
            base[0] + x.start..base[0] + x.end,
            base[1] + y.start..base[1] + y.end,
        )
    };
    if a.is_empty() || b.is_empty() {
        if a.len() + b.len() > 0 {
            out.push(hunk(0..a.len(), 0..b.len()));
        }
        return;
    }
    let long = a.len() + b.len() > DIRECT;
    if long && anchor {
        let anchors = unique_anchors(a, b);
        let (mut i, mut j) = (0, 0);
        for (x, y) in anchors {
            // Already covered by the run of equal lines after the last anchor.
            if x < i || y < j {
                continue;
            }
            diff_range(&a[i..x], &b[j..y], [base[0] + i, base[1] + j], false, out);
            let run = a[x..].iter().zip(&b[y..]).take_while(|(p, q)| p == q);
            let run = run.count();
            (i, j) = (x + run, y + run);
        }
        diff_range(&a[i..], &b[j..], [base[0] + i, base[1] + j], false, out);
        return;
    }
    if long {
        // Lines the other side does not have at all cannot match; leaving them
        // out makes the common case of entirely new text trivial.
        let present = |of: &[u64], other: &[u64]| -> Vec<usize> {
            let other: HashSet<u64, BuildHasherDefault<Identity>> = other.iter().copied().collect();
            (0..of.len()).filter(|i| other.contains(&of[*i])).collect()
        };
        let (at_a, at_b) = (present(a, b), present(b, a));
        let pick = |of: &[u64], at: &[usize]| -> Vec<u64> { at.iter().map(|i| of[*i]).collect() };
        // Equal pairs lie between the edits; everything between pairs differs.
        let (mut i, mut j) = (0, 0);
        let mut pairs_until = |p: &mut [usize; 2], x: usize| {
            while p[0] < x {
                let (next_i, next_j) = (at_a[p[0]], at_b[p[1]]);
                if next_i > i || next_j > j {
                    out.push(hunk(i..next_i, j..next_j));
                }
                (i, j) = (next_i + 1, next_j + 1);
                *p = [p[0] + 1, p[1] + 1];
            }
        };
        let mut p = [0, 0];
        bounded_myers(&pick(a, &at_a), &pick(b, &at_b), |x, y| {
            pairs_until(&mut p, x.start);
            p = [x.end, y.end];
        });
        pairs_until(&mut p, at_a.len());
        if i < a.len() || j < b.len() {
            out.push(hunk(i..a.len(), j..b.len()));
        }
        return;
    }
    let mut input = InternedInput::default();
    input.reserve(a.len() as u32, b.len() as u32);
    input.update_before(a.iter().copied());
    input.update_after(b.iter().copied());
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_no_heuristic(&input);
    let at = |r: Range<u32>| r.start as usize..r.end as usize;
    out.extend(diff.hunks().map(|h| hunk(at(h.before), at(h.after))));
}

/// Myers' greedy diff, for long inputs without unique lines. After `STEPS` edits
/// it settles for the path that got furthest and starts over from there, which
/// bounds the time to `STEPS` times the input length.
fn bounded_myers(a: &[u64], b: &[u64], mut emit: impl FnMut(Range<usize>, Range<usize>)) {
    const STEPS: usize = 256;
    const UNREACHED: i64 = -(1 << 40);
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let (a, b) = (&a[i..], &b[j..]);
        let (n, m) = (a.len() as i64, b.len() as i64);
        // Entry `d + 1 + k` of `reach[d]`: how far along `a` diagonal `k` (the
        // distance between the positions in `a` and `b`) is reached in `d` edits.
        let mut reach: Vec<Vec<i64>> = Vec::new();
        let step = |previous: &[i64], d: i64, k: i64| {
            let at = |k: i64| previous.get((d + k) as usize).copied().unwrap_or(UNREACHED);
            let insert = Some(at(k + 1)).filter(|x| *x >= 0 && x - k <= m);
            let delete = Some(at(k - 1) + 1).filter(|x| *x > 0 && *x <= n);
            match (insert, delete) {
                (Some(x), Some(y)) if y > x => Some((y, false)),
                (Some(x), _) => Some((x, true)),
                (None, y) => y.map(|y| (y, false)),
            }
        };
        let mut goal = None;
        for d in 0..=STEPS as i64 {
            let mut row = vec![UNREACHED; 2 * d as usize + 3];
            for k in (-d..=d).step_by(2) {
                let start = match reach.last() {
                    None => Some(0),
                    Some(previous) => step(previous, d, k).map(|s| s.0),
                };
                let Some(x) = start else {
                    continue;
                };
                let run = a[x as usize..].iter().zip(&b[(x - k) as usize..]);
                let x = x + run.take_while(|(p, q)| p == q).count() as i64;
                row[(d + 1 + k) as usize] = x;
                if x == n && x - k == m {
                    goal = Some(k);
                }
            }
            reach.push(row);
            if goal.is_some() {
                break;
            }
        }
        let last = reach.len() as i64 - 1;
        let mut k = goal.unwrap_or_else(|| {
            (-last..=last)
                .step_by(2)
                .max_by_key(|k| 2 * reach[last as usize][(last + 1 + k) as usize] - k)
                .unwrap()
        });
        let x = reach[last as usize][(last + 1 + k) as usize];
        let end = (x as usize, (x - k) as usize);
        let mut edits = Vec::new();
        for d in (1..=last).rev() {
            let (x, inserted) = step(&reach[d as usize - 1], d, k).unwrap();
            let (x, y) = (i + x as usize, j + (x - k) as usize);
            if inserted {
                edits.push((x..x, y - 1..y));
                k += 1;
            } else {
                edits.push((x - 1..x, y..y));
                k -= 1;
            }
        }
        edits.into_iter().rev().for_each(|(x, y)| emit(x, y));
        (i, j) = (i + end.0, j + end.1);
    }
}

/// The longest increasing chain of lines that are unique in both inputs.
fn unique_anchors(a: &[u64], b: &[u64]) -> Vec<(usize, usize)> {
    #[derive(Default)]
    struct Seen {
        count: [u32; 2],
        at: [u32; 2],
    }
    let mut seen: HashMap<u64, Seen, BuildHasherDefault<Identity>> =
        HashMap::with_capacity_and_hasher(a.len().max(b.len()), Default::default());
    for (side, lines) in [a, b].into_iter().enumerate() {
        for (i, hash) in lines.iter().enumerate() {
            let s = seen.entry(*hash).or_default();
            s.count[side] += 1;
            s.at[side] = i as u32;
        }
    }
    let pairs: Vec<(u32, u32)> = a
        .iter()
        .filter_map(|h| seen.get(h).filter(|s| s.count == [1, 1]))
        .map(|s| (s.at[0], s.at[1]))
        .collect();

    // Patience sorting: `piles[k]` ends the best chain of length k + 1.
    let mut piles: Vec<u32> = Vec::new();
    let mut previous = vec![u32::MAX; pairs.len()];
    for (i, pair) in pairs.iter().enumerate() {
        let k = piles.partition_point(|p| pairs[*p as usize].1 < pair.1);
        if k > 0 {
            previous[i] = piles[k - 1];
        }
        if k == piles.len() {
            piles.push(i as u32);
        } else {
            piles[k] = i as u32;
        }
    }
    let mut chain = Vec::with_capacity(piles.len());
    let mut at = piles.last().copied().unwrap_or(u32::MAX);
    while at != u32::MAX {
        let (x, y) = pairs[at as usize];
        chain.push((x as usize, y as usize));
        at = previous[at as usize];
    }
    chain.reverse();
    chain
}

/// The keys are hashes already.
#[derive(Default)]
struct Identity(u64);

impl Hasher for Identity {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("only used for u64 keys")
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

pub(crate) fn diff_lines(
    docs: [&Document; 2],
    lines: [Range<usize>; 2],
    ignore: Ignore,
    progress: &Progress,
) -> Result<Vec<Hunk>> {
    let [a, b] = lines;
    if a.is_empty() || b.is_empty() {
        return Ok(if a.is_empty() && b.is_empty() {
            Vec::new()
        } else {
            vec![Hunk::new(a, b)]
        });
    }
    let hashes = |doc: &Document, range: Range<usize>| {
        let mut hasher = LineHasher::new(doc.codec, ignore);
        let mut out = Vec::with_capacity(range.len());
        doc.for_lines(range, |_, l| out.push(hasher.hash(l).0));
        out
    };

    let mut out = Vec::new();
    let (mut i, mut j) = (a.start, b.start);
    // Windows slide: whatever is still unmatched at the end of one is looked at
    // again in the next, so an insertion may be anywhere up to a window long.
    while i < a.end || j < b.end {
        progress.check()?;
        let (wa, wb) = (i..a.end.min(i + WINDOW), j..b.end.min(j + WINDOW));
        let (ha, hb) = rayon::join(
            || hashes(docs[0], wa.clone()),
            || hashes(docs[1], wb.clone()),
        );
        let mut hunks = diff_tokens(&ha, &hb);
        let (mut next_i, mut next_j) = (wa.end, wb.end);
        let finished = wa.end == a.end && wb.end == b.end;
        if !finished
            && let Some(last) = hunks.last().copied()
            && last.end == [ha.len() as u32, hb.len() as u32]
        {
            let consumed = last.start[0] + last.start[1];
            if consumed as usize >= WINDOW / 4 {
                hunks.pop();
                next_i = i + last.start[0] as usize;
                next_j = j + last.start[1] as usize;
            }
        }
        out.extend(hunks.into_iter().map(|h| {
            let (x, y) = (h.lines(0), h.lines(1));
            Hunk::new(i + x.start..i + x.end, j + y.start..j + y.end)
        }));
        (i, j) = (next_i, next_j);
    }
    Ok(join(out.into_iter()))
}

/// What a display row shows: the line on each side, if any, and the hunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub lines: [Option<usize>; 2],
    pub hunk: Option<usize>,
}

/// The side-by-side alignment: rows are lines of either file, padded so that
/// equal lines share a row.
#[derive(Default, Clone)]
pub struct Alignment {
    hunks: Vec<Hunk>,
    /// Which lines of each hunk share a row.
    joints: Vec<Joints>,
    /// Hunks that were too large to compare again after an edit. They may
    /// contain equal lines until `settle` is called.
    rough: Vec<bool>,
    /// Row at which each hunk starts.
    rows: Vec<usize>,
    lines: [usize; 2],
    blank: [bool; 2],
}

impl Alignment {
    pub fn new(hunks: Vec<Hunk>, docs: [&Document; 2]) -> Alignment {
        let mut map = Alignment {
            rows: Vec::with_capacity(hunks.len()),
            joints: hunks.par_iter().map(|h| pair::joints(docs, h)).collect(),
            rough: vec![false; hunks.len()],
            hunks,
            ..Default::default()
        };
        map.measure(docs);
        map.fill_rows(0);
        map
    }

    fn measure(&mut self, docs: [&Document; 2]) {
        self.lines = docs.map(|d| d.line_count());
        self.blank = docs.map(|d| d.has_final_blank());
    }

    fn fill_rows(&mut self, from: usize) {
        self.rows.truncate(from);
        for i in from..self.hunks.len() {
            let start = self.hunks[i].start;
            let row = match i.checked_sub(1) {
                None => start[0] as usize,
                Some(p) => {
                    let prev = &self.hunks[p];
                    self.rows[p] + self.height(p) + (start[0] - prev.end[0]) as usize
                }
            };
            self.rows.push(row);
        }
    }

    fn height(&self, hunk: usize) -> usize {
        let h = &self.hunks[hunk];
        let last = self.joints[hunk].last().copied().unwrap_or_default();
        let rest = |s: usize| h.lines(s).len() - last.lines[s] as usize;
        last.row as usize + rest(0).max(rest(1))
    }

    /// The part of a hunk's rows in which both sides run in parallel: where it
    /// starts and the lines at which the next one does, relative to the hunk.
    fn stretch(&self, hunk: usize, starts_before: impl Fn(&Joint) -> bool) -> (Joint, [usize; 2]) {
        let joints = &self.joints[hunk];
        let next = joints.partition_point(starts_before);
        let start = next.checked_sub(1).map_or(Joint::default(), |i| joints[i]);
        let end = match joints.get(next) {
            Some(joint) => joint.lines.map(|l| l as usize),
            None => [0, 1].map(|s| self.hunks[hunk].lines(s).len()),
        };
        (start, end)
    }

    /// The alignment with left and right exchanged.
    pub fn swapped(mut self) -> Alignment {
        for hunk in &mut self.hunks {
            hunk.start.swap(0, 1);
            hunk.end.swap(0, 1);
        }
        for joint in self.joints.iter_mut().flatten() {
            joint.lines.swap(0, 1);
        }
        self.lines.swap(0, 1);
        self.blank.swap(0, 1);
        self
    }

    pub fn hunks(&self) -> &[Hunk] {
        &self.hunks
    }

    pub fn hunk_rows(&self, hunk: usize) -> Range<usize> {
        self.rows[hunk]..self.rows[hunk] + self.height(hunk)
    }

    /// Rows that hold real lines.
    pub fn body(&self) -> usize {
        match self.hunks.last() {
            None => self.lines[0],
            Some(h) => {
                let last = self.rows.len() - 1;
                self.rows[last] + self.height(last) + self.lines[0] - h.end[0] as usize
            }
        }
    }

    pub fn row_count(&self) -> usize {
        self.body() + (self.blank[0] || self.blank[1]) as usize
    }

    /// Index of the last hunk starting at or before `row`.
    fn hunk_before(&self, row: usize) -> Option<usize> {
        self.rows.partition_point(|r| *r <= row).checked_sub(1)
    }

    pub fn row(&self, row: usize) -> Row {
        if row >= self.body() {
            let blank = |s: usize| self.blank[s].then_some(self.lines[s]);
            return Row {
                lines: [blank(0), blank(1)],
                hunk: None,
            };
        }
        let Some(i) = self.hunk_before(row) else {
            return Row {
                lines: [Some(row), Some(row)],
                hunk: None,
            };
        };
        let hunk = &self.hunks[i];
        let offset = row - self.rows[i];
        let height = self.height(i);
        if offset < height {
            let (start, end) = self.stretch(i, |j| j.row as usize <= offset);
            let line = |s: usize| {
                let line = start.lines[s] as usize + offset - start.row as usize;
                (line < end[s]).then_some(hunk.start[s] as usize + line)
            };
            Row {
                lines: [line(0), line(1)],
                hunk: Some(i),
            }
        } else {
            let after = offset - height;
            Row {
                lines: [0, 1].map(|s| Some(hunk.end[s] as usize + after)),
                hunk: None,
            }
        }
    }

    pub fn row_of(&self, side: usize, line: usize) -> usize {
        if line >= self.lines[side] {
            return self.body();
        }
        let i = self
            .hunks
            .partition_point(|h| h.start[side] as usize <= line);
        let Some(i) = i.checked_sub(1) else {
            return line;
        };
        let hunk = &self.hunks[i];
        if line < hunk.end[side] as usize {
            let line = line - hunk.start[side] as usize;
            let (start, _) = self.stretch(i, |j| j.lines[side] as usize <= line);
            self.rows[i] + start.row as usize + line - start.lines[side] as usize
        } else {
            self.rows[i] + self.height(i) + line - hunk.end[side] as usize
        }
    }

    /// The line at a row, or the next one if there is only padding.
    pub fn line_from(&self, side: usize, row: usize) -> usize {
        let at = self.row(row);
        match (at.lines[side], at.hunk) {
            (Some(line), _) => line,
            (None, Some(i)) => {
                let offset = row - self.rows[i];
                let (_, end) = self.stretch(i, |j| j.row as usize <= offset);
                self.hunks[i].start[side] as usize + end[side]
            }
            (None, None) => self.lines[side],
        }
    }

    /// Hunk that starts after `row`, or the last one ending at or before it.
    pub fn next_hunk(&self, row: usize) -> Option<usize> {
        let i = self.rows.partition_point(|r| *r <= row);
        (i < self.hunks.len()).then_some(i)
    }

    pub fn previous_hunk(&self, row: usize) -> Option<usize> {
        self.rows.partition_point(|r| *r < row).checked_sub(1)
    }

    /// Updates the alignment after an edit by comparing only its surroundings.
    pub fn apply(&mut self, side: usize, change: Change, docs: [&Document; 2], ignore: Ignore) {
        let other = 1 - side;
        let delta = change.new as i64 - change.old as i64;
        let mut region = self.region(side, change, CONTEXT);
        let size = |r: &(Range<usize>, [Range<usize>; 2])| r.1[0].len() + r.1[1].len();
        if size(&region) + change.new > LOCAL_LIMIT {
            region = self.region(side, change, 0);
        }
        let coarse = size(&region) + change.new > LOCAL_LIMIT;
        let (touched, mut lines) = region;
        // Too many lines to pair again, but the old pairs are still good.
        let kept = (coarse && touched.len() == 1)
            .then(|| (&self.hunks[touched.start], &self.joints[touched.start]))
            .filter(|(h, _)| [h.lines(0), h.lines(1)] == lines)
            .map(|(h, joints)| {
                let start = change.start - h.start[side] as usize;
                let opposite = h.lines(other).len();
                pair::shift(joints, side, Change { start, ..change }, opposite)
            });
        lines[side].end = lines[side].end.wrapping_add_signed(delta as isize);

        let new = if coarse {
            let hunk = Hunk::new(lines[0].clone(), lines[1].clone());
            if hunk.height() > 0 {
                vec![hunk]
            } else {
                vec![]
            }
        } else {
            diff_lines(docs, lines, ignore, &Progress::default()).expect("only cancellation fails")
        };
        let first = touched.start;
        let rest = first + new.len();
        let joints: Vec<Joints> = match kept {
            Some(kept) if !new.is_empty() => vec![kept],
            _ if coarse => vec![Joints::default(); new.len()],
            _ => new.par_iter().map(|h| pair::joints(docs, h)).collect(),
        };
        self.joints.splice(touched.clone(), joints);
        self.rough.splice(touched.clone(), vec![coarse; new.len()]);
        self.hunks.splice(touched, new);
        for hunk in &mut self.hunks[rest..] {
            hunk.start[side] = (hunk.start[side] as i64 + delta) as u32;
            hunk.end[side] = (hunk.end[side] as i64 + delta) as u32;
        }
        debug_assert!(
            self.hunks
                .windows(2)
                .all(|w| w[0].end[other] <= w[1].start[other])
        );
        self.measure(docs);
        self.fill_rows(first);
    }

    /// Updates the alignment after the lines of a hunk were replaced by exact
    /// copies of the other side's. Returns false, having done nothing, if the
    /// change was not that.
    pub fn resolve(
        &mut self,
        hunk: usize,
        side: usize,
        change: Change,
        docs: [&Document; 2],
    ) -> bool {
        let (own, copied) = (
            self.hunks[hunk].lines(side),
            self.hunks[hunk].lines(1 - side).len(),
        );
        if (change.start, change.old, change.new) != (own.start, own.len(), copied) {
            return false;
        }
        self.hunks.remove(hunk);
        self.joints.remove(hunk);
        self.rough.remove(hunk);
        let delta = change.new as i64 - change.old as i64;
        for hunk in &mut self.hunks[hunk..] {
            hunk.start[side] = (hunk.start[side] as i64 + delta) as u32;
            hunk.end[side] = (hunk.end[side] as i64 + delta) as u32;
        }
        self.measure(docs);
        self.fill_rows(hunk);
        true
    }

    pub fn has_rough(&self) -> bool {
        self.rough.contains(&true)
    }

    /// Hunks that `examine` has to look at.
    pub fn rough(&self) -> Vec<(usize, Hunk)> {
        let rough = self.rough.iter().enumerate().filter(|(_, r)| **r);
        rough.map(|(i, _)| (i, self.hunks[i])).collect()
    }

    /// Puts what `examine` found in place of the rough hunks, given in order.
    pub fn settle(&mut self, found: Vec<(usize, Examined)>) {
        let Some(first) = found.first().map(|f| f.0) else {
            return;
        };
        for (i, new) in found.into_iter().rev() {
            self.rough.splice(i..i + 1, vec![false; new.hunks.len()]);
            self.joints.splice(i..i + 1, new.joints);
            self.hunks.splice(i..i + 1, new.hunks);
        }
        self.fill_rows(first);
    }

    /// The hunks near a change and the aligned line ranges covering them all.
    fn region(
        &self,
        side: usize,
        change: Change,
        context: usize,
    ) -> (Range<usize>, [Range<usize>; 2]) {
        let other = 1 - side;
        let mut from = change.start.saturating_sub(context);
        let mut to = (change.start + change.old + context).min(self.lines[side]);
        let first = self
            .hunks
            .partition_point(|h| (h.end[side] as usize) < from);
        let last = self
            .hunks
            .partition_point(|h| h.start[side] as usize <= to)
            .max(first);
        if first < last {
            from = from.min(self.hunks[first].start[side] as usize);
            to = to.max(self.hunks[last - 1].end[side] as usize);
        }
        // Outside of the touched hunks the two sides run in parallel.
        let shift = |line: usize, hunks_before: usize| match hunks_before.checked_sub(1) {
            None => line,
            Some(i) => {
                let end = self.hunks[i].end;
                line - end[side] as usize + end[other] as usize
            }
        };
        let opposite = shift(from, first)..shift(to, last);
        let mut lines = [from..to, opposite];
        if side == 1 {
            lines.swap(0, 1);
        }
        (first..last, lines)
    }
}

/// What is really different within a rough hunk.
pub struct Examined {
    hunks: Vec<Hunk>,
    joints: Vec<Joints>,
}

/// Compares the lines of a rough hunk. May take long, unlike an edit.
pub fn examine(
    docs: [&Document; 2],
    hunk: &Hunk,
    ignore: Ignore,
    progress: &Progress,
) -> Result<Examined> {
    let hunks = diff_lines(docs, [hunk.lines(0), hunk.lines(1)], ignore, progress)?;
    let joints = hunks.par_iter().map(|h| pair::joints(docs, h)).collect();
    Ok(Examined { hunks, joints })
}

/// Byte ranges that differ between two versions of a line, or `None` if they
/// have too little in common for that to be helpful.
pub fn refine(a: &str, b: &str) -> Option<[Vec<Range<usize>>; 2]> {
    let sides = [a, b].map(|s| pair::words(s).collect::<Vec<_>>());
    let mut input = InternedInput::default();
    input.update_before(sides[0].iter().copied());
    input.update_after(sides[1].iter().copied());
    let mut diff = Diff::compute(Algorithm::Myers, &input);
    diff.postprocess_no_heuristic(&input);

    let mut changes: Vec<[Range<usize>; 2]> = Vec::new();
    for h in diff.hunks() {
        let [x, y] = [h.before, h.after].map(|r| r.start as usize..r.end as usize);
        match changes.last_mut() {
            // Words changed one after the other are one change.
            Some([p, q]) if sides[0][p.end..x.start].iter().all(|w| w.trim().is_empty()) => {
                (p.end, q.end) = (x.end, y.end);
            }
            _ => changes.push([x, y]),
        }
    }

    // Text that was only added to a line, however long, is worth showing. So
    // what counts is how much of the shorter version is left.
    let weigh = |words: &[&str]| words.iter().map(|w| w.trim().len()).sum::<usize>();
    let total = sides.each_ref().map(|words| weigh(words));
    let changed: usize = changes.iter().map(|c| weigh(&sides[0][c[0].clone()])).sum();
    if (total[0] - changed) * 10 < total[0].min(total[1]) * 3 {
        return None;
    }

    let mut out = [Vec::new(), Vec::new()];
    for (side, words) in sides.iter().enumerate() {
        let (mut at, mut word) = (0, 0);
        let mut offset = |to: usize| {
            at += words[word..to].iter().map(|w| w.len()).sum::<usize>();
            word = to;
            at
        };
        for change in &changes {
            let range = offset(change[side].start)..offset(change[side].end);
            if !range.is_empty() {
                out[side].push(range);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::tests::Rng;

    fn doc(lines: &[String]) -> Document {
        Document::from_bytes(lines.concat().as_bytes(), Codec::Utf8)
    }

    fn all(doc: &Document) -> Vec<&[u8]> {
        let mut v = Vec::new();
        doc.for_lines(0..doc.line_count(), |_, l| v.push(l));
        v
    }

    /// Everything outside the hunks must be equal, and rows must round-trip.
    fn check(map: &Alignment, a: &Document, b: &Document) {
        let (la, lb) = (all(a), all(b));
        let (mut i, mut j) = (0, 0);
        for h in map.hunks() {
            assert!(h.height() > 0);
            assert_eq!(la[i..h.lines(0).start], lb[j..h.lines(1).start]);
            (i, j) = (h.lines(0).end, h.lines(1).end);
        }
        assert_eq!(la[i..], lb[j..]);
        for (side, doc) in [a, b].into_iter().enumerate() {
            for line in 0..doc.line_count() {
                assert_eq!(map.row(map.row_of(side, line)).lines[side], Some(line));
            }
        }
        for row in 0..map.row_count() {
            for (side, line) in map.row(row).lines.into_iter().enumerate() {
                if let Some(line) = line {
                    assert_eq!(map.row_of(side, line), row);
                }
            }
        }
    }

    fn mutate(rng: &mut Rng, lines: &mut Vec<String>, count: usize) {
        for _ in 0..count {
            let at = rng.next(lines.len() + 1);
            match rng.next(3) {
                0 => lines.insert(at, format!("new {}\n", rng.next(50))),
                1 if at < lines.len() => _ = lines.remove(at),
                _ if at < lines.len() => lines[at] = format!("changed {}\n", rng.next(50)),
                _ => {}
            }
        }
    }

    #[test]
    fn compare_and_local_updates_stay_valid() {
        for seed in 0..80 {
            let mut rng = Rng(seed);
            let n = rng.next(4000);
            let a: Vec<String> = (0..n)
                .map(|_| format!("line {}\n", rng.next(3000)))
                .collect();
            let mut b = a.clone();
            let edits = rng.next(60);
            mutate(&mut rng, &mut b, edits);
            let mut docs = [doc(&a), doc(&b)];
            let hunks = compare(
                [&docs[0], &docs[1]],
                [None, None],
                Ignore::default(),
                &Progress::default(),
            )
            .unwrap();
            let mut map = Alignment::new(hunks, [&docs[0], &docs[1]]);
            check(&map, &docs[0], &docs[1]);
            for _ in 0..30 {
                let side = rng.next(2);
                let total = docs[side].line_count();
                let from = rng.next(total + 1);
                let to = (from + rng.next(4)).min(total);
                let change = if rng.next(3) == 0 && !map.hunks().is_empty() {
                    // Take over a hunk from the other side.
                    let h = map.hunks()[rng.next(map.hunks().len())];
                    let pieces = docs[1 - side].pieces(h.lines(1 - side));
                    docs[side].replace_lines(h.lines(side), pieces)
                } else {
                    let new = "typed\n".repeat(rng.next(3));
                    docs[side].replace_lines(from..to, vec![new.into_bytes().into()])
                };
                map.apply(side, change.change, [&docs[0], &docs[1]], Ignore::default());
                check(&map, &docs[0], &docs[1]);
            }
        }
    }

    #[test]
    fn huge_gaps_are_diffed_in_windows() {
        // Every line differs from its neighbours; one in three was changed, and
        // the right side starts with an insertion.
        let line = |i: usize, v: u32| format!("{i} {v}\n");
        let n = WINDOW * 2 + 1000;
        let a: Vec<String> = (0..n).map(|i| line(i, 0)).collect();
        let mut b: Vec<String> = (0..5000).map(|i| line(i, 9)).collect();
        b.extend((0..n).map(|i| line(i, (i % 3 == 0) as u32)));
        let (a, b) = (doc(&a), doc(&b));
        let hunks = compare(
            [&a, &b],
            [None, None],
            Ignore::default(),
            &Progress::default(),
        )
        .unwrap();
        let changed: usize = hunks.iter().map(|h| h.lines(0).len()).sum();
        assert_eq!(changed, n.div_ceil(3));
        check(&Alignment::new(hunks, [&a, &b]), &a, &b);
    }

    #[test]
    fn repetitive_input_stays_fast_and_correct() {
        for (n, changes) in [(3000, 40), (3000, 3000), (200_000, 5), (60_000, 3000)] {
            let mut rng = Rng(n as u64);
            let a: Vec<u64> = (0..n).map(|_| rng.next(3) as u64).collect();
            let mut b = a.clone();
            for _ in 0..changes {
                let at = rng.next(b.len());
                match rng.next(3) {
                    0 => b.insert(at, 7),
                    1 => _ = b.remove(at),
                    _ => b[at] = 8,
                }
            }
            let (mut i, mut j, mut changed) = (0, 0, 0);
            for h in diff_tokens(&a, &b) {
                assert!(a[i..h.lines(0).start] == b[j..h.lines(1).start]);
                (i, j) = (h.lines(0).end, h.lines(1).end);
                changed += h.height();
            }
            assert!(a[i..] == b[j..]);
            assert!(
                changed <= changes * 2,
                "{changed} lines for {changes} changes"
            );
        }
    }

    #[test]
    fn whitespace_and_encoding() {
        let p = Progress::default();
        let a = Document::from_bytes(b"if x:\n\tgo( 1 )\n", Codec::Utf8);
        let b = Document::from_bytes(b"if x:\r\n    go(1)\r\n", Codec::Utf8);
        let hunks = |a: &Document, b: &Document, eol, spaces| {
            let ignore = Ignore { eol, spaces };
            compare([a, b], [None, None], ignore, &p).unwrap()
        };
        assert_eq!(hunks(&a, &b, false, false).len(), 1);
        assert!(hunks(&a, &b, false, true).is_empty());
        // Without line endings the indentation still counts.
        assert_eq!(hunks(&a, &b, true, false), [Hunk::new(1..2, 1..2)]);
        let c = Document::from_bytes(b"x \r\n\r\ny", Codec::Utf8);
        let d = Document::from_bytes(b"x \n\ny\n", Codec::Utf8);
        assert_eq!(hunks(&c, &d, true, false), [Hunk::new(2..3, 2..3)]);

        let utf8 = Document::from_bytes("가나다\n라마\n".as_bytes(), Codec::Utf8);
        let raw = Codec::EucKr.encode("가나다\n라바\n").unwrap();
        let cp949 = Document::from_bytes(&raw, Codec::EucKr);
        let hunks = hunks(&utf8, &cp949, false, false);
        assert_eq!(hunks, [Hunk::new(1..2, 1..2)]);
    }

    #[test]
    fn refines_words() {
        let [a, b] = refine("let total = 10;", "let total = 25;").unwrap();
        assert!(a.iter().chain(&b).eq(&[12..14, 12..14]));
        assert!(refine("abc", "xyz").is_none());

        let marked = |a: &str, b: &str| {
            let [x, y] = refine(a, b).unwrap();
            let pick =
                |s: &str, r: Vec<Range<usize>>| r.into_iter().map(|r| s[r].to_owned()).collect();
            let sides: [Vec<String>; 2] = [pick(a, x), pick(b, y)];
            sides
        };
        // Whole words, also in Korean.
        let [a, b] = marked("나는 학교에 간다", "나는 학교에서 간다");
        assert_eq!((a, b), (vec!["학교에".into()], vec!["학교에서".into()]));
        // More than half of the line is new.
        let [a, b] = marked("call()", "call() and a much longer tail than before");
        assert_eq!(
            (a.len(), b),
            (0, vec![" and a much longer tail than before".into()])
        );
        // Neighbours are marked as one.
        let [a, _] = marked("the old small house stands", "the new big house stands");
        assert_eq!(a, ["old small"]);
    }

    #[test]
    fn large_merges_match_a_full_comparison() {
        let p = Progress::default();
        let ignore = Ignore::default();
        // Another difference on each side of the large one must survive.
        let text = |c: &str, n: usize| format!("{c}1\nx\n{}y\n{c}2\n", format!("{c}\n").repeat(n));
        for (n, m) in [(100, 100), (20_001, 20_001), (30_000, 45_000)] {
            for to in 0..2 {
                let mut docs = [text("a", n), text("b", m)]
                    .map(|t| Document::from_bytes(t.as_bytes(), Codec::Utf8));
                let full = |docs: &[Document; 2]| {
                    compare([&docs[0], &docs[1]], [None, None], ignore, &p).unwrap()
                };
                let before = full(&docs);
                assert_eq!(before.len(), 3);
                let start = Alignment::new(before.clone(), [&docs[0], &docs[1]]);
                let h = before[1];
                let pieces = docs[1 - to].pieces(h.lines(1 - to));
                let done = docs[to].replace_lines(h.lines(to), pieces);
                let after = full(&docs);
                assert_eq!(after.len(), 2);

                // Known to be a copy.
                let mut map = start.clone();
                assert!(map.resolve(1, to, done.change, [&docs[0], &docs[1]]));
                assert_eq!(map.hunks(), after);
                check(&map, &docs[0], &docs[1]);

                // Not known, as after a redo.
                let settle = |map: &mut Alignment, docs: &[Document; 2]| {
                    let docs = [&docs[0], &docs[1]];
                    let found = map.rough().into_iter();
                    let found = found.map(|(i, h)| (i, examine(docs, &h, ignore, &p).unwrap()));
                    map.settle(found.collect());
                };
                let mut map = start.clone();
                map.apply(to, done.change, [&docs[0], &docs[1]], ignore);
                assert_eq!(map.rough().is_empty(), n == 100);
                settle(&mut map, &docs);
                assert_eq!(map.hunks(), after);
                check(&map, &docs[0], &docs[1]);

                // And back again.
                let Change { start, old: _, new } = done.change;
                let undone = docs[to].replace_lines(start..start + new, done.removed);
                map.apply(to, undone.change, [&docs[0], &docs[1]], ignore);
                settle(&mut map, &docs);
                assert_eq!(map.hunks(), before);
                assert!(map.rough().is_empty());
                check(&map, &docs[0], &docs[1]);
            }
        }
    }

    #[test]
    fn similar_lines_share_a_row() {
        let build = |a: &[String], b: &[String]| {
            let docs = [doc(a), doc(b)];
            let p = Progress::default();
            let hunks = compare([&docs[0], &docs[1]], [None, None], Ignore::default(), &p).unwrap();
            let map = Alignment::new(hunks, [&docs[0], &docs[1]]);
            check(&map, &docs[0], &docs[1]);
            (docs, map)
        };
        let lines = |s: &str| -> Vec<String> { s.lines().map(|l| format!("{l}\n")).collect() };
        let a = lines("start\nlet width = 10;\nlet height = 20;\nend");
        let b = lines("start\n// a new comment here\nlet width = 15;\nlet height = 25;\nend");
        let (_, map) = build(&a, &b);
        assert_eq!(map.hunks().len(), 1);
        let rows: Vec<_> = (0..map.row_count()).map(|r| map.row(r).lines).collect();
        let expected = [
            [Some(0), Some(0)],
            [None, Some(1)],
            [Some(1), Some(2)],
            [Some(2), Some(3)],
            [Some(3), Some(4)],
        ];
        assert_eq!(rows[..5], expected);
        assert_eq!(map.line_from(0, 1), 1);
        assert_eq!(map.clone().swapped().row(1).lines, [Some(1), None]);

        // Thousands of lines that all differ in their indentation.
        let a: Vec<String> = (0..60_000).map(|i| format!("line number {i}\n")).collect();
        let mut b: Vec<String> = a.iter().map(|l| format!("  {l}")).collect();
        b.insert(100, "something else\n".into());
        let (mut docs, mut map) = build(&a, &b);
        assert_eq!(map.hunks().len(), 1);
        assert_eq!(map.row(50_000).lines, [Some(49_999), Some(50_000)]);
        // Too large to be compared again, but the lines stay together.
        for (at, new, moved) in [(30_000, "x\ny\n", 1), (30_000, "", 0), (99, "", -1)] {
            let done = docs[0].replace_lines(at..at + 1, vec![new.as_bytes().to_vec().into()]);
            map.apply(0, done.change, [&docs[0], &docs[1]], Ignore::default());
            check(&map, &docs[0], &docs[1]);
            let line = 49_999usize.checked_add_signed(moved).unwrap();
            let row = map.row_of(0, line);
            assert_eq!(map.row(row).lines, [Some(line), Some(50_000)]);
        }
    }
}
