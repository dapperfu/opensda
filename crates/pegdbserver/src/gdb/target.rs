//! The interface between the GDB RSP server and a debug target.
//!
//! The server is single-threaded and calls these methods only from its own
//! loop. While the core runs, the server calls [`Target::poll_stop`] roughly
//! every 10 ms and [`Target::halt`] when GDB sends Ctrl-C.
//!
//! Conventions:
//! * Registers are addressed by **GDB register number** as defined by the
//!   target description XML (r0-r31 = 0..31, pc = 64, msr = 65, cr = 66,
//!   lr = 67, ctr = 68, xer = 69, SPRs by their `regnum=` attribute). All
//!   e200 registers are 32 bits.
//! * Memory is addressed by 32-bit physical/effective address; byte buffers
//!   are in target (big-endian) memory order.
//! * Flash: GDB sends erase/program for regions marked flash in the memory
//!   map. `flash_program` may buffer; `flash_done` must commit everything.

use std::fmt;

#[allow(dead_code)] // variants used by hardware backends
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    /// Operation not implemented by this target (GDB gets an empty reply).
    Unsupported,
    /// Access to the given address failed (bus error, unmapped, ...).
    Memory(u32),
    /// Probe or communication failure.
    Comm(String),
    /// Other failure with a message.
    Other(String),
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TargetError::Unsupported => write!(f, "unsupported"),
            TargetError::Memory(a) => write!(f, "memory access failed at {a:#010x}"),
            TargetError::Comm(s) => write!(f, "communication error: {s}"),
            TargetError::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for TargetError {}

pub type TResult<T> = Result<T, TargetError>;

/// Breakpoint / watchpoint kind, matching GDB's Z0..Z4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BpKind {
    Software,
    Hardware,
    WatchWrite,
    WatchRead,
    WatchAccess,
}

impl BpKind {
    pub fn from_z(n: u8) -> Option<BpKind> {
        Some(match n {
            0 => BpKind::Software,
            1 => BpKind::Hardware,
            2 => BpKind::WatchWrite,
            3 => BpKind::WatchRead,
            4 => BpKind::WatchAccess,
            _ => return None,
        })
    }
}

/// Why the core stopped.
#[allow(dead_code)] // variants used by hardware backends
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Halted on request (Ctrl-C / `halt`) — reported as SIGINT.
    Halted,
    /// Single step completed — SIGTRAP.
    Step,
    /// Instruction breakpoint hit — SIGTRAP.
    Breakpoint,
    /// Data watchpoint hit at `addr` — SIGTRAP with `watch` info.
    Watchpoint { kind: BpKind, addr: u32 },
    /// Reset or other unexpected debug entry — SIGTRAP.
    Other,
}

/// A debuggable core. Implemented by the real e200/OnCE target and by
/// [`super::fake::FakeTarget`] for tests.
pub trait Target {
    /// Stop the core and enter debug mode. Idempotent.
    fn halt(&mut self) -> TResult<()>;
    /// Leave debug mode and run from the current pc. Must return promptly.
    fn resume(&mut self) -> TResult<()>;
    /// Execute one instruction. May complete synchronously; the server then
    /// polls [`Target::poll_stop`] for `StopReason::Step`.
    fn step(&mut self) -> TResult<()>;
    /// Reset the device; leave it halted at the reset vector if `halt`.
    fn reset(&mut self, halt: bool) -> TResult<()>;
    /// `Some(reason)` once the core is halted after `resume`/`step`
    /// (reported once per run), `None` while it is still running.
    fn poll_stop(&mut self) -> TResult<Option<StopReason>>;

    fn read_reg(&mut self, regnum: u32) -> TResult<u32>;
    fn write_reg(&mut self, regnum: u32, value: u32) -> TResult<()>;

    fn read_mem(&mut self, addr: u32, buf: &mut [u8]) -> TResult<()>;
    fn write_mem(&mut self, addr: u32, data: &[u8]) -> TResult<()>;

    /// Erase `len` bytes of flash starting at `addr` (block aligned).
    fn flash_erase(&mut self, addr: u32, len: u32) -> TResult<()>;
    /// Program previously erased flash.
    fn flash_program(&mut self, addr: u32, data: &[u8]) -> TResult<()>;
    /// End of a flash programming sequence; flush any buffered data.
    fn flash_done(&mut self) -> TResult<()> {
        Ok(())
    }

    /// Insert a breakpoint/watchpoint. `len` is GDB's kind/length field.
    fn add_breakpoint(&mut self, kind: BpKind, addr: u32, len: u32) -> TResult<()>;
    fn remove_breakpoint(&mut self, kind: BpKind, addr: u32, len: u32) -> TResult<()>;

    /// Select the core addressed by subsequent calls (`-corenum`,
    /// `monitor selectcore n`). Single-core targets accept only 0.
    fn select_core(&mut self, core: u32) -> TResult<()> {
        if core == 0 { Ok(()) } else { Err(TargetError::Unsupported) }
    }
}
