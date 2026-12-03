//! Intel HEX reader.
//!
//! Supports every record type in the Intel HEX specification (I8HEX, I16HEX
//! and I32HEX). Data records are collected into a sorted list of contiguous
//! segments; overlapping records are accepted only when they agree byte for
//! byte.

use std::fmt;

/// A contiguous run of bytes starting at `addr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub addr: u32,
    pub data: Vec<u8>,
}

impl Segment {
    /// One past the last address covered by this segment.
    pub fn end(&self) -> u64 {
        self.addr as u64 + self.data.len() as u64
    }
}

/// A parsed image: sorted, non-overlapping, maximally merged segments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Image {
    pub segments: Vec<Segment>,
    /// Start address from a type 03 or 05 record, if present.
    pub entry: Option<u32>,
}

impl Image {
    pub fn total_bytes(&self) -> usize {
        self.segments.iter().map(|s| s.data.len()).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// 1-based line number, or 0 for errors not tied to one line.
    pub line: usize,
    pub msg: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            write!(f, "{}", self.msg)
        } else {
            write!(f, "line {}: {}", self.line, self.msg)
        }
    }
}

impl std::error::Error for ParseError {}

fn err<T>(line: usize, msg: impl Into<String>) -> Result<T, ParseError> {
    Err(ParseError {
        line,
        msg: msg.into(),
    })
}

fn decode_hex(line: usize, s: &str) -> Result<Vec<u8>, ParseError> {
    if !s.len().is_multiple_of(2) {
        return err(line, "odd number of hex digits");
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.as_bytes().chunks(2) {
        let txt = std::str::from_utf8(pair).unwrap_or("??");
        match u8::from_str_radix(txt, 16) {
            Ok(b) => out.push(b),
            Err(_) => return err(line, format!("invalid hex digits {txt:?}")),
        }
    }
    Ok(out)
}

/// Parse the text of an Intel HEX file.
pub fn parse(text: &str) -> Result<Image, ParseError> {
    let mut chunks: Vec<(u64, Vec<u8>, usize)> = Vec::new();
    let mut base: u64 = 0;
    let mut entry = None;
    let mut saw_eof = false;

    for (idx, raw) in text.lines().enumerate() {
        let lineno = idx + 1;
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Some(body) = line.strip_prefix(':') else {
            return err(lineno, "record does not start with ':'");
        };
        let bytes = decode_hex(lineno, body)?;
        if bytes.len() < 5 {
            return err(lineno, "record too short");
        }
        let count = bytes[0] as usize;
        if bytes.len() != count + 5 {
            return err(
                lineno,
                format!(
                    "byte count {count} does not match record length {}",
                    bytes.len() - 5
                ),
            );
        }
        let sum = bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        if sum != 0 {
            let expected = bytes[..bytes.len() - 1]
                .iter()
                .fold(0u8, |a, &b| a.wrapping_add(b))
                .wrapping_neg();
            return err(
                lineno,
                format!(
                    "checksum mismatch (got {:02X}, expected {expected:02X})",
                    bytes[bytes.len() - 1]
                ),
            );
        }
        let offset = u16::from_be_bytes([bytes[1], bytes[2]]) as u64;
        let rtype = bytes[3];
        let data = &bytes[4..4 + count];

        match rtype {
            0x00 => {
                if !data.is_empty() {
                    let addr = base + offset;
                    if addr + data.len() as u64 > 1 << 32 {
                        return err(lineno, "data extends past the 4 GiB address space");
                    }
                    chunks.push((addr, data.to_vec(), lineno));
                }
            }
            0x01 => {
                saw_eof = true;
                break;
            }
            0x02 => {
                if count != 2 {
                    return err(lineno, "extended segment address record must hold 2 bytes");
                }
                base = (u16::from_be_bytes([data[0], data[1]]) as u64) << 4;
            }
            0x03 => {
                if count != 4 {
                    return err(lineno, "start segment address record must hold 4 bytes");
                }
                let cs = u16::from_be_bytes([data[0], data[1]]) as u32;
                let ip = u16::from_be_bytes([data[2], data[3]]) as u32;
                entry = Some((cs << 4).wrapping_add(ip));
            }
            0x04 => {
                if count != 2 {
                    return err(lineno, "extended linear address record must hold 2 bytes");
                }
                base = (u16::from_be_bytes([data[0], data[1]]) as u64) << 16;
            }
            0x05 => {
                if count != 4 {
                    return err(lineno, "start linear address record must hold 4 bytes");
                }
                entry = Some(u32::from_be_bytes([data[0], data[1], data[2], data[3]]));
            }
            other => return err(lineno, format!("unknown record type {other:02X}")),
        }
    }

    if !saw_eof {
        return err(0, "missing end-of-file record (file truncated?)");
    }

    // Stable sort keeps file order for equal addresses, so error messages
    // point at the later of two conflicting records.
    chunks.sort_by_key(|c| c.0);

    let mut segments: Vec<Segment> = Vec::new();
    for (addr, data, lineno) in chunks {
        if let Some(cur) = segments.last_mut() {
            let cur_end = cur.end();
            if addr <= cur_end {
                let overlap = ((cur_end - addr) as usize).min(data.len());
                let start_in_cur = (addr - cur.addr as u64) as usize;
                let existing = &cur.data[start_in_cur..start_in_cur + overlap];
                if let Some(i) = existing
                    .iter()
                    .zip(&data[..overlap])
                    .position(|(a, b)| a != b)
                {
                    return err(
                        lineno,
                        format!("conflicting data for address 0x{:08X}", addr + i as u64),
                    );
                }
                cur.data.extend_from_slice(&data[overlap..]);
                continue;
            }
        }
        segments.push(Segment {
            addr: addr as u32,
            data,
        });
    }

    Ok(Image { segments, entry })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linear_records_and_merges() {
        let text = "\
:020000040001F9
:0400000001020304F2
:0400040005060708DE
:0400050006070809D9
:0400000500010000F6
:00000001FF
";
        let img = parse(text).unwrap();
        assert_eq!(
            img.segments,
            vec![Segment {
                addr: 0x0001_0000,
                data: vec![1, 2, 3, 4, 5, 6, 7, 8, 9]
            }]
        );
        assert_eq!(img.entry, Some(0x0001_0000));
        assert_eq!(img.total_bytes(), 9);
    }

    #[test]
    fn keeps_gaps_as_separate_segments() {
        let text = ":01000000AA55\n:01001000BB34\n:00000001FF\n";
        let img = parse(text).unwrap();
        assert_eq!(img.segments.len(), 2);
        assert_eq!(
            img.segments[1],
            Segment {
                addr: 0x10,
                data: vec![0xBB]
            }
        );
    }

    #[test]
    fn segment_address_records() {
        let text = ":020000021000EC\n:0100040042B9\n:00000001FF\n";
        let img = parse(text).unwrap();
        assert_eq!(
            img.segments,
            vec![Segment {
                addr: 0x10004,
                data: vec![0x42]
            }]
        );
    }

    #[test]
    fn rejects_bad_checksum() {
        let e = parse(":0100000042BE\n:00000001FF\n").unwrap_err();
        assert_eq!(e.line, 1);
        assert!(e.msg.contains("checksum"), "{e}");
    }

    #[test]
    fn rejects_conflicting_overlap() {
        let e = parse(":01000000AA55\n:01000000BB44\n:00000001FF\n").unwrap_err();
        assert_eq!(e.line, 2);
        assert!(e.msg.contains("conflicting"), "{e}");
    }

    #[test]
    fn rejects_missing_eof() {
        let e = parse(":01000000AA55\n").unwrap_err();
        assert!(e.msg.contains("end-of-file"), "{e}");
    }

    #[test]
    fn ignores_crlf_and_blank_lines() {
        let img = parse(":01000000AA55\r\n\r\n:00000001FF\r\n").unwrap();
        assert_eq!(img.total_bytes(), 1);
    }
}
