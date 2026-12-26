//! Byte-level text rules: where lines end, and how raw bytes become `str`.

use std::borrow::Cow;

use memchr::memchr;

/// A physical line longer than this is shown as several "soft" lines, so that
/// no operation ever has to touch more than `MAX_LINE` bytes for one line. A
/// 1 GB single-line JSON file is then no different from any other file.
const MIN_SOFT: usize = 8 * 1024;
pub const MAX_LINE: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Utf8,
    EucKr,
    Latin1,
}

impl Codec {
    pub fn detect(sample: &[u8]) -> Codec {
        match std::str::from_utf8(sample) {
            Ok(_) => return Codec::Utf8,
            // Only the character cut off by the end of the sample is broken.
            Err(e) if e.error_len().is_none() => return Codec::Utf8,
            Err(_) => {}
        }
        // The sample may end inside a two-byte character, so drop the last line.
        let end = memchr::memrchr(b'\n', sample).unwrap_or(sample.len());
        if !encoding_rs::EUC_KR
            .decode_without_bom_handling(&sample[..end])
            .1
        {
            return Codec::EucKr;
        }
        // Mostly-valid UTF-8 (a log with a few broken bytes) stays UTF-8.
        let bad = sample.utf8_chunks().filter(|c| !c.invalid().is_empty());
        let multibyte = sample.iter().filter(|b| **b >= 0xC0).count();
        if bad.count() * 10 < multibyte {
            Codec::Utf8
        } else {
            Codec::Latin1
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Codec::Utf8 => "UTF-8",
            Codec::EucKr => "CP949",
            Codec::Latin1 => "Windows-1252",
        }
    }

    /// `None` when the text has characters this encoding cannot represent.
    pub fn encode(self, text: &str) -> Option<Vec<u8>> {
        let encoding = match self {
            Codec::Utf8 => return Some(text.as_bytes().to_vec()),
            Codec::EucKr => encoding_rs::EUC_KR,
            Codec::Latin1 => encoding_rs::WINDOWS_1252,
        };
        let (bytes, _, unmappable) = encoding.encode(text);
        (!unmappable).then(|| bytes.into_owned())
    }
}

/// Decoded text that remembers which raw byte each character came from, so an
/// edit replaces only the bytes it covers and never "repairs" its neighbours.
#[derive(Debug, Default, Clone)]
pub struct Decoded {
    pub text: String,
    /// `(text offset, raw offset)` of each character; `None` = identical.
    map: Option<Vec<(u32, u32)>>,
}

impl Decoded {
    pub fn new(raw: &[u8], codec: Codec) -> Decoded {
        if (raw.is_ascii() || codec == Codec::Utf8)
            && let Ok(text) = std::str::from_utf8(raw)
        {
            return Decoded {
                text: text.to_owned(),
                map: None,
            };
        }
        let mut text = String::with_capacity(raw.len() * 3 / 2);
        let mut map = Vec::with_capacity(raw.len());
        let mut push = |text: &mut String, ch: char, at: usize| {
            map.push((text.len() as u32, at as u32));
            text.push(ch);
        };
        match codec {
            Codec::Utf8 => {
                let mut at = 0;
                for chunk in raw.utf8_chunks() {
                    for (i, ch) in chunk.valid().char_indices() {
                        push(&mut text, ch, at + i);
                    }
                    at += chunk.valid().len();
                    for _ in chunk.invalid() {
                        push(&mut text, '\u{FFFD}', at);
                        at += 1;
                    }
                }
            }
            Codec::EucKr => {
                let mut at = 0;
                while at < raw.len() {
                    let len = euc_char_len(&raw[at..]);
                    let (s, bad) =
                        encoding_rs::EUC_KR.decode_without_bom_handling(&raw[at..at + len]);
                    let mut chars = s.chars();
                    match (chars.next(), chars.next(), bad) {
                        (Some(ch), None, false) => push(&mut text, ch, at),
                        _ => {
                            for i in 0..len {
                                push(&mut text, '\u{FFFD}', at + i);
                            }
                        }
                    }
                    at += len;
                }
            }
            Codec::Latin1 => {
                for (at, b) in raw.iter().enumerate() {
                    let s = encoding_rs::WINDOWS_1252
                        .decode_without_bom_handling(std::slice::from_ref(b))
                        .0;
                    push(&mut text, s.chars().next().unwrap_or('\u{FFFD}'), at);
                }
            }
        }
        map.push((text.len() as u32, raw.len() as u32));
        Decoded {
            text,
            map: Some(map),
        }
    }

    /// Raw byte offset of a text offset.
    pub fn raw_offset(&self, text_offset: usize) -> usize {
        match &self.map {
            None => text_offset,
            Some(map) => {
                let i = map.partition_point(|m| (m.0 as usize) < text_offset);
                map[i.min(map.len() - 1)].1 as usize
            }
        }
    }
}

fn euc_char_len(raw: &[u8]) -> usize {
    if raw[0] >= 0x81 && raw.len() > 1 && raw[1] >= 0x41 {
        2
    } else {
        1
    }
}

/// End of the line that starts at `start`, or `None` if the buffer ran out
/// before anything ended it.
///
/// Only bytes *before* the returned position are looked at. That makes line
/// splitting stable: changing or appending later text never moves an earlier
/// line's end. Long lines are cut where their content hashes to a chosen value
/// rather than at fixed offsets, so both files get cut at the same places again
/// shortly after an insertion.
pub fn line_break(buf: &[u8], start: usize, codec: Codec) -> Option<usize> {
    let window = &buf[start..buf.len().min(start + MAX_LINE)];
    let newline = memchr(b'\n', window).map(|i| i + 1);
    let limit = newline.unwrap_or(window.len());
    if limit > MIN_SOFT {
        for p in MIN_SOFT..limit {
            // Two ASCII bytes in a row cannot be the middle of a character in
            // any supported encoding.
            if window[p - 1] < 0x80 && window[p - 2] < 0x80 && window[p - 1] != b'\r' {
                let tail = u64::from_le_bytes(window[p - 8..p].try_into().unwrap());
                if tail.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 53 == 0 {
                    return Some(start + p);
                }
            }
        }
    }
    if let Some(end) = newline {
        return Some(start + end);
    }
    if window.len() < MAX_LINE {
        return None;
    }
    let mut end = MAX_LINE;
    match codec {
        Codec::Utf8 => {
            // Stop before a character that the window may have cut off.
            let lead = (1..=4).find(|n| window[MAX_LINE - n] & 0xC0 != 0x80);
            if let Some(n) = lead
                && window[MAX_LINE - n] >= 0xC0
            {
                end = MAX_LINE - n;
            }
        }
        Codec::EucKr => {
            let mut at = 0;
            while at + 2 <= MAX_LINE {
                at += euc_char_len(&window[at..]);
            }
            end = at;
        }
        Codec::Latin1 => {}
    }
    if window[end - 1] == b'\r' {
        end -= 1;
    }
    Some(start + end)
}

pub fn line_end(buf: &[u8], start: usize, codec: Codec) -> usize {
    line_break(buf, start, codec).unwrap_or(buf.len())
}

/// Splits a buffer that starts at a line start into its lines, line ends included.
pub fn lines(buf: &[u8], codec: Codec) -> impl Iterator<Item = &[u8]> {
    let mut at = 0;
    std::iter::from_fn(move || {
        if at >= buf.len() {
            return None;
        }
        let end = line_end(buf, at, codec);
        let line = &buf[at..end];
        at = end;
        Some(line)
    })
}

/// The line without its line break.
pub fn trim_eol(line: &[u8]) -> &[u8] {
    match line.strip_suffix(b"\n") {
        Some(l) => l.strip_suffix(b"\r").unwrap_or(l),
        None => line,
    }
}

/// Whole lines with all their line breaks turned into `eol`.
pub fn with_eol<'a>(raw: &'a [u8], eol: &str) -> Cow<'a, [u8]> {
    // No supported encoding uses these bytes inside another character.
    let crlf = eol == "\r\n";
    let differs = |i: usize| (i > 0 && raw[i - 1] == b'\r') != crlf;
    if !memchr::memchr_iter(b'\n', raw).any(differs) {
        return Cow::Borrowed(raw);
    }
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 16);
    for line in raw.split_inclusive(|b| *b == b'\n') {
        match line.strip_suffix(b"\n") {
            Some(text) => {
                out.extend_from_slice(text.strip_suffix(b"\r").unwrap_or(text));
                out.extend_from_slice(eol.as_bytes());
            }
            None => out.extend_from_slice(line),
        }
    }
    Cow::Owned(out)
}

/// Bytes of one encoding re-encoded for a file in another one.
pub fn transcode(raw: &[u8], from: Codec, to: Codec) -> Option<Cow<'_, [u8]>> {
    if from == to || raw.is_ascii() {
        return Some(Cow::Borrowed(raw));
    }
    to.encode(&Decoded::new(raw, from).text).map(Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_line_breaks() {
        let mixed = b"a\r\nb\n\r\n\nc\rd";
        assert_eq!(*with_eol(mixed, "\n"), *b"a\nb\n\n\nc\rd");
        assert_eq!(*with_eol(mixed, "\r\n"), *b"a\r\nb\r\n\r\n\r\nc\rd");
        assert!(matches!(with_eol(b"a\r\n", "\r\n"), Cow::Borrowed(_)));
    }

    #[test]
    fn decodes_and_maps_cp949() {
        let raw = Codec::EucKr.encode("가a나").unwrap();
        assert_eq!(raw.len(), 5);
        assert_eq!(Codec::detect(&raw), Codec::EucKr);
        let d = Decoded::new(&raw, Codec::EucKr);
        assert_eq!(d.text, "가a나");
        assert_eq!(d.raw_offset(3), 2);
        assert_eq!(d.raw_offset(4), 3);
        assert_eq!(d.raw_offset(7), 5);
        assert!(Codec::EucKr.encode("🙂").is_none());
    }

    #[test]
    fn invalid_utf8_keeps_offsets() {
        let d = Decoded::new(b"a\xFF\xFEb", Codec::Utf8);
        assert_eq!(d.text, "a\u{FFFD}\u{FFFD}b");
        assert_eq!(d.raw_offset(7), 3);
    }

    #[test]
    fn long_lines_resync_after_an_insertion() {
        let mut state = 1u64;
        let text: Vec<u8> = (0..400_000)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                b'a' + (state >> 59) as u8 % 26
            })
            .collect();
        let mut other = b"inserted".to_vec();
        other.extend_from_slice(&text);
        let a: Vec<_> = lines(&text, Codec::Utf8).collect();
        let b: Vec<_> = lines(&other, Codec::Utf8).collect();
        assert!(a.iter().all(|l| l.len() <= MAX_LINE));
        assert_eq!(a.concat(), text);
        let common = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take_while(|(x, y)| x == y);
        assert!(common.count() + 5 > a.len());
    }

    #[test]
    fn soft_breaks_never_split_a_character() {
        for codec in [Codec::Utf8, Codec::EucKr] {
            let raw = codec
                .encode(&("a".to_owned() + &"한글".repeat(30_000)))
                .unwrap();
            let joined: String = lines(&raw, codec)
                .map(|l| Decoded::new(l, codec).text)
                .collect();
            assert!(!joined.contains('\u{FFFD}'));
        }
    }
}
