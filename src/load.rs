//! Opening, indexing and saving files.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use rayon::prelude::*;

use crate::{
    diff::{LineHasher, chain},
    doc::{BLOCK_BYTES, Block, Document, Piece, Source},
    text::{self, Codec},
};

/// Files up to this size are read into memory instead of being mapped.
const READ_LIMIT: u64 = 8 << 20;
const SEGMENT: usize = 16 << 20;
const PREVIEW: usize = 256 << 10;

/// Shared between a background job and the UI that shows it.
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}

impl Progress {
    pub fn check(&self) -> Result<()> {
        if self.cancel.load(Relaxed) {
            bail!("cancelled");
        }
        Ok(())
    }

    pub fn fraction(&self) -> f32 {
        let total = self.total.load(Relaxed).max(1);
        (self.done.load(Relaxed) as f32 / total as f32).min(1.)
    }
}

/// Tells whether a file on disk is still the one that was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    pub fn of(path: &Path) -> io::Result<Stamp> {
        let meta = fs::metadata(path)?;
        Ok(Stamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

/// How the bytes on disk differ from the bytes in memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    Plain,
    Utf16Le,
    Utf16Be,
}

pub struct Opened {
    pub source: Arc<Source>,
    pub codec: Codec,
    pub container: Container,
    pub stamp: Stamp,
}

pub fn open(path: &Path) -> Result<Opened> {
    let meta = fs::metadata(path).with_context(|| format!("{}", path.display()))?;
    if meta.is_dir() {
        bail!("{} is a folder", path.display());
    }
    let mut file = File::open(path).with_context(|| format!("{}", path.display()))?;
    let stamp = Stamp::of(path)?;

    let mut bom = [0; 2];
    let container = match file.read_exact(&mut bom) {
        Ok(()) if bom == [0xFF, 0xFE] => Container::Utf16Le,
        Ok(()) if bom == [0xFE, 0xFF] => Container::Utf16Be,
        _ => Container::Plain,
    };
    if container != Container::Plain {
        // Line breaks are not single bytes in UTF-16, so it is converted once.
        let raw = fs::read(path)?;
        let encoding = match container {
            Container::Utf16Le => encoding_rs::UTF_16LE,
            _ => encoding_rs::UTF_16BE,
        };
        let (text, _, broken) = encoding.decode(&raw);
        if broken || raw.len() % 2 != 0 {
            bail!("{} is not valid UTF-16", path.display());
        }
        return Ok(Opened {
            source: Arc::new(Source::Memory(text.into_owned().into_bytes())),
            codec: Codec::Utf8,
            container,
            stamp,
        });
    }

    let source = if meta.len() <= READ_LIMIT {
        Source::Memory(fs::read(path)?)
    } else {
        // SAFETY: the mapping is private to this process and only ever read as
        // bytes; UTF-8 validity is checked again at every use. Another process
        // truncating the file while it is open remains a hazard on Unix.
        Source::Mapped(unsafe { memmap2::Mmap::map(&file) }?)
    };
    let sample = &source.bytes()[..source.bytes().len().min(PREVIEW)];
    Ok(Opened {
        codec: Codec::detect(sample),
        source: Arc::new(source),
        container,
        stamp,
    })
}

impl Opened {
    /// The first few hundred kilobytes, available without indexing the file.
    pub fn preview(&self) -> Document {
        let buf = self.source.bytes();
        let mut scan = Scan::new(self, LineHasher::new(self.codec, false));
        while scan.at < buf.len().min(PREVIEW) {
            scan.block();
        }
        Document::from_blocks(scan.out, self.codec)
    }

    /// Splits the file into blocks and hashes them, on all cores.
    ///
    /// Blocks end after lines whose *content* hashes to a chosen value. Two
    /// files that share a long stretch of text therefore get identical blocks
    /// there, no matter how much was inserted before it.
    pub fn index(&self, progress: &Progress) -> Result<(Document, Vec<u64>)> {
        let buf = self.source.bytes();
        let segments: Vec<usize> = (0..buf.len()).step_by(SEGMENT).collect();
        let parts: Vec<_> = segments
            .into_par_iter()
            .map(|start| self.index_segment(start, progress))
            .collect::<Result<_>>()?;
        let count = parts.iter().map(|p| p.0.len()).sum();
        let mut blocks = Vec::with_capacity(count);
        let mut hashes = Vec::with_capacity(count);
        for (b, h) in parts {
            blocks.extend(b);
            hashes.extend(h);
        }
        let doc = Document::from_blocks(blocks, self.codec);
        if doc.line_count() >= u32::MAX as usize {
            bail!("more than 4 billion lines are not supported");
        }
        Ok((doc, hashes))
    }

    /// Indexes from the first natural block start in this segment up to the
    /// first one in the next, so the pieces fit together exactly.
    fn index_segment(&self, start: usize, progress: &Progress) -> Result<(Vec<Block>, Vec<u64>)> {
        let buf = self.source.bytes();
        let end = (start + SEGMENT).min(buf.len());
        let mut scan = Scan::new(self, LineHasher::new(self.codec, false));
        if start > 0 {
            let Some(newline) = memchr::memchr(b'\n', &buf[start - 1..end]) else {
                return Ok(Default::default());
            };
            scan.at = start + newline;
            loop {
                if scan.at >= end {
                    return Ok(Default::default());
                }
                if scan.line().natural_end {
                    break;
                }
            }
        }
        let (mut passed_end, mut reported) = (false, start);
        while scan.at < buf.len() {
            progress.check()?;
            let natural = scan.block_with(|line_start, physical| {
                passed_end |= line_start >= end && physical;
                passed_end
            });
            let now = scan.at.min(end).max(reported);
            progress.done.fetch_add((now - reported) as u64, Relaxed);
            reported = now;
            if natural {
                break;
            }
        }
        Ok((scan.out, scan.hashes))
    }
}

struct Line {
    start: usize,
    hash: u64,
    /// The line starts a physical line.
    physical: bool,
    natural_end: bool,
}

struct Scan<'a> {
    opened: &'a Opened,
    hasher: LineHasher,
    at: usize,
    out: Vec<Block>,
    hashes: Vec<u64>,
}

impl<'a> Scan<'a> {
    fn new(opened: &'a Opened, hasher: LineHasher) -> Self {
        Scan {
            opened,
            hasher,
            at: 0,
            out: Vec::new(),
            hashes: Vec::new(),
        }
    }

    fn line(&mut self) -> Line {
        let buf = self.opened.source.bytes();
        let start = self.at;
        self.at = text::line_end(buf, start, self.opened.codec);
        let (hash, core) = self.hasher.hash(&buf[start..self.at]);
        let physical = start == 0 || buf[start - 1] == b'\n';
        Line {
            start,
            hash,
            physical,
            natural_end: physical && core >> 58 == 0 && buf[self.at - 1] == b'\n',
        }
    }

    fn block(&mut self) {
        self.block_with(|_, _| false);
    }

    /// Reads one block. Returns true if its last line was a natural end that
    /// also satisfied `stop(line start, is a physical line start)`.
    fn block_with(&mut self, mut stop: impl FnMut(usize, bool) -> bool) -> bool {
        let buf = self.opened.source.bytes();
        let start = self.at;
        let (mut lines, mut newlines, mut hash) = (0, 0, 0);
        let mut stopped = false;
        while self.at < buf.len() {
            let line = self.line();
            lines += 1;
            newlines += (buf[self.at - 1] == b'\n') as u32;
            hash = chain(hash, line.hash);
            let may_stop = stop(line.start, line.physical);
            if line.natural_end {
                stopped = may_stop;
                break;
            }
            if self.at - start >= BLOCK_BYTES {
                break;
            }
        }
        self.out.push(Block {
            piece: Piece::Shared {
                source: self.opened.source.clone(),
                offset: start as u64,
                len: (self.at - start) as u32,
            },
            lines,
            newlines,
        });
        self.hashes.push(hash);
        stopped
    }
}

/// Writes the document next to `path` and then swaps it in, so a crash or a
/// full disk never leaves a half-written file. Memory maps of the old file stay
/// valid: they refer to the old data, which lives until they are dropped.
pub fn save(doc: &Document, container: Container, path: &Path) -> Result<Stamp> {
    // Replace what a symlink points at, not the link itself.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let name = path.file_name().context("not a file path")?;
    let temp: PathBuf = path.with_file_name(format!(
        ".{}.{}.adiff-tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let write = || -> Result<()> {
        let mut out = io::BufWriter::with_capacity(1 << 20, File::create(&temp)?);
        match container {
            Container::Plain => doc.write_to(&mut out)?,
            Container::Utf16Le | Container::Utf16Be => {
                let little = container == Container::Utf16Le;
                out.write_all(if little { &[0xFF, 0xFE] } else { &[0xFE, 0xFF] })?;
                for block in doc.blocks() {
                    for unit in std::str::from_utf8(block.piece.bytes())?.encode_utf16() {
                        out.write_all(&if little {
                            unit.to_le_bytes()
                        } else {
                            unit.to_be_bytes()
                        })?;
                    }
                }
            }
        }
        let file = out.into_inner().map_err(|e| e.into_error())?;
        if let Ok(meta) = fs::metadata(path) {
            if meta.permissions().readonly() {
                bail!("the file is read-only");
            }
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        Ok(())
    };
    write()
        .inspect_err(|_| _ = fs::remove_file(&temp))
        .with_context(|| format!("could not save {}", path.display()))?;
    Ok(Stamp::of(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::tests::{Rng, bytes};

    fn memory(bytes: Vec<u8>) -> Opened {
        Opened {
            codec: Codec::detect(&bytes),
            source: Arc::new(Source::Memory(bytes)),
            container: Container::Plain,
            stamp: Stamp {
                len: 0,
                modified: None,
            },
        }
    }

    #[test]
    fn segments_fit_together() {
        let mut rng = Rng(7);
        let mut data = Vec::new();
        while data.len() < 3 * SEGMENT + 12345 {
            match rng.next(2000) {
                0 => data.extend((0..rng.next(300_000)).map(|i| b'a' + (i * i % 23) as u8)),
                _ => data.extend_from_slice(
                    format!("{} {}\n", rng.next(1 << 30), "x".repeat(rng.next(90))).as_bytes(),
                ),
            }
        }
        let opened = memory(data.clone());
        let (doc, hashes) = opened.index(&Progress::default()).unwrap();
        assert_eq!(hashes.len(), doc.blocks().len());
        assert!(bytes(&doc) == data);
        // The same blocks as one thread would have found.
        let mut scan = Scan::new(&opened, LineHasher::new(Codec::Utf8, false));
        while scan.at < data.len() {
            scan.block();
        }
        assert!(scan.hashes == hashes);
        assert_eq!(doc.line_count(), text::lines(&data, Codec::Utf8).count());
    }

    #[test]
    fn saves_over_a_file_that_is_still_mapped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        let original = b"some line of text\n".repeat(1 << 20);
        fs::write(&path, &original).unwrap();
        let opened = open(&path).unwrap();
        assert!(matches!(*opened.source, Source::Mapped(_)));
        let (mut doc, _) = opened.index(&Progress::default()).unwrap();
        for round in 0..3 {
            let undo = doc.edit((500_000, 0), (500_000, 4), b"SOME");
            let stamp = save(&doc, Container::Plain, &path).unwrap();
            assert_eq!(stamp, Stamp::of(&path).unwrap());
            assert!(fs::read(&path).unwrap() == bytes(&doc), "round {round}");
            doc.replace_lines(500_000..500_001, undo.removed);
        }
        assert!(bytes(&doc) == original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn utf16_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("u16.txt");
        let mut raw = vec![0xFF, 0xFE];
        raw.extend("한글\r\nabc\r\n".encode_utf16().flat_map(u16::to_le_bytes));
        fs::write(&path, &raw).unwrap();
        let opened = open(&path).unwrap();
        let (doc, _) = opened.index(&Progress::default()).unwrap();
        assert_eq!(doc.line(0), "한글\r\n".as_bytes());
        save(&doc, opened.container, &path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), raw);
    }
}
