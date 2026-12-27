//! In-memory target for tests and `-interface=SIM`.
//!
//! RAM and flash are sparse byte maps; flash reads 0xFF when erased and
//! rejects programming non-erased bytes. "Running" executes nothing: the
//! core stops on the next poll if a hardware/software breakpoint matches
//! `pc + 4`, otherwise it stays running until halted.

use super::target::*;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Default)]
pub struct FakeTarget {
    pub regs: BTreeMap<u32, u32>,
    pub mem: BTreeMap<u32, u8>,
    /// (start, len) flash ranges.
    pub flash: Vec<(u32, u32)>,
    pub running: bool,
    pending: Option<StopReason>,
    pub bps: HashSet<(BpKind, u32)>,
    pub resets: u32,
    pub flash_done_calls: u32,
    pub log: Vec<String>,
}

impl FakeTarget {
    pub fn new() -> Self {
        Self::default()
    }

    fn in_flash(&self, a: u32) -> bool {
        self.flash.iter().any(|&(s, l)| a >= s && a - s < l)
    }

    fn pc(&self) -> u32 {
        self.regs.get(&64).copied().unwrap_or(0)
    }
}

impl Target for FakeTarget {
    fn halt(&mut self) -> TResult<()> {
        self.log.push("halt".into());
        if self.running {
            self.running = false;
            self.pending = Some(StopReason::Halted);
        }
        Ok(())
    }
    fn resume(&mut self) -> TResult<()> {
        self.log.push("resume".into());
        self.running = true;
        let next = self.pc().wrapping_add(4);
        if self.bps.contains(&(BpKind::Hardware, next)) || self.bps.contains(&(BpKind::Software, next)) {
            self.regs.insert(64, next);
            self.running = false;
            self.pending = Some(StopReason::Breakpoint);
        }
        Ok(())
    }
    fn step(&mut self) -> TResult<()> {
        self.log.push("step".into());
        let pc = self.pc().wrapping_add(4);
        self.regs.insert(64, pc);
        self.pending = Some(StopReason::Step);
        Ok(())
    }
    fn reset(&mut self, halt: bool) -> TResult<()> {
        self.log.push(format!("reset {halt}"));
        self.resets += 1;
        self.regs.insert(64, 0);
        self.running = !halt;
        Ok(())
    }
    fn poll_stop(&mut self) -> TResult<Option<StopReason>> {
        Ok(self.pending.take())
    }
    fn read_reg(&mut self, r: u32) -> TResult<u32> {
        Ok(self.regs.get(&r).copied().unwrap_or(r))
    }
    fn write_reg(&mut self, r: u32, v: u32) -> TResult<()> {
        self.regs.insert(r, v);
        Ok(())
    }
    fn read_mem(&mut self, addr: u32, buf: &mut [u8]) -> TResult<()> {
        for (i, b) in buf.iter_mut().enumerate() {
            let a = addr.wrapping_add(i as u32);
            let def = if self.in_flash(a) { 0xff } else { 0 };
            *b = self.mem.get(&a).copied().unwrap_or(def);
        }
        Ok(())
    }
    fn write_mem(&mut self, addr: u32, data: &[u8]) -> TResult<()> {
        if self.in_flash(addr) {
            return Err(TargetError::Memory(addr));
        }
        for (i, &b) in data.iter().enumerate() {
            self.mem.insert(addr.wrapping_add(i as u32), b);
        }
        Ok(())
    }
    fn flash_erase(&mut self, addr: u32, len: u32) -> TResult<()> {
        self.log.push(format!("erase {addr:#x} {len:#x}"));
        for a in addr..addr + len {
            self.mem.remove(&a);
        }
        Ok(())
    }
    fn flash_program(&mut self, addr: u32, data: &[u8]) -> TResult<()> {
        for (i, &b) in data.iter().enumerate() {
            let a = addr + i as u32;
            if !self.in_flash(a) || self.mem.contains_key(&a) {
                return Err(TargetError::Memory(a));
            }
            self.mem.insert(a, b);
        }
        Ok(())
    }
    fn flash_done(&mut self) -> TResult<()> {
        self.flash_done_calls += 1;
        Ok(())
    }
    fn flash_abort(&mut self) {
        self.log.push("flash abort".to_string());
    }
    fn add_breakpoint(&mut self, kind: BpKind, addr: u32, _len: u32) -> TResult<()> {
        self.bps.insert((kind, addr));
        Ok(())
    }
    fn remove_breakpoint(&mut self, kind: BpKind, addr: u32, _len: u32) -> TResult<()> {
        self.bps.remove(&(kind, addr));
        Ok(())
    }
    fn is_running(&self) -> bool {
        self.running
    }
}
