//! Program an image through a GDB server, the way GDB's `load` does it.
//!
//! The server's memory map decides how each byte is written: bytes in flash
//! regions are erased block by block with `vFlashErase` and written with
//! `vFlashWrite`/`vFlashDone`; bytes in RAM use plain memory writes. Without
//! a memory map, everything is a plain memory write, exactly as in GDB.

use std::error::Error;
use std::io::IsTerminal;
use std::time::Instant;

use crate::ihex::Image;
use crate::report::{self, say, Event};
use crate::rsp::{self, Client};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Ram,
    Rom,
    Flash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub kind: Kind,
    pub start: u64,
    pub length: u64,
    pub blocksize: Option<u64>,
}

impl Region {
    pub fn end(&self) -> u64 {
        self.start + self.length
    }
}

/// A number in hex (`0x` prefix) or decimal.
pub fn parse_number(s: &str) -> Option<u64> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = tag;
    while let Some(pos) = rest.find(name) {
        let before_ok = pos == 0 || rest[..pos].ends_with(|c: char| c.is_whitespace());
        let after = rest[pos + name.len()..].trim_start();
        if before_ok {
            if let Some(after_eq) = after.strip_prefix('=') {
                let after_eq = after_eq.trim_start();
                let quote = after_eq.chars().next()?;
                if quote == '"' || quote == '\'' {
                    let body = &after_eq[1..];
                    return body.find(quote).map(|end| &body[..end]);
                }
            }
        }
        rest = &rest[pos + name.len()..];
    }
    None
}

/// Parse GDB memory-map XML (`<memory-map>` with `<memory>` elements).
pub fn parse_memory_map(xml: &str) -> std::result::Result<Vec<Region>, String> {
    let mut regions = Vec::new();
    let mut rest = xml;
    while let Some(pos) = rest.find("<memory") {
        let after = &rest[pos + "<memory".len()..];
        // Skip <memory-map> and anything else that only starts with "<memory".
        if !after.starts_with(|c: char| c.is_whitespace() || c == '/' || c == '>') {
            rest = after;
            continue;
        }
        let close = after.find('>').ok_or("unterminated <memory> tag")?;
        let tag = &after[..close];
        let self_closing = tag.trim_end().ends_with('/');
        let mut body = "";
        rest = &after[close + 1..];
        if !self_closing {
            let end = rest.find("</memory>").ok_or("missing </memory>")?;
            body = &rest[..end];
            rest = &rest[end + "</memory>".len()..];
        }

        let kind = match attribute(tag, "type") {
            Some("ram") => Kind::Ram,
            Some("rom") => Kind::Rom,
            Some("flash") => Kind::Flash,
            other => return Err(format!("unknown memory type {other:?}")),
        };
        let start = attribute(tag, "start")
            .and_then(parse_number)
            .ok_or("memory region without a valid start")?;
        let length = attribute(tag, "length")
            .and_then(parse_number)
            .ok_or("memory region without a valid length")?;

        let mut blocksize = None;
        let mut props = body;
        while let Some(p) = props.find("<property") {
            let after = &props[p..];
            let Some(gt) = after.find('>') else { break };
            let ptag = &after[..gt];
            let Some(end) = after.find("</property>") else {
                break;
            };
            if attribute(ptag, "name") == Some("blocksize") {
                blocksize = parse_number(&after[gt + 1..end]).filter(|&b| b > 0);
            }
            props = &after[end + "</property>".len()..];
        }

        regions.push(Region {
            kind,
            start,
            length,
            blocksize,
        });
    }
    regions.sort_by_key(|r| r.start);
    Ok(regions)
}

/// What to send, in order: plain writes, flash erases, flash writes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan<'a> {
    pub ram: Vec<(u64, &'a [u8])>,
    pub erase: Vec<(u64, u64)>,
    pub flash: Vec<(u64, &'a [u8])>,
    /// Flash regions without a block size, which the server erases as given.
    pub unaligned_erase: bool,
}

/// Split the image across the memory map. `None` means no map: plain writes.
pub fn plan<'a>(image: &'a Image, map: Option<&[Region]>) -> std::result::Result<Plan<'a>, String> {
    let mut plan = Plan::default();
    let Some(map) = map else {
        plan.ram = image
            .segments
            .iter()
            .map(|s| (s.addr as u64, &s.data[..]))
            .collect();
        return Ok(plan);
    };

    // Erase ranges per region index, merged as they are added.
    let mut erase: Vec<(usize, u64, u64)> = Vec::new();
    for seg in &image.segments {
        let mut addr = seg.addr as u64;
        let end = seg.end();
        while addr < end {
            let Some((ri, region)) = map
                .iter()
                .enumerate()
                .find(|(_, r)| r.start <= addr && addr < r.end())
            else {
                return Err(format!(
                    "image data at 0x{addr:08X} is outside the target memory map"
                ));
            };
            let piece_end = end.min(region.end());
            let off = (addr - seg.addr as u64) as usize;
            let data = &seg.data[off..off + (piece_end - addr) as usize];
            match region.kind {
                Kind::Rom => {
                    return Err(format!("image data at 0x{addr:08X} is in read-only memory"))
                }
                Kind::Ram => plan.ram.push((addr, data)),
                Kind::Flash => {
                    plan.flash.push((addr, data));
                    let (lo, hi) = match region.blocksize {
                        Some(bs) => {
                            let lo = region.start + (addr - region.start) / bs * bs;
                            let hi = region.start + (piece_end - region.start).div_ceil(bs) * bs;
                            (lo, hi.min(region.end()))
                        }
                        None => {
                            plan.unaligned_erase = true;
                            (addr, piece_end)
                        }
                    };
                    match erase.last_mut() {
                        Some((r, _, e)) if *r == ri && lo <= *e => *e = (*e).max(hi),
                        _ => erase.push((ri, lo, hi)),
                    }
                }
            }
            addr = piece_end;
        }
    }
    plan.erase = erase.into_iter().map(|(_, lo, hi)| (lo, hi - lo)).collect();
    Ok(plan)
}

/// One-line progress on stderr: live percentage on a terminal, a summary
/// line either way.
pub struct Progress {
    label: &'static str,
    total: usize,
    done: usize,
    shown: Option<usize>,
    live: bool,
    reporter: Option<report::Reporter>,
    start: Instant,
}

impl Progress {
    pub fn new(label: &'static str, total: usize, quiet_live: bool) -> Self {
        let reporter = report::current();
        let mut p = Progress {
            label,
            total,
            done: 0,
            shown: None,
            live: reporter.is_some() || (!quiet_live && std::io::stderr().is_terminal()),
            reporter,
            start: Instant::now(),
        };
        p.add(0);
        p
    }

    pub fn add(&mut self, n: usize) {
        self.done += n;
        if !self.live {
            return;
        }
        let pct = (self.done * 100).checked_div(self.total).unwrap_or(100);
        if self.shown != Some(pct) {
            self.shown = Some(pct);
            match &self.reporter {
                Some(r) => r.emit(Event::Progress {
                    phase: self.label.to_string(),
                    done: self.done as u64,
                    total: self.total as u64,
                }),
                None => eprint!("\r{:<12} {pct:3}%", self.label),
            }
        }
    }

    pub fn finish(self) {
        self.finish_with("");
    }

    /// Finish with a note appended to the summary line.
    pub fn finish_with(self, note: &str) {
        let secs = self.start.elapsed().as_secs_f64();
        let rate = if secs > 0.0 {
            self.total as f64 / 1024.0 / secs
        } else {
            0.0
        };
        if self.live && self.reporter.is_none() {
            eprint!("\r");
        }
        let note = if note.is_empty() {
            String::new()
        } else {
            format!(", {note}")
        };
        say!(
            "{:<12} 100%  {} in {secs:.1}s ({rate:.1} KiB/s{note})",
            self.label,
            human(self.total as u64)
        );
    }
}

/// Send `vFlashDone` and report how long it took. Servers such as P&E's
/// queue every `vFlashErase`/`vFlashWrite` and do all the erasing and
/// programming here, so this is usually the slow step.
pub fn commit(client: &mut Client, label: &str, bytes: u64) -> Result<()> {
    report::commit()?;
    let reporter = report::current();
    if let Some(r) = &reporter {
        // The server's own progress, when it sends any, takes over from here.
        r.emit(Event::Progress { phase: "Waiting for server".to_string(), done: 0, total: 0 });
    }
    let live = reporter.is_none() && std::io::stderr().is_terminal();
    if live {
        eprint!("{label:<12} ...");
    }
    let start = Instant::now();
    let r = client.flash_done(bytes);
    if live {
        // Keep an error message off the "..." line.
        eprint!("{}", if r.is_ok() { "\r" } else { "\n" });
    }
    r?;
    say!("{label:<12} done in {:.1}s", start.elapsed().as_secs_f64());
    Ok(())
}

pub fn human(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.2} MiB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.1} KiB", n as f64 / 1024.0)
    } else {
        format!("{n} bytes")
    }
}

pub struct Options {
    pub verify: bool,
    pub verbose: bool,
}

/// The server's memory map, or `None` when it has none.
pub fn read_memory_map(client: &mut Client, verbose: bool) -> Result<Option<Vec<Region>>> {
    let Some(xml) = client.memory_map()? else {
        return Ok(None);
    };
    let regions = parse_memory_map(&xml).map_err(|e| format!("bad memory map from server: {e}"))?;
    if verbose {
        for r in &regions {
            say!(
                "memory map: {:?} 0x{:08X}..0x{:08X}{}",
                r.kind,
                r.start,
                r.end(),
                r.blocksize
                    .map(|b| format!(" blocksize 0x{b:X}"))
                    .unwrap_or_default()
            );
        }
    }
    Ok(Some(regions))
}

/// Program `image` through `client`, then verify it if asked.
pub fn run(client: &mut Client, image: &Image, opts: &Options) -> Result<()> {
    let map = read_memory_map(client, opts.verbose)?;
    if map.is_none() {
        say!(
            "warning: the server sent no memory map; using plain memory writes \
             (the server must program flash on its own)"
        );
    }

    let plan = plan(image, map.as_deref())?;
    if plan.unaligned_erase {
        say!(
            "warning: a flash region has no block size; erasing only the bytes being written"
        );
    }

    if !plan.ram.is_empty() {
        let total = plan.ram.iter().map(|(_, d)| d.len()).sum();
        let label = if map.is_some() {
            "Writing RAM"
        } else {
            "Writing"
        };
        let mut p = Progress::new(label, total, opts.verbose);
        for &(addr, data) in &plan.ram {
            report::check()?;
            client.write_memory(addr, data, &mut |n| p.add(n))?;
        }
        p.finish();
    }

    if !plan.flash.is_empty() {
        // Erase requests and data go to the server first. Some servers erase
        // and program as the requests arrive; others (P&E's, and ours) only
        // queue them and do everything at vFlashDone, erasing the whole
        // flash module. So the two phases are reported as what is measured:
        // sending, then the wait for vFlashDone.
        if opts.verbose {
            for &(addr, len) in &plan.erase {
                say!("erase request 0x{addr:08X}..0x{:08X}", addr + len);
            }
        }
        let total: usize = plan.flash.iter().map(|(_, d)| d.len()).sum();
        let mut p = Progress::new("Sending", total, opts.verbose);
        for &(addr, len) in &plan.erase {
            client.flash_erase(addr, len)?;
        }
        for &(addr, data) in &plan.flash {
            report::check()?;
            client.flash_write(addr, data, &mut |n| p.add(n))?;
        }
        p.finish();
        commit(client, "Programming", total as u64)?;
    }

    if opts.verify {
        verify(client, image, opts.verbose)?;
    }
    Ok(())
}

/// End the session: reset the target with the monitor command `reset_cmd`
/// and detach so it runs, or leave it halted when `reset_cmd` is `None`.
pub fn finish(client: &mut Client, reset_cmd: Option<&str>) -> Result<()> {
    let Some(cmd) = reset_cmd else {
        say!("Target left halted");
        return Ok(());
    };
    if !reset(client, cmd)? {
        say!("warning: the server does not support monitor commands; target not reset");
    }
    client.detach()?;
    Ok(())
}

/// Reset the target with the monitor command `cmd`. P&E's `reset` leaves
/// the core halted at the reset vector; detaching afterwards lets it run.
/// `Ok(false)` means the server has no monitor commands.
pub fn reset(client: &mut Client, cmd: &str) -> Result<bool> {
    let Some(out) = client.monitor(cmd)? else {
        return Ok(false);
    };
    let out = out.trim();
    if monitor_failed(out) {
        return Err(format!("monitor {cmd} failed: {out}").into());
    }
    if !out.is_empty() {
        say!("{out}");
    }
    say!("Reset target (monitor {cmd})");
    Ok(true)
}

/// Servers report monitor failures as console text, not as error replies:
/// ours says "Error: …" or "Unknown monitor command: …", P&E's says
/// "Unrecognized Command: …".
fn monitor_failed(out: &str) -> bool {
    let lower = out.to_ascii_lowercase();
    ["error", "unknown monitor command", "unrecognized command"]
        .iter()
        .any(|p| lower.starts_with(p))
}

/// Bytes read back at a time by `verify`, so that progress moves.
const VERIFY_CHUNK: usize = 4096;

/// Compare target memory with `image`: by `qCRC` when the server computes
/// it, otherwise by reading memory back.
pub fn verify(client: &mut Client, image: &Image, verbose: bool) -> Result<()> {
    let mut p = Progress::new("Verifying", image.total_bytes(), verbose);
    let mut use_crc = true;
    let mut read_back = false;
    for seg in &image.segments {
        let addr = seg.addr as u64;
        if use_crc {
            match client.crc(addr, seg.data.len() as u64) {
                Ok(Some(crc)) => {
                    let want = rsp::gdb_crc32(&seg.data, 0xffff_ffff);
                    if crc != want {
                        return Err(format!(
                            "verify failed: 0x{addr:08X}..0x{:08X} has CRC {crc:08x}, expected {want:08x}",
                            seg.end()
                        )
                        .into());
                    }
                    p.add(seg.data.len());
                    continue;
                }
                Ok(None) | Err(rsp::Error::Remote(_)) => use_crc = false,
                Err(e) => return Err(e.into()),
            }
        }
        read_back = true;
        for (addr, want) in (addr..).step_by(VERIFY_CHUNK).zip(seg.data.chunks(VERIFY_CHUNK)) {
            report::check()?;
            let got = client.read_memory(addr, want.len())?;
            if let Some(i) = got.iter().zip(want).position(|(a, b)| a != b) {
                return Err(format!(
                    "verify failed at 0x{:08X}: read 0x{:02X}, expected 0x{:02X}",
                    addr + i as u64,
                    got[i],
                    want[i]
                )
                .into());
            }
            p.add(want.len());
        }
    }
    p.finish_with(if read_back { "read back" } else { "qCRC" });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ihex::Segment;

    const MAP: &str = r#"<?xml version="1.0"?>
<!DOCTYPE memory-map PUBLIC "+//IDN gnu.org//DTD GDB Memory Map V1.0//EN" "http://sourceware.org/gdb/gdb-memory-map.dtd">
<memory-map>
  <memory type="flash" start="0x00F98000" length="0x8000">
    <property name="blocksize">0x4000</property>
  </memory>
  <memory type="flash" start="0x01000000" length="0x40000">
    <property name = 'blocksize'>0x10000</property>
  </memory>
  <memory type="ram" start="0x40000000" length="0x60000"/>
  <memory type="rom" start="0xFFFFC000" length="16384"/>
</memory-map>"#;

    #[test]
    fn parses_memory_map() {
        let m = parse_memory_map(MAP).unwrap();
        assert_eq!(
            m,
            vec![
                Region {
                    kind: Kind::Flash,
                    start: 0xF98000,
                    length: 0x8000,
                    blocksize: Some(0x4000)
                },
                Region {
                    kind: Kind::Flash,
                    start: 0x1000000,
                    length: 0x40000,
                    blocksize: Some(0x10000)
                },
                Region {
                    kind: Kind::Ram,
                    start: 0x40000000,
                    length: 0x60000,
                    blocksize: None
                },
                Region {
                    kind: Kind::Rom,
                    start: 0xFFFFC000,
                    length: 0x4000,
                    blocksize: None
                },
            ]
        );
    }

    fn image(segs: &[(u32, usize)]) -> Image {
        Image {
            segments: segs
                .iter()
                .map(|&(addr, n)| Segment {
                    addr,
                    data: vec![0xA5; n],
                })
                .collect(),
            entry: None,
        }
    }

    #[test]
    fn plans_block_aligned_erases_per_region() {
        let map = parse_memory_map(MAP).unwrap();
        // One segment in each flash region (the second spills into a
        // second block) and one in RAM.
        let img = image(&[(0xF9C010, 0x10), (0x1000000, 0x10010), (0x40000100, 4)]);
        let p = plan(&img, Some(&map)).unwrap();
        assert_eq!(p.erase, vec![(0xF9C000, 0x4000), (0x1000000, 0x20000)]);
        assert_eq!(p.flash.len(), 2);
        assert_eq!(p.ram, vec![(0x40000100, &[0xA5u8; 4][..])]);
        assert!(!p.unaligned_erase);
    }

    #[test]
    fn merges_erases_within_a_region() {
        let map = parse_memory_map(MAP).unwrap();
        let img = image(&[(0xF98000, 0x10), (0xF98100, 0x10), (0xF9C000, 4)]);
        let p = plan(&img, Some(&map)).unwrap();
        assert_eq!(p.erase, vec![(0xF98000, 0x8000)]);
    }

    #[test]
    fn splits_a_segment_that_crosses_regions() {
        let map = vec![
            Region {
                kind: Kind::Flash,
                start: 0,
                length: 0x100,
                blocksize: Some(0x40),
            },
            Region {
                kind: Kind::Flash,
                start: 0x100,
                length: 0x100,
                blocksize: Some(0x80),
            },
        ];
        let img = image(&[(0xF0, 0x20)]);
        let p = plan(&img, Some(&map)).unwrap();
        assert_eq!(
            p.flash
                .iter()
                .map(|(a, d)| (*a, d.len()))
                .collect::<Vec<_>>(),
            vec![(0xF0, 0x10), (0x100, 0x10)]
        );
        assert_eq!(p.erase, vec![(0xC0, 0x40), (0x100, 0x80)]);
    }

    #[test]
    fn rejects_rom_and_unmapped_data() {
        let map = parse_memory_map(MAP).unwrap();
        assert!(plan(&image(&[(0xFFFFC000, 4)]), Some(&map))
            .unwrap_err()
            .contains("read-only"));
        assert!(plan(&image(&[(0x2000_0000, 4)]), Some(&map))
            .unwrap_err()
            .contains("outside"));
    }

    #[test]
    fn monitor_failure_text() {
        assert!(monitor_failed("Unrecognized Command: rset")); // P&E
        assert!(monitor_failed("Unknown monitor command: rset")); // ours
        assert!(monitor_failed("Error: target not halted"));
        assert!(!monitor_failed("Command Executed successfully: reset"));
        assert!(!monitor_failed(""));
    }

    #[test]
    fn no_map_means_plain_writes() {
        let img = image(&[(0x1000, 8)]);
        let p = plan(&img, None).unwrap();
        assert_eq!(p.ram.len(), 1);
        assert!(p.erase.is_empty() && p.flash.is_empty());
    }
}
