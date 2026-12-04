//! MPC5744P C55 flash erase/program through target memory writes.
//!
//! Only the JTAG/OnCE simulator (`sim.rs`) uses this. The server programs flash
//! through `target::pe`, which follows P&E's flow (queue until `vFlashDone`,
//! erase the code module, program 128-byte blocks) and NXP's C55 driver
//! sequence verified on hardware (`docs/parity.md`). Values tagged `[HW]` match
//! that; anything else is unverified.

use super::MemAccess;
use crate::jtag::{JtagError, Result};

/// C55FMC register block base. [ASSUMED]
pub const C55FMC_BASE: u32 = 0xFFFE_0000;
/// Register offsets. [ASSUMED]
pub const MCR: u32 = 0x00;
pub const LOCK0: u32 = 0x10;
pub const LOCK1: u32 = 0x14;
pub const LOCK2: u32 = 0x18;
pub const SEL0: u32 = 0x38;
pub const SEL1: u32 = 0x3C;
pub const SEL2: u32 = 0x40;

/// MCR bits (LSB = 0). [docs/references.md: NXP SSD driver headers]
pub const MCR_EHV: u32 = 0x0001;
/// [HW] ERS/PGM as NXP's C55 driver for MPC5744P uses them.
pub const MCR_ERS: u32 = 0x0004;
pub const MCR_PGM: u32 = 0x0010;
pub const MCR_DONE: u32 = 0x0400;
/// [HW] MCR reads 0x600 (DONE|PEG) when idle on a DEVKIT-MPC5744P.
pub const MCR_PEG: u32 = 0x0200;

/// Program page: up to 32 bytes, 32-byte aligned. [ASSUMED]
pub const PAGE_SIZE: u32 = 32;
/// Erased flash value.
pub const ERASED: u8 = 0xFF;

/// Address space a block's lock/select bit lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    /// LOCK0/SEL0 bits 0..15.
    Low,
    /// LOCK0/SEL0 bits 16..31.
    Mid,
    /// LOCK1/SEL1.
    High,
    /// LOCK2/SEL2 (256 KB blocks).
    Large,
}

impl Space {
    pub fn lock_reg(self) -> u32 {
        match self {
            Space::Low | Space::Mid => LOCK0,
            Space::High => LOCK1,
            Space::Large => LOCK2,
        }
    }
    pub fn sel_reg(self) -> u32 {
        match self {
            Space::Low | Space::Mid => SEL0,
            Space::High => SEL1,
            Space::Large => SEL2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlashBlock {
    pub base: u32,
    pub size: u32,
    pub space: Space,
    pub bit: u32,
}

impl FlashBlock {
    pub fn mask(&self) -> u32 {
        1 << (self.bit + if self.space == Space::Mid { 16 } else { 0 })
    }
    pub fn contains(&self, a: u32) -> bool {
        a >= self.base && a - self.base < self.size
    }
}

const fn blk(base: u32, size: u32, space: Space, bit: u32) -> FlashBlock {
    FlashBlock { base, size, space, bit }
}

/// MPC5744P code flash map. [HW] block sizes and addresses from the implemented
/// SEL bits (SEL0 bits 18-19, SEL1 0x3F, SEL2 0xFF); which of the two 16 KB
/// blocks is SEL0 bit 18 and which is bit 19 is not confirmed.
pub const BLOCKS: &[FlashBlock] = &[
    blk(0x00F9_8000, 0x4000, Space::Mid, 2),
    blk(0x00F9_C000, 0x4000, Space::Mid, 3),
    blk(0x00FA_0000, 0x1_0000, Space::High, 0),
    blk(0x00FB_0000, 0x1_0000, Space::High, 1),
    blk(0x00FC_0000, 0x1_0000, Space::High, 2),
    blk(0x00FD_0000, 0x1_0000, Space::High, 3),
    blk(0x00FE_0000, 0x1_0000, Space::High, 4),
    blk(0x00FF_0000, 0x1_0000, Space::High, 5),
    blk(0x0100_0000, 0x4_0000, Space::Large, 0),
    blk(0x0104_0000, 0x4_0000, Space::Large, 1),
    blk(0x0108_0000, 0x4_0000, Space::Large, 2),
    blk(0x010C_0000, 0x4_0000, Space::Large, 3),
    blk(0x0110_0000, 0x4_0000, Space::Large, 4),
    blk(0x0114_0000, 0x4_0000, Space::Large, 5),
    blk(0x0118_0000, 0x4_0000, Space::Large, 6),
    blk(0x011C_0000, 0x4_0000, Space::Large, 7),
];

pub const FLASH_START: u32 = 0x00F9_8000;
/// Code flash ends at 0x011F_FFFF; 0x0120_0000 up is unmapped. [HW]
pub const FLASH_END: u32 = 0x0120_0000;

pub fn block_at(addr: u32) -> Option<&'static FlashBlock> {
    BLOCKS.iter().find(|b| b.contains(addr))
}

pub fn is_flash(addr: u32) -> bool {
    (FLASH_START..FLASH_END).contains(&addr)
}

/// C55 flash driver.
pub struct C55Flash {
    pub base: u32,
    pub poll_limit: u32,
}

impl Default for C55Flash {
    fn default() -> Self {
        C55Flash { base: C55FMC_BASE, poll_limit: 100_000 }
    }
}

impl C55Flash {
    fn rd(&self, m: &mut dyn MemAccess, off: u32) -> Result<u32> {
        m.read_u32(self.base + off)
    }
    fn wr(&self, m: &mut dyn MemAccess, off: u32, v: u32) -> Result<()> {
        m.write_u32(self.base + off, v)
    }

    fn unlock(&self, m: &mut dyn MemAccess, b: &FlashBlock) -> Result<()> {
        let r = b.space.lock_reg();
        let v = self.rd(m, r)?;
        self.wr(m, r, v & !b.mask())
    }

    /// Set EHV, wait DONE, check PEG, clear EHV.
    fn run_hv(&self, m: &mut dyn MemAccess, mode: u32, what: &str) -> Result<()> {
        self.wr(m, MCR, mode | MCR_EHV)?;
        let mut mcr = 0;
        let mut done = false;
        for _ in 0..self.poll_limit {
            mcr = self.rd(m, MCR)?;
            if mcr & MCR_DONE != 0 {
                done = true;
                break;
            }
        }
        self.wr(m, MCR, mode)?;
        self.wr(m, MCR, 0)?;
        if !done {
            return Err(JtagError::Timeout("C55 MCR[DONE]"));
        }
        if mcr & MCR_PEG == 0 {
            return Err(JtagError::Target(format!("C55 {what} failed (MCR={mcr:#010x})")));
        }
        Ok(())
    }

    /// Erase every block overlapping `[addr, addr+len)`.
    pub fn erase(&self, m: &mut dyn MemAccess, addr: u32, len: u32) -> Result<()> {
        let end = addr.checked_add(len).ok_or_else(|| JtagError::Target("range overflow".into()))?;
        let blocks: Vec<_> =
            BLOCKS.iter().filter(|b| b.base < end && addr < b.base + b.size).collect();
        if blocks.is_empty() && len > 0 {
            return Err(JtagError::Target(format!("{addr:#010x} is not code flash")));
        }
        for b in blocks {
            self.unlock(m, b)?;
            self.wr(m, MCR, MCR_ERS)?;
            for r in [SEL0, SEL1, SEL2] {
                self.wr(m, r, if r == b.space.sel_reg() { b.mask() } else { 0 })?;
            }
            m.write_u32(b.base, 0xFFFF_FFFF)?; // erase interlock write
            self.run_hv(m, MCR_ERS, "erase")?;
        }
        Ok(())
    }

    /// Program `data` at `addr` one 32-byte page at a time (target must be erased).
    pub fn program(&self, m: &mut dyn MemAccess, addr: u32, data: &[u8]) -> Result<()> {
        let end = addr as u64 + data.len() as u64;
        let mut page = addr & !(PAGE_SIZE - 1);
        let mut unlocked: Vec<u32> = Vec::new();
        while (page as u64) < end {
            let mut buf = [ERASED; PAGE_SIZE as usize];
            for (i, byte) in buf.iter_mut().enumerate() {
                let a = page as u64 + i as u64;
                if a >= addr as u64 && a < end {
                    *byte = data[(a - addr as u64) as usize];
                }
            }
            if buf.iter().any(|&b| b != ERASED) {
                let b = block_at(page)
                    .ok_or_else(|| JtagError::Target(format!("{page:#010x} is not code flash")))?;
                if !unlocked.contains(&b.base) {
                    self.unlock(m, b)?;
                    unlocked.push(b.base);
                }
                self.wr(m, MCR, MCR_PGM)?;
                for (i, c) in buf.chunks(4).enumerate() {
                    m.write_u32(page + 4 * i as u32, u32::from_be_bytes([c[0], c[1], c[2], c[3]]))?;
                }
                self.run_hv(m, MCR_PGM, "program")?;
            }
            page += PAGE_SIZE;
        }
        let mut check = vec![0u8; data.len()];
        m.read_memory(addr, &mut check)?;
        if check != data {
            return Err(JtagError::Target(format!("flash verify failed at {addr:#010x}")));
        }
        Ok(())
    }
}
