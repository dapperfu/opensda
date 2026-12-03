//! Software JTAGC + e200z4 OnCE + Nexus3 + C55 flash simulator.
//!
//! It implements [`JtagProbe`] with the same (partly assumed) semantics that
//! `e200.rs` encodes, so the driver can be tested end to end without hardware.
//! Every instruction is 4 bytes; only the opcode-31 subset the driver uses is
//! interpreted, anything else executes as a no-op.

use std::collections::HashMap;

use super::c55flash as fl;
use super::e200::*;
use crate::jtag::{Bits, JtagError, JtagProbe, Result};

pub const SIM_IDCODE: u32 = 0x0AE4_801D;
pub const SIM_RESET_PC: u32 = 0x00FA_0000;
/// Instructions run per resume before the sim reports "still running".
pub const SIM_RUN_BUDGET: usize = 10_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum NexusState {
    Idle,
    Data { reg: u8, write: bool },
}

pub struct SimProbe {
    // TAP
    once: bool,
    ocmd: u64,
    nexus: NexusState,
    // Core
    pub gpr: [u32; 32],
    pub spr: HashMap<u32, u32>,
    pub cr: u32,
    pub msr: u32,
    pub pc: u32,
    pub debug: bool,
    pub in_reset: bool,
    cpuscr: Cpuscr,
    err: bool,
    // OnCE regs
    ocr: u32,
    dbcr0: u32,
    dbsr: u32,
    iac: [u32; 4],
    dac: [u32; 2],
    // Nexus RWA/RWCS
    rwa: u32,
    rwcs: u32,
    // Memory: sparse bytes; flash defaults to 0xFF.
    pub mem: HashMap<u32, u8>,
    // C55
    pub fmc: HashMap<u32, u32>,
    pgm_buf: Vec<(u32, u8)>,
    erase_interlock: bool,
    pub speed_khz: u32,
}

impl Default for SimProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl SimProbe {
    pub fn new() -> Self {
        let mut s = SimProbe {
            once: false,
            ocmd: 0,
            nexus: NexusState::Idle,
            gpr: [0; 32],
            spr: HashMap::new(),
            cr: 0,
            msr: 0,
            pc: SIM_RESET_PC,
            debug: false,
            in_reset: false,
            cpuscr: Cpuscr::default(),
            err: false,
            ocr: 0,
            dbcr0: 0,
            dbsr: 0,
            iac: [0; 4],
            dac: [0; 2],
            rwa: 0,
            rwcs: 0,
            mem: HashMap::new(),
            fmc: HashMap::new(),
            pgm_buf: Vec::new(),
            erase_interlock: false,
            speed_khz: 1000,
        };
        s.reset_fmc();
        s
    }

    fn reset_fmc(&mut self) {
        self.fmc.clear();
        for r in [fl::LOCK0, fl::LOCK1, fl::LOCK2] {
            self.fmc.insert(r, 0xFFFF_FFFF);
        }
    }

    // ------------------------------------------------------- memory ----

    pub fn peek(&self, a: u32) -> u8 {
        *self.mem.get(&a).unwrap_or(&if fl::is_flash(a) { fl::ERASED } else { 0 })
    }

    pub fn load(&mut self, addr: u32, bytes: &[u8]) {
        for (i, b) in bytes.iter().enumerate() {
            self.mem.insert(addr + i as u32, *b);
        }
    }

    fn bus_read(&mut self, a: u32, n: u32) -> u32 {
        if (fl::C55FMC_BASE..fl::C55FMC_BASE + 0x100).contains(&a) {
            return *self.fmc.get(&(a - fl::C55FMC_BASE)).unwrap_or(&0);
        }
        (0..n).fold(0, |acc, i| (acc << 8) | self.peek(a + i) as u32)
    }

    fn bus_write(&mut self, a: u32, n: u32, v: u32) {
        if (fl::C55FMC_BASE..fl::C55FMC_BASE + 0x100).contains(&a) {
            self.fmc_write(a - fl::C55FMC_BASE, v);
            return;
        }
        let bytes: Vec<u8> = (0..n).map(|i| (v >> (8 * (n - 1 - i))) as u8).collect();
        if fl::is_flash(a) {
            let mcr = self.fmc[&fl::MCR];
            if mcr & fl::MCR_PGM != 0 {
                for (i, b) in bytes.iter().enumerate() {
                    self.pgm_buf.push((a + i as u32, *b));
                }
            } else if mcr & fl::MCR_ERS != 0 {
                self.erase_interlock = true;
            }
            return; // the array is not writable directly
        }
        self.load(a, &bytes);
    }

    fn fmc_write(&mut self, off: u32, v: u32) {
        let old = *self.fmc.get(&fl::MCR).unwrap_or(&0);
        if off != fl::MCR {
            self.fmc.insert(off, v);
            return;
        }
        let mode = v & (fl::MCR_PGM | fl::MCR_ERS);
        let mut mcr = mode | (v & fl::MCR_EHV) | (old & (fl::MCR_DONE | fl::MCR_PEG));
        if mode == 0 {
            mcr = 0;
            self.pgm_buf.clear();
            self.erase_interlock = false;
        }
        if v & fl::MCR_EHV != 0 && old & fl::MCR_EHV == 0 {
            let ok = if mode == fl::MCR_PGM {
                let buf = std::mem::take(&mut self.pgm_buf);
                let ok = !buf.is_empty() && buf.iter().all(|(a, _)| self.unlocked(*a));
                if ok {
                    for (a, b) in buf {
                        let cur = self.peek(a);
                        self.mem.insert(a, cur & b); // programming only clears bits
                    }
                }
                ok
            } else if mode == fl::MCR_ERS && self.erase_interlock {
                let mut any = false;
                for b in fl::BLOCKS {
                    let sel = *self.fmc.get(&b.space.sel_reg()).unwrap_or(&0);
                    let lock = self.fmc[&b.space.lock_reg()];
                    if sel & b.mask() != 0 && lock & b.mask() == 0 {
                        self.mem.retain(|a, _| !b.contains(*a));
                        any = true;
                    }
                }
                any
            } else {
                false
            };
            mcr |= fl::MCR_DONE | if ok { fl::MCR_PEG } else { 0 };
        }
        self.fmc.insert(fl::MCR, mcr);
    }

    fn unlocked(&self, a: u32) -> bool {
        fl::block_at(a).is_some_and(|b| self.fmc[&b.space.lock_reg()] & b.mask() == 0)
    }

    // ------------------------------------------------------ core -------

    fn enter_debug(&mut self) {
        self.debug = true;
        self.cpuscr = Cpuscr { pc: self.pc, msr: self.msr, ..Default::default() };
    }

    /// Execute `ir`. `ra_ff` replaces the RA operand (FFRA). Returns the
    /// writeback result (WBBR) and whether a DAC event hit.
    fn execute(&mut self, ir: u32, ra_ff: Option<u32>, check_dac: bool) -> (Option<u32>, bool) {
        if ir >> 26 != OP31 {
            return (None, false);
        }
        let rt = ((ir >> 21) & 31) as usize;
        let ra = ((ir >> 16) & 31) as usize;
        let rb = ((ir >> 11) & 31) as usize;
        let x = (ir >> 1) & 0x3FF;
        let a = ra_ff.unwrap_or(self.gpr[ra]);
        let a0 = ra_ff.unwrap_or(if ra == 0 { 0 } else { self.gpr[ra] });
        let ea = a0.wrapping_add(self.gpr[rb]);
        let sprn = (ra | (rb << 5)) as u32;
        let mut hit = false;
        let dac = |s: &Self, write: bool| {
            if check_dac {
                for i in 0..2 {
                    let en = if write { DBCR0_DACW[i] } else { DBCR0_DACR[i] };
                    if s.dbcr0 & en != 0 && s.dac[i] == ea {
                        return Some(if write { DBSR_DACW[i] } else { DBSR_DACR[i] });
                    }
                }
            }
            None
        };
        let mut dbsr = None;
        let res = match x {
            xo::OR => {
                let r = self.gpr[rt] | self.gpr[rb];
                self.gpr[ra] = r;
                Some(r)
            }
            xo::ADD => {
                let r = a.wrapping_add(self.gpr[rb]);
                self.gpr[rt] = r;
                Some(r)
            }
            xo::LWZX | xo::LHZX | xo::LBZX => {
                let n = match x {
                    xo::LWZX => 4,
                    xo::LHZX => 2,
                    _ => 1,
                };
                dbsr = dac(self, false);
                let r = self.bus_read(ea, n);
                self.gpr[rt] = r;
                Some(r)
            }
            xo::STWX | xo::STHX | xo::STBX => {
                let n = match x {
                    xo::STWX => 4,
                    xo::STHX => 2,
                    _ => 1,
                };
                dbsr = dac(self, true);
                let v = self.gpr[rt];
                self.bus_write(ea, n, if n == 4 { v } else { v & ((1 << (8 * n)) - 1) });
                None
            }
            xo::MFSPR => {
                let r = *self.spr.get(&sprn).unwrap_or(&0);
                self.gpr[rt] = r;
                Some(r)
            }
            xo::MTSPR => {
                self.spr.insert(sprn, self.gpr[rt]);
                None
            }
            xo::MFCR => {
                self.gpr[rt] = self.cr;
                Some(self.cr)
            }
            xo::MTCRF => {
                let fxm = (ir >> 12) & 0xFF;
                let mask = (0..8).fold(0u32, |m, i| {
                    if fxm & (0x80 >> i) != 0 { m | (0xF000_0000 >> (4 * i)) } else { m }
                });
                self.cr = (self.cr & !mask) | (self.gpr[rt] & mask);
                None
            }
            xo::MFMSR => {
                self.gpr[rt] = self.msr;
                Some(self.msr)
            }
            xo::MTMSR => {
                self.msr = self.gpr[rt];
                None
            }
            _ => None,
        };
        if let Some(d) = dbsr {
            self.dbsr |= d;
            hit = true;
        }
        (res, hit)
    }

    fn run(&mut self) {
        for i in 0..SIM_RUN_BUDGET {
            if i > 0 {
                for n in 0..4 {
                    if self.dbcr0 & DBCR0_IAC[n] != 0 && self.iac[n] == self.pc {
                        self.dbsr |= DBSR_IAC[n];
                        return self.enter_debug();
                    }
                }
            }
            let ir = self.bus_read(self.pc, 4);
            self.pc = self.pc.wrapping_add(4);
            let (_, dac_hit) = self.execute(ir, None, true);
            if dac_hit {
                return self.enter_debug();
            }
            if self.dbcr0 & DBCR0_ICMP != 0 {
                self.dbsr |= DBSR_ICMP;
                return self.enter_debug();
            }
            if self.ocr & OCR_DR != 0 {
                return self.enter_debug();
            }
        }
    }

    fn osr(&self) -> u16 {
        let mut v = osr::FIXED_ONE | osr::MCLK;
        if self.debug {
            v |= osr::DEBUG;
        }
        if self.in_reset {
            v |= osr::RESET;
        }
        if self.err {
            v |= osr::ERR;
        }
        v
    }

    // ------------------------------------------------- OnCE DR ---------

    fn once_dr(&mut self, input: &Bits) -> Result<Bits> {
        let reg = (self.ocmd & OCMD_RS_MASK) as u8;
        let read = self.ocmd & OCMD_RW_READ != 0;
        let go = self.ocmd & OCMD_GO != 0;
        let ex = self.ocmd & OCMD_EX != 0;
        let w32 = |v: u32| Bits::from_u64(v as u64, 32);
        let iv = input.word(0);
        let out = match reg {
            rs::JTAG_ID => w32(SIM_IDCODE),
            rs::CPUSCR => {
                let cap = Cpuscr { msr: self.msr, ..self.cpuscr }.to_bits();
                if !read {
                    if !self.debug {
                        return Err(JtagError::Protocol("CPUSCR write while running".into()));
                    }
                    self.cpuscr = Cpuscr::from_bits(input);
                    self.msr = self.cpuscr.msr;
                    self.pc = self.cpuscr.pc;
                    if go {
                        self.go(ex);
                    }
                }
                cap
            }
            rs::NO_REG => {
                if go && self.debug {
                    self.go(ex);
                }
                Bits::zeros(input.len)
            }
            rs::OCR => self.rw32(read, iv, |s| &mut s.ocr),
            rs::DBSR => {
                let cap = w32(self.dbsr);
                if !read {
                    self.dbsr &= !iv;
                }
                cap
            }
            rs::DBCR0 => self.rw32(read, iv, |s| &mut s.dbcr0),
            r if (rs::IAC1..rs::IAC1 + 4).contains(&r) => {
                let i = (r - rs::IAC1) as usize;
                self.rw32(read, iv, |s| &mut s.iac[i])
            }
            r if (rs::DAC1..rs::DAC1 + 2).contains(&r) => {
                let i = (r - rs::DAC1) as usize;
                self.rw32(read, iv, |s| &mut s.dac[i])
            }
            rs::NEXUS3 => self.nexus_dr(input)?,
            _ => Bits::zeros(input.len),
        };
        if reg == rs::OCR && !read && self.ocr & OCR_DR != 0 && !self.debug && !self.in_reset {
            self.enter_debug();
        }
        Ok(Bits::from_bytes(&out.data, input.len))
    }

    fn rw32(&mut self, read: bool, v: u32, f: impl Fn(&mut Self) -> &mut u32) -> Bits {
        let cap = *f(self);
        if !read {
            *f(self) = v;
        }
        Bits::from_u64(cap as u64, 32)
    }

    fn go(&mut self, ex: bool) {
        if ex {
            self.debug = false;
            self.run();
        } else {
            let ff = (self.cpuscr.ctl & CTL_FFRA != 0).then_some(self.cpuscr.wbbr_lo);
            let (res, _) = self.execute(self.cpuscr.ir, ff, false);
            if let Some(r) = res {
                self.cpuscr.wbbr_lo = r;
            }
            self.cpuscr.msr = self.msr;
        }
    }

    fn nexus_dr(&mut self, input: &Bits) -> Result<Bits> {
        match self.nexus {
            NexusState::Idle => {
                let v = input.to_u64();
                self.nexus = NexusState::Data { reg: (v >> 1) as u8, write: v & NEXUS_WRITE != 0 };
                Ok(Bits::zeros(input.len))
            }
            NexusState::Data { reg, write } => {
                self.nexus = NexusState::Idle;
                let v = input.word(0);
                let out = match (reg, write) {
                    (NEXUS_RWA, true) => {
                        self.rwa = v;
                        0
                    }
                    (NEXUS_RWA, false) => self.rwa,
                    (NEXUS_RWCS, true) => {
                        self.rwcs = v;
                        if v & RWCS_AC != 0 && v & RWCS_RW == 0 {
                            self.rwcs |= RWCS_DV;
                        }
                        0
                    }
                    (NEXUS_RWCS, false) => self.rwcs,
                    (NEXUS_RWD, true) => {
                        if self.rwcs & RWCS_AC != 0 && self.rwcs & RWCS_RW != 0 {
                            self.bus_write(self.rwa, 4, v);
                            self.nexus_advance();
                        }
                        0
                    }
                    (NEXUS_RWD, false) => {
                        if self.rwcs & RWCS_DV == 0 {
                            return Err(JtagError::Protocol("RWD read without DV".into()));
                        }
                        let d = self.bus_read(self.rwa, 4);
                        self.nexus_advance();
                        d
                    }
                    _ => 0,
                };
                Ok(Bits::from_u64(out as u64, input.len.min(64)))
            }
        }
    }

    fn nexus_advance(&mut self) {
        self.rwa = self.rwa.wrapping_add(4);
        let cnt = (self.rwcs >> RWCS_CNT_SHIFT) & RWCS_CNT_MAX;
        let cnt = cnt.saturating_sub(1);
        self.rwcs = (self.rwcs & !(RWCS_CNT_MAX << RWCS_CNT_SHIFT)) | (cnt << RWCS_CNT_SHIFT);
        if cnt == 0 {
            self.rwcs &= !(RWCS_AC | RWCS_DV);
        }
    }
}

impl JtagProbe for SimProbe {
    fn tms_reset(&mut self) -> Result<()> {
        self.once = false;
        self.nexus = NexusState::Idle;
        Ok(())
    }

    fn shift_ir(&mut self, bits: &[u8], len: usize) -> Result<Vec<u8>> {
        let b = Bits::from_bytes(bits, len);
        if !self.once {
            if len != JTAGC_IR_LEN {
                return Err(JtagError::Protocol(format!("JTAGC IR scan of {len} bits")));
            }
            if b.to_u64() == JTAGC_ACCESS_AUX_TAP_ONCE {
                self.once = true;
            }
            return Ok(Bits::from_u64(0b01, len).data);
        }
        if len != OCMD_LEN {
            return Err(JtagError::Protocol(format!("OCMD scan of {len} bits")));
        }
        let cap = self.osr();
        self.ocmd = b.to_u64();
        if self.ocmd & OCMD_RS_MASK == rs::NEXUS3 as u64 {
            self.nexus = NexusState::Idle;
        }
        Ok(Bits::from_u64(cap as u64, len).data)
    }

    fn shift_dr(&mut self, bits: &[u8], len: usize) -> Result<Vec<u8>> {
        let b = Bits::from_bytes(bits, len);
        if !self.once {
            return Ok(Bits::from_u64(SIM_IDCODE as u64, len.min(32)).data);
        }
        Ok(self.once_dr(&b)?.data)
    }

    fn reset_target(&mut self, assert: bool) -> Result<()> {
        if assert {
            self.in_reset = true;
            self.debug = false;
            self.gpr = [0; 32];
            self.spr.clear();
            self.cr = 0;
            self.msr = 0;
            self.pc = SIM_RESET_PC;
            self.dbcr0 = 0;
            self.dbsr = 0;
            self.reset_fmc();
        } else if self.in_reset {
            self.in_reset = false;
            if self.ocr & OCR_DR != 0 {
                self.enter_debug();
            } else {
                self.run();
            }
        }
        Ok(())
    }

    fn set_speed_khz(&mut self, khz: u32) -> Result<u32> {
        self.speed_khz = khz.clamp(10, 12_000);
        Ok(self.speed_khz)
    }
}

#[cfg(test)]
mod tests {
    use super::super::c55flash::C55Flash;
    use super::super::MemAccess;
    use super::*;

    const RAM: u32 = 0x4000_0000;

    fn halted() -> E200<SimProbe> {
        let mut t = E200::new(SimProbe::new());
        assert_eq!(t.attach().unwrap(), SIM_IDCODE);
        assert!(!t.is_halted());
        assert_eq!(t.halt().unwrap(), StopReason::Request);
        t
    }

    #[test]
    fn halt_and_registers() {
        let mut t = halted();
        let pc = t.read_pc().unwrap();
        for n in 0..32 {
            t.write_gpr(n, 0x1000_0000 + n * 3).unwrap();
        }
        for n in 0..32 {
            assert_eq!(t.read_gpr(n).unwrap(), 0x1000_0000 + n * 3);
        }
        t.write_lr(0xDEAD_BEE0).unwrap();
        t.write_ctr(7).unwrap();
        t.write_xer(0x2000_0000).unwrap();
        t.write_cr(0x1234_5678).unwrap();
        assert_eq!(t.read_lr().unwrap(), 0xDEAD_BEE0);
        assert_eq!(t.read_ctr().unwrap(), 7);
        assert_eq!(t.read_xer().unwrap(), 0x2000_0000);
        assert_eq!(t.read_cr().unwrap(), 0x1234_5678);
        assert_eq!(t.read_spr(272).unwrap(), 0); // SPRG0 untouched
        // Scratch registers restored.
        assert_eq!(t.read_gpr(SCRATCH_A).unwrap(), 0x1000_0000 + 31 * 3);
        assert_eq!(t.read_gpr(SCRATCH_B).unwrap(), 0x1000_0000 + 30 * 3);
        t.write_msr(0x0200_0000).unwrap();
        assert_eq!(t.read_msr_insn().unwrap(), 0x0200_0000);
        assert_eq!(t.read_pc().unwrap(), pc);
        assert_eq!(t.probe_mut().gpr[5], 0x1000_000F);
    }

    fn mem_roundtrip(nexus: bool) {
        let mut t = halted();
        t.use_nexus = nexus;
        let data: Vec<u8> = (0..37u8).map(|i| i.wrapping_mul(7) ^ 0x5A).collect();
        t.write_memory(RAM + 3, &data).unwrap();
        let mut back = vec![0u8; data.len()];
        t.read_memory(RAM + 3, &mut back).unwrap();
        assert_eq!(back, data);
        assert_eq!(t.probe_mut().peek(RAM + 3), data[0]);
        t.write_u32(RAM + 0x100, 0xCAFE_F00D).unwrap();
        assert_eq!(t.read_u32(RAM + 0x100).unwrap(), 0xCAFE_F00D);
        t.write_u16(RAM + 0x200, 0xBEEF).unwrap();
        assert_eq!(t.read_u16(RAM + 0x200).unwrap(), 0xBEEF);
    }

    #[test]
    fn memory_cpu_path() {
        mem_roundtrip(false);
    }

    #[test]
    fn memory_nexus_path() {
        mem_roundtrip(true);
    }

    #[test]
    fn step_resume_breakpoint_watchpoint() {
        let mut t = halted();
        // Program at RAM: add r3,r3,r4 x4, stwx r3,0,r5, then nops.
        let add = x_form(3, 3, 4, xo::ADD);
        let mut prog = Vec::new();
        for _ in 0..4 {
            prog.extend_from_slice(&add.to_be_bytes());
        }
        prog.extend_from_slice(&x_form(3, 0, 5, xo::STWX).to_be_bytes());
        prog.extend_from_slice(&[0x18, 0, 0, 0].repeat(64)); // non-op31 = nop in sim
        t.write_memory(RAM, &prog).unwrap();
        t.write_pc(RAM).unwrap();
        t.write_gpr(3, 0).unwrap();
        t.write_gpr(4, 10).unwrap();
        t.write_gpr(5, RAM + 0x800).unwrap();

        assert_eq!(t.step().unwrap(), StopReason::Step);
        assert_eq!(t.read_pc().unwrap(), RAM + 4);
        assert_eq!(t.read_gpr(3).unwrap(), 10);

        t.set_breakpoint(1, RAM + 12).unwrap();
        t.resume().unwrap();
        assert!(!t.is_halted());
        assert_eq!(t.poll().unwrap(), Some(StopReason::Breakpoint(1)));
        assert_eq!(t.read_pc().unwrap(), RAM + 12);
        assert_eq!(t.read_gpr(3).unwrap(), 30);
        t.clear_breakpoint(1).unwrap();

        t.set_watchpoint(0, RAM + 0x800, WatchKind::Write).unwrap();
        t.resume().unwrap();
        assert_eq!(t.poll().unwrap(), Some(StopReason::Watchpoint { index: 0, write: true }));
        assert_eq!(t.read_pc().unwrap(), RAM + 20);
        assert_eq!(t.read_u32(RAM + 0x800).unwrap(), 40);
        t.clear_watchpoint(0).unwrap();

        // Free-run then halt request.
        t.write_pc(RAM + 24).unwrap();
        t.resume().unwrap();
        assert_eq!(t.poll().unwrap(), None);
        assert_eq!(t.halt().unwrap(), StopReason::Request);
    }

    #[test]
    fn reset_halt() {
        let mut t = halted();
        t.write_gpr(7, 99).unwrap();
        t.reset(true).unwrap();
        assert!(t.is_halted());
        assert_eq!(t.read_pc().unwrap(), SIM_RESET_PC);
        assert_eq!(t.read_gpr(7).unwrap(), 0);
        t.reset(false).unwrap();
        assert!(!t.is_halted());
        t.halt().unwrap();
    }

    #[test]
    fn flash_erase_program() {
        for nexus in [false, true] {
            let mut t = halted();
            t.use_nexus = nexus;
            let f = C55Flash::default();
            let base = 0x0104_0000;
            t.probe_mut().load(base + 0x10, &[0x00; 8]); // dirty block
            f.erase(&mut t, base + 0x10, 4).unwrap();
            assert_eq!(t.read_u32(base + 0x10).unwrap(), 0xFFFF_FFFF);
            let data: Vec<u8> = (0..100u8).collect();
            f.program(&mut t, base + 5, &data).unwrap();
            let mut back = vec![0; 100];
            t.read_memory(base + 5, &mut back).unwrap();
            assert_eq!(back, data);
            assert_eq!(t.probe_mut().peek(base + 4), 0xFF);
            // Plain writes do not touch flash.
            assert!(f.program(&mut t, 0x2000_0000, &[1]).is_err());
            t.write_u32(base, 0).unwrap();
            assert_eq!(t.read_u32(base).unwrap(), 0xFFFF_FFFF);
        }
    }

    #[test]
    fn requires_halt() {
        let mut t = E200::new(SimProbe::new());
        t.attach().unwrap();
        assert_eq!(t.read_gpr(1), Err(JtagError::NotHalted));
        let mut b = [0u8; 4];
        assert_eq!(t.read_memory(RAM, &mut b), Err(JtagError::NotHalted));
    }
}
