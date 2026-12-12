//! e200 debug over a P&E OpenSDA probe, doing what P&E's server does.
//!
//! Everything here was recovered by decoding the JTAG streams of P&E's
//! `pegdbserver_power_console` driving a DEVKIT-MPC5744P (`docs/parity.md`):
//!
//! * The probe clocks raw TMS/TDI ([`PeLink::jtag`]); this module builds the
//!   IR/DR scans. Every scan starts and ends in Run-Test/Idle.
//! * JTAGC IR is 5 bits. `0x1A` routes the TAP to the e200 OnCE (10-bit OCMD,
//!   OSR captured on every IR scan). `OCMD NOREG` followed by an empty DR
//!   update hands the TAP back to the JTAGC.
//! * While halted, every register and memory access executes one instruction
//!   through CPUSCR with GO (no EX), at PC `0xFFFFC000` and MSR `0x02000000`,
//!   passing the operand in WBBRlow with CTL[FFRA] and reading the result back
//!   from WBBRlow. r29-r31, CR, CSRR0/1 and IVPR are saved on debug entry and
//!   restored before the core runs; IVPR points at SRAM while halted.
//! * A single step writes the core's own CPUSCR back with GO and no EX. Run
//!   writes it with GO|EX after arming DBCR0 (EDM + IAC/DAC enables).

use crate::devices::Device;
use crate::gdb::target::{BpKind, StopReason, TResult, Target, TargetError};
use crate::jtag::{Bits, JtagError};
use crate::usb::pemicro::PeLink;
use std::time::{Duration, Instant};

// ------------------------------------------------------------- constants ----

const JTAGC_IDCODE: u64 = 0x01;

/// JTAGC instruction width and the aux-TAP opcodes for one device.
/// MPC5744P is the 5-bit path recovered from P&E. MPC5748G is 6-bit; the
/// boot Z4 is `ACCESS_AUX_TAP_Z4` = 0x28 (NXP, MPC5746C/5748G TAP sharing).
#[derive(Clone, Copy)]
struct Jtagc {
    ir_len: usize,
    once: u64,
    /// Nexus port controller. Absent when that opcode is not known for the part.
    npc: Option<u64>,
}

fn jtagc_for(name: &str) -> Jtagc {
    if name == "MPC5748G" {
        Jtagc { ir_len: 6, once: 0x28, npc: None }
    } else {
        Jtagc { ir_len: 5, once: 0x1A, npc: Some(0x10) }
    }
}

/// IEEE 1149.1 IDCODE with NXP's manufacturer id (0x00E) in bits 11:1.
fn idcode_nxp(id: u32) -> bool {
    id & 1 == 1 && (id >> 1) & 0x7FF == 0x00E
}
const OCMD_LEN: usize = 10;
const OCMD_READ: u64 = 0x200;
const OCMD_GO: u64 = 0x100;
const OCMD_EX: u64 = 0x080;

mod rs {
    pub const JTAG_ID: u64 = 0x02;
    pub const CPUSCR: u64 = 0x10;
    pub const NOREG: u64 = 0x11;
    pub const OCR: u64 = 0x12;
    pub const IAC1: u64 = 0x20;
    pub const DAC1: u64 = 0x24;
    pub const DAC2: u64 = 0x25;
    /// External debug status (EDBSR0); P&E reads it for the stop reason.
    pub const EDBSR: u64 = 0x2F;
    pub const DBCR0: u64 = 0x31;
    pub const DBCR2: u64 = 0x33;
    pub const ENABLE_ONCE: u64 = 0x7E;
    /// Nexus3 register access (P&E reads SIUL2 MIDR2 this way after reset).
    pub const NEXUS: u64 = 0x7C;
}

/// OSR bits (LSB = 0). A halted MPC5744P reads `0x209`.
const OSR_DEBUG: u64 = 1 << 3;
const OSR_ERR: u64 = 1 << 8;
/// Ten-bit OSR with every bit set: TDO stayed high, so the OnCE was not
/// shifting yet. DEBUG is set in that pattern too, which is not a halt.
const OSR_STUCK: u64 = (1 << 10) - 1;

/// True when `osr` is a core sitting in debug mode. All-ones is the scan
/// result while TDO is held high (right after RESET, before the OnCE answers)
/// and must not count: it sets DEBUG and would start debug-mode instructions
/// that never run.
fn osr_halted(osr: u64) -> bool {
    let osr = osr & OSR_STUCK;
    // FIXED_ONE is bit 0 of every real OnCE status. A shifted-in word can
    // have DEBUG set without it (TDO noise); that is not a halt.
    osr & 1 == 1 && osr & OSR_DEBUG != 0 && osr != OSR_STUCK
}

/// A real OnCE status: bit 0 is the fixed 1 and bit 1 is clear. All-ones and
/// all-zeros are the scan while TDO is stuck, not a core state.
fn osr_live(osr: u64) -> bool {
    let osr = osr & OSR_STUCK;
    osr & 0b11 == 1
}

/// The core is clocked and answering, but not in debug. The OCR request
/// written while RESET is held does not keep the core there: after release
/// an MPC5744P sits in wait (`0x205`) until the request is written again.
fn osr_needs_debug_request(osr: u64) -> bool {
    osr_live(osr) && !osr_halted(osr)
}

/// OCR values P&E writes: halt request, run, and running.
const OCR_HALT: u32 = 0x1807;
const OCR_RESUME: u32 = 0x1806;
const OCR_RUNNING: u32 = 0x1802;
/// DBCR0[EDM] external debug mode.
const DBCR0_EDM: u32 = 0x8000_0000;
const DBCR0_IAC: [u32; 4] = [0x0080_0000, 0x0040_0000, 0x0020_0000, 0x0010_0000];
/// DBCR0[DAC1] field shift (01 = store, 10 = load, 11 = both).
const DBCR0_DAC1_SHIFT: u32 = 18;
/// DBCR2 value P&E writes: DAC1/DAC2 form an inclusive address range.
const DBCR2_DAC_RANGE: u32 = 0x0080_0000;
const DBSR_IAC: u32 = 0x00F0_0000;
const DBSR_DAC: u32 = 0x000F_0000;

/// PC and MSR P&E uses for its own debug-mode instructions.
const EXEC_PC: u32 = 0xFFFF_C000;
const EXEC_MSR: u32 = 0x0200_0000;
/// CPUSCR CTL as captured on debug entry, and with FFRA set.
const CTL_BASE: u32 = 0x0000_0002;
const CTL_FFRA: u32 = 0x0000_0400;
/// CTL[PCOFST]: the captured PC is this many words past the next instruction.
const CTL_PCOFST_SHIFT: u32 = 12;
/// `or r0,r0,r0`, fed in IR when PCOFST is set (as P&E does).
const NOP: u32 = 0x7C00_0378;
/// IVPR while halted.
const DEBUG_IVPR: u32 = 0x4000_0000;

// ------------------------------------------------------ VLE / PowerISA ----

const SCRATCH: u32 = 30;
const DATA: u32 = 31;

const fn e_ori(r: u32) -> u32 {
    0x1800_D000 | (r << 21) | (r << 16)
}
const fn d_form(op: u32, rd: u32, ra: u32) -> u32 {
    (op << 26) | (rd << 21) | (ra << 16)
}
const E_LWZ: u32 = d_form(20, DATA, SCRATCH);
const E_STW: u32 = d_form(21, DATA, SCRATCH);
const E_LHZ: u32 = d_form(22, DATA, SCRATCH);
const E_STH: u32 = d_form(23, DATA, SCRATCH);
const E_LBZ: u32 = d_form(12, DATA, SCRATCH);
const E_STB: u32 = d_form(13, DATA, SCRATCH);
/// `e_addi r31,r31,128` (the same instruction P&E's flash algorithm loops on).
const E_ADDI_R31_128: u32 = 0x1BFF_8080;
/// `e_bdnz -8`: decrement CTR, branch back two instructions while non-zero.
const E_BDNZ_BACK8: u32 = 0x7A20_FFF8;
/// `e_stmw r0,0(r31)`: store all 32 GPRs (P&E's `meminit.l`).
const E_STMW_R0_R31: u32 = 0x181F_0900;

const fn spr_field(spr: u32) -> u32 {
    ((spr & 0x1F) << 16) | ((spr >> 5) << 11)
}
const fn mfspr(rd: u32, spr: u32) -> u32 {
    0x7C00_02A6 | (rd << 21) | spr_field(spr)
}
const fn mtspr(spr: u32, rs: u32) -> u32 {
    0x7C00_03A6 | (rs << 21) | spr_field(spr)
}
const fn mfcr(rd: u32) -> u32 {
    0x7C00_0026 | (rd << 21)
}
const fn mtcrf_all(rs: u32) -> u32 {
    0x7C00_0120 | (rs << 21) | (0xFF << 12)
}

const SPR_XER: u32 = 1;
const SPR_LR: u32 = 8;
const SPR_CTR: u32 = 9;
const SPR_CSRR0: u32 = 58;
const SPR_CSRR1: u32 = 59;
const SPR_IVPR: u32 = 63;
const SPR_MCSR: u32 = 572;
const SPR_L1CSR0: u32 = 1010;
const SPR_L1CSR1: u32 = 1011;

// -------------------------------------------------------------- JTAG ----

/// One scan, from Run-Test/Idle back to Run-Test/Idle.
#[derive(Clone, Debug)]
enum Scan {
    Ir(Bits),
    Dr(Bits),
    /// Capture-DR -> Update-DR with no bits shifted.
    DrUpdate,
    /// Test-Logic-Reset, then Run-Test/Idle.
    Reset,
}

fn ir(len: usize, v: u64) -> Scan {
    Scan::Ir(Bits::from_u64(v, len))
}
fn ocmd(v: u64) -> Scan {
    ir(OCMD_LEN, v)
}
fn dr32(v: u32) -> Scan {
    Scan::Dr(Bits::from_u64(v as u64, 32))
}
/// An 8-bit DR scan, used for Nexus3 register selects.
fn ir_dr8(v: u64) -> Scan {
    Scan::Dr(Bits::from_u64(v, 8))
}
fn dr_zero(len: usize) -> Scan {
    Scan::Dr(Bits::zeros(len))
}

/// Clock list with the positions of the shifted bits of every IR/DR scan.
fn clocks(scans: &[Scan]) -> (Vec<(bool, bool)>, Vec<(usize, usize)>) {
    let mut c = Vec::new();
    let mut caps = Vec::new();
    let tms = |c: &mut Vec<(bool, bool)>, bits: &[u8]| c.extend(bits.iter().map(|&b| (b != 0, false)));
    for s in scans {
        match s {
            Scan::Reset => tms(&mut c, &[1, 1, 1, 1, 1, 1, 1, 1, 0]),
            Scan::DrUpdate => tms(&mut c, &[1, 0, 1, 0, 1, 1, 0, 0]),
            Scan::Ir(b) | Scan::Dr(b) => {
                if matches!(s, Scan::Ir(_)) {
                    tms(&mut c, &[0, 1, 1, 0, 0]);
                } else {
                    tms(&mut c, &[1, 0, 0]);
                }
                caps.push((c.len(), b.len));
                for i in 0..b.len {
                    c.push((i + 1 == b.len, b.get(i)));
                }
                tms(&mut c, &[1, 0]);
            }
        }
    }
    (c, caps)
}

/// Pack clocks into `0F 69` tokens of up to 16 cycles.
fn tokens(c: &[(bool, bool)]) -> Vec<[u8; 5]> {
    c.chunks(16)
        .map(|ch| {
            let (mut d0, mut d1, mut d2, mut d3) = (0u8, 0u8, 0u8, 0u8);
            for (i, &(t, d)) in ch.iter().enumerate() {
                if i < 8 {
                    d2 |= (d as u8) << (7 - i);
                    d3 |= (t as u8) << (7 - i);
                } else {
                    d0 |= (d as u8) << (15 - i);
                    d1 |= (t as u8) << (15 - i);
                }
            }
            [ch.len() as u8, d0, d1, d2, d3]
        })
        .collect()
}

/// TDO of every clock from the token replies.
fn tdo_bits(c: &[(bool, bool)], replies: &[[u8; 2]]) -> Vec<bool> {
    let mut out = Vec::with_capacity(c.len());
    for (k, ch) in c.chunks(16).enumerate() {
        let n = ch.len();
        let [t0, t1] = replies[k];
        for i in 0..n {
            let bit = if n <= 8 || i >= 8 { (t1 >> (n - 1 - i)) & 1 } else { (t0 >> (7 - i)) & 1 };
            out.push(bit != 0);
        }
    }
    out
}

fn comm(e: JtagError) -> TargetError {
    TargetError::Comm(e.to_string())
}

// ------------------------------------------------------------- target ----

/// State captured when the core entered debug mode.
#[derive(Clone, Copy, Debug)]
struct Halted {
    /// CPUSCR words: WBBRlow, WBBRhigh, MSR, PC, IR, CTL.
    cpuscr: [u32; 6],
    pc_dirty: bool,
    r29: u32,
    r30: u32,
    r31: u32,
    cr: u32,
    csrr0: u32,
    csrr1: u32,
    ivpr: u32,
}

// ------------------------------------------------------------ C55 flash ----

/// MPC5744P C55 flash controller, as observed on hardware (`docs/parity.md`).
mod c55 {
    pub const MCR: u32 = 0xFFFE_0000;
    pub const LOCK: [u32; 4] = [0xFFFE_0010, 0xFFFE_0014, 0xFFFE_0018, 0xFFFE_001C];
    pub const SEL: [u32; 4] = [0xFFFE_0038, 0xFFFE_003C, 0xFFFE_0040, 0xFFFE_0044];
    // MCR bits as NXP's C55 driver (inside P&E's MPC5744P .pcp) uses them.
    pub const MCR_EHV: u32 = 0x0001;
    pub const MCR_ERS: u32 = 0x0004;
    pub const MCR_PGM: u32 = 0x0010;
    pub const MCR_PEG: u32 = 0x0200;
    pub const MCR_DONE: u32 = 0x0400;
    /// Write-1-to-clear error flags; masked out of read-modify-writes.
    pub const MCR_W1C_KEEP: u32 = 0xFFFF_1FFF;
    /// Registers the driver sets up before every erase (bit 31 of +0x100,
    /// and +0x1B0 = 0x80); not otherwise documented here.
    pub const ERASE_CFG0: u32 = 0xFFFE_0100;
    pub const ERASE_CFG1: u32 = 0xFFFE_01B0;
    /// Written before programming to clear earlier read errors (P&E does this).
    pub const MCR_CLEAR_RWE: u32 = 0x8000;
    /// LOCK0..3 as P&E's code-flash setup writes them: the two 16 KB, six
    /// 64 KB and eight 256 KB code blocks open, data flash and UTEST locked.
    pub const LOCKS: [u32; 4] = [0xBFF3_FFFF, 0, 0, 0];
    /// SEL0..3 for those same blocks: the "erase module" P&E does on every load.
    /// (Implemented SEL bits read back 0x000F0003 / 0x3F / 0xFF / 0; the
    /// SEL0 bits 0, 1, 16 and 17 are data flash.)
    pub const SEL_CODE: [u32; 4] = [0x000C_0000, 0x0000_003F, 0x0000_00FF, 0];
    /// Code flash: 0x00F98000 + 2464 KB. 0x01200000 up is unmapped.
    pub const CODE_START: u32 = 0x00F9_8000;
    pub const CODE_END: u32 = 0x0120_0000;
    /// Largest program operation (the driver's "programmable size"): 128
    /// bytes inside one 128-byte aligned block.
    pub const PAGE: u32 = 128;
    /// SWT unlock keys and the disable value P&E writes before programming.
    pub const SWT_SR: u32 = 0xFC05_0010;
    pub const SWT_CR: u32 = 0xFC05_0000;
}

/// Code-flash window and the C55 lock/select masks for one part.
///
/// MPC5748G block bits use the reference-manual numbering (bit 0 is the MSB),
/// which is what `SEL0.R = 0x00000200` selects for 0x00FB8000 (bit 22).
/// Mid 0x00F90000–0x00FBFFFF are SEL0 bits 31..22 (value 0x000003FF). The
/// 0x00FC0000–0x00FFFFFF blocks are SEL0 bits 13..7 (value 0x017C0000). The
/// 22 large blocks 0x01000000–0x0157FFFF are SEL2 bits 31..10. UTEST and the
/// HSM blocks stay locked. The window is the P&E header
/// `device=$00F90000, length=$005F0000`.
#[derive(Clone, Copy)]
struct CodeFlash {
    start: u32,
    end: u32,
    locks: [u32; 4],
    sel: [u32; 4],
    /// MPC5744P writes the two extra erase-config registers before EHV.
    erase_cfg: bool,
}

fn code_flash_for(name: &str) -> Option<CodeFlash> {
    if name == "MPC5744P" {
        return Some(CodeFlash {
            start: c55::CODE_START,
            end: c55::CODE_END,
            locks: c55::LOCKS,
            sel: c55::SEL_CODE,
            erase_cfg: true,
        });
    }
    if name == "MPC5748G" {
        let sel = [0x017C_03FF, 0, 0x003F_FFFF, 0];
        return Some(CodeFlash {
            start: 0x00F9_0000,
            end: 0x00F9_0000 + 0x005F_0000,
            locks: [!sel[0], !sel[1], !sel[2], !sel[3]],
            sel,
            erase_cfg: false,
        });
    }
    None
}

/// Nexus3 register select (DR8): `(index << 1) | write`.
mod nexus {
    pub const RWCS_W: u64 = (7 << 1) | 1;
    pub const RWCS_R: u64 = 7 << 1;
    pub const RWA_W: u64 = (9 << 1) | 1;
    pub const RWD_R: u64 = 10 << 1;
    pub const RWD_W: u64 = (10 << 1) | 1;
    /// RWCS: AC (start) | SZ = 32 bit | PR = 3, as P&E writes it; CNT in bits 15:2.
    pub const RWCS_READ32: u32 = 0x90C0_0000;
    /// The same with RW set: a block write.
    pub const RWCS_WRITE32: u32 = 0xD0C0_0000;
    pub const RWCS_ERR: u32 = 0x2;
    /// Longest block one RWCS start covers (CNT is 14 bits).
    pub const MAX_WORDS: usize = 1024;
}

/// CRC-16/CCITT-FALSE, used for the verify lines (P&E's own CRC differs).
fn crc16(data: &[u8]) -> u16 {
    let mut c = 0xFFFFu16;
    for &b in data {
        c ^= (b as u16) << 8;
        for _ in 0..8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 };
        }
    }
    c
}

/// A debug-mode instruction: opcode and optional WBBRlow operand (FFRA).
#[derive(Clone, Copy)]
struct Exec(u32, Option<u32>);

pub struct PeTarget {
    link: PeLink,
    dev: &'static Device,
    halted: Option<Halted>,
    running: bool,
    pending: Option<StopReason>,
    /// Instruction breakpoints by IAC slot.
    iac: [Option<u32>; 4],
    /// The data watchpoint: (first address, last address, DBCR0 DAC1 field).
    /// P&E uses DAC1..DAC2 as one range, so there is only one.
    dac: Option<(u32, u32, u32)>,
    /// Flash data queued by `vFlashWrite`, programmed at `vFlashDone`.
    flash_queue: std::collections::BTreeMap<u32, u8>,
    /// Directory printed in front of the flash algorithm name (P&E's `gdi/P&E`).
    pub alg_dir: String,
    /// `-resetdelay`: extra wait after RESET is released, on every reset.
    pub reset_delay_ms: u32,
    /// Register values read since the core last halted (nothing changes them
    /// while it stays halted, except our own writes, which update this).
    regs: std::collections::HashMap<u32, u32>,
    /// Try Nexus block writes for flash program data (cleared if the C55
    /// does not accept them).
    flash_nexus: bool,
    jtag: Jtagc,
    flash: Option<CodeFlash>,
}

impl PeTarget {
    /// Run P&E's connect sequence on an opened probe. The core is reset and
    /// halted by the caller (`reset` or `halt`).
    pub fn new(mut link: PeLink, dev: &'static Device) -> TResult<Self> {
        for cmd in [&[0x02, 0x1D, 0x01, 0x00][..], &[0x0F, 0x87, 0xFF]] {
            link.transact(cmd).map_err(comm)?;
        }
        let jtag = jtagc_for(dev.name);
        let flash = code_flash_for(dev.name);
        Ok(PeTarget { link, dev, halted: None, running: false, pending: None, iac: [None; 4], dac: None, flash_queue: Default::default(), alg_dir: String::new(), reset_delay_ms: 0, regs: Default::default(), flash_nexus: true, jtag, flash })
    }

    fn pins(&mut self, cmds: &[&[u8]]) -> TResult<()> {
        for c in cmds {
            self.link.transact(c).map_err(comm)?;
        }
        Ok(())
    }

    /// Run scans; returns what each IR/DR scan captured.
    fn scan(&mut self, scans: &[Scan]) -> TResult<Vec<Bits>> {
        let (c, caps) = clocks(scans);
        let replies = self.link.jtag(&tokens(&c)).map_err(comm)?;
        let tdo = tdo_bits(&c, &replies);
        Ok(caps
            .into_iter()
            .map(|(start, len)| {
                let mut b = Bits::zeros(len);
                for i in 0..len {
                    b.set(i, tdo[start + i]);
                }
                b
            })
            .collect())
    }

    fn osr(&mut self) -> TResult<u64> {
        Ok(self.scan(&[ocmd(rs::NOREG)])?[0].to_u64())
    }

    fn write_once32(&mut self, reg: u64, v: u32) -> TResult<()> {
        self.scan(&[ocmd(reg), dr32(v)])?;
        Ok(())
    }

    /// Select this device's OnCE and request a halt. Used when a running
    /// application has dropped TDO and the request written before the first
    /// RESET release is no longer in effect.
    /// Poll OnCE while the probe is still holding RESET. A status of 0 means
    /// the reset escalator already fired; the only recovery is a power cycle
    /// with RESET held the whole time. This does not release RESET and does
    /// not retry a background-mode entry after the core is running.
    fn halt_while_reset_held(&mut self) -> TResult<()> {
        println!("Holding RESET. Halt is requested before the watchdog can run.");
        let t0 = Instant::now();
        let mut told = false;
        loop {
            let osr = self.osr()?;
            if osr_halted(osr) {
                crate::gdb::vlog!("OSR {osr:#05x} while RESET is held");
                return Ok(());
            }
            if osr == 0 && !told {
                println!(
                    "OnCE status is 0 while RESET is held. The part is in reset escalation. Power-cycle the board now; RESET stays asserted until the core halts."
                );
                told = true;
            }
            if t0.elapsed() > Duration::from_secs(45) {
                return Err(TargetError::Other(
                    "OnCE did not answer while RESET was held. Power-cycle the board while RESET is held, then connect again.".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn arm_debug(&mut self) -> TResult<()> {
        let j = self.jtag;
        let mut s = vec![ocmd(rs::NOREG), Scan::DrUpdate, ir(j.ir_len, j.once), ocmd(rs::ENABLE_ONCE)];
        s.extend([ocmd(rs::OCR), dr32(OCR_HALT), ocmd(rs::DBCR0), dr32(DBCR0_EDM)]);
        self.scan(&s)?;
        Ok(())
    }

    fn read_once32(&mut self, reg: u64) -> TResult<u32> {
        Ok(self.scan(&[ocmd(OCMD_READ | reg), dr_zero(32)])?[1].word(0))
    }

    fn cpuscr_scan(words: [u32; 6]) -> Scan {
        Scan::Dr(Bits::from_words(&words))
    }

    /// Execute debug-mode instructions, as few clocks and USB transfers as
    /// possible. With `read`, returns WBBRlow after each.
    ///
    /// Per instruction: OCMD GO + a CPUSCR write of 192 bits when it takes an
    /// operand in WBBRlow (FFRA), otherwise 128 bits (MSR, PC, IR, CTL; P&E
    /// does the same). With `read`, OCMD R CPUSCR + a 32-bit scan returns just
    /// WBBRlow. Completion is checked on the OSR that the next IR scan
    /// captures, and once more at the end of the batch.
    fn exec(&mut self, ops: &[Exec], read: bool) -> TResult<Vec<u32>> {
        let per = if read { 64 } else { 128 };
        let mut out = Vec::with_capacity(ops.len());
        for chunk in ops.chunks(per) {
            let mut scans = Self::exec_scans(chunk, read);
            scans.push(ocmd(rs::NOREG));
            let caps = self.scan(&scans)?;
            out.extend(Self::exec_results(&caps, chunk, read)?);
        }
        Ok(out)
    }

    /// The scans for `ops`; the caller must follow them with an IR scan
    /// (it captures the OSR of the last instruction).
    fn exec_scans(ops: &[Exec], read: bool) -> Vec<Scan> {
        let mut scans = Vec::with_capacity(ops.len() * 4);
        for &Exec(insn, wbbr) in ops {
            scans.push(ocmd(OCMD_GO | rs::CPUSCR));
            scans.push(match wbbr {
                Some(w) => Self::cpuscr_scan([w, 0, EXEC_MSR, EXEC_PC, insn, CTL_BASE | CTL_FFRA]),
                None => Scan::Dr(Bits::from_words(&[EXEC_MSR, EXEC_PC, insn, CTL_BASE])),
            });
            if read {
                scans.push(ocmd(OCMD_READ | rs::CPUSCR));
                scans.push(dr_zero(32));
            }
        }
        scans
    }

    /// Check the OSRs and collect WBBRlow values from the captures of
    /// [`Self::exec_scans`] (`caps` starts at its first scan).
    fn exec_results(caps: &[Bits], ops: &[Exec], read: bool) -> TResult<Vec<u32>> {
        // The IR scan that follows each GO captures the OSR. Like P&E, a
        // faulting access (OSR[ERR], e.g. a bus error) still yields WBBRlow;
        // only a core that left debug mode is fatal.
        let step = if read { 4 } else { 2 };
        let mut out = Vec::new();
        for (i, &Exec(insn, _)) in ops.iter().enumerate() {
            let osr = caps[i * step + 2].to_u64();
            if !osr_halted(osr) {
                return Err(TargetError::Other(format!("instruction {insn:#010x}: OnCE status {osr:#05x}")));
            }
            if osr & OSR_ERR != 0 {
                crate::gdb::vlog!("instruction {insn:#010x} faulted (OnCE status {osr:#05x})");
            }
            if read {
                out.push(caps[i * step + 3].word(0));
            }
        }
        Ok(out)
    }

    fn exec1(&mut self, insn: u32, wbbr: Option<u32>) -> TResult<u32> {
        Ok(self.exec(&[Exec(insn, wbbr)], true)?[0])
    }

    fn halted(&mut self) -> TResult<&mut Halted> {
        self.halted.as_mut().ok_or_else(|| TargetError::Other("Target is currently running.".into()))
    }

    /// Capture the core state on debug entry, as P&E does.
    fn enter_debug(&mut self) -> TResult<StopReason> {
        self.regs.clear();
        // One batch: CPUSCR, the registers P&E saves, IVPR -> SRAM, then read
        // and clear the debug status and disarm DBCR0.
        let reads = [
            Exec(e_ori(30), None),
            Exec(e_ori(31), None),
            Exec(e_ori(29), None),
            Exec(mfcr(SCRATCH), None),
            Exec(mfspr(SCRATCH, SPR_CSRR0), None),
            Exec(mfspr(SCRATCH, SPR_CSRR1), None),
            Exec(mfspr(SCRATCH, SPR_IVPR), None),
        ];
        let writes = [Exec(e_ori(SCRATCH), Some(DEBUG_IVPR)), Exec(mtspr(SPR_IVPR, SCRATCH), Some(DEBUG_IVPR))];
        let mut scans = vec![ocmd(OCMD_READ | rs::CPUSCR), dr_zero(192)];
        scans.extend(Self::exec_scans(&reads, true));
        scans.extend(Self::exec_scans(&writes, false));
        scans.extend([ocmd(OCMD_READ | rs::EDBSR), dr_zero(32)]);
        scans.extend([ocmd(rs::EDBSR), dr32(0xFFFF_FFFF), ocmd(rs::DBCR0), dr32(DBCR0_EDM), ocmd(rs::NOREG)]);
        let caps = self.scan(&scans)?;
        let cpuscr: [u32; 6] = std::array::from_fn(|i| caps[1].word(i));
        let v = Self::exec_results(&caps[2..], &reads, true)?;
        let w0 = 2 + reads.len() * 4;
        Self::exec_results(&caps[w0..], &writes, false)?;
        let dbsr = caps[w0 + writes.len() * 2 + 1].word(0);
        self.halted = Some(Halted {
            cpuscr,
            pc_dirty: false,
            r30: v[0],
            r31: v[1],
            r29: v[2],
            cr: v[3],
            csrr0: v[4],
            csrr1: v[5],
            ivpr: v[6],
        });
        self.running = false;
        Ok(if dbsr & DBSR_IAC != 0 {
            StopReason::Breakpoint
        } else if dbsr & DBSR_DAC != 0 {
            StopReason::Watchpoint { kind: BpKind::WatchAccess, addr: self.dac.map(|d| d.0).unwrap_or(0) }
        } else {
            StopReason::Halted
        })
    }

    /// Restore everything P&E saved, leaving the core ready to run. Returns
    /// the CPUSCR to resume with.
    fn leave_debug_plan(&mut self) -> TResult<([u32; 6], Vec<Exec>)> {
        let mut h = *self.halted()?;
        let pcofst = (h.cpuscr[5] >> CTL_PCOFST_SHIFT) & 0xF;
        if h.pc_dirty {
            // A new PC needs the instruction there in IR.
            let mut w = [0u8; 4];
            self.read_mem(h.cpuscr[3], &mut w)?;
            h.cpuscr[4] = u32::from_be_bytes(w);
            h.cpuscr[5] = CTL_BASE;
        } else if pcofst != 0 {
            // After a data watchpoint the PC is ahead: back up and feed a nop,
            // keeping PCOFST, exactly as P&E does.
            h.cpuscr[3] = h.cpuscr[3].wrapping_sub(4 * pcofst);
            h.cpuscr[4] = NOP;
            h.cpuscr[5] = CTL_BASE | (pcofst << CTL_PCOFST_SHIFT);
        } else {
            // P&E always leaves debug with CTL = 2; the captured value (0x82
            // after an IAC hit) would stop the core again at the same place.
            h.cpuscr[5] = CTL_BASE;
        }
        self.regs.clear();
        let set = |spr: u32, v: u32| [Exec(e_ori(SCRATCH), Some(v)), Exec(mtspr(spr, SCRATCH), None)];
        let mut ops = vec![Exec(mtcrf_all(SCRATCH), Some(h.cr))];
        ops.extend(set(SPR_CSRR0, h.csrr0));
        ops.extend(set(SPR_CSRR1, h.csrr1));
        // P&E reads MCSR and writes the value back (clearing the write-1-to-clear
        // bits); doing both on the core saves a USB round trip.
        ops.extend([Exec(mfspr(SCRATCH, SPR_MCSR), None), Exec(mtspr(SPR_MCSR, SCRATCH), None)]);
        ops.extend(set(SPR_IVPR, h.ivpr));
        ops.extend([Exec(e_ori(30), Some(h.r30)), Exec(e_ori(31), Some(h.r31)), Exec(e_ori(29), Some(h.r29))]);
        self.halted = None;
        Ok((h.cpuscr, ops))
    }

    /// Split `addr..addr+len` into naturally aligned accesses of 4, 2 or 1 bytes.
    fn accesses(addr: u32, len: usize) -> Vec<(u32, usize)> {
        let mut ops = Vec::new();
        let mut a = addr;
        let end = addr as u64 + len as u64;
        while (a as u64) < end {
            let left = end - a as u64;
            let n = if a % 4 == 0 && left >= 4 {
                4
            } else if a % 2 == 0 && left >= 2 {
                2
            } else {
                1
            };
            ops.push((a, n));
            a = a.wrapping_add(n as u32);
            if a == 0 {
                break;
            }
        }
        ops
    }

    fn arm_debug_scans(&self) -> (Vec<Scan>, u32) {
        let mut dbcr0 = DBCR0_EDM;
        let mut scans = Vec::new();
        for (i, a) in self.iac.iter().enumerate() {
            if let Some(a) = a {
                scans.extend([ocmd(rs::IAC1 + i as u64), dr32(*a)]);
                dbcr0 |= DBCR0_IAC[i];
            }
        }
        if let Some((first, last, field)) = self.dac {
            scans.extend([ocmd(rs::DAC1), dr32(first), ocmd(rs::DAC2), dr32(last), ocmd(rs::DBCR2), dr32(DBCR2_DAC_RANGE)]);
            dbcr0 |= field << DBCR0_DAC1_SHIFT;
        }
        scans.extend([ocmd(rs::EDBSR), dr32(0xFFFF_FFFF)]);
        (scans, dbcr0)
    }
}

impl Target for PeTarget {
    fn halt(&mut self) -> TResult<()> {
        if self.halted.is_some() {
            return Ok(());
        }
        self.write_once32(rs::OCR, OCR_HALT)?;
        self.write_once32(rs::DBCR0, DBCR0_EDM)?;
        let t0 = Instant::now();
        while !osr_halted(self.osr()?) {
            if t0.elapsed() > Duration::from_secs(2) {
                return Err(TargetError::Other("Can not enter background mode.".into()));
            }
        }
        self.enter_debug()?;
        self.pending = Some(StopReason::Halted);
        Ok(())
    }

    /// One USB batch: restore what P&E saved, arm breakpoints, GO|EX.
    fn resume(&mut self) -> TResult<()> {
        let (cpuscr, ops) = self.leave_debug_plan()?;
        let (arm, dbcr0) = self.arm_debug_scans();
        let mut scans = Self::exec_scans(&ops, false);
        scans.extend(arm);
        scans.extend([
            ocmd(rs::DBCR0),
            dr32(dbcr0),
            ocmd(rs::OCR),
            dr32(OCR_RESUME),
            ocmd(OCMD_GO | OCMD_EX | rs::CPUSCR),
            Self::cpuscr_scan(cpuscr),
            ocmd(rs::OCR),
            dr32(OCR_RUNNING),
        ]);
        let caps = self.scan(&scans)?;
        Self::exec_results(&caps, &ops, false)?;
        self.running = true;
        Ok(())
    }

    /// Two USB batches per instruction stepped (see `step_once`).
    fn step(&mut self) -> TResult<()> {
        // After a data watchpoint (CTL[PCOFST] != 0) the first GO only runs
        // the nop that leave_debug_plan feeds; the instruction at the PC
        // needs a second one. P&E's step advances the PC here.
        let h = self.halted()?;
        let refetch = !h.pc_dirty && (h.cpuscr[5] >> CTL_PCOFST_SHIFT) & 0xF != 0;
        self.step_once()?;
        if refetch {
            self.step_once()?;
        }
        self.pending = Some(StopReason::Step);
        Ok(())
    }
    fn reset(&mut self, halt: bool) -> TResult<()> {
        // Assert RESET and route the TAP to the OnCE, as P&E does.
        // MPC5748G: a 0x7C here releases RESET long enough for the watchdog to
        // run. Keep the pin low from the first write. 0x7C and 0x5C wait until
        // the core is halted and the watchdog is disabled.
        let hold_through_halt = self.dev.name == "MPC5748G";
        if hold_through_halt {
            println!(
                "Hold the reset button down, then plug in USB, and leave the button down until programming finishes."
            );
            self.pins(&[&[0x0F, 0x65, 0xFC], &[0x0F, 0x66, 0x04], &[0x0F, 0x87, 0xFF], &[0x0F, 0x65, 0x74]])?;
        } else {
            self.pins(&[&[0x0F, 0x65, 0xFC], &[0x0F, 0x66, 0x04], &[0x0F, 0x87, 0xFF], &[0x0F, 0x65, 0x7C], &[0x0F, 0x65, 0x74]])?;
        }
        std::thread::sleep(Duration::from_millis(120));
        self.pins(&[&[0x0F, 0x66, 0x01], &[0x0F, 0x66, 0x00]])?;
        let to_jtagc = [ocmd(rs::NOREG), Scan::DrUpdate];
        // The configured width is tried first. A stuck IDCODE (all zeros or
        // all ones) means that width did not select IDCODE, so the other
        // width is tried before any OnCE opcode is used.
        let alt = if self.jtag.ir_len == 6 {
            Jtagc { ir_len: 5, once: 0x1A, npc: Some(0x10) }
        } else {
            Jtagc { ir_len: 6, once: 0x28, npc: None }
        };
        let mut live = None;
        for j in [self.jtag, alt] {
            let mut s = to_jtagc.to_vec();
            s.extend([ir(j.ir_len, j.once), Scan::Reset]);
            s.extend(to_jtagc.clone());
            self.scan(&s)?;
            let id = self.scan(&[ir(j.ir_len, JTAGC_IDCODE), dr_zero(32)])?[1].word(0);
            crate::gdb::vlog!("JTAG IDCODE {id:#010x} (IR {} bits)", j.ir_len);
            if idcode_nxp(id) {
                live = Some(j);
                break;
            }
        }
        let j = live.unwrap_or(self.jtag);
        self.jtag = j;
        let mut s = vec![ir(j.ir_len, j.once), ocmd(rs::ENABLE_ONCE)];
        // Nexus port controller set-up (MPC5744P). MPC5748G stays on the Z4 TAP.
        if let Some(npc) = j.npc {
            for v in [0x1FC, 0x1FE] {
                s.extend(to_jtagc.clone());
                s.extend([ir(j.ir_len, npc), ir(4, 0), Scan::Dr(Bits::from_u64(v, 9)), dr_zero(32), Scan::DrUpdate]);
                s.push(ir(j.ir_len, j.once));
            }
        }
        s.extend([ocmd(rs::OCR), dr32(OCR_HALT), ocmd(rs::DBCR0), dr32(DBCR0_EDM), ocmd(rs::DBCR0), dr32(DBCR0_EDM)]);
        self.scan(&s)?;
        // The MPC5748G watchdog resets the part a few times and then the reset
        // escalator holds it there. OnCE stays at 0 once that has happened, and
        // releasing RESET to "force background mode" does not bring it back.
        // Halt while RESET is still held, stop the watchdog, then release.
        if self.dev.name == "MPC5748G" {
            self.halt_while_reset_held()?;
            self.enter_debug()?;
            self.disable_swt()?;
            self.pins(&[&[0x0F, 0x65, 0x7C]])?;
            std::thread::sleep(Duration::from_millis(20));
            self.halted = None;
            self.pending = None;
            if !halt {
                self.resume()?;
            }
            return Ok(());
        }
        // Release RESET; the core stops at the first instruction of the application.
        self.pins(&[&[0x0F, 0x65, 0x7C]])?;
        // P&E puts -resetdelay here, on top of its usual 13 ms.
        std::thread::sleep(Duration::from_millis(13 + self.reset_delay_ms as u64));
        self.pins(&[&[0x0F, 0x65, 0x5C]])?;
        std::thread::sleep(Duration::from_millis(19));
        self.pins(&[&[0x0F, 0x65, 0x7C]])?;
        std::thread::sleep(Duration::from_millis(7));
        self.pins(&[&[0x0F, 0x64]])?;
        self.halted = None;
        let t0 = Instant::now();
        let mut requested = false;
        let mut rearmed = false;
        loop {
            let osr = self.osr()?;
            if osr_halted(osr) {
                break;
            }
            // OCR written under RESET is gone once the core is clocking. A
            // live status that is not debug (wait is `0x205` on this part)
            // needs the halt request again, or the poll never sees DEBUG.
            if !requested && osr_needs_debug_request(osr) {
                crate::gdb::vlog!("OSR {osr:#05x} after reset; requesting debug");
                self.write_once32(rs::OCR, OCR_HALT)?;
                self.write_once32(rs::DBCR0, DBCR0_EDM)?;
                requested = true;
            }
            // A running MPC5748G application leaves TDO low after the first
            // release, so the status is 0 and the request above never runs.
            // Hold RESET again and rewrite the halt before the next release.
            if !rearmed && osr == 0 && t0.elapsed() > Duration::from_millis(40) {
                crate::gdb::vlog!("OSR 0 after reset; reasserting RESET");
                self.pins(&[&[0x0F, 0x65, 0x74]])?;
                std::thread::sleep(Duration::from_millis(20));
                self.arm_debug()?;
                self.pins(&[&[0x0F, 0x65, 0x7C]])?;
                std::thread::sleep(Duration::from_millis(20));
                rearmed = true;
            }
            if t0.elapsed() > Duration::from_secs(2) {
                crate::gdb::vlog!("OSR {osr:#05x}: not in debug after reset");
                let extra = if osr == 0 {
                    " OnCE status stayed 0 after RESET; power-cycle the board and try again."
                } else {
                    ""
                };
                return Err(TargetError::Other(format!("Can not enter background mode.{extra}")));
            }
        }
        self.enter_debug()?;
        self.pending = None;
        if !halt {
            self.resume()?;
        }
        Ok(())
    }

    fn poll_stop(&mut self) -> TResult<Option<StopReason>> {
        if let Some(r) = self.pending.take() {
            return Ok(Some(r));
        }
        if !self.running {
            return Ok(None);
        }
        if !osr_halted(self.osr()?) {
            return Ok(None);
        }
        Ok(Some(self.enter_debug()?))
    }

    fn read_reg(&mut self, r: u32) -> TResult<u32> {
        Ok(self.read_regs(&[r])?[0])
    }

    /// All registers that need an instruction executed are read in one batch,
    /// and kept until the core runs again.
    fn read_regs(&mut self, regs: &[u32]) -> TResult<Vec<u32>> {
        let h = *self.halted()?;
        let mut missing: Vec<(u32, u32)> = Vec::new();
        for &r in regs {
            if self.regs.contains_key(&r) {
                continue;
            }
            let fixed = match r {
                29 => Some(h.r29),
                30 => Some(h.r30),
                31 => Some(h.r31),
                64 => Some(h.cpuscr[3]),
                65 => Some(h.cpuscr[2]),
                66 => Some(h.cr),
                r if r >= 100 && [SPR_CSRR0, SPR_CSRR1, SPR_IVPR].contains(&(r - 100)) => Some(match r - 100 {
                    SPR_CSRR0 => h.csrr0,
                    SPR_CSRR1 => h.csrr1,
                    _ => h.ivpr,
                }),
                _ => None,
            };
            if let Some(v) = fixed {
                self.regs.insert(r, v);
                continue;
            }
            let insn = match r {
                0..=28 => e_ori(r),
                67 => mfspr(SCRATCH, SPR_LR),
                68 => mfspr(SCRATCH, SPR_CTR),
                69 => mfspr(SCRATCH, SPR_XER),
                r if r >= 100 => mfspr(SCRATCH, r - 100),
                _ => return Err(TargetError::Unsupported),
            };
            if !missing.iter().any(|m| m.0 == r) {
                missing.push((r, insn));
            }
        }
        if !missing.is_empty() {
            let ops: Vec<Exec> = missing.iter().map(|&(_, i)| Exec(i, None)).collect();
            let vals = self.exec(&ops, true)?;
            for ((r, _), v) in missing.into_iter().zip(vals) {
                self.regs.insert(r, v);
            }
        }
        Ok(regs.iter().map(|r| self.regs[r]).collect())
    }

    fn write_reg(&mut self, r: u32, v: u32) -> TResult<()> {
        if self.halted.is_some() {
            self.regs.remove(&r);
        }
        let set_spr = |spr: u32| vec![Exec(e_ori(SCRATCH), Some(v)), Exec(mtspr(spr, SCRATCH), Some(v))];
        let h = self.halted()?;
        let ops = match r {
            29..=31 => {
                match r {
                    29 => h.r29 = v,
                    30 => h.r30 = v,
                    _ => h.r31 = v,
                }
                // The hardware copy matters to `meminit.l` (e_stmw r0..r31).
                vec![Exec(e_ori(r), Some(v))]
            }
            0..=28 => vec![Exec(e_ori(r), Some(v))],
            64 => {
                h.cpuscr[3] = v;
                h.pc_dirty = true;
                return Ok(());
            }
            65 => {
                h.cpuscr[2] = v;
                return Ok(());
            }
            66 => {
                h.cr = v;
                return Ok(());
            }
            67 => set_spr(SPR_LR),
            68 => set_spr(SPR_CTR),
            69 => set_spr(SPR_XER),
            r if r >= 100 => match r - 100 {
                SPR_CSRR0 => {
                    h.csrr0 = v;
                    return Ok(());
                }
                SPR_CSRR1 => {
                    h.csrr1 = v;
                    return Ok(());
                }
                SPR_IVPR => {
                    h.ivpr = v;
                    return Ok(());
                }
                spr => set_spr(spr),
            },
            _ => return Err(TargetError::Unsupported),
        };
        self.regs.remove(&r);
        self.exec(&ops, false)?;
        self.regs.insert(r, v);
        Ok(())
    }

    fn read_mem(&mut self, addr: u32, buf: &mut [u8]) -> TResult<()> {
        self.halted()?;
        let (head, mid) = Self::split_words(addr, buf.len());
        if mid >= 8 && self.nexus_ok(addr + head as u32, mid, false) {
            let a = addr + head as u32;
            if self.nexus_read(a, &mut buf[head..head + mid]).is_ok() {
                self.cpu_read(addr, &mut buf[..head])?;
                return self.cpu_read(a + mid as u32, &mut buf[head + mid..]);
            }
            // A Nexus error (e.g. a hole) falls back to P&E's CPU loads, which
            // read faulting addresses as zeros.
        }
        self.cpu_read(addr, buf)
    }

    fn write_mem(&mut self, addr: u32, data: &[u8]) -> TResult<()> {
        self.halted()?;
        let (head, mid) = Self::split_words(addr, data.len());
        if mid >= 8 && self.nexus_ok(addr + head as u32, mid, true) {
            let a = addr + head as u32;
            self.cpu_write(addr, &data[..head])?;
            if self.nexus_write(a, &data[head..head + mid]).is_err() {
                self.cpu_write(a, &data[head..head + mid])?;
            }
            return self.cpu_write(a + mid as u32, &data[head + mid..]);
        }
        self.cpu_write(addr, data)
    }

    /// P&E's `meminit.l`: `e_stmw r0,0(r31)` for every 128-byte block, with
    /// r31 = block address (so each block holds r0..r30 then its own address).
    /// Executed one debug-mode instruction at a time that takes ~3 s for 384
    /// KB, so the same loop is run natively on the core instead, with an
    /// identical result; the slow way is the fallback.
    fn mem_init(&mut self, start: u32, end: u32) -> TResult<()> {
        self.halted()?;
        let first = start & !0x7F;
        let blocks = ((end as u64 + 1 - first as u64 + 0x7F) / 0x80) as u32;
        if blocks >= 2 {
            match self.mem_init_native(first, blocks) {
                Ok(()) => return Ok(()),
                Err(e) => crate::gdb::vlog!("native meminit failed ({e}); using debug-mode stores"),
            }
        }
        let mut ops = Vec::new();
        let mut a = first;
        for _ in 0..blocks {
            ops.extend([Exec(e_ori(DATA), Some(a)), Exec(E_STMW_R0_R31, None)]);
            a = a.wrapping_add(0x80);
        }
        self.exec(&ops, false).map(|_| ())
    }

    fn execute_opcode(&mut self, opcode: u32) -> TResult<()> {
        self.halted()?;
        self.exec1(opcode, None).map(|_| ())
    }

    /// Like P&E, erasing is deferred: `vFlashDone` erases the whole code
    /// flash module before programming.
    fn flash_erase(&mut self, addr: u32, len: u32) -> TResult<()> {
        self.check_code_flash(addr, len)
    }

    fn flash_program(&mut self, addr: u32, data: &[u8]) -> TResult<()> {
        self.check_code_flash(addr, data.len() as u32)?;
        for (i, &b) in data.iter().enumerate() {
            self.flash_queue.insert(addr + i as u32, b);
        }
        Ok(())
    }

    fn flash_done(&mut self) -> TResult<()> {
        if self.flash_queue.is_empty() {
            return Ok(());
        }
        let r = self.program_queued();
        self.flash_queue.clear();
        r
    }

    fn is_running(&self) -> bool {
        self.running
    }

    fn add_breakpoint(&mut self, kind: BpKind, addr: u32, len: u32) -> TResult<()> {
        match kind {
            BpKind::Software | BpKind::Hardware => {
                let slot = self.iac.iter().position(Option::is_none).ok_or(TargetError::Other("no free IAC".into()))?;
                self.iac[slot] = Some(addr);
            }
            w => {
                let field = match w {
                    BpKind::WatchWrite => 1,
                    BpKind::WatchRead => 2,
                    _ => 3,
                };
                if self.dac.is_some() {
                    return Err(TargetError::Other("only one watchpoint is supported".into()));
                }
                self.dac = Some((addr, addr.wrapping_add(len.max(1) - 1), field));
            }
        }
        Ok(())
    }

    fn remove_breakpoint(&mut self, kind: BpKind, addr: u32, _len: u32) -> TResult<()> {
        match kind {
            BpKind::Software | BpKind::Hardware => {
                if let Some(s) = self.iac.iter_mut().find(|s| **s == Some(addr)) {
                    *s = None;
                }
            }
            _ => {
                if self.dac.is_some_and(|d| d.0 == addr) {
                    self.dac = None;
                }
            }
        }
        Ok(())
    }
}

impl PeTarget {
    /// One instruction: restore + GO (+ status), then debug entry.
    fn step_once(&mut self) -> TResult<()> {
        let (cpuscr, ops) = self.leave_debug_plan()?;
        let mut scans = Self::exec_scans(&ops, false);
        scans.extend([ocmd(OCMD_GO | rs::CPUSCR), Self::cpuscr_scan(cpuscr), ocmd(rs::NOREG)]);
        let caps = self.scan(&scans)?;
        Self::exec_results(&caps, &ops, false)?;
        let mut osr = caps[caps.len() - 1].to_u64();
        let t0 = Instant::now();
        while !osr_halted(osr) {
            osr = self.osr()?;
            if t0.elapsed() > Duration::from_secs(2) {
                self.running = true;
                return Err(TargetError::Other("step did not complete".into()));
            }
        }
        self.enter_debug()?;
        Ok(())
    }

    /// The C55 block masks above were read from an MPC5744P; on any other
    /// device a wrong select mask could erase the wrong blocks, so refuse.
    fn check_code_flash(&self, addr: u32, len: u32) -> TResult<()> {
        let Some(f) = &self.flash else {
            return Err(TargetError::Other(format!("flash programming is not implemented for {}", self.dev.name)));
        };
        let end = addr as u64 + len as u64;
        if addr < f.start || end > f.end as u64 {
            return Err(TargetError::Memory(addr));
        }
        Ok(())
    }

    fn w32(&mut self, addr: u32, v: u32) -> TResult<()> {
        self.write_mem(addr, &v.to_be_bytes())
    }

    fn r32(&mut self, addr: u32) -> TResult<u32> {
        let mut b = [0u8; 4];
        self.read_mem(addr, &mut b)?;
        Ok(u32::from_be_bytes(b))
    }

    /// Contiguous runs of queued bytes: (start, data).
    fn queued_runs(&self) -> Vec<(u32, Vec<u8>)> {
        let mut runs: Vec<(u32, Vec<u8>)> = Vec::new();
        for (&a, &b) in &self.flash_queue {
            match runs.last_mut() {
                Some((s, d)) if *s + d.len() as u32 == a => d.push(b),
                _ => runs.push((a, vec![b])),
            }
        }
        runs
    }

    /// Read memory through Nexus3 block reads: about 50 TCKs per word instead
    /// of two CPUSCR round trips, which matters when verifying megabytes.
    fn nexus_read(&mut self, addr: u32, buf: &mut [u8]) -> TResult<()> {
        let start = addr & !3;
        let end = (addr as u64 + buf.len() as u64 + 3) & !3;
        let words = ((end - start as u64) / 4) as usize;
        let mut data = Vec::with_capacity(words * 4);
        let mut a = start;
        let mut left = words;
        while left > 0 {
            let n = left.min(nexus::MAX_WORDS);
            let mut scans = vec![
                ocmd(rs::NEXUS),
                ir_dr8(nexus::RWA_W),
                dr32(a),
                ir_dr8(nexus::RWCS_W),
                dr32(nexus::RWCS_READ32 | ((n as u32) << 2)),
            ];
            for _ in 0..n {
                scans.extend([ir_dr8(nexus::RWD_R), dr_zero(32)]);
            }
            scans.extend([ir_dr8(nexus::RWCS_R), dr_zero(32)]);
            let caps = self.scan(&scans)?;
            let status = caps[5 + 2 * n + 1].word(0);
            if status & nexus::RWCS_ERR != 0 {
                return Err(TargetError::Memory(a));
            }
            // RWD delivers each word with its bytes reversed (seen on the
            // DEVKIT: 0x57443413 at 0xFFFC0004 reads back as 0x13344457).
            for i in 0..n {
                data.extend_from_slice(&caps[5 + 2 * i + 1].word(0).to_le_bytes());
            }
            a = a.wrapping_add(4 * n as u32);
            left -= n;
        }
        let off = (addr - start) as usize;
        buf.copy_from_slice(&data[off..off + buf.len()]);
        Ok(())
    }

    /// Write whole words through Nexus3 block writes (RWD takes each word
    /// byte-reversed, as it returns them).
    fn nexus_write(&mut self, addr: u32, data: &[u8]) -> TResult<()> {
        debug_assert!(addr % 4 == 0 && data.len() % 4 == 0);
        let mut a = addr;
        for chunk in data.chunks(4 * nexus::MAX_WORDS) {
            let n = chunk.len() / 4;
            let mut scans = vec![
                ocmd(rs::NEXUS),
                ir_dr8(nexus::RWA_W),
                dr32(a),
                ir_dr8(nexus::RWCS_W),
                dr32(nexus::RWCS_WRITE32 | ((n as u32) << 2)),
            ];
            for w in chunk.chunks(4) {
                scans.extend([ir_dr8(nexus::RWD_W), dr32(u32::from_le_bytes([w[0], w[1], w[2], w[3]]))]);
            }
            scans.extend([ir_dr8(nexus::RWCS_R), dr_zero(32)]);
            let caps = self.scan(&scans)?;
            if caps[5 + 2 * n + 1].word(0) & nexus::RWCS_ERR != 0 {
                return Err(TargetError::Memory(a));
            }
            a = a.wrapping_add(chunk.len() as u32);
        }
        Ok(())
    }

    /// Where Nexus block access gives the same result as the CPU loads and
    /// stores P&E uses: code/data flash and UTEST (read only) and SRAM, on the
    /// MPC5744P, with the data cache off (Nexus bypasses it).
    fn nexus_ok(&mut self, addr: u32, len: usize, write: bool) -> bool {
        if self.dev.name != "MPC5744P" || len < 8 {
            return false;
        }
        let end = addr as u64 + len as u64;
        let within = |s: u32, e: u32| addr >= s && end <= e as u64;
        let sram = within(0x4000_0000, 0x4006_0000);
        let flash = !write
            && self.dev.regions.iter().any(|r| {
                matches!(r.kind, crate::devices::RegionKind::Flash { .. }) && within(r.start, r.start.saturating_add(r.len))
            });
        if !(sram || flash) {
            return false;
        }
        if sram {
            // L1CSR0[DCE]: with the data cache on, only CPU accesses are coherent.
            match self.read_regs(&[100 + SPR_L1CSR0]) {
                Ok(v) if v[0] & 1 == 0 => {}
                _ => return false,
            }
        }
        true
    }

    /// CPU loads exactly as P&E does them: the address is the FFRA operand of
    /// every load. That matters for faults: the load then leaves WBBRlow as
    /// it was written, so a faulting address reads back as P&E returns it
    /// (address 0 reads as 0). Only the 32-bit result is shifted back.
    fn cpu_read(&mut self, addr: u32, buf: &mut [u8]) -> TResult<()> {
        let acc = Self::accesses(addr, buf.len());
        let ops: Vec<Exec> = acc
            .iter()
            .map(|&(a, n)| Exec(if n == 4 { E_LWZ } else if n == 2 { E_LHZ } else { E_LBZ }, Some(a)))
            .collect();
        let vals = self.exec(&ops, true)?;
        let mut i = 0;
        for (v, (_, n)) in vals.into_iter().zip(acc) {
            buf[i..i + n].copy_from_slice(&v.to_be_bytes()[4 - n..]);
            i += n;
        }
        Ok(())
    }

    /// CPU stores relative to a base in r30, so only the base and the data
    /// are FFRA operands and each store is a short 128-bit CPUSCR write.
    fn cpu_write(&mut self, addr: u32, data: &[u8]) -> TResult<()> {
        let ops = Self::store_ops(addr, data);
        self.exec(&ops, false).map(|_| ())
    }

    /// The debug-mode instructions that store `data` at `addr`.
    fn store_ops(addr: u32, data: &[u8]) -> Vec<Exec> {
        let mut ops = Vec::new();
        let mut base = None::<u32>;
        let mut i = 0;
        for (a, n) in Self::accesses(addr, data.len()) {
            let d = base.map(|b| a.wrapping_sub(b) as i32);
            if d.is_none_or(|d| !(-0x8000..0x8000).contains(&d)) {
                base = Some(a);
                ops.push(Exec(e_ori(SCRATCH), Some(a)));
            }
            let d = (a.wrapping_sub(base.unwrap()) as u32) & 0xFFFF;
            let mut w = [0u8; 4];
            w[4 - n..].copy_from_slice(&data[i..i + n]);
            i += n;
            let insn = (if n == 4 { E_STW } else if n == 2 { E_STH } else { E_STB }) | d;
            ops.extend([Exec(e_ori(DATA), Some(u32::from_be_bytes(w))), Exec(insn, None)]);
        }
        ops
    }

    /// Split an access into an unaligned head, a word-aligned middle and a tail.
    fn split_words(addr: u32, len: usize) -> (usize, usize) {
        let head = ((4 - (addr % 4)) % 4) as usize;
        let head = head.min(len);
        let mid = (len - head) & !3;
        (head, mid)
    }

    /// Flash contents for verification: Nexus block reads, falling back to
    /// CPU reads if Nexus reports an error.
    fn read_for_verify(&mut self, addr: u32, buf: &mut [u8]) -> TResult<()> {
        match self.nexus_read(addr, buf) {
            Ok(()) => Ok(()),
            Err(e) => {
                crate::gdb::vlog!("Nexus read at {addr:#010x} failed ({e}); using CPU reads");
                self.read_mem(addr, buf)
            }
        }
    }

    /// P&E's `VC`: compare every queued run with the device. Returns whether
    /// all match; prints like P&E, stopping at the first mismatch.
    fn verify_queued(&mut self, runs: &[(u32, Vec<u8>)]) -> TResult<bool> {
        println!("CMD>VC");
        println!("Verifying object file CRC-16 to device ranges ... ");
        let mut all = Vec::new();
        for (a, d) in runs {
            println!("   block {:08X}-{:08X} ... ", a, a + d.len() as u32 - 1);
            let mut dev = vec![0u8; d.len()];
            self.read_for_verify(*a, &mut dev)?;
            if &dev != d {
                println!("Calculated CRC-16 does not match block. (File = ${:04X}, Device = ${:04X}) ", crc16(d), crc16(&dev));
                println!(" ");
                return Ok(false);
            }
            println!("Ok. ");
            all.extend_from_slice(d);
        }
        println!("   Checksum Verification Successful. (Cumulative CRC-16=${:04X}) ", crc16(&all));
        println!(" ");
        Ok(true)
    }

    fn mcr_set(&mut self, set: u32, clear: u32) -> TResult<()> {
        // CPU load, not Nexus: a Nexus transaction while halted leaves the
        // OnCE unusable for the store that follows (OSR comes back without
        // DEBUG).
        let v = self.r32(c55::MCR)?;
        self.w32(c55::MCR, ((v | set) & !clear) & c55::MCR_W1C_KEEP)
    }

    /// Start high voltage and wait for DONE while halted.
    ///
    /// A tight MCR poll loses the OnCE after a few hundred milliseconds, with
    /// DONE still clear. Leaving debug to spin resets the part. One load
    /// every two seconds does neither: at two seconds the erase is still
    /// running (`MCR` 0x205, OSR 0x209) and a later load sees it finished.
    /// `0x600` (DONE|PEG, EHV clear) is also the idle value after a reset, so
    /// a finished operation has to still have EHV set.
    fn c55_run(&mut self, mode: u32, what: &str, timeout: Duration) -> TResult<()> {
        self.mcr_set(c55::MCR_EHV, 0)?;
        let armed = self.r32(c55::MCR)?;
        crate::gdb::vlog!("flash {what}: armed MCR={armed:#010x}");
        let t0 = Instant::now();
        let limit = timeout.min(Duration::from_secs(30));
        let mcr = loop {
            std::thread::sleep(Duration::from_secs(2));
            let osr = self.osr()?;
            if !osr_halted(osr) {
                return Err(TargetError::Other(format!(
                    "flash {what}: left debug during the wait (OSR {osr:#05x})"
                )));
            }
            let m = self.r32(c55::MCR)?;
            crate::gdb::vlog!(
                "flash {what}: MCR={m:#010x} OSR {osr:#05x} at {}ms",
                t0.elapsed().as_millis()
            );
            if m & (c55::MCR_DONE | c55::MCR_PEG | c55::MCR_EHV) == c55::MCR_DONE | c55::MCR_PEG | c55::MCR_EHV {
                break m;
            }
            if m & c55::MCR_EHV == 0 && m & mode == 0 {
                return Err(TargetError::Other(format!(
                    "flash {what}: MCR={m:#010x} is idle, not a finished operation"
                )));
            }
            if t0.elapsed() >= limit {
                return Err(TargetError::Other(format!("flash {what} not complete (MCR={m:#010x})")));
            }
        };
        self.mcr_set(0, c55::MCR_EHV)?;
        self.mcr_set(0, mode)?;
        Ok(())
    }

    /// Erase every code flash block, as P&E's `EM` does (NXP C55 driver sequence).
    fn erase_code_module(&mut self) -> TResult<()> {
        // reset() does not re-run the startup script. ECC-init SRAM first so
        // the lockstep checker is not looking at uninitialised memory for the
        // several seconds this erase sits in debug.
        let flash = self.flash.clone().ok_or_else(|| TargetError::Other(format!("flash programming is not implemented for {}", self.dev.name)))?;
        self.mem_init(0x4000_0000, 0x4005_FFFF)?;
        for (r, v) in c55::SEL.into_iter().zip(flash.sel) {
            self.w32(r, v)?;
        }
        let mut cfg0 = 0;
        if flash.erase_cfg {
            cfg0 = self.r32(c55::ERASE_CFG0)?;
            self.w32(c55::ERASE_CFG0, cfg0 | 0x8000_0000)?;
            self.w32(c55::ERASE_CFG1, 0x80)?;
        }
        self.mcr_set(c55::MCR_ERS, 0)?;
        // Interlock write to the main array, then high voltage.
        self.w32(flash.start, 0xFFFF_FFFF)?;
        let r = self.c55_run(c55::MCR_ERS, "erase", Duration::from_secs(60));
        // Clearing the select bits is cleanup. If the erase already failed,
        // that error is the one to report; a dead core would otherwise hide
        // it behind the first store that no longer completes.
        let mut cleanup = Ok(());
        for reg in c55::SEL {
            if let Err(e) = self.w32(reg, 0) {
                cleanup = Err(e);
                break;
            }
        }
        if cleanup.is_ok() && flash.erase_cfg {
            cleanup = self.w32(c55::ERASE_CFG0, cfg0);
        }
        r?;
        cleanup
    }

    /// Program `data` at `addr` (doubleword aligned, inside one 128-byte
    /// block): MCR = PGM, the data (the first store is the interlock), MCR =
    /// PGM|EHV, wait for DONE, check PEG, then EHV off and PGM off, as NXP's
    /// driver does. Nothing else touches MCR during a load, so the writes are
    /// absolute values and a whole block goes out in one batch.
    fn program_block(&mut self, addr: u32, data: &[u8]) -> TResult<()> {
        if self.flash_nexus {
            self.exec(&Self::store_ops(c55::MCR, &c55::MCR_PGM.to_be_bytes()), false)?;
            let r = self.nexus_write(addr, data);
            let mut ops = Self::store_ops(c55::MCR, &(c55::MCR_PGM | c55::MCR_EHV).to_be_bytes());
            ops.extend(Self::load_op(c55::MCR));
            let v = self.exec(&ops, true)?;
            if r.is_ok() && v[v.len() - 1] & c55::MCR_EHV != 0 {
                return self.program_finish();
            }
            // The interlock was not taken from Nexus: nothing was programmed.
            crate::gdb::vlog!("flash: Nexus writes not accepted as program data; using CPU stores");
            self.exec(&Self::store_ops(c55::MCR, &0u32.to_be_bytes()), false)?;
            self.flash_nexus = false;
        }
        let mut ops = Self::store_ops(c55::MCR, &c55::MCR_PGM.to_be_bytes());
        ops.extend(Self::store_ops(addr, data));
        ops.extend(Self::store_ops(c55::MCR, &(c55::MCR_PGM | c55::MCR_EHV).to_be_bytes()));
        self.exec(&ops, false)?;
        self.program_finish()
    }

    /// Wait for DONE after EHV, then clear EHV and PGM. The program write
    /// stores MCR = PGM|EHV, so DONE is clear until the page finishes
    /// (well under a millisecond). The load is one debug-mode read after the
    /// page has already finished, not the multi-second erase poll.
    fn program_finish(&mut self) -> TResult<()> {
        let t0 = Instant::now();
        let mcr = loop {
            let m = self.r32(c55::MCR)?;
            if m & c55::MCR_DONE != 0 {
                break m;
            }
            if t0.elapsed() > Duration::from_secs(1) {
                return Err(TargetError::Other(format!("flash program timed out (MCR={m:#010x})")));
            }
        };
        let mut ops = Self::store_ops(c55::MCR, &c55::MCR_PGM.to_be_bytes());
        ops.extend(Self::store_ops(c55::MCR, &0u32.to_be_bytes()));
        self.exec(&ops, false)?;
        if mcr & c55::MCR_PEG == 0 {
            return Err(TargetError::Other(format!("flash program failed (MCR={mcr:#010x})")));
        }
        Ok(())
    }

    /// One P&E-style CPU load (address as the FFRA operand).
    fn load_op(addr: u32) -> [Exec; 1] {
        [Exec(E_LWZ, Some(addr))]
    }

    /// Unlock SWT and write P&E's `SWT_CR` value in one instruction stream.
    /// Separate `w32` calls put a USB round trip between the two keys, so the
    /// unlock expires and `SWT_CR` stays at its reset value.
    fn disable_swt(&mut self) -> TResult<()> {
        let before = self.r32(c55::SWT_CR)?;
        let mut ops = Vec::new();
        let mut store = |addr: u32, v: u32, reload: bool| {
            if reload {
                ops.push(Exec(e_ori(SCRATCH), Some(addr)));
            }
            ops.push(Exec(e_ori(DATA), Some(v)));
            ops.push(Exec(E_STW, None));
        };
        store(c55::SWT_SR, 0xC520, true);
        store(c55::SWT_SR, 0xD928, false);
        store(c55::SWT_CR, 0xFF00_000A, true);
        self.exec(&ops, false)?;
        let after = self.r32(c55::SWT_CR)?;
        crate::gdb::vlog!("SWT_CR {before:#010x} -> {after:#010x}");
        if after != 0xFF00_000A {
            return Err(TargetError::Other(format!(
                "watchdog did not disable (SWT_CR {before:#010x} -> {after:#010x})"
            )));
        }
        Ok(())
    }

    /// Loads and stores of flash go through the core. With the caches on, a
    /// verify reads stale lines and a program store may never reach the C55.
    fn disable_caches(&mut self) -> TResult<()> {
        let mut ops = Vec::new();
        for spr in [SPR_L1CSR0, SPR_L1CSR1] {
            ops.push(Exec(e_ori(SCRATCH), Some(0)));
            ops.push(Exec(mtspr(spr, SCRATCH), None));
        }
        self.exec(&ops, false)?;
        Ok(())
    }

    /// What P&E's `vFlashDone` does: reset, verify, and if anything differs
    /// erase the code flash module, program the queued data and verify again.
    fn program_queued(&mut self) -> TResult<()> {
        let runs = self.queued_runs();
        println!("Copyright 2017 P&E Microcomputer Systems,Inc.");
        println!("Command Line :{}", std::env::args().collect::<Vec<_>>().join(" "));
        println!(" ");
        println!("CMD>RE");
        println!(" ");
        println!("Initializing.");
        self.reset(true)?;
        println!("{} Device detected. ", self.dev.name);
        println!("Target has been RESET and is active.");
        // P&E loads its algorithm here; we only print what it prints.
        println!("CMD>CM {}/{}", self.alg_dir, self.dev.flash_alg);
        println!(" ");
        println!("Initializing.");
        println!("{} Device detected. ", self.dev.name);
        println!("Initialized.");
        println!(" ");
        for h in self.dev.flash_alg_header {
            println!("{h}");
            println!(" ");
        }
        println!("Loading programming algorithm ... ");
        println!(" ");
        println!("Done.");
        // Watchdog off, read errors cleared, code blocks unlocked (P&E's set-up,
        // done when it loads its algorithm, before verifying). The two unlock
        // writes have to be consecutive bus stores: a USB gap between them
        // lets the soft-lock close again, the CR write is ignored, and the
        // still-running SWT resets the part mid-erase.
        self.disable_swt()?;
        self.disable_caches()?;
        self.w32(c55::MCR, c55::MCR_CLEAR_RWE)?;
        let locks = self.flash.as_ref().map(|f| f.locks).unwrap_or(c55::LOCKS);
        for (r, v) in c55::LOCK.into_iter().zip(locks) {
            self.w32(r, v)?;
        }
        if self.verify_queued(&runs)? {
            println!("Application verified in memory. No need to reprogram. ");
            if self.dev.name == "MPC5748G" {
                println!("Programming finished. The reset button can be released.");
            }
            return Ok(());
        }
        println!("CMD>EM");
        println!(" ");
        println!("Erasing.");
        self.erase_code_module()?;
        println!("Module has been erased.");
        println!("CMD>PM");
        println!(" ");
        println!("Programming.");
        println!("Processing Object File Data ... ");
        println!("{:32}", "");
        println!("{:32}", "");
        // One program operation per 128-byte block, covering the doublewords
        // that hold queued data (gaps inside it are written as 0xFF).
        let mut blocks: std::collections::BTreeMap<u32, (u32, u32)> = Default::default();
        for &a in self.flash_queue.keys() {
            let e = blocks.entry(a & !(c55::PAGE - 1)).or_insert((a & !7, (a & !7) + 8));
            e.0 = e.0.min(a & !7);
            e.1 = e.1.max((a & !7) + 8);
        }
        for (_, (start, end)) in blocks {
            let data: Vec<u8> =
                (start..end).map(|a| self.flash_queue.get(&a).copied().unwrap_or(0xFF)).collect();
            if data.iter().any(|&b| b != 0xFF) {
                self.program_block(start, &data)?;
            }
        }
        println!(". ");
        println!("Programmed.");
        if !self.verify_queued(&runs)? {
            return Err(TargetError::Other("flash verify failed".into()));
        }
        if self.dev.name == "MPC5748G" {
            println!("Programming finished. The reset button can be released.");
        }
        Ok(())
    }

    /// Run `e_stmw r0,0(r31); e_addi r31,r31,128; e_bdnz` on the core from
    /// the last block, over all blocks but the last, then initialise the last
    /// block (and so overwrite the loop) the P&E way.
    fn mem_init_native(&mut self, first: u32, blocks: u32) -> TResult<()> {
        let last = first + (blocks - 1) * 0x80;
        let one_block = |a: u32| [Exec(e_ori(DATA), Some(a)), Exec(E_STMW_R0_R31, None)];
        // The loop lives in the last block, which must be ECC-initialised first.
        self.exec(&one_block(last), false)?;
        let ctr = self.read_regs(&[68])?[0];
        let mut code = Vec::new();
        for w in [E_STMW_R0_R31, E_ADDI_R31_128, E_BDNZ_BACK8, NOP] {
            code.extend_from_slice(&w.to_be_bytes());
        }
        self.cpu_write(last, &code)?;
        // r31 = first block, CTR = blocks - 1; stop on IAC1 after the branch.
        // e_stmw stores r30 too, so it must hold what P&E's run would have
        // (the value last given to r30, i.e. the reset script's) once CTR is set.
        let r30 = self.halted()?.r30;
        self.exec(
            &[
                Exec(e_ori(DATA), Some(first)),
                Exec(e_ori(SCRATCH), Some(blocks - 1)),
                Exec(mtspr(SPR_CTR, SCRATCH), None),
                Exec(e_ori(SCRATCH), Some(r30)),
            ],
            false,
        )?;
        // Start at `last`: IR = nop at last-4, as P&E starts its algorithm.
        let run = [0, 0, 0x0000_0002, last - 4, NOP, CTL_BASE];
        let r = (|| -> TResult<()> {
            self.scan(&[
                ocmd(rs::IAC1),
                dr32(last + 12),
                ocmd(rs::EDBSR),
                dr32(0xFFFF_FFFF),
                ocmd(rs::DBCR0),
                dr32(DBCR0_EDM | DBCR0_IAC[0]),
                ocmd(rs::OCR),
                dr32(OCR_RESUME),
                ocmd(OCMD_GO | OCMD_EX | rs::CPUSCR),
                Self::cpuscr_scan(run),
                ocmd(rs::OCR),
                dr32(OCR_RUNNING),
            ])?;
            let t0 = Instant::now();
            while !osr_halted(self.osr()?) {
                if t0.elapsed() > Duration::from_secs(2) {
                    return Err(TargetError::Other("meminit loop did not stop".into()));
                }
            }
            let caps = self.scan(&[ocmd(OCMD_READ | rs::CPUSCR), dr_zero(192), ocmd(OCMD_READ | rs::EDBSR), dr_zero(32)])?;
            let pc = caps[1].word(3);
            if pc != last + 12 || caps[3].word(0) & DBSR_IAC == 0 {
                return Err(TargetError::Other(format!("meminit loop stopped at {pc:#010x}")));
            }
            Ok(())
        })();
        // Whatever happened: disarm, put CTR back, and redo the last block.
        self.scan(&[ocmd(rs::EDBSR), dr32(0xFFFF_FFFF), ocmd(rs::DBCR0), dr32(DBCR0_EDM), ocmd(rs::NOREG)])?;
        self.exec(
            &[Exec(e_ori(SCRATCH), Some(ctr)), Exec(mtspr(SPR_CTR, SCRATCH), None), Exec(e_ori(SCRATCH), Some(r30))],
            false,
        )?;
        self.exec(&one_block(last), false)?;
        self.regs.retain(|&k, _| k != 68 && k < 29 && k != 31);
        r
    }

    /// The OnCE JTAG ID (sanity check used by tests and `-verbose`).
    #[allow(dead_code)]
    pub fn once_id(&mut self) -> TResult<u32> {
        self.read_once32(rs::JTAG_ID)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpc5748g_tap_and_code_window() {
        let j = jtagc_for("MPC5748G");
        assert_eq!(j.ir_len, 6);
        assert_eq!(j.once, 0x28);
        assert!(j.npc.is_none());
        let p = jtagc_for("MPC5744P");
        assert_eq!((p.ir_len, p.once, p.npc), (5, 0x1A, Some(0x10)));
        let f = code_flash_for("MPC5748G").unwrap();
        assert_eq!((f.start, f.end), (0x00F9_0000, 0x0158_0000));
        assert_eq!(f.sel, [0x017C_03FF, 0, 0x003F_FFFF, 0]);
        assert_eq!(f.locks[0] & f.sel[0], 0);
        assert!(!f.erase_cfg);
        assert!(code_flash_for("MPC5744P").unwrap().erase_cfg);
        assert!(code_flash_for("MPC5777C").is_none());
    }

    /// Tokens P&E sends for "read OSR" and "read IDCODE", byte for byte.
    #[test]
    fn token_packing_matches_capture() {
        let (c, _) = clocks(&[ocmd(rs::NOREG)]);
        assert_eq!(c.len(), 17);
        // P&E: 05 00 00 00 60 | 0c 00 60 88 00 (same clocks, split 5 + 12).
        // Clocks 0-4 RTI->Shift-IR, 5-14 shift 0x011 LSB first (TMS on the
        // last), 15-16 Update-IR -> RTI.
        let t = tokens(&c);
        assert_eq!(t, vec![[16, 0x40, 0x03, 0x04, 0x60], [1, 0, 0, 0, 0]]);
        let (c, caps) = clocks(&[dr32(0)]);
        assert_eq!(caps, vec![(3, 32)]);
        assert_eq!(c.len(), 37);
    }

    #[test]
    fn tdo_unpacking() {
        // 5-clock token: P&E returns 00 1f for five ones.
        assert_eq!(tdo_bits(&[(false, false); 5], &[[0x00, 0x1F]]), vec![true; 5]);
        // 16-clock token carrying 0x3413 LSB first: c8 2c.
        let bits = tdo_bits(&[(false, false); 16], &[[0xC8, 0x2C]]);
        let v: u32 = bits.iter().enumerate().map(|(i, &b)| (b as u32) << i).sum();
        assert_eq!(v, 0x3413);
        // 12-clock token: OSR 0x209 then two idle ones -> 90 07.
        let bits = tdo_bits(&[(false, false); 12], &[[0x90, 0x07]]);
        let v: u32 = bits[..10].iter().enumerate().map(|(i, &b)| (b as u32) << i).sum();
        assert_eq!(v, 0x209);
    }

    #[test]
    fn stuck_tdo_is_not_a_halt() {
        assert!(osr_halted(0x209));
        assert!(osr_halted(0x209 | OSR_ERR));
        assert!(!osr_halted(OSR_STUCK));
        assert!(!osr_halted(0));
        assert!(!osr_halted(0x201));
        assert!(!osr_halted(0x03A));
        // After RESET the part answers with wait (FIXED_ONE|WAIT|MCLK), not
        // debug. That status is live and needs another OCR write.
        assert!(osr_needs_debug_request(0x205));
        assert!(osr_needs_debug_request(0x201));
        assert!(!osr_needs_debug_request(0x209));
        assert!(!osr_needs_debug_request(OSR_STUCK));
        assert!(!osr_needs_debug_request(0));
    }

    #[test]
    fn encodings_match_capture() {
        assert_eq!(e_ori(3), 0x1863_D000);
        assert_eq!(e_ori(31), 0x1BFF_D000);
        assert_eq!(E_LWZ, 0x53FE_0000);
        assert_eq!(E_STW, 0x57FE_0000);
        assert_eq!(mfspr(30, 8), 0x7FC8_02A6);
        assert_eq!(mtspr(63, 30), 0x7FDF_0BA6);
        assert_eq!(mfspr(30, 572), 0x7FDC_8AA6);
        assert_eq!(E_STMW_R0_R31, 0x181F_0900);
    }
}
