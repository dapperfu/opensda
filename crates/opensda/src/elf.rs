//! Read the loadable sections of a 32-bit ELF file.
//!
//! Used when `llvm-objcopy` is not installed. It takes what `objcopy -O ihex`
//! takes: every allocated section with file contents, at its load address (the
//! containing segment's `p_paddr`). Sections rather than whole segments,
//! because a segment can also cover the ELF headers.

use crate::ihex::{Image, Segment};

const SHT_NOBITS: u32 = 8;
const SHF_ALLOC: u32 = 2;
const PT_LOAD: u32 = 1;

struct Reader<'a> {
    data: &'a [u8],
    big: bool,
}

impl Reader<'_> {
    fn bytes(&self, at: usize, n: usize) -> Result<&[u8], String> {
        at.checked_add(n)
            .and_then(|end| self.data.get(at..end))
            .ok_or_else(|| "the ELF file is truncated".to_string())
    }
    fn u16(&self, at: usize) -> Result<usize, String> {
        let b = self.bytes(at, 2)?.try_into().unwrap();
        Ok(if self.big { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) } as usize)
    }
    fn u32(&self, at: usize) -> Result<u32, String> {
        let b = self.bytes(at, 4)?.try_into().unwrap();
        Ok(if self.big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
    }
}

pub fn parse(data: &[u8]) -> Result<Image, String> {
    let big = match data.get(..6) {
        Some([0x7f, b'E', b'L', b'F', 1, order @ (1 | 2)]) => *order == 2,
        Some([0x7f, b'E', b'L', b'F', ..]) => return Err("not a 32-bit ELF file".into()),
        _ => return Err("not an ELF file".into()),
    };
    let r = Reader { data, big };
    // Headers of `n` entries of `size` bytes from `off`, as file offsets.
    let table = |off: usize, size: usize, n: usize, min: usize| -> Result<Vec<usize>, String> {
        if n > 0 && size < min {
            return Err("the ELF file has a bad header size".into());
        }
        r.bytes(off, size * n)?;
        Ok((0..n).map(|i| off + i * size).collect())
    };
    // (offset, load address, size in the file) of each loaded segment.
    let mut segments = Vec::new();
    for h in table(r.u32(28)? as usize, r.u16(42)?, r.u16(44)?, 32)? {
        if r.u32(h)? == PT_LOAD {
            segments.push((r.u32(h + 4)?, r.u32(h + 12)?, r.u32(h + 16)?));
        }
    }
    if segments.is_empty() {
        return Err("the ELF file has no loadable segments (is it an unlinked object?)".into());
    }

    let mut parts: Vec<Segment> = Vec::new();
    for h in table(r.u32(32)? as usize, r.u16(46)?, r.u16(48)?, 40)? {
        let (kind, flags) = (r.u32(h + 4)?, r.u32(h + 8)?);
        let (off, size) = (r.u32(h + 16)?, r.u32(h + 20)?);
        if kind == 0 || kind == SHT_NOBITS || flags & SHF_ALLOC == 0 || size == 0 {
            continue;
        }
        let end = off as u64 + size as u64;
        let &(seg_off, paddr, _) = segments
            .iter()
            .find(|&&(o, _, n)| o <= off && end <= o as u64 + n as u64)
            .ok_or("the ELF file has a loadable section outside every segment")?;
        let addr = paddr
            .checked_add(off - seg_off)
            .filter(|a| *a as u64 + size as u64 <= 1 << 32)
            .ok_or("an ELF section goes past the 32-bit address space")?;
        parts.push(Segment { addr, data: r.bytes(off as usize, size as usize)?.to_vec() });
    }
    parts.sort_by_key(|s| s.addr);

    let mut image = Image { segments: Vec::new(), entry: Some(r.u32(24)?) };
    for part in parts {
        match image.segments.last_mut() {
            Some(last) if last.end() > part.addr as u64 => {
                return Err(format!("two ELF sections overlap at 0x{:08X}", part.addr))
            }
            Some(last) if last.end() == part.addr as u64 => last.data.extend(part.data),
            _ => image.segments.push(part),
        }
    }
    Ok(image)
}

/// A big-endian ELF with an uncovered header, `.text`, `.data` that runs at
/// another address than it is loaded at, `.bss` and a debug section.
#[cfg(test)]
pub fn sample() -> Vec<u8> {
    let mut f = vec![0u8; 0x200];
    let w16 = |f: &mut Vec<u8>, at: usize, v: u16| f[at..at + 2].copy_from_slice(&v.to_be_bytes());
    let w32 = |f: &mut Vec<u8>, at: usize, v: u32| f[at..at + 4].copy_from_slice(&v.to_be_bytes());
    f[..6].copy_from_slice(b"\x7fELF\x01\x02");
    w32(&mut f, 28, 52); // e_phoff
    w32(&mut f, 32, 0x138); // e_shoff
    for (at, v) in [(42, 32), (44, 2), (46, 40), (48, 5)] {
        w16(&mut f, at, v);
    }
    // The first segment starts at the ELF header, as LLD links it.
    for (i, seg) in [[1, 0, 0x00FA_0000, 0x00FA_0000, 0x108, 0x108], [1, 0x108, 0x4000_0000, 0x00FA_0108, 4, 0x20]]
        .iter()
        .enumerate()
    {
        for (j, v) in seg.iter().enumerate() {
            w32(&mut f, 52 + i * 32 + j * 4, *v);
        }
    }
    f[0x100..0x10C].copy_from_slice(b"TEXTtextDATA");
    // type, flags, addr, offset, size
    let sections: [[u32; 5]; 4] = [
        [1, 6, 0x00FA_0100, 0x100, 8],
        [1, 3, 0x4000_0000, 0x108, 4],
        [8, 3, 0x4000_0004, 0x10C, 0x1C],
        [1, 0, 0, 0x100, 12],
    ];
    for (i, s) in sections.iter().enumerate() {
        for (j, v) in s.iter().enumerate() {
            w32(&mut f, 0x138 + (i + 1) * 40 + 4 + j * 4, *v);
        }
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_sections_with_contents_at_their_load_address() {
        let image = parse(&sample()).unwrap();
        // .text and .data are adjacent when loaded; the header is left out.
        assert_eq!(image.segments, [Segment { addr: 0x00FA_0100, data: b"TEXTtextDATA".to_vec() }]);
    }

    #[test]
    fn rejects_damaged_files_without_panicking() {
        let elf = sample();
        for n in 0..elf.len() {
            let _ = parse(&elf[..n]);
        }
        assert!(parse(&elf[..0x150]).unwrap_err().contains("truncated"));
        let mut wide = elf.clone();
        wide[4] = 2;
        assert!(parse(&wide).unwrap_err().contains("32-bit"));
        let mut object = elf;
        object[44..46].copy_from_slice(&[0, 0]);
        assert!(parse(&object).unwrap_err().contains("no loadable segments"));
    }
}
