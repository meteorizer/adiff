//! Finds the lines within a hunk that are versions of each other, so that they
//! can be shown in the same row and compared word by word.

use std::ops::Range;

use xxhash_rust::xxh3::xxh3_64;

use crate::{
    diff::{Hunk, Ignore, diff_lines},
    doc::{Change, Document},
    load::Progress,
    text::{self, Decoded},
};

/// Up to this many pairs of lines are all looked at.
const DIRECT: usize = 1 << 14;
/// Hunks with more lines than this are left alone.
const LIMIT: usize = 1 << 20;
/// Words of a line that are looked at.
const WORDS: usize = 256;

/// From `row` on, the lines from `lines` on are next to each other, until the
/// next joint. All relative to the start of the hunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Joint {
    pub row: u32,
    pub lines: [u32; 2],
}

/// Without any joint both sides simply start in the first row.
pub type Joints = Box<[Joint]>;

/// Splits text into words, and single characters of anything else.
pub fn words(text: &str) -> impl Iterator<Item = &str> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut rest = text;
    std::iter::from_fn(move || {
        let first = rest.chars().next()?;
        let end = if is_word(first) {
            rest.find(|c| !is_word(c)).unwrap_or(rest.len())
        } else {
            first.len_utf8()
        };
        let (word, tail) = rest.split_at(end);
        rest = tail;
        Some(word)
    })
}

pub fn joints(docs: [&Document; 2], hunk: &Hunk) -> Joints {
    let lines = [hunk.lines(0), hunk.lines(1)];
    let [a, b] = [lines[0].len(), lines[1].len()];
    if a == 0 || b == 0 || a.max(b) == 1 || a.max(b) > LIMIT {
        return Joints::default();
    }
    let mut pairs = Vec::new();
    if a * b <= DIRECT {
        pair_similar(docs, lines, [0, 0], &mut pairs);
        return join(pairs);
    }
    // Lines that differ only in white space come first: that is fast.
    let ignore = Ignore {
        eol: true,
        spaces: true,
    };
    let rest = diff_lines(docs, lines.clone(), ignore, &Progress::default())
        .expect("only cancellation fails");
    let mut at = [lines[0].start, lines[1].start];
    let mut relative = Vec::new();
    for gap in rest {
        let [x, y] = [gap.lines(0), gap.lines(1)];
        // One pair is enough for a stretch of equal lines.
        if x.start > at[0] {
            relative.push([at[0] - lines[0].start, at[1] - lines[1].start]);
        }
        at = [x.end, y.end];
        if x.len() * y.len() <= DIRECT {
            let base = [x.start - lines[0].start, y.start - lines[1].start];
            pair_similar(docs, [x, y], base, &mut relative);
        }
    }
    if at[0] < lines[0].end {
        relative.push([at[0] - lines[0].start, at[1] - lines[1].start]);
    }
    pairs.append(&mut relative);
    join(pairs)
}

/// Joints that put each pair of lines, given in order, into one row.
fn join(pairs: impl IntoIterator<Item = [usize; 2]>) -> Joints {
    let mut out: Vec<Joint> = Vec::new();
    let mut last = Joint::default();
    for pair in pairs {
        let lines = pair.map(|l| l as u32);
        let [x, y] = [0, 1].map(|s| lines[s] - last.lines[s]);
        if x != y {
            let row = last.row + x.max(y);
            last = Joint { row, lines };
            out.push(last);
        }
    }
    out.into()
}

/// The joints after a change of some lines on one side, which are given
/// relative to the hunk. The other side has `opposite` lines.
pub fn shift(joints: &Joints, side: usize, change: Change, opposite: usize) -> Joints {
    if change.old == change.new {
        return joints.clone();
    }
    let end = change.start + change.old;
    let position = |j: &Joint| j.lines[side] as usize;
    let kept = joints.partition_point(|j| position(j) <= change.start);
    let next = joints.partition_point(|j| position(j) <= end);
    let mut pairs: Vec<[usize; 2]> = Vec::with_capacity(kept + 1 + joints.len() - next);
    pairs.extend(joints[..kept].iter().map(|j| j.lines.map(|l| l as usize)));

    // The line after the change stays next to the one it was next to, if any.
    let current = next.checked_sub(1).map_or(Joint::default(), |i| joints[i]);
    let beside = current.lines[1 - side] as usize + end - position(&current);
    let limit = (joints.get(next)).map_or(opposite, |j| j.lines[1 - side] as usize);
    if beside < limit {
        let mut pair = [beside; 2];
        pair[side] = change.start + change.new;
        pairs.push(pair);
    }
    pairs.extend(joints[next..].iter().map(|j| {
        let mut pair = j.lines.map(|l| l as usize);
        pair[side] = pair[side] - change.old + change.new;
        pair
    }));
    join(pairs)
}

struct Line {
    /// Hash and length of each word, sorted.
    words: Vec<(u64, u32)>,
    weight: u32,
}

impl Line {
    fn new(raw: &[u8], doc: &Document) -> Line {
        let text = Decoded::new(text::trim_eol(raw), doc.codec).text;
        let mut words: Vec<_> = words(&text)
            .filter(|w| !w.trim().is_empty())
            .take(WORDS)
            .map(|w| (xxh3_64(w.as_bytes()), w.len() as u32))
            .collect();
        words.sort_unstable();
        Line {
            weight: words.iter().map(|w| w.1).sum(),
            words,
        }
    }

    /// 0 if these are not two versions of a line, up to 1 if they are equal.
    fn similarity(&self, other: &Line) -> f32 {
        if self.weight == 0 || other.weight == 0 {
            // Blank lines go together if nothing else is at stake.
            return if self.weight == other.weight {
                0.05
            } else {
                0.
            };
        }
        let (mut i, mut j, mut common) = (0, 0, 0);
        while i < self.words.len() && j < other.words.len() {
            match self.words[i].cmp(&other.words[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    common += self.words[i].1;
                    (i, j) = (i + 1, j + 1);
                }
            }
        }
        let common = common as f32;
        let [short, long] = [
            self.weight.min(other.weight) as f32,
            self.weight.max(other.weight) as f32,
        ];
        if common < short * 0.5 || common < long * 0.2 {
            return 0.;
        }
        2. * common / (short + long)
    }
}

/// Appends the pairs, in order, that are most similar in total.
fn pair_similar(
    docs: [&Document; 2],
    lines: [Range<usize>; 2],
    base: [usize; 2],
    out: &mut Vec<[usize; 2]>,
) {
    let [a, b] = [0, 1].map(|s| {
        let mut v = Vec::with_capacity(lines[s].len());
        docs[s].for_lines(lines[s].clone(), |_, raw| v.push(Line::new(raw, docs[s])));
        v
    });
    // best[i][j]: total similarity that lines from i and j on can reach.
    let width = b.len() + 1;
    let mut best = vec![0f32; (a.len() + 1) * width];
    let mut similar = vec![0f32; a.len() * width];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            let s = a[i].similarity(&b[j]);
            similar[i * width + j] = s;
            let skip = best[(i + 1) * width + j].max(best[i * width + j + 1]);
            best[i * width + j] = skip.max(best[(i + 1) * width + j + 1] + s);
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let s = similar[i * width + j];
        let here = best[i * width + j];
        if s > 0. && here == best[(i + 1) * width + j + 1] + s {
            out.push([base[0] + i, base[1] + j]);
            (i, j) = (i + 1, j + 1);
        } else if here == best[(i + 1) * width + j] {
            i += 1;
        } else {
            j += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::tests::Rng;

    #[test]
    fn shifted_joints_stay_in_order() {
        let mut rng = Rng(3);
        for _ in 0..2000 {
            let mut at = [0, 0];
            let pairs: Vec<_> = (0..rng.next(6))
                .map(|_| {
                    at = at.map(|l| l + 1 + rng.next(5));
                    at
                })
                .collect();
            let lens = at.map(|l| l + 1 + rng.next(5));
            let joints = join(pairs);
            let side = rng.next(2);
            let start = rng.next(lens[side]);
            let old = rng.next(lens[side] - start + 1);
            let new = rng.next(5);
            let change = Change { start, old, new };
            let shifted = shift(&joints, side, change, lens[1 - side]);
            let mut last = Joint::default();
            for joint in &shifted {
                assert!(joint.row > last.row);
                assert!((0..2).all(|s| joint.lines[s] >= last.lines[s]));
                assert!(joint.lines[side] as usize <= lens[side] - old + new);
                assert!((joint.lines[1 - side] as usize) < lens[1 - side]);
                last = *joint;
            }
        }
    }
}
