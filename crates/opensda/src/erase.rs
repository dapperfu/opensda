//! Erase flash through a GDB server.
//!
//! The protocol's erase request (`vFlashErase`) is not enough on its own.
//! P&E's server, and ours, which copies it, only queue erase and write
//! requests. At `vFlashDone` they compare the queued data with the flash.
//! If any of it differs, they erase the whole flash module and program the
//! queued data; with nothing queued they do nothing at all. Both were checked
//! on an MPC5744P.
//!
//! So besides `vFlashErase`, the whole range is written with 0xFF.
//! - A deferred-erase server then erases exactly when the range is not
//!   blank already.
//! - A server that erases on request has erased already, and the 0xFF
//!   writes change nothing.
//!
//! A blank check afterwards confirms that the range reads back as 0xFF.

use std::error::Error;
use std::fmt;

use crate::flash::{self, Kind, Progress, Region};
use crate::report::{self, say};
use crate::rsp::{self, Client};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Pages read by the default (sampled) blank check.
const SAMPLE_PAGES: usize = 64;
const PAGE: u64 = 32;

/// A byte range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub end: u64,
}

impl Range {
    fn len(&self) -> u64 {
        self.end - self.start
    }
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:08X}..0x{:08X}", self.start, self.end)
    }
}

/// Parse `START+LEN` or `START..END` (each hex with `0x`, or decimal).
pub fn parse_range(s: &str) -> std::result::Result<Range, String> {
    let num = |t: &str| {
        flash::parse_number(t).ok_or_else(|| format!("invalid number '{t}' in range '{s}'"))
    };
    let (start, end) = if let Some((a, l)) = s.split_once('+') {
        let a = num(a)?;
        let end = a
            .checked_add(num(l)?)
            .ok_or_else(|| format!("range '{s}' overflows"))?;
        (a, end)
    } else if let Some((a, b)) = s.split_once("..") {
        (num(a)?, num(b)?)
    } else {
        return Err(format!(
            "invalid range '{s}' (use START+LEN or START..END, e.g. 0x01000000+0x40000)"
        ));
    };
    if end <= start {
        return Err(format!("range '{s}' is empty"));
    }
    Ok(Range { start, end })
}

/// The largest flash region: what `opensda erase` erases when no range is
/// given. On the MPC57xx parts this is the code flash; the small UTEST
/// (one-time programmable) and data flash regions are left alone.
pub fn default_range(map: &[Region]) -> Option<Range> {
    map.iter()
        .filter(|r| r.kind == Kind::Flash)
        .max_by_key(|r| r.length)
        .map(|r| Range {
            start: r.start,
            end: r.end(),
        })
}

/// Map `ranges` onto the flash regions, widened to whole erase blocks and
/// merged. Every byte must be in flash.
pub fn plan(map: &[Region], ranges: &[Range]) -> std::result::Result<Vec<Range>, String> {
    let mut spans: Vec<Range> = Vec::new();
    for range in ranges {
        let mut addr = range.start;
        while addr < range.end {
            let Some(region) = map.iter().find(|r| r.start <= addr && addr < r.end()) else {
                return Err(format!(
                    "0x{addr:08X} is outside the target memory map, so it cannot be erased"
                ));
            };
            if region.kind != Kind::Flash {
                return Err(format!(
                    "0x{addr:08X} is in {} memory, not flash",
                    if region.kind == Kind::Ram { "RAM" } else { "read-only" }
                ));
            }
            let piece_end = range.end.min(region.end());
            let (lo, hi) = match region.blocksize {
                Some(bs) => (
                    region.start + (addr - region.start) / bs * bs,
                    (region.start + (piece_end - region.start).div_ceil(bs) * bs)
                        .min(region.end()),
                ),
                None => (addr, piece_end),
            };
            spans.push(Range { start: lo, end: hi });
            addr = piece_end;
        }
    }
    spans.sort_by_key(|r| r.start);
    let mut merged: Vec<Range> = Vec::new();
    for s in spans {
        match merged.last_mut() {
            Some(m) if s.start <= m.end => m.end = m.end.max(s.end),
            _ => merged.push(s),
        }
    }
    Ok(merged)
}

pub struct Options {
    /// Read back every byte instead of a sample when the server has no qCRC.
    pub full_check: bool,
    pub verbose: bool,
}

/// Erase `ranges` (or the default range when empty), then blank-check them.
pub fn run(client: &mut Client, ranges: &[Range], opts: &Options) -> Result<()> {
    let map = flash::read_memory_map(client, opts.verbose)?.ok_or(
        "the server sent no memory map, so it is unknown which addresses are flash",
    )?;
    let requested = if ranges.is_empty() {
        let r = default_range(&map).ok_or("the server's memory map has no flash")?;
        say!("No range given: erasing the largest flash region, {r}");
        vec![r]
    } else {
        ranges.to_vec()
    };
    let spans = plan(&map, &requested)?;
    for s in &spans {
        say!("Erasing {s} ({})", flash::human(s.len()));
    }

    let total: usize = spans.iter().map(|s| s.len() as usize).sum();
    let mut p = Progress::new("Sending", total, opts.verbose);
    for s in &spans {
        client.flash_erase(s.start, s.len())?;
    }
    let ff = vec![0xFFu8; 0x10000];
    for s in &spans {
        let mut addr = s.start;
        while addr < s.end {
            report::check()?;
            let n = (s.end - addr).min(ff.len() as u64) as usize;
            client.flash_write(addr, &ff[..n], &mut |k| p.add(k))?;
            addr += n as u64;
        }
    }
    p.finish();
    flash::commit(client, "Erasing", total as u64)?;

    blank_check(client, &spans, opts)
}

/// GDB's CRC-32 of `len` bytes of 0xFF.
fn erased_crc(len: u64) -> u32 {
    let ff = [0xFFu8; 4096];
    let mut crc = 0xffff_ffff;
    let mut left = len;
    while left > 0 {
        let n = left.min(ff.len() as u64) as usize;
        crc = rsp::gdb_crc32(&ff[..n], crc);
        left -= n as u64;
    }
    crc
}

/// Up to `count` 32-byte pages spread evenly over `spans`, plus the first and
/// last page of each span.
fn sample_pages(spans: &[Range], count: usize) -> Vec<Range> {
    let mut pages = Vec::new();
    let total: u64 = spans.iter().map(Range::len).sum();
    let step = (total / count as u64).max(PAGE) / PAGE * PAGE;
    let mut offset = 0;
    for s in spans {
        let page = |a: u64| Range {
            start: a,
            end: (a + PAGE).min(s.end),
        };
        pages.push(page(s.start));
        // The next sample point at or after this span's start.
        let mut a = s.start + (step - offset % step) % step;
        while a < s.end {
            pages.push(page(a));
            a += step;
        }
        pages.push(page(s.end.saturating_sub(PAGE).max(s.start)));
        offset += s.len();
    }
    pages.sort_by_key(|p| p.start);
    pages.dedup();
    pages
}

/// Check that `spans` read back as 0xFF: exactly by qCRC when the server
/// computes it, otherwise by reading memory back (a sample of pages unless
/// `full_check`).
fn blank_check(client: &mut Client, spans: &[Range], opts: &Options) -> Result<()> {
    let mut crc_supported = true;
    for s in spans {
        match client.crc(s.start, s.len()) {
            Ok(Some(crc)) => {
                let want = erased_crc(s.len());
                if crc != want {
                    return Err(format!(
                        "blank check failed: {s} is not erased (CRC {crc:08x}, \
                         {want:08x} expected for all 0xFF)"
                    )
                    .into());
                }
            }
            Ok(None) | Err(rsp::Error::Remote(_)) => {
                crc_supported = false;
                break;
            }
            Err(e) => return Err(e.into()),
        }
    }
    if crc_supported {
        say!("Blank check  ok (qCRC of every byte)");
        return Ok(());
    }

    let pages = if opts.full_check {
        spans.to_vec()
    } else {
        sample_pages(spans, SAMPLE_PAGES)
    };
    let total = pages.iter().map(|p| p.len() as usize).sum();
    let mut p = Progress::new("Blank check", total, opts.verbose);
    for page in &pages {
        let got = client.read_memory(page.start, page.len() as usize)?;
        if let Some(i) = got.iter().position(|&b| b != 0xFF) {
            return Err(format!(
                "blank check failed: 0x{:08X} reads 0x{:02X} after the erase \
                 (the server acknowledged the erase but the flash is not blank)",
                page.start + i as u64,
                got[i]
            )
            .into());
        }
        p.add(page.len() as usize);
    }
    let note = if opts.full_check {
        "read back".to_string()
    } else {
        format!("{} sampled pages read back", pages.len())
    };
    p.finish_with(&note);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> Vec<Region> {
        flash::parse_memory_map(
            r#"<memory-map>
  <memory type="ram" start="0x0" length="0x400000"/>
  <memory type="flash" start="0x400000" length="0x4000"><property name="blocksize">0x800</property></memory>
  <memory type="flash" start="0x800000" length="0x14000"><property name="blocksize">0x800</property></memory>
  <memory type="flash" start="0xf98000" length="0x268000"><property name="blocksize">0x800</property></memory>
  <memory type="rom" start="0xffff0000" length="0x100"/>
</memory-map>"#,
        )
        .unwrap()
    }

    #[test]
    fn parses_ranges() {
        assert_eq!(
            parse_range("0x1000000+0x40000").unwrap(),
            Range {
                start: 0x100_0000,
                end: 0x104_0000
            }
        );
        assert_eq!(
            parse_range("0xF98000..0xFA0000").unwrap(),
            Range {
                start: 0xF9_8000,
                end: 0xFA_0000
            }
        );
        assert!(parse_range("0x1000").unwrap_err().contains("START+LEN"));
        assert!(parse_range("0x2000..0x1000").unwrap_err().contains("empty"));
        assert!(parse_range("0x10+zz").unwrap_err().contains("invalid number"));
    }

    #[test]
    fn default_is_the_largest_flash_region() {
        assert_eq!(
            default_range(&map()),
            Some(Range {
                start: 0xF9_8000,
                end: 0x120_0000
            })
        );
    }

    #[test]
    fn plan_widens_to_blocks_and_merges() {
        let p = plan(
            &map(),
            &[
                parse_range("0xF98100+0x10").unwrap(),
                parse_range("0xF98700..0xF98900").unwrap(),
                parse_range("0x1000000+0x800").unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(
            p,
            vec![
                Range {
                    start: 0xF9_8000,
                    end: 0xF9_9000
                },
                Range {
                    start: 0x100_0000,
                    end: 0x100_0800
                }
            ]
        );
    }

    #[test]
    fn plan_rejects_ram_rom_and_unmapped() {
        assert!(plan(&map(), &[parse_range("0x1000+4").unwrap()])
            .unwrap_err()
            .contains("RAM"));
        assert!(plan(&map(), &[parse_range("0xFFFF0000+4").unwrap()])
            .unwrap_err()
            .contains("read-only"));
        assert!(plan(&map(), &[parse_range("0x1200000+4").unwrap()])
            .unwrap_err()
            .contains("outside"));
    }

    #[test]
    fn samples_cover_both_ends_of_every_span() {
        let spans = [
            Range {
                start: 0x1000,
                end: 0x2000,
            },
            Range {
                start: 0x10_0000,
                end: 0x14_0000,
            },
        ];
        let pages = sample_pages(&spans, 16);
        for s in &spans {
            assert!(pages.iter().any(|p| p.start == s.start));
            assert!(pages.iter().any(|p| p.end == s.end));
        }
        assert!(pages.iter().all(|p| p.len() <= PAGE && p.start % PAGE == 0));
        assert!(pages.len() <= 16 + 2 * spans.len());
        assert!(pages.windows(2).all(|w| w[0].start < w[1].start));
    }

    #[test]
    fn crc_of_erased_flash() {
        assert_eq!(erased_crc(3), rsp::gdb_crc32(&[0xFF; 3], 0xffff_ffff));
        assert_eq!(
            erased_crc(5000),
            rsp::gdb_crc32(&vec![0xFF; 5000], 0xffff_ffff)
        );
    }
}
