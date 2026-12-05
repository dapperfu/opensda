//! e200z4 OnCE debug for MPC5744P over a [`JtagProbe`].
//!
//! Provenance tags on constants:
//! - `[RM-e200z4]`  e200z4 Power Architecture Core Reference Manual (OnCE chapter).
//! - `[RM-5744P]`   MPC5744P Reference Manual (JTAGC / Nexus chapters).
//! - `[PowerISA]`   Power ISA 2.06 Book E / VLE instruction encodings.
//! - `[ASSUMED]`    reconstructed from memory or common tool practice; verify
//!                  against `docs/references.md` and hardware before trusting.
//!
//! Bit numbers below are LSB = 0 (the reference manuals number MSB = 0; the
//! comments give the manual's big-endian bit name where it helps).

use super::MemAccess;
use crate::jtag::{Bits, JtagError, JtagExt, JtagProbe, Result};

// ---------------------------------------------------------------- JTAGC ----

/// JTAGC instruction register length on MPC5744P. [HW] 5 bits, seen in P&E's
/// JTAG stream (see `target::pe`, which is the verified hardware backend).
pub const JTAGC_IR_LEN: usize = 5;
/// JTAGC IDCODE instruction (IDCODE reads 0x39B4501D on a DEVKIT-MPC5744P). [HW]
pub const JTAGC_IDCODE: u64 = 0b0_0001;
/// JTAGC instruction that routes the TAP to the e200z4 OnCE. [HW] P&E uses 0x1A.
pub const JTAGC_ACCESS_AUX_TAP_ONCE: u64 = 0b1_1010;
/// JTAGC BYPASS. [RM-5744P]
pub const JTAGC_BYPASS: u64 = 0b1_1111;

// ----------------------------------------------------------------- OCMD ----

/// OnCE command register (IR when OnCE is selected) length. [RM-e200z4]
pub const OCMD_LEN: usize = 10;
/// OCMD[R/W] (BE bit 0): 1 = read the selected register. [RM-e200z4]
pub const OCMD_RW_READ: u64 = 1 << 9;
/// OCMD[GO] (BE bit 1): execute the instruction in CPUSCR on Update-DR. [RM-e200z4]
pub const OCMD_GO: u64 = 1 << 8;
/// OCMD[EX] (BE bit 2): leave debug mode after GO. [RM-e200z4]
pub const OCMD_EX: u64 = 1 << 7;
/// OCMD[RS] register select field mask (BE bits 3..9). [RM-e200z4]
pub const OCMD_RS_MASK: u64 = 0x7F;

/// OnCE register selects (OCMD[RS]). [RM-e200z4] table "OnCE register addressing"; [ASSUMED] where noted.
pub mod rs {
    /// JTAG ID (read-only). [RM-e200z4]
    pub const JTAG_ID: u8 = 0x02;
    /// CPU scan register (192 bits). [RM-e200z4]
    pub const CPUSCR: u8 = 0x10;
    /// No register selected (used with GO to resume without rewriting CPUSCR). [RM-e200z4]
    pub const NO_REG: u8 = 0x11;
    /// OnCE control register. [RM-e200z4]
    pub const OCR: u8 = 0x12;
    /// Instruction address compare 1..4. [ASSUMED] 0x20..0x23
    pub const IAC1: u8 = 0x20;
    /// Data address compare 1..2. [ASSUMED] 0x24..0x25
    pub const DAC1: u8 = 0x24;
    /// Debug status register (write-1-to-clear). [ASSUMED] 0x30
    pub const DBSR: u8 = 0x30;
    /// Debug control 0..2. [ASSUMED] 0x31..0x33
    pub const DBCR0: u8 = 0x31;
    pub const DBCR1: u8 = 0x32;
    pub const DBCR2: u8 = 0x33;
    /// Nexus3 register access through the OnCE. [RM-e200z4] 0x7C
    pub const NEXUS3: u8 = 0x7C;
    /// Bypass. [RM-e200z4]
    pub const BYPASS: u8 = 0x7F;
}

// ------------------------------------------------------------------ OSR ----

/// OnCE status register, captured in Capture-IR while OnCE is selected. [RM-e200z4]
/// BE layout MCLK ERR CHKSTOP RESET HALT STOP DEBUG WAIT 0 1; shifted out LSB first.
pub mod osr {
    pub const FIXED_ONE: u16 = 1 << 0;
    pub const WAIT: u16 = 1 << 2;
    pub const DEBUG: u16 = 1 << 3;
    pub const STOP: u16 = 1 << 4;
    pub const HALT: u16 = 1 << 5;
    pub const RESET: u16 = 1 << 6;
    pub const CHKSTOP: u16 = 1 << 7;
    pub const ERR: u16 = 1 << 8;
    pub const MCLK: u16 = 1 << 9;
}

/// Decoded OSR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Osr(pub u16);

impl Osr {
    pub fn valid(self) -> bool {
        self.0 & 0b11 == osr::FIXED_ONE
    }
    pub fn debug(self) -> bool {
        self.0 & osr::DEBUG != 0
    }
    pub fn reset(self) -> bool {
        self.0 & osr::RESET != 0
    }
    pub fn err(self) -> bool {
        self.0 & osr::ERR != 0
    }
    pub fn halted_or_stopped(self) -> bool {
        self.0 & (osr::HALT | osr::STOP | osr::WAIT) != 0
    }
}

// ------------------------------------------------------------------ OCR ----

/// OCR[DR] debug request. [ASSUMED] bit positions; AN3283 writes 0x05 to halt,
/// which docs/references.md reads as DR|FDB (here DR|WKUP) -- verify in e200z4RM.
pub const OCR_DR: u32 = 1 << 0;
/// OCR[FDB] force breakpoint debug (bkpt/se_illegal enter debug). [ASSUMED]
pub const OCR_FDB: u32 = 1 << 1;
/// OCR[WKUP] wake the core clock. [ASSUMED]
pub const OCR_WKUP: u32 = 1 << 2;

// --------------------------------------------------------------- CPUSCR ----

/// CPUSCR length. [RM-e200z4]
pub const CPUSCR_LEN: usize = 192;
/// 32-bit word index of each CPUSCR field in shift order (first-out = word 0).
/// [docs/references.md: AN3283] order CTL IR PC MSR WBBRhigh WBBRlow, WBBRlow nearest TDO.
pub const CPUSCR_W_WBBR_LO: usize = 0;
pub const CPUSCR_W_WBBR_HI: usize = 1;
pub const CPUSCR_W_MSR: usize = 2;
pub const CPUSCR_W_PC: usize = 3;
pub const CPUSCR_W_IR: usize = 4;
pub const CPUSCR_W_CTL: usize = 5;

/// CTL[FFRA] (BE bit 21): WBBRlow feeds the RA operand of the instruction in IR.
/// [RM-e200z4] position; [ASSUMED] that WBBRlow always captures the writeback result.
pub const CTL_FFRA: u32 = 1 << 10;
/// CTL[PCINV] (BE bit 20): PC/IR are invalid. [RM-e200z4]
pub const CTL_PCINV: u32 = 1 << 11;
/// CTL[PCOFST] (BE bits 16..19). [RM-e200z4]
pub const CTL_PCOFST_SHIFT: u32 = 12;
pub const CTL_PCOFST_MASK: u32 = 0xF << CTL_PCOFST_SHIFT;
/// CTL[IRSTAT0..9] (BE bits 22..31). [RM-e200z4]
pub const CTL_IRSTAT_MASK: u32 = 0x3FF;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cpuscr {
    pub wbbr_lo: u32,
    pub wbbr_hi: u32,
    pub msr: u32,
    pub pc: u32,
    pub ir: u32,
    pub ctl: u32,
}

impl Cpuscr {
    pub fn to_bits(&self) -> Bits {
        let mut w = [0u32; 6];
        w[CPUSCR_W_WBBR_LO] = self.wbbr_lo;
        w[CPUSCR_W_WBBR_HI] = self.wbbr_hi;
        w[CPUSCR_W_MSR] = self.msr;
        w[CPUSCR_W_PC] = self.pc;
        w[CPUSCR_W_IR] = self.ir;
        w[CPUSCR_W_CTL] = self.ctl;
        Bits::from_words(&w)
    }

    pub fn from_bits(b: &Bits) -> Self {
        Cpuscr {
            wbbr_lo: b.word(CPUSCR_W_WBBR_LO),
            wbbr_hi: b.word(CPUSCR_W_WBBR_HI),
            msr: b.word(CPUSCR_W_MSR),
            pc: b.word(CPUSCR_W_PC),
            ir: b.word(CPUSCR_W_IR),
            ctl: b.word(CPUSCR_W_CTL),
        }
    }
}

// ---------------------------------------------------------- DBCR0/DBSR -----

/// DBCR0[EDM] (BE 0) external debug mode. [PowerISA]/[RM-e200z4]
pub const DBCR0_EDM: u32 = 1 << 31;
/// DBCR0[IDM] (BE 1). [PowerISA]
pub const DBCR0_IDM: u32 = 1 << 30;
/// DBCR0[ICMP] (BE 7) instruction complete event. [PowerISA]
pub const DBCR0_ICMP: u32 = 1 << 24;
/// DBCR0[IAC1..4] (BE 8..11). [PowerISA]
pub const DBCR0_IAC: [u32; 4] = [1 << 23, 1 << 22, 1 << 21, 1 << 20];
/// DBCR0[DAC1R,DAC1W,DAC2R,DAC2W] (BE 12..15). [PowerISA]
pub const DBCR0_DACR: [u32; 2] = [1 << 19, 1 << 17];
pub const DBCR0_DACW: [u32; 2] = [1 << 18, 1 << 16];

/// DBSR[ICMP] (BE 4). [PowerISA]
pub const DBSR_ICMP: u32 = 1 << 27;
/// DBSR[IAC1..4] (BE 8..11). [PowerISA]
pub const DBSR_IAC: [u32; 4] = [1 << 23, 1 << 22, 1 << 21, 1 << 20];
/// DBSR[DAC1R,DAC1W,DAC2R,DAC2W] (BE 12..15). [PowerISA]
pub const DBSR_DACR: [u32; 2] = [1 << 19, 1 << 17];
pub const DBSR_DACW: [u32; 2] = [1 << 18, 1 << 16];

// --------------------------------------------------------------- Nexus3 ----

/// Nexus register-index scan length (7-bit index + R/W). [RM-5744P] NPC protocol
pub const NEXUS_ADDR_LEN: usize = 8;
/// Nexus R/W bit in the index scan: 1 = write. [RM-5744P]
pub const NEXUS_WRITE: u64 = 1;
/// Nexus data scan length. [RM-5744P]
pub const NEXUS_DATA_LEN: usize = 32;
/// Read/Write Access Control/Status. [RM-5744P]
pub const NEXUS_RWCS: u8 = 0x07;
/// Read/Write Access Address. [RM-5744P]
pub const NEXUS_RWA: u8 = 0x09;
/// Read/Write Access Data. [RM-5744P]
pub const NEXUS_RWD: u8 = 0x0A;
/// RWCS[AC] start access. [RM-5744P]
pub const RWCS_AC: u32 = 1 << 31;
/// RWCS[RW] 1 = write. [RM-5744P]
pub const RWCS_RW: u32 = 1 << 30;
/// RWCS[SZ] field (0 = 8, 1 = 16, 2 = 32, 3 = 64 bit). [RM-5744P]
pub const RWCS_SZ_SHIFT: u32 = 27;
pub const RWCS_SZ_32: u32 = 2 << RWCS_SZ_SHIFT;
/// RWCS[CNT] access count (14 bits). [RM-5744P]
pub const RWCS_CNT_SHIFT: u32 = 2;
pub const RWCS_CNT_MAX: u32 = 0x3FFF;
/// RWCS[ERR]. [RM-5744P]
pub const RWCS_ERR: u32 = 1 << 1;
/// RWCS[DV] read data valid. [RM-5744P]
pub const RWCS_DV: u32 = 1 << 0;

// ---------------------------------------------------- instruction encoding ---
// Only opcode-31 X/XO-form instructions: identical encodings in Book E and VLE.

/// Primary opcode 31. [PowerISA]
pub const OP31: u32 = 31;
/// Extended opcodes. [PowerISA]
pub mod xo {
    pub const MFCR: u32 = 19;
    pub const LWZX: u32 = 23;
    pub const LBZX: u32 = 87;
    pub const MFMSR: u32 = 83;
    pub const MTCRF: u32 = 144;
    pub const MTMSR: u32 = 146;
    pub const STWX: u32 = 151;
    pub const STBX: u32 = 215;
    pub const ADD: u32 = 266;
    pub const LHZX: u32 = 279;
    pub const MFSPR: u32 = 339;
    pub const STHX: u32 = 407;
    pub const OR: u32 = 444;
    pub const MTSPR: u32 = 467;
}

/// SPR numbers. [PowerISA]
pub mod spr {
    pub const XER: u32 = 1;
    pub const LR: u32 = 8;
    pub const CTR: u32 = 9;
}

/// Scratch GPRs clobbered (and restored) by memory/SPR helpers.
pub const SCRATCH_A: u32 = 31;
pub const SCRATCH_B: u32 = 30;

pub const fn x_form(rt: u32, ra: u32, rb: u32, xo: u32) -> u32 {
    (OP31 << 26) | ((rt & 31) << 21) | ((ra & 31) << 16) | ((rb & 31) << 11) | ((xo & 0x3FF) << 1)
}

/// mfspr/mtspr split the SPR number into two swapped 5-bit halves. [PowerISA]
pub const fn spr_form(rt: u32, sprn: u32, xo: u32) -> u32 {
    x_form(rt, sprn & 31, (sprn >> 5) & 31, xo)
}

// ------------------------------------------------------------ driver -------

/// Why the core is in debug mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    Step,
    Breakpoint(usize),
    Watchpoint { index: usize, write: bool },
    /// Halt request, reset-halt or anything not latched in DBSR.
    Request,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchKind {
    Read,
    Write,
    Access,
}

/// e200z4 debug session.
pub struct E200<P: JtagProbe> {
    probe: P,
    once_selected: bool,
    /// CPUSCR captured on debug entry; written back on resume. `None` = running.
    saved: Option<Cpuscr>,
    /// Use Nexus3 RWCS/RWD for word-aligned memory runs instead of CPU loads/stores.
    pub use_nexus: bool,
    /// Poll iterations before [`JtagError::Timeout`].
    pub poll_limit: u32,
}

impl<P: JtagProbe> E200<P> {
    pub fn new(probe: P) -> Self {
        E200 { probe, once_selected: false, saved: None, use_nexus: true, poll_limit: 1000 }
    }

    pub fn probe_mut(&mut self) -> &mut P {
        &mut self.probe
    }

    pub fn into_probe(self) -> P {
        self.probe
    }

    /// Reset the TAP and route it to the OnCE. Returns the JTAGC IDCODE.
    pub fn attach(&mut self) -> Result<u32> {
        self.probe.tms_reset()?;
        self.once_selected = false;
        self.probe.scan_ir(&Bits::from_u64(JTAGC_IDCODE, JTAGC_IR_LEN))?;
        let id = self.probe.scan_dr(&Bits::zeros(32))?.word(0);
        self.select_once()?;
        if self.status()?.debug() {
            self.saved = Some(self.read_cpuscr()?);
        }
        Ok(id)
    }

    pub fn select_once(&mut self) -> Result<()> {
        if !self.once_selected {
            self.probe.scan_ir(&Bits::from_u64(JTAGC_ACCESS_AUX_TAP_ONCE, JTAGC_IR_LEN))?;
            self.once_selected = true;
        }
        Ok(())
    }

    /// Shift an OCMD; returns the OSR captured during the IR scan.
    pub fn ocmd(&mut self, read: bool, go: bool, ex: bool, reg: u8) -> Result<Osr> {
        self.select_once()?;
        let mut v = reg as u64 & OCMD_RS_MASK;
        if read {
            v |= OCMD_RW_READ;
        }
        if go {
            v |= OCMD_GO;
        }
        if ex {
            v |= OCMD_EX;
        }
        let osr = Osr(self.probe.scan_ir(&Bits::from_u64(v, OCMD_LEN))?.to_u64() as u16);
        if !osr.valid() {
            return Err(JtagError::Protocol(format!("bad OSR capture {:#05x}", osr.0)));
        }
        Ok(osr)
    }

    pub fn status(&mut self) -> Result<Osr> {
        self.ocmd(true, false, false, rs::BYPASS)
    }

    pub fn read_once(&mut self, reg: u8, len: usize) -> Result<Bits> {
        self.ocmd(true, false, false, reg)?;
        self.probe.scan_dr(&Bits::zeros(len))
    }

    pub fn write_once(&mut self, reg: u8, b: &Bits, go: bool, ex: bool) -> Result<()> {
        self.ocmd(false, go, ex, reg)?;
        self.probe.scan_dr(b)?;
        Ok(())
    }

    pub fn read_once32(&mut self, reg: u8) -> Result<u32> {
        Ok(self.read_once(reg, 32)?.word(0))
    }

    pub fn write_once32(&mut self, reg: u8, v: u32) -> Result<()> {
        self.write_once(reg, &Bits::from_u64(v as u64, 32), false, false)
    }

    pub fn read_cpuscr(&mut self) -> Result<Cpuscr> {
        Ok(Cpuscr::from_bits(&self.read_once(rs::CPUSCR, CPUSCR_LEN)?))
    }

    fn wait_debug(&mut self) -> Result<Osr> {
        for _ in 0..self.poll_limit {
            let s = self.status()?;
            if s.debug() {
                return Ok(s);
            }
        }
        Err(JtagError::Timeout("OSR[DEBUG]"))
    }

    pub fn is_halted(&self) -> bool {
        self.saved.is_some()
    }

    /// Poll the core; if it entered debug mode since the last resume, capture
    /// CPUSCR and return the stop reason.
    pub fn poll(&mut self) -> Result<Option<StopReason>> {
        if self.saved.is_some() {
            return Ok(None);
        }
        if !self.status()?.debug() {
            return Ok(None);
        }
        self.enter_debug_state()?;
        Ok(Some(self.stop_reason()?))
    }

    fn enter_debug_state(&mut self) -> Result<()> {
        self.saved = Some(self.read_cpuscr()?);
        self.write_once32(rs::OCR, OCR_FDB | OCR_WKUP)
    }

    /// Request debug mode via OCR[DR] and wait for it.
    pub fn halt(&mut self) -> Result<StopReason> {
        if self.saved.is_some() {
            return Ok(StopReason::Request);
        }
        self.write_once32(rs::OCR, OCR_DR | OCR_FDB | OCR_WKUP)?;
        self.wait_debug()?;
        self.enter_debug_state()?;
        self.stop_reason()
    }

    /// Read and clear DBSR into a [`StopReason`].
    pub fn stop_reason(&mut self) -> Result<StopReason> {
        let dbsr = self.read_once32(rs::DBSR)?;
        if dbsr != 0 {
            self.write_once32(rs::DBSR, dbsr)?;
        }
        if dbsr & DBSR_ICMP != 0 {
            return Ok(StopReason::Step);
        }
        for (i, m) in DBSR_IAC.iter().enumerate() {
            if dbsr & m != 0 {
                return Ok(StopReason::Breakpoint(i));
            }
        }
        for i in 0..2 {
            if dbsr & DBSR_DACW[i] != 0 {
                return Ok(StopReason::Watchpoint { index: i, write: true });
            }
            if dbsr & DBSR_DACR[i] != 0 {
                return Ok(StopReason::Watchpoint { index: i, write: false });
            }
        }
        Ok(StopReason::Request)
    }

    fn saved(&self) -> Result<Cpuscr> {
        self.saved.ok_or(JtagError::NotHalted)
    }

    /// Execute one instruction in debug mode; returns WBBRlow afterwards.
    pub fn exec(&mut self, ir: u32, wbbr: u32, ffra: bool) -> Result<u32> {
        let s = self.saved()?;
        let c = Cpuscr {
            wbbr_lo: wbbr,
            wbbr_hi: 0,
            msr: s.msr,
            pc: s.pc,
            ir,
            ctl: if ffra { CTL_FFRA } else { 0 },
        };
        self.write_once(rs::CPUSCR, &c.to_bits(), true, false)?;
        let osr = self.wait_debug()?;
        let r = self.read_cpuscr()?;
        if osr.err() {
            return Err(JtagError::Target(format!("instruction {ir:#010x} faulted")));
        }
        Ok(r.wbbr_lo)
    }

    pub fn read_gpr(&mut self, n: u32) -> Result<u32> {
        self.exec(x_form(n, n, n, xo::OR), 0, false) // mr rN,rN
    }

    /// rN <- (v - rN) + rN using `add rN,rA(WBBR),rN` with FFRA.
    pub fn write_gpr(&mut self, n: u32, v: u32) -> Result<()> {
        let old = self.read_gpr(n)?;
        self.exec(x_form(n, 0, n, xo::ADD), v.wrapping_sub(old), true)?;
        Ok(())
    }

    fn with_scratch<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let a = self.read_gpr(SCRATCH_A)?;
        let b = self.read_gpr(SCRATCH_B)?;
        let r = f(self);
        self.write_gpr(SCRATCH_A, a)?;
        self.write_gpr(SCRATCH_B, b)?;
        r
    }

    pub fn read_spr(&mut self, sprn: u32) -> Result<u32> {
        self.with_scratch(|t| t.exec(spr_form(SCRATCH_A, sprn, xo::MFSPR), 0, false))
    }

    pub fn write_spr(&mut self, sprn: u32, v: u32) -> Result<()> {
        self.with_scratch(|t| {
            t.write_gpr(SCRATCH_A, v)?;
            t.exec(spr_form(SCRATCH_A, sprn, xo::MTSPR), 0, false).map(drop)
        })
    }

    pub fn read_cr(&mut self) -> Result<u32> {
        self.with_scratch(|t| t.exec(x_form(SCRATCH_A, 0, 0, xo::MFCR), 0, false))
    }

    pub fn write_cr(&mut self, v: u32) -> Result<()> {
        self.with_scratch(|t| {
            t.write_gpr(SCRATCH_A, v)?;
            // mtcrf 0xFF,rS: FXM occupies instruction bits 12..19.
            t.exec(x_form(SCRATCH_A, 0, 0, xo::MTCRF) | (0xFF << 12), 0, false).map(drop)
        })
    }

    pub fn read_lr(&mut self) -> Result<u32> {
        self.read_spr(spr::LR)
    }
    pub fn write_lr(&mut self, v: u32) -> Result<()> {
        self.write_spr(spr::LR, v)
    }
    pub fn read_ctr(&mut self) -> Result<u32> {
        self.read_spr(spr::CTR)
    }
    pub fn write_ctr(&mut self, v: u32) -> Result<()> {
        self.write_spr(spr::CTR, v)
    }
    pub fn read_xer(&mut self) -> Result<u32> {
        self.read_spr(spr::XER)
    }
    pub fn write_xer(&mut self, v: u32) -> Result<()> {
        self.write_spr(spr::XER, v)
    }

    pub fn read_pc(&self) -> Result<u32> {
        Ok(self.saved()?.pc)
    }
    pub fn write_pc(&mut self, v: u32) -> Result<()> {
        self.saved.as_mut().ok_or(JtagError::NotHalted)?.pc = v;
        Ok(())
    }
    pub fn read_msr(&self) -> Result<u32> {
        Ok(self.saved()?.msr)
    }
    /// MSR travels in CPUSCR, so it is applied on the next exec/resume.
    pub fn write_msr(&mut self, v: u32) -> Result<()> {
        self.saved.as_mut().ok_or(JtagError::NotHalted)?.msr = v;
        Ok(())
    }

    /// Leave debug mode, restoring the saved CPUSCR. [ASSUMED] the core
    /// resumes fetching at CPUSCR.PC with PCOFST/IRSTAT cleared.
    pub fn resume(&mut self) -> Result<()> {
        let mut s = self.saved()?;
        s.ctl &= !(CTL_FFRA | CTL_PCOFST_MASK | CTL_PCINV | CTL_IRSTAT_MASK);
        self.write_once32(rs::OCR, OCR_FDB)?;
        self.write_once(rs::CPUSCR, &s.to_bits(), true, true)?;
        self.saved = None;
        Ok(())
    }

    fn modify_dbcr0(&mut self, set: u32, clear: u32) -> Result<()> {
        let v = self.read_once32(rs::DBCR0)?;
        self.write_once32(rs::DBCR0, ((v & !clear) | set) | DBCR0_EDM)
    }

    /// Single-step one instruction via DBCR0[ICMP].
    pub fn step(&mut self) -> Result<StopReason> {
        self.modify_dbcr0(DBCR0_ICMP, 0)?;
        self.resume()?;
        let r = self.wait_debug().and_then(|_| {
            self.enter_debug_state()?;
            self.stop_reason()
        });
        self.modify_dbcr0(0, DBCR0_ICMP)?;
        r
    }

    pub fn set_breakpoint(&mut self, index: usize, addr: u32) -> Result<()> {
        if index >= 4 {
            return Err(JtagError::Target(format!("no IAC{}", index + 1)));
        }
        self.write_once32(rs::IAC1 + index as u8, addr)?;
        self.modify_dbcr0(DBCR0_IAC[index], 0)
    }

    pub fn clear_breakpoint(&mut self, index: usize) -> Result<()> {
        if index >= 4 {
            return Err(JtagError::Target(format!("no IAC{}", index + 1)));
        }
        self.modify_dbcr0(0, DBCR0_IAC[index])
    }

    pub fn set_watchpoint(&mut self, index: usize, addr: u32, kind: WatchKind) -> Result<()> {
        if index >= 2 {
            return Err(JtagError::Target(format!("no DAC{}", index + 1)));
        }
        let set = match kind {
            WatchKind::Read => DBCR0_DACR[index],
            WatchKind::Write => DBCR0_DACW[index],
            WatchKind::Access => DBCR0_DACR[index] | DBCR0_DACW[index],
        };
        self.write_once32(rs::DAC1 + index as u8, addr)?;
        self.modify_dbcr0(set, DBCR0_DACR[index] | DBCR0_DACW[index])
    }

    pub fn clear_watchpoint(&mut self, index: usize) -> Result<()> {
        if index >= 2 {
            return Err(JtagError::Target(format!("no DAC{}", index + 1)));
        }
        self.modify_dbcr0(0, DBCR0_DACR[index] | DBCR0_DACW[index])
    }

    /// Pulse the reset line. With `halt`, OCR[DR] is held across reset so the
    /// core enters debug mode before the first instruction.
    pub fn reset(&mut self, halt: bool) -> Result<()> {
        self.saved = None;
        self.write_once32(rs::OCR, if halt { OCR_DR | OCR_WKUP } else { 0 })?;
        self.probe.reset_target(true)?;
        self.probe.reset_target(false)?;
        if halt {
            self.wait_debug()?;
            self.enter_debug_state()?;
            let dbsr = self.read_once32(rs::DBSR)?;
            self.write_once32(rs::DBSR, dbsr)?;
        }
        Ok(())
    }

    // ------------------------------------------------------ Nexus3 -----

    fn nexus_write(&mut self, reg: u8, v: u32) -> Result<()> {
        self.ocmd(false, false, false, rs::NEXUS3)?;
        self.probe.scan_dr(&Bits::from_u64(((reg as u64) << 1) | NEXUS_WRITE, NEXUS_ADDR_LEN))?;
        self.probe.scan_dr(&Bits::from_u64(v as u64, NEXUS_DATA_LEN))?;
        Ok(())
    }

    fn nexus_read(&mut self, reg: u8) -> Result<u32> {
        self.ocmd(false, false, false, rs::NEXUS3)?;
        self.probe.scan_dr(&Bits::from_u64((reg as u64) << 1, NEXUS_ADDR_LEN))?;
        Ok(self.probe.scan_dr(&Bits::zeros(NEXUS_DATA_LEN))?.word(0))
    }

    fn rwcs(write: bool, count: usize) -> u32 {
        RWCS_AC | if write { RWCS_RW } else { 0 } | RWCS_SZ_32 | ((count as u32) << RWCS_CNT_SHIFT)
    }

    /// Word reads through Nexus RWCS/RWA/RWD. `addr` must be 4-aligned.
    pub fn nexus_read_words(&mut self, addr: u32, out: &mut [u32]) -> Result<()> {
        for (ci, chunk) in out.chunks_mut(RWCS_CNT_MAX as usize).enumerate() {
            self.nexus_write(NEXUS_RWA, addr + (ci as u32) * RWCS_CNT_MAX * 4)?;
            self.nexus_write(NEXUS_RWCS, Self::rwcs(false, chunk.len()))?;
            for w in chunk.iter_mut() {
                let mut ok = false;
                for _ in 0..self.poll_limit {
                    let cs = self.nexus_read(NEXUS_RWCS)?;
                    if cs & RWCS_ERR != 0 {
                        return Err(JtagError::Target("Nexus read bus error".into()));
                    }
                    if cs & RWCS_DV != 0 {
                        ok = true;
                        break;
                    }
                }
                if !ok {
                    return Err(JtagError::Timeout("RWCS[DV]"));
                }
                *w = self.nexus_read(NEXUS_RWD)?;
            }
        }
        Ok(())
    }

    pub fn nexus_write_words(&mut self, addr: u32, words: &[u32]) -> Result<()> {
        for (ci, chunk) in words.chunks(RWCS_CNT_MAX as usize).enumerate() {
            self.nexus_write(NEXUS_RWA, addr + (ci as u32) * RWCS_CNT_MAX * 4)?;
            self.nexus_write(NEXUS_RWCS, Self::rwcs(true, chunk.len()))?;
            for &w in chunk {
                self.nexus_write(NEXUS_RWD, w)?;
            }
            let mut done = false;
            for _ in 0..self.poll_limit {
                let cs = self.nexus_read(NEXUS_RWCS)?;
                if cs & RWCS_ERR != 0 {
                    return Err(JtagError::Target("Nexus write bus error".into()));
                }
                if cs & RWCS_AC == 0 {
                    done = true;
                    break;
                }
            }
            if !done {
                return Err(JtagError::Timeout("RWCS[AC] clear"));
            }
        }
        Ok(())
    }

    // ------------------------------------------- CPU load/store path ---

    fn cpu_load(&mut self, addr: u32, xo_load: u32) -> Result<u32> {
        self.write_gpr(SCRATCH_A, addr)?;
        // lXzx rA', 0, rB: EA = rB (rA = 0 means literal zero).
        self.exec(x_form(SCRATCH_A, 0, SCRATCH_A, xo_load), 0, false)
    }

    fn cpu_store(&mut self, addr: u32, v: u32, xo_store: u32) -> Result<()> {
        self.write_gpr(SCRATCH_A, addr)?;
        self.write_gpr(SCRATCH_B, v)?;
        self.exec(x_form(SCRATCH_B, 0, SCRATCH_A, xo_store), 0, false).map(drop)
    }

    /// Split `[addr, addr+len)` into (offset, len, is_aligned_word_run).
    fn split(addr: u32, len: usize) -> Vec<(usize, usize, bool)> {
        let mut v = Vec::new();
        let mut off = 0usize;
        while off < len {
            let a = addr.wrapping_add(off as u32);
            if a % 4 == 0 && len - off >= 4 {
                let n = (len - off) & !3;
                v.push((off, n, true));
                off += n;
            } else {
                v.push((off, 1, false));
                off += 1;
            }
        }
        v
    }
}

impl<P: JtagProbe> MemAccess for E200<P> {
    fn read_memory(&mut self, addr: u32, buf: &mut [u8]) -> Result<()> {
        self.saved()?;
        let nexus = self.use_nexus;
        let parts = Self::split(addr, buf.len());
        let needs_cpu = parts.iter().any(|p| !p.2 || !nexus);
        let body = |t: &mut Self| -> Result<()> {
            for (off, n, aligned) in parts {
                let a = addr.wrapping_add(off as u32);
                if aligned {
                    let mut words = vec![0u32; n / 4];
                    if nexus {
                        t.nexus_read_words(a, &mut words)?;
                    } else {
                        for (i, w) in words.iter_mut().enumerate() {
                            *w = t.cpu_load(a + 4 * i as u32, xo::LWZX)?;
                        }
                    }
                    for (i, w) in words.iter().enumerate() {
                        buf[off + 4 * i..off + 4 * i + 4].copy_from_slice(&w.to_be_bytes());
                    }
                } else {
                    buf[off] = t.cpu_load(a, xo::LBZX)? as u8;
                }
            }
            Ok(())
        };
        if needs_cpu {
            self.with_scratch(body)
        } else {
            body(self)
        }
    }

    fn write_memory(&mut self, addr: u32, data: &[u8]) -> Result<()> {
        self.saved()?;
        let nexus = self.use_nexus;
        let parts = Self::split(addr, data.len());
        let needs_cpu = parts.iter().any(|p| !p.2 || !nexus);
        let body = |t: &mut Self| -> Result<()> {
            for (off, n, aligned) in parts {
                let a = addr.wrapping_add(off as u32);
                if aligned {
                    let words: Vec<u32> = data[off..off + n]
                        .chunks(4)
                        .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]))
                        .collect();
                    if nexus {
                        t.nexus_write_words(a, &words)?;
                    } else {
                        for (i, w) in words.iter().enumerate() {
                            t.cpu_store(a + 4 * i as u32, *w, xo::STWX)?;
                        }
                    }
                } else {
                    t.cpu_store(a, data[off] as u32, xo::STBX)?;
                }
            }
            Ok(())
        };
        if needs_cpu {
            self.with_scratch(body)
        } else {
            body(self)
        }
    }
}

impl<P: JtagProbe> E200<P> {
    /// 16-bit load/store helpers (lhzx/sthx), for peripheral registers.
    pub fn read_u16(&mut self, addr: u32) -> Result<u16> {
        self.saved()?;
        self.with_scratch(|t| t.cpu_load(addr, xo::LHZX)).map(|v| v as u16)
    }
    pub fn write_u16(&mut self, addr: u32, v: u16) -> Result<()> {
        self.saved()?;
        self.with_scratch(|t| t.cpu_store(addr, v as u32, xo::STHX))
    }
    pub fn read_msr_insn(&mut self) -> Result<u32> {
        self.with_scratch(|t| t.exec(x_form(SCRATCH_A, 0, 0, xo::MFMSR), 0, false))
    }
}
