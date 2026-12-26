//! An editable file of any size.
//!
//! A document is a list of *blocks*, each a run of whole lines of at most about
//! 64 KB. A block points either into the memory-mapped original or at bytes in
//! memory; editing replaces only the blocks it touches. Line numbers are found
//! through a Fenwick tree over the blocks, so there is no per-line table at all:
//! the index of a 5 GB file is a few tens of megabytes.

use std::{ops::Range, sync::Arc};

use crate::text::{self, Codec};

pub const BLOCK_BYTES: usize = 64 * 1024;
/// Mapped pieces smaller than this are copied and merged with their neighbours.
const SHARE_BYTES: usize = 16 * 1024;

pub enum Source {
    Mapped(memmap2::Mmap),
    Memory(Vec<u8>),
}

impl Source {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Source::Mapped(m) => m,
            Source::Memory(v) => v,
        }
    }
}

#[derive(Clone)]
pub enum Piece {
    Shared {
        source: Arc<Source>,
        offset: u64,
        len: u32,
    },
    Owned(Arc<[u8]>),
}

impl Piece {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Piece::Shared {
                source,
                offset,
                len,
            } => &source.bytes()[*offset as usize..*offset as usize + *len as usize],
            Piece::Owned(b) => b,
        }
    }

    fn slice(&self, range: Range<usize>) -> Piece {
        match self {
            Piece::Shared { source, offset, .. } => Piece::Shared {
                source: source.clone(),
                offset: offset + range.start as u64,
                len: range.len() as u32,
            },
            Piece::Owned(b) if range == (0..b.len()) => self.clone(),
            Piece::Owned(b) => Piece::Owned(b[range].into()),
        }
    }
}

impl From<Vec<u8>> for Piece {
    fn from(v: Vec<u8>) -> Self {
        Piece::Owned(v.into())
    }
}

#[derive(Clone)]
pub struct Block {
    pub piece: Piece,
    pub lines: u32,
    /// Fewer than `lines` when long physical lines were broken up.
    pub newlines: u32,
}

impl Block {
    fn new(piece: Piece, codec: Codec) -> Block {
        let (mut lines, mut newlines) = (0, 0);
        for line in text::lines(piece.bytes(), codec) {
            lines += 1;
            newlines += line.ends_with(b"\n") as u32;
        }
        Block {
            piece,
            lines,
            newlines,
        }
    }
}

/// Prefix sums of `(lines, newlines)` with O(log n) updates and lookups.
#[derive(Clone, Default)]
struct Fenwick(Vec<[u64; 2]>);

impl Fenwick {
    fn build(blocks: &[Block]) -> Fenwick {
        let mut t: Vec<[u64; 2]> = blocks
            .iter()
            .map(|b| [b.lines as u64, b.newlines as u64])
            .collect();
        for i in 1..=t.len() {
            let parent = i + i.isolate_lowest_one();
            if parent <= t.len() {
                let v = t[i - 1];
                t[parent - 1][0] += v[0];
                t[parent - 1][1] += v[1];
            }
        }
        Fenwick(t)
    }

    fn add(&mut self, index: usize, lines: i64, newlines: i64) {
        let mut i = index + 1;
        while i <= self.0.len() {
            self.0[i - 1][0] = self.0[i - 1][0].wrapping_add_signed(lines);
            self.0[i - 1][1] = self.0[i - 1][1].wrapping_add_signed(newlines);
            i += i.isolate_lowest_one();
        }
    }

    /// The block holding `line`, with the lines and newlines before that block.
    fn find(&self, line: u64) -> (usize, [u64; 2]) {
        let (mut pos, mut sum) = (0, [0, 0]);
        let mut step = self.0.len().checked_ilog2().map_or(0, |l| 1usize << l);
        while step > 0 {
            let next = pos + step;
            if next <= self.0.len() && sum[0] + self.0[next - 1][0] <= line {
                pos = next;
                sum[0] += self.0[next - 1][0];
                sum[1] += self.0[next - 1][1];
            }
            step >>= 1;
        }
        (pos, sum)
    }
}

/// Lines `start..start + old` became `start..start + new`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub start: usize,
    pub old: usize,
    pub new: usize,
}

/// A finished replacement and what it takes to revert it.
pub struct Replaced {
    pub change: Change,
    pub removed: Vec<Piece>,
    pub inserted: Vec<Piece>,
}

/// Cloning is O(1); the first edit after a clone copies the block list.
#[derive(Clone)]
pub struct Document {
    blocks: Arc<Vec<Block>>,
    index: Arc<Fenwick>,
    line_count: usize,
    byte_len: u64,
    pub codec: Codec,
}

impl Document {
    pub fn from_blocks(blocks: Vec<Block>, codec: Codec) -> Document {
        Document {
            line_count: blocks.iter().map(|b| b.lines as usize).sum(),
            byte_len: blocks.iter().map(|b| b.piece.bytes().len() as u64).sum(),
            index: Arc::new(Fenwick::build(&blocks)),
            blocks: Arc::new(blocks),
            codec,
        }
    }

    pub fn empty() -> Document {
        Document::from_blocks(Vec::new(), Codec::Utf8)
    }

    pub fn from_bytes(bytes: &[u8], codec: Codec) -> Document {
        let mut doc = Document::from_blocks(Vec::new(), codec);
        doc.replace_lines(0..0, vec![bytes.to_vec().into()]);
        doc
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    pub fn line_count(&self) -> usize {
        self.line_count
    }

    pub fn byte_len(&self) -> u64 {
        self.byte_len
    }

    /// True when a caret can sit on an empty line after the last real one.
    pub fn has_final_blank(&self) -> bool {
        self.blocks
            .last()
            .is_none_or(|b| b.piece.bytes().ends_with(b"\n"))
    }

    /// Calls `f(line, bytes)` for every line in the range.
    pub fn for_lines<'a>(&'a self, range: Range<usize>, mut f: impl FnMut(usize, &'a [u8])) {
        if range.is_empty() {
            return;
        }
        let (first, before) = self.index.find(range.start as u64);
        let mut n = before[0] as usize;
        for block in &self.blocks[first..] {
            for line in text::lines(block.piece.bytes(), self.codec) {
                if n >= range.end {
                    return;
                }
                if n >= range.start {
                    f(n, line);
                }
                n += 1;
            }
        }
    }

    /// Raw bytes of a line including its line break; empty past the end.
    pub fn line(&self, line: usize) -> &[u8] {
        let mut found: &[u8] = &[];
        self.for_lines(line..line + 1, |_, l| found = l);
        found
    }

    /// 1-based number of the physical line, and whether `line` is where it starts.
    pub fn line_number(&self, line: usize) -> (u64, bool) {
        let (block, before) = self.index.find(line as u64);
        let mut number = before[1];
        let mut starts = block == 0
            || self
                .blocks
                .get(block - 1)
                .is_none_or(|b| b.piece.bytes().ends_with(b"\n"));
        if let Some(b) = self.blocks.get(block) {
            for l in text::lines(b.piece.bytes(), self.codec).take(line - before[0] as usize) {
                starts = l.ends_with(b"\n");
                number += starts as u64;
            }
        }
        (number + 1, starts)
    }

    /// The bytes of a line range without copying whole blocks.
    pub fn pieces(&self, range: Range<usize>) -> Vec<Piece> {
        let mut out = Vec::new();
        if range.is_empty() {
            return out;
        }
        let (first, before) = self.index.find(range.start as u64);
        let mut line = before[0] as usize;
        for block in &self.blocks[first..] {
            if line >= range.end {
                break;
            }
            let end = line + block.lines as usize;
            if range.start <= line && end <= range.end {
                out.push(block.piece.clone());
            } else {
                let from = self.offset_in(block, range.start.saturating_sub(line));
                let to = self.offset_in(block, range.end - line);
                out.push(block.piece.slice(from..to));
            }
            line = end;
        }
        out
    }

    fn offset_in(&self, block: &Block, line: usize) -> usize {
        text::lines(block.piece.bytes(), self.codec)
            .take(line)
            .map(|l| l.len())
            .sum()
    }

    /// Replaces whole lines. The range grows when needed so that the result is
    /// split into lines exactly as if the file had been read from scratch.
    pub fn replace_lines(&mut self, mut range: Range<usize>, mut pieces: Vec<Piece>) -> Replaced {
        range.end = range.end.min(self.line_count);
        range.start = range.start.min(range.end);
        pieces.retain(|p| !p.bytes().is_empty());

        // Appending to a last line that has no line break extends that line.
        if range.start == self.line_count && !self.has_final_blank() && !pieces.is_empty() {
            range.start -= 1;
            let mut joined = self.line(range.start).to_vec();
            joined.extend_from_slice(pieces[0].bytes());
            pieces[0] = joined.into();
        }
        // An unfinished last line swallows the lines that follow it.
        while let Some(last) = pieces.last()
            && range.end < self.line_count
            && !is_finished(last.bytes(), self.codec)
        {
            let mut joined = last.bytes().to_vec();
            joined.extend_from_slice(self.line(range.end));
            *pieces.last_mut().unwrap() = joined.into();
            range.end += 1;
        }

        let removed = self.pieces(range.clone());
        let inserted = pieces.clone();
        let old_total = self.line_count;

        // The blocks to replace, and what survives of the first and last one.
        let (first, before) = self.index.find(range.start as u64);
        let first = first.min(self.blocks.len().saturating_sub(1));
        let mut last = first;
        if self.blocks.is_empty() {
            last = 0;
        } else {
            let first_line = if range.start == self.line_count {
                self.line_count - self.blocks[first].lines as usize
            } else {
                before[0] as usize
            };
            let block = &self.blocks[first];
            let cut = self.offset_in(block, range.start - first_line);
            pieces.insert(0, block.piece.slice(0..cut));

            let mut line = first_line;
            loop {
                let end = line + self.blocks[last].lines as usize;
                if end >= range.end {
                    let block = &self.blocks[last];
                    let cut = self.offset_in(block, range.end - line);
                    pieces.push(block.piece.slice(cut..block.piece.bytes().len()));
                    break;
                }
                line = end;
                last += 1;
            }
            last += 1;
        }

        let new = build_blocks(pieces, self.codec);
        let old_bytes: u64 = self.blocks[first..last]
            .iter()
            .map(|b| b.piece.bytes().len() as u64)
            .sum();
        let new_bytes: u64 = new.iter().map(|b| b.piece.bytes().len() as u64).sum();
        self.byte_len = self.byte_len - old_bytes + new_bytes;
        let blocks = Arc::make_mut(&mut self.blocks);
        if new.len() == last - first {
            let index = Arc::make_mut(&mut self.index);
            for (i, block) in new.into_iter().enumerate() {
                let old = &blocks[first + i];
                let lines = block.lines as i64 - old.lines as i64;
                let newlines = block.newlines as i64 - old.newlines as i64;
                self.line_count = self.line_count.wrapping_add_signed(lines as isize);
                index.add(first + i, lines, newlines);
                blocks[first + i] = block;
            }
        } else {
            let count = |b: &[Block]| b.iter().map(|b| b.lines as usize).sum::<usize>();
            self.line_count = self.line_count - count(&blocks[first..last]) + count(&new);
            blocks.splice(first..last, new);
            self.index = Arc::new(Fenwick::build(blocks));
        }

        Replaced {
            change: Change {
                start: range.start,
                old: range.len(),
                new: range.len() + self.line_count - old_total,
            },
            removed,
            inserted,
        }
    }

    /// Replaces a byte range given as `(line, byte in line)` positions.
    pub fn edit(&mut self, from: (usize, usize), to: (usize, usize), new: &[u8]) -> Replaced {
        let head = self.line(from.0);
        let tail = self.line(to.0);
        let head = &head[..from.1.min(head.len())];
        let tail = &tail[to.1.min(tail.len())..];
        let bytes = [head, new, tail].concat();
        self.replace_lines(from.0..to.0 + 1, vec![bytes.into()])
    }

    pub fn write_to(&self, mut out: impl std::io::Write) -> std::io::Result<()> {
        for block in self.blocks.iter() {
            out.write_all(block.piece.bytes())?;
        }
        Ok(())
    }
}

/// Whether the last line in `buf` is ended by its own content, not by the buffer.
fn is_finished(buf: &[u8], codec: Codec) -> bool {
    let mut at = 0;
    while at < buf.len() {
        match text::line_break(buf, at, codec) {
            Some(end) => at = end,
            None => return false,
        }
    }
    true
}

/// Packs line-aligned pieces into blocks, copying only the small ones.
fn build_blocks(pieces: Vec<Piece>, codec: Codec) -> Vec<Block> {
    fn flush(buf: &mut Vec<u8>, codec: Codec, out: &mut Vec<Block>) {
        let (mut start, mut at) = (0, 0);
        while at < buf.len() {
            at = text::line_end(buf, at, codec);
            if at - start >= BLOCK_BYTES || at == buf.len() {
                out.push(Block::new(buf[start..at].to_vec().into(), codec));
                start = at;
            }
        }
        buf.clear();
    }
    let mut out = Vec::new();
    let mut buf = Vec::new();
    for piece in pieces {
        let bytes = piece.bytes();
        let share = matches!(piece, Piece::Shared { .. }) && bytes.len() >= SHARE_BYTES;
        if share || buf.len() + bytes.len() > BLOCK_BYTES {
            flush(&mut buf, codec, &mut out);
        }
        if share {
            out.push(Block::new(piece, codec));
        } else {
            buf.extend_from_slice(bytes);
        }
    }
    flush(&mut buf, codec, &mut out);
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub struct Rng(pub u64);
    impl Rng {
        pub fn next(&mut self, bound: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % bound.max(1)
        }
    }

    pub fn bytes(doc: &Document) -> Vec<u8> {
        let mut v = Vec::new();
        doc.write_to(&mut v).unwrap();
        v
    }

    fn check(doc: &Document, expected: &[u8]) {
        assert_eq!(bytes(doc), expected);
        let lines: Vec<&[u8]> = text::lines(expected, Codec::Utf8).collect();
        assert_eq!(doc.line_count(), lines.len());
        assert_eq!(doc.byte_len(), expected.len() as u64);
        let mut seen = Vec::new();
        doc.for_lines(0..doc.line_count(), |_, l| seen.push(l));
        assert_eq!(seen, lines);
        for i in [0, lines.len() / 2, lines.len().saturating_sub(1)] {
            let newlines = lines[..i.min(lines.len())]
                .iter()
                .filter(|l| l.ends_with(b"\n"));
            assert_eq!(doc.line_number(i).0, newlines.count() as u64 + 1);
        }
    }

    #[test]
    fn random_edits_match_a_plain_buffer() {
        for seed in 0..60 {
            let mut rng = Rng(seed);
            let mut model: Vec<u8> = Vec::new();
            for i in 0..rng.next(6000) {
                model.extend_from_slice(format!("line {i} {}\n", rng.next(99)).as_bytes());
            }
            if seed % 3 == 0 {
                // A long physical line, i.e. soft breaks.
                model.extend((0..200_000).map(|_| b'a' + rng.next(26) as u8));
            }
            let mut doc = Document::from_bytes(&model, Codec::Utf8);
            check(&doc, &model);
            for _ in 0..25 {
                let total = doc.line_count();
                let a = rng.next(total + 1);
                let reach = if rng.next(5) == 0 { 3000 } else { 3 };
                let b = (a + rng.next(reach)).min(total);
                let (ab, bb) = (
                    rng.next(doc.line(a).len() + 1),
                    rng.next(doc.line(b).len() + 1),
                );
                let (from, to) = ((a, ab), if a == b { (b, bb.max(ab)) } else { (b, bb) });
                let offset = |(l, c): (usize, usize)| {
                    let mut n = c;
                    doc.for_lines(0..l, |_, x| n += x.len());
                    n
                };
                let (x, y) = (offset(from), offset(to));
                let new: Vec<u8> = match rng.next(4) {
                    0 => Vec::new(),
                    1 => b"x".to_vec(),
                    2 => b"one\ntwo".to_vec(),
                    _ => b"row\n".repeat(rng.next(30_000)),
                };
                let before = model.clone();
                let r = doc.edit(from, to, &new);
                model.splice(x..y, new.iter().copied());
                check(&doc, &model);

                let mut undone = doc.clone();
                let c = r.change;
                undone.replace_lines(c.start..c.start + c.new, r.removed);
                check(&undone, &before);
            }
        }
    }
}
