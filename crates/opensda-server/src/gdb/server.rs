//! One GDB client session over a [`Conn`], driving a [`Target`].
//!
//! Replies follow P&E's `pegdbserver_power_console` v6.51 as captured on a
//! DEVKIT-MPC5744P (see `docs/parity.md`): its feature set, error codes
//! (`E02` read, `E03` write, `E04`/`E05` registers, `E06`/`E07` breakpoints),
//! upper-case memory hex, monitor replies and console messages.

use super::packet::{unescape, Conn, Incoming, PacketIo};
use super::target::{BpKind, StopReason, TResult, Target};
use super::vlog;
use crate::devices::{self, Device};
use crate::script;
use std::io;
use std::time::Duration;

/// Registers sent in the `g` packet, in order: r0-r31, pc, msr, cr, lr,
/// ctr, xer. Everything else in the target XML is read with `p`.
pub const G_REGS: [u32; 38] = {
    let mut a = [0u32; 38];
    let mut i = 0;
    while i < 32 {
        a[i] = i as u32;
        i += 1;
    }
    while i < 38 {
        a[i] = 64 + (i as u32 - 32);
        i += 1;
    }
    a
};

/// `qSupported` reply, verbatim.
pub const SUPPORTED: &str = "PacketSize=480;qXfer:memory-map:read+;qXfer:features:read+;QStartNoAckMode+";
const POLL: Duration = Duration::from_millis(10);
/// Largest `m` request served in one reply (P&E has no practical cap).
const MAX_READ: usize = 0x10000;

const SIGINT: u8 = 2;
const SIGTRAP: u8 = 5;

/// How a session ended.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionEnd {
    Detached,
    Disconnected,
}

/// Per-server settings a session needs.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub device: Option<&'static Device>,
    pub core: u32,
    /// Directory printed in front of reset script names.
    pub script_dir: String,
}

impl SessionConfig {
    #[cfg(test)]
    pub fn new(device: &'static Device) -> Self {
        SessionConfig { device: Some(device), core: 0, script_dir: String::new() }
    }
}

pub struct Session<'a, C: Conn> {
    io: PacketIo<C>,
    target: &'a mut dyn Target,
    cfg: SessionConfig,
    /// Signal reported by `?` (`S05` until something else stops the core).
    last_sig: u8,
    /// Register numbers present in the target description.
    regs: Vec<u32>,
    /// Breakpoints/watchpoints currently inserted.
    bps: Vec<(BpKind, u32, u32)>,
    /// A vFlashErase/vFlashWrite happened since the last vFlashDone.
    flashing: bool,
    /// A vFlashWrite happened since the last vFlashDone.
    flash_data: bool,
}

fn hex_upper(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02X}")).collect()
}

fn unhex(s: &[u8]) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    s.chunks(2)
        .map(|c| std::str::from_utf8(c).ok().and_then(|t| u8::from_str_radix(t, 16).ok()))
        .collect()
}

fn num(s: &[u8]) -> Option<u32> {
    u32::from_str_radix(std::str::from_utf8(s).ok()?, 16).ok()
}

/// Parse `addr,len` (hex).
fn addr_len(s: &[u8]) -> Option<(u32, u32)> {
    let i = s.iter().position(|&c| c == b',')?;
    Some((num(&s[..i])?, num(&s[i + 1..])?))
}

/// Split at the first `sep`.
fn split(s: &[u8], sep: u8) -> Option<(&[u8], &[u8])> {
    let i = s.iter().position(|&c| c == sep)?;
    Some((&s[..i], &s[i + 1..]))
}

/// Serve a qXfer read of `doc` at `off,len`. Unparsable ranges read as the end.
fn xfer(doc: &[u8], args: &[u8]) -> Vec<u8> {
    let (off, len) = addr_len(args).unwrap_or((u32::MAX, 0));
    let off = (off as usize).min(doc.len());
    let end = off.saturating_add(len as usize).min(doc.len());
    let mut r = vec![if end == doc.len() { b'l' } else { b'm' }];
    r.extend_from_slice(&doc[off..end]);
    r
}

/// Register numbers declared by a target description (`regnum=` or sequential).
pub fn xml_regnums(xml: &str) -> Vec<u32> {
    let mut v = Vec::new();
    let mut next = 0u32;
    for tag in xml.split("<reg ").skip(1) {
        let tag = &tag[..tag.find('>').unwrap_or(tag.len())];
        if let Some(i) = tag.find("regnum=\"") {
            if let Some(n) = tag[i + 8..].split('"').next().and_then(|n| n.parse().ok()) {
                next = n;
            }
        }
        v.push(next);
        next += 1;
    }
    v
}

/// What P&E says for a stop: `T05` for steps and breakpoints, `T02` for a halt.
fn stop_signal(r: StopReason) -> u8 {
    match r {
        StopReason::Halted => SIGINT,
        _ => SIGTRAP,
    }
}

fn is_disconnect(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
    )
}

enum Flow {
    Reply(Vec<u8>),
    NoReply,
    End(SessionEnd),
}

fn reply(v: &[u8]) -> io::Result<Flow> {
    Ok(Flow::Reply(v.to_vec()))
}

/// Monitor command outcome, worded as P&E words it.
enum Mon {
    Ok,
    Unrecognized,
    Error,
}

impl<'a, C: Conn> Session<'a, C> {
    pub fn new(conn: C, target: &'a mut dyn Target, cfg: SessionConfig) -> Self {
        let xml = cfg.device.map(|d| d.target_xml(cfg.core)).unwrap_or("");
        let regs = xml_regnums(xml);
        Session { io: PacketIo::new(conn), target, cfg, last_sig: SIGTRAP, regs, bps: Vec::new(), flashing: false, flash_data: false }
    }

    /// Run until GDB detaches, kills or disconnects.
    pub fn run(mut self) -> io::Result<SessionEnd> {
        let end = self.serve();
        // A client that left between vFlashWrite and vFlashDone gave up on
        // that image; its data must not end up in the next session's.
        if self.flashing {
            self.target.flash_abort();
        }
        end
    }

    fn serve(&mut self) -> io::Result<SessionEnd> {
        loop {
            let pkt = match self.io.recv(None) {
                Ok(Incoming::Packet(p)) => p,
                // Outside `c`/`s` P&E ignores Ctrl-C: no reply, nothing printed,
                // even when an earlier session left the core running.
                Ok(Incoming::Interrupt) => continue,
                Ok(Incoming::Idle) => continue,
                Err(e) if is_disconnect(&e) => return Ok(SessionEnd::Disconnected),
                Err(e) => return Err(e),
            };
            vlog!("<- {}", String::from_utf8_lossy(&pkt[..pkt.len().min(200)]));
            let pkt = unescape(&pkt);
            let r = match self.handle(&pkt) {
                Ok(Flow::Reply(r)) => self.io.send(&r),
                Ok(Flow::NoReply) => Ok(()),
                Ok(Flow::End(e)) => return Ok(e),
                Err(e) => Err(e),
            };
            match r {
                Ok(()) => {}
                // GDB closing the socket is a normal end, never an error.
                Err(e) if is_disconnect(&e) => return Ok(SessionEnd::Disconnected),
                Err(e) => return Err(e),
            }
        }
    }

    fn handle(&mut self, p: &[u8]) -> io::Result<Flow> {
        let Some(&cmd) = p.first() else { return reply(b"") };
        let rest = &p[1..];
        match cmd {
            b'?' => reply(format!("S{:02X}", self.last_sig).as_bytes()),
            b'g' => {
                if self.target.is_running() {
                    println!("PE-ERROR: Warning. Can't read registers while part is running.");
                    return reply("00000000".repeat(G_REGS.len()).as_bytes());
                }
                match self.target.read_regs(&G_REGS) {
                    Ok(v) => reply(v.iter().map(|v| format!("{v:08x}")).collect::<String>().as_bytes()),
                    Err(e) => {
                        vlog!("registers: {e}");
                        println!("PE-ERROR: ERROR Reading Registers");
                        reply(b"E04")
                    }
                }
            }
            b'G' => {
                let d = unhex(rest).filter(|d| d.len() >= G_REGS.len() * 4);
                let ok = d.is_some_and(|d| {
                    d.chunks_exact(4)
                        .zip(G_REGS)
                        .all(|(c, r)| self.target.write_reg(r, u32::from_be_bytes([c[0], c[1], c[2], c[3]])).is_ok())
                });
                if ok {
                    reply(b"OK")
                } else {
                    println!("PE-ERROR: ERROR Writing Registers");
                    reply(b"E05")
                }
            }
            b'p' => {
                let r = num(rest);
                if !r.is_some_and(|r| self.regs.contains(&r)) {
                    println!("PE-ERROR: Reading Register {} is not supported!", String::from_utf8_lossy(rest));
                    return reply(b"00000000");
                }
                let r = r.unwrap_or(0);
                if self.target.is_running() {
                    return reply(b"00000000");
                }
                match self.target.read_reg(r) {
                    Ok(v) => reply(format!("{v:08x}").as_bytes()),
                    Err(e) => {
                        vlog!("register {r}: {e}");
                        reply(b"E04")
                    }
                }
            }
            b'P' => {
                let (rn, val) = split(rest, b'=').unwrap_or((rest, b""));
                let name = String::from_utf8_lossy(rn);
                let Some(r) = num(rn).filter(|r| self.regs.contains(r)) else {
                    println!("PE-ERROR: Writing Register {name} is not supported!");
                    return reply(b"E05");
                };
                let Some(v) = unhex(val).filter(|v| v.len() == 4) else {
                    println!("PE-ERROR: ERROR Writing Register {name} while converting value!");
                    return reply(b"E05");
                };
                match self.target.write_reg(r, u32::from_be_bytes([v[0], v[1], v[2], v[3]])) {
                    Ok(()) => reply(b"OK"),
                    Err(_) => reply(b"E05"),
                }
            }
            b'm' => {
                let Some((a, l)) = addr_len(rest) else {
                    println!("PE-ERROR: ERROR Reading Memory (Converting Address/Length Fields)!");
                    return reply(b"E02");
                };
                let mut buf = vec![0u8; (l as usize).min(MAX_READ)];
                match self.target.read_mem(a, &mut buf) {
                    Ok(()) => reply(hex_upper(&buf).as_bytes()),
                    Err(e) => {
                        vlog!("read {a:#x}: {e}");
                        reply(b"E02")
                    }
                }
            }
            b'M' => {
                let parsed = split(rest, b':').and_then(|(al, d)| Some((addr_len(al)?, unhex(d)?)));
                let Some(((a, l), d)) = parsed.filter(|((_, l), d)| d.len() >= *l as usize) else {
                    println!("PE-ERROR: ERROR Writing Memory (Converting Address/Length Fields)!");
                    return reply(b"E03");
                };
                self.write_mem(a, &d[..l as usize])
            }
            b'X' => {
                let parsed = split(rest, b':').and_then(|(al, d)| Some((addr_len(al)?, d)));
                let Some(((a, l), d)) = parsed else {
                    println!("PE-ERROR: ERROR Writing Memory (Converting Address/Length Fields)!");
                    return reply(b"E03");
                };
                if l == 0 {
                    return reply(b"OK");
                }
                let d = d[..d.len().min(l as usize)].to_vec();
                self.write_mem(a, &d)
            }
            // P&E ignores the resume address of `c addr` / `s addr`.
            b'c' => self.run_target(false),
            b's' => self.run_target(true),
            b'Z' | b'z' => self.breakpoint(cmd == b'Z', rest),
            b'D' => {
                self.clear_breakpoints();
                let _ = self.target.resume();
                self.io.send(b"OK")?;
                Ok(Flow::End(SessionEnd::Detached))
            }
            // P&E answers nothing, leaves the core as it is and waits for GDB
            // to close the connection.
            b'k' => Ok(Flow::NoReply),
            b'R' => {
                if let Err(e) = self.reset() {
                    println!("PE-ERROR: {e}");
                }
                Ok(Flow::NoReply)
            }
            b'H' => reply(b"OK"),
            b'q' | b'Q' => self.query(p),
            b'v' => self.v_packet(p),
            _ => reply(b""),
        }
    }

    fn write_mem(&mut self, a: u32, d: &[u8]) -> io::Result<Flow> {
        match self.target.write_mem(a, d) {
            Ok(()) => reply(b"OK"),
            Err(e) => {
                vlog!("write {a:#x}: {e}");
                println!("PE-ERROR: Error writing to Memory Address: {a:08X} - Length of: {}", d.len());
                reply(b"E03")
            }
        }
    }

    fn breakpoint(&mut self, insert: bool, rest: &[u8]) -> io::Result<Flow> {
        let err: &[u8] = if insert { b"E06" } else { b"E07" };
        let mut parts = rest.splitn(3, |&c| c == b',');
        let (t, a, l) = (parts.next(), parts.next().and_then(num), parts.next());
        let l = l.map(|l| split(l, b';').map(|x| x.0).unwrap_or(l)).and_then(num);
        let ty = t.filter(|t| t.len() == 1).and_then(|t| t[0].checked_sub(b'0'));
        if ty.is_some_and(|n| n > 4) {
            return reply(err);
        }
        let kind = ty.and_then(BpKind::from_z);
        let (Some(kind), Some(a), Some(l)) = (kind, a, l) else {
            println!(
                "PE-ERROR: ERROR {} breakpoint - Bad Parameters",
                if insert { "Setting" } else { "Removing" }
            );
            return reply(err);
        };
        let r = if insert {
            self.target.add_breakpoint(kind, a, l).map(|()| self.bps.push((kind, a, l)))
        } else {
            self.target.remove_breakpoint(kind, a, l).map(|()| self.bps.retain(|b| *b != (kind, a, l)))
        };
        match r {
            Ok(()) => reply(b"OK"),
            Err(e) => {
                vlog!("breakpoint: {e}");
                reply(err)
            }
        }
    }

    fn clear_breakpoints(&mut self) {
        for (k, a, l) in std::mem::take(&mut self.bps) {
            let _ = self.target.remove_breakpoint(k, a, l);
        }
        println!("No breakpoints currently set. ");
    }

    fn reset(&mut self) -> TResult<()> {
        let r = match self.cfg.device {
            Some(d) => script::reset_with_script(self.target, d, &self.cfg.script_dir),
            None => self.target.reset(true),
        };
        self.last_sig = SIGTRAP;
        r
    }

    fn query(&mut self, p: &[u8]) -> io::Result<Flow> {
        if p.starts_with(b"qSupported") {
            return reply(SUPPORTED.as_bytes());
        }
        if p == b"QStartNoAckMode" {
            self.io.send(b"OK")?;
            self.io.no_ack = true;
            return Ok(Flow::NoReply);
        }
        if let Some(a) = p.strip_prefix(b"qXfer:features:read:") {
            // P&E serves the core's description whatever the annex is.
            let args = split(a, b':').map(|x| x.1).unwrap_or(b"");
            let xml = self.cfg.device.map(|d| d.target_xml(self.cfg.core)).unwrap_or("");
            return Ok(Flow::Reply(xfer(xml.as_bytes(), args)));
        }
        if let Some(a) = p.strip_prefix(b"qXfer:memory-map:read::") {
            let map = match self.cfg.device {
                Some(d) => d.memory_map_xml(),
                None => devices::allram_memory_map().to_string(),
            };
            return Ok(Flow::Reply(xfer(map.as_bytes(), a)));
        }
        if let Some(h) = p.strip_prefix(b"qRcmd,") {
            let text = unhex(h).filter(|t| !t.is_empty());
            let Some(text) = text else {
                println!("PE-ERROR: ERROR Reading Memory (Converting Address/Length Fields)!");
                return reply(b"E02");
            };
            return self.monitor(&String::from_utf8_lossy(&text));
        }
        if p == b"qTStatus" {
            return reply(b"T0");
        }
        if p == b"qfThreadInfo" || p == b"qsThreadInfo" {
            return reply(b"l");
        }
        if p.starts_with(b"qL") {
            return reply(b"qM0010000000000000000");
        }
        // P&E matches on the prefix, so qCRC also answers QC0.
        if p.starts_with(b"qC") {
            return reply(b"QC0");
        }
        if p.starts_with(b"qSymbol") {
            return reply(b"OK");
        }
        if p.starts_with(b"qAttached") {
            return reply(b"1");
        }
        reply(b"")
    }

    fn v_packet(&mut self, p: &[u8]) -> io::Result<Flow> {
        if let Some(a) = p.strip_prefix(b"vFlashErase:") {
            let Some((a, l)) = addr_len(a) else { return reply(b"E01") };
            if self.cfg.device.and_then(|d| d.flash_region(a)).is_none() {
                return reply(b"E01");
            }
            self.flashing = true;
            return Ok(Flow::Reply(self.flash_result(|t| t.flash_erase(a, l))));
        }
        if let Some(a) = p.strip_prefix(b"vFlashWrite:") {
            let Some((a, d)) = split(a, b':') else { return reply(b"E01") };
            let Some(a) = num(a) else { return reply(b"E01") };
            let d = d.to_vec();
            self.flashing = true;
            self.flash_data = true;
            return Ok(Flow::Reply(self.flash_result(|t| t.flash_program(a, &d))));
        }
        if p == b"vFlashDone" {
            if !std::mem::take(&mut self.flashing) {
                println!("PE-ERROR: Error downloading to the device.");
                return reply(b"E03");
            }
            if !std::mem::take(&mut self.flash_data) {
                // Erases alone change nothing in P&E's server.
                println!("Warning: No data was programmed in FLASH ");
                return reply(b"OK");
            }
            let r = self.flash_result(|t| t.flash_done());
            if r == b"OK" {
                // P&E resets the device (running the reset script) after programming.
                println!("CMD>RE");
                println!(" ");
                println!("Initializing.");
                if let Some(d) = self.cfg.device {
                    println!("{} Device detected. ", d.name);
                }
                println!("Target has been RESET and is active.");
                if let Err(e) = self.reset() {
                    println!("PE-ERROR: {e}");
                }
            }
            return Ok(Flow::Reply(r));
        }
        // No vCont, vAttach, vRun, vKill, vMustReplyEmpty...: empty reply.
        reply(b"")
    }

    fn flash_result(&mut self, f: impl FnOnce(&mut dyn Target) -> TResult<()>) -> Vec<u8> {
        match f(self.target) {
            Ok(()) => b"OK".to_vec(),
            Err(e) => {
                vlog!("flash: {e}");
                println!("PE-ERROR: Error downloading to the device.");
                self.flashing = false;
                self.flash_data = false;
                b"E03".to_vec()
            }
        }
    }

    /// `monitor` commands. P&E answers with the hex of one status line.
    fn monitor(&mut self, cmd: &str) -> io::Result<Flow> {
        vlog!("monitor {cmd}");
        let words: Vec<String> = cmd.split_whitespace().map(|w| w.to_ascii_lowercase()).collect();
        let first = words.first().map(String::as_str).unwrap_or("");
        let arg = words.get(1).map(String::as_str);
        let outcome = match first {
            "reset" | "_reset" => match self.reset() {
                Ok(()) => Mon::Ok,
                Err(e) => {
                    println!("PE-ERROR: {e}");
                    Mon::Error
                }
            },
            "step" | "stepall" | "_stepall" => {
                if self.target.step().is_ok() {
                    let _ = self.wait_stop();
                }
                Mon::Ok
            }
            "go" => {
                println!("Waiting for keystroke or breakpoint ...");
                println!(" ");
                if self.target.resume().is_ok() {
                    match self.wait_stop()? {
                        Some(_) => {}
                        None => return Ok(Flow::End(SessionEnd::Disconnected)),
                    }
                }
                Mon::Ok
            }
            "preserve0" | "preserve1" | "preserve2" => Mon::Ok,
            "preserve3" => {
                println!("PE-ERROR: ERROR setting preserve memory range.");
                Mon::Ok
            }
            "preserve" => {
                println!("PE-ERROR: Exception Occured : Access violation");
                Mon::Error
            }
            "selectcore" => {
                if let Some(n) = arg.and_then(|a| a.parse::<u32>().ok()) {
                    if self.cfg.device.is_some_and(|d| n < d.num_cores()) && self.target.select_core(n).is_ok() {
                        self.cfg.core = n;
                        self.regs = xml_regnums(self.cfg.device.map(|d| d.target_xml(n)).unwrap_or(""));
                    }
                }
                Mon::Ok
            }
            "delay" => {
                let ms = arg.unwrap_or("0");
                println!("Delaying for {ms}mS ... ");
                std::thread::sleep(Duration::from_millis(ms.parse().unwrap_or(0)));
                println!("Done. ");
                Mon::Ok
            }
            "hgo" => {
                println!("Error: No debug information loaded. Use the HLOAD or LOAD command. ");
                Mon::Ok
            }
            "showmmu" | "reg" | "md" | "status" => Mon::Ok,
            _ => Mon::Unrecognized,
        };
        let text = match outcome {
            Mon::Ok => format!("Command Executed successfully: {cmd}\r\n"),
            Mon::Unrecognized => format!("Unrecognized Command: {cmd}\r\n"),
            Mon::Error => format!("Error Executing Command: {cmd}\r\n"),
        };
        Ok(Flow::Reply(hex_upper(text.as_bytes()).into_bytes()))
    }

    /// Poll until the core stops; Ctrl-C halts it. `None` if GDB went away.
    fn wait_stop(&mut self) -> io::Result<Option<StopReason>> {
        let mut interrupted = false;
        loop {
            match self.target.poll_stop() {
                Ok(Some(r)) => return Ok(Some(r)),
                Ok(None) if interrupted => return Ok(Some(StopReason::Halted)),
                Ok(None) => {}
                Err(e) => {
                    println!("PE-ERROR: {e}");
                    return Ok(Some(StopReason::Other));
                }
            }
            match self.io.recv(Some(POLL)) {
                Ok(Incoming::Interrupt) => {
                    println!("Interrupt command received. Halting execution.");
                    if let Err(e) = self.target.halt() {
                        println!("PE-ERROR: {e}");
                    }
                    interrupted = true;
                }
                Ok(Incoming::Packet(p)) => vlog!("ignoring packet while running: {}", String::from_utf8_lossy(&p)),
                Ok(Incoming::Idle) => {}
                Err(e) if is_disconnect(&e) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }

    /// Resume or step, then wait for a stop (or Ctrl-C / disconnect).
    fn run_target(&mut self, step: bool) -> io::Result<Flow> {
        let r = if step { self.target.step() } else { self.target.resume() };
        if let Err(e) = r {
            vlog!("resume/step failed: {e}");
            return reply(b"E01");
        }
        match self.wait_stop()? {
            Some(reason) => {
                if matches!(reason, StopReason::Watchpoint { .. }) {
                    println!("Preset data breakpoint encountered.");
                    println!(" ");
                }
                self.last_sig = stop_signal(reason);
                reply(format!("T{:02X}", self.last_sig).as_bytes())
            }
            // GDB vanished; leave the core running.
            None => Ok(Flow::End(SessionEnd::Disconnected)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::FakeTarget;
    use super::super::packet::{checksum, frame};
    use super::*;

    fn hex(data: &[u8]) -> String {
        data.iter().map(|b| format!("{b:02x}")).collect()
    }
    use std::collections::VecDeque;

    /// Scripted connection: feeds `input`, records output. When input runs
    /// out it reports EOF.
    struct Script {
        input: VecDeque<u8>,
        out: Vec<u8>,
    }
    impl Conn for Script {
        fn read_byte(&mut self, _t: Option<Duration>) -> io::Result<Option<u8>> {
            self.input.pop_front().map(Some).ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
        }
        fn write_all(&mut self, d: &[u8]) -> io::Result<()> {
            self.out.extend_from_slice(d);
            Ok(())
        }
    }
    impl Conn for &mut Script {
        fn read_byte(&mut self, t: Option<Duration>) -> io::Result<Option<u8>> {
            (**self).read_byte(t)
        }
        fn write_all(&mut self, d: &[u8]) -> io::Result<()> {
            (**self).write_all(d)
        }
    }

    fn pkt(s: &[u8]) -> Vec<u8> {
        let mut v = vec![b'$'];
        v.extend_from_slice(s);
        v.extend_from_slice(format!("#{:02x}", checksum(s)).as_bytes());
        v
    }

    fn cfg() -> SessionConfig {
        SessionConfig::new(devices::find("MPC5744P").unwrap())
    }

    /// Run a no-ack session with the given packets; return replies.
    fn session(t: &mut FakeTarget, pkts: &[&[u8]]) -> (Vec<String>, SessionEnd) {
        let mut input = pkt(b"QStartNoAckMode");
        input.push(b'+');
        for p in pkts {
            if *p == b"\x03" {
                input.push(3);
            } else {
                input.extend(pkt(p));
            }
        }
        let mut conn = Script { input: input.into(), out: Vec::new() };
        let end = Session::new(&mut conn as &mut Script, t, cfg()).run().unwrap();
        let mut r = parse_out(&conn.out);
        r.remove(0); // OK for QStartNoAckMode
        (r, end)
    }

    fn parse_out(o: &[u8]) -> Vec<String> {
        let mut v = Vec::new();
        let mut i = 0;
        while i < o.len() {
            if o[i] == b'$' {
                let end = i + o[i..].iter().position(|&c| c == b'#').unwrap();
                let body = unescape(&o[i + 1..end]);
                assert_eq!(format!("{:02x}", checksum(&o[i + 1..end])).as_bytes(), &o[end + 1..end + 3]);
                v.push(String::from_utf8_lossy(&body).into_owned());
                i = end + 3;
            } else {
                i += 1;
            }
        }
        v
    }

    fn mon(c: &str) -> Vec<u8> {
        format!("qRcmd,{}", hex(c.as_bytes())).into_bytes()
    }

    fn unmon(r: &str) -> String {
        String::from_utf8(unhex(r.as_bytes()).unwrap()).unwrap()
    }

    #[test]
    fn framing_escape() {
        let f = frame(b"a#b");
        assert_eq!(&f[..5], b"$a}\x03b");
        assert_eq!(unescape(b"a}\x03b"), b"a#b");
    }

    /// Bad checksum: `-` then an E01 packet; good packet: `+` then the reply.
    #[test]
    fn ack_mode_and_bad_checksum() {
        let mut input = b"$?#00".to_vec();
        input.extend(pkt(b"?"));
        input.extend(pkt(b""));
        let mut t = FakeTarget::new();
        let mut conn = Script { input: input.into(), out: Vec::new() };
        Session::new(&mut conn as &mut Script, &mut t, cfg()).run().unwrap();
        assert_eq!(conn.out, b"-$E01#a6+$S05#b8+$#00");
    }

    /// Replies captured from P&E's server for GDB's handshake.
    #[test]
    fn handshake_matches_pe() {
        let mut t = FakeTarget::new();
        let (r, end) = session(
            &mut t,
            &[
                b"qSupported:multiprocess+;qRelocInsn+", b"Hg0", b"qTStatus", b"?", b"qfThreadInfo", b"qsThreadInfo",
                b"qL1200000000000000000", b"Hc-1", b"qC", b"qAttached", b"qOffsets", b"qSymbol::", b"vCont?",
                b"vMustReplyEmpty", b"QNonStop:0", b"qThreadExtraInfo,1", b"qCRC:40000000,4", b"T1", b"vCont;c",
                b"C05", b"qXfer:threads:read::0,fff", b"k",
            ],
        );
        assert_eq!(
            r,
            [
                SUPPORTED, "OK", "T0", "S05", "l", "l", "qM0010000000000000000", "OK", "QC0", "1", "", "OK", "", "",
                "", "", "QC0", "", "", "", ""
            ]
        );
        assert_eq!(end, SessionEnd::Disconnected);
    }

    #[test]
    fn xfer_docs() {
        let mut t = FakeTarget::new();
        let xml = devices::find("MPC5744P").unwrap().target_xml(0);
        let (r, _) = session(
            &mut t,
            &[
                b"qXfer:features:read:target.xml:0,fff",
                b"qXfer:features:read:target.xml:fff,fff",
                b"qXfer:features:read:foo.xml:0,10",
                b"qXfer:features:read:target.xml:13a0,100",
                b"qXfer:features:read:target.xml:zz,10",
                b"qXfer:memory-map:read::0,fff",
            ],
        );
        assert_eq!(r[0].len(), 0x1000);
        assert_eq!(format!("{}{}", &r[0][1..], &r[1][1..]), xml);
        assert!(r[1].starts_with('l'));
        assert_eq!(r[2], "m<?xml version=\"1");
        assert_eq!(r[3], "l");
        assert_eq!(r[4], "l");
        assert!(r[5].starts_with("l<?xml version=\"1.0\" ?>\n<!DOCTYPE memory-map\n"));
    }

    #[test]
    fn registers() {
        let mut t = FakeTarget::new();
        t.regs.insert(64, 0x1234_5678);
        let (r, _) = session(
            &mut t,
            &[b"g", b"p40", b"P41=deadbeef", b"p41", b"p7e", b"p9999", b"P9999=00000000", b"P3=zz", b"G00"],
        );
        assert_eq!(r[0].len(), 38 * 8);
        assert_eq!(&r[0][32 * 8..33 * 8], "12345678");
        assert_eq!(&r[1..], ["12345678", "OK", "deadbeef", "0000007e", "00000000", "E05", "E05", "E05"]);
        assert_eq!(t.regs[&65], 0xdead_beef);

        let mut t = FakeTarget::new();
        let g: String = (0..38).map(|i| format!("{:08x}", i * 2)).collect();
        let (r, _) = session(&mut t, &[format!("G{g}").as_bytes()]);
        assert_eq!(r[0], "OK");
        assert_eq!(t.regs[&64], 64);
        assert_eq!(t.regs[&69], 74);
    }

    #[test]
    fn memory() {
        let mut t = FakeTarget::new();
        let (r, _) = session(
            &mut t,
            &[
                b"M40000000,4:a5a55a5a", b"m40000000,6", b"X40000010,3:a}\x03b", b"m40000010,3", b"X40000000,0:",
                b"m40000000", b"mzz,4", b"M40000000,4:zz",
            ],
        );
        assert_eq!(r, ["OK", "A5A55A5A0000", "OK", "612362", "OK", "E02", "E02", "E03"]);
    }

    #[test]
    fn flash_sequence() {
        let mut t = FakeTarget::new();
        t.flash = vec![(0xf9_8000, 0x26_8000)];
        let (r, _) = session(
            &mut t,
            &[
                b"vFlashDone",
                b"vFlashErase:00f98000,00000800",
                b"vFlashWrite:f98000:\x11\x22}\x03",
                b"vFlashDone",
                b"mf98000,4",
                b"vFlashErase:40000000,800",
                b"vFlashWrite:f98000:\x55",
            ],
        );
        assert_eq!(r, ["E03", "OK", "OK", "OK", "112223FF", "E01", "E03"]);
        assert_eq!(t.flash_done_calls, 1);
        assert!(!t.log.contains(&"flash abort".to_string()));
    }

    #[test]
    fn flash_data_is_dropped_when_the_session_ends_before_done() {
        let mut t = FakeTarget::new();
        t.flash = vec![(0xf9_8000, 0x26_8000)];
        session(&mut t, &[b"vFlashErase:00f98000,00000800", b"vFlashWrite:f98000:\x11"]);
        assert_eq!(t.flash_done_calls, 0);
        assert!(t.log.contains(&"flash abort".to_string()));
    }

    #[test]
    fn breakpoints_and_continue() {
        let mut t = FakeTarget::new();
        t.regs.insert(64, 0x100);
        let (r, _) = session(
            &mut t,
            &[b"Z1,104,4", b"c", b"?", b"z1,104,4", b"s", b"Z5,0,0", b"z5,0,0", b"Z1,zz,2", b"Z2,40000000,4"],
        );
        assert_eq!(r, ["OK", "T05", "S05", "OK", "T05", "E06", "E07", "E06", "OK"]);
        assert_eq!(t.regs[&64], 0x108);
    }

    #[test]
    fn ctrl_c_interrupts_running() {
        let mut t = FakeTarget::new();
        // The second Ctrl-C arrives while halted: P&E sends nothing back.
        let (r, _) = session(&mut t, &[b"c", b"\x03", b"?", b"\x03", b"?"]);
        assert_eq!(r, ["T02", "S02", "S02"]);
        assert!(t.log.contains(&"halt".to_string()));
    }

    /// A session that finds the core running (left so by an earlier `D`)
    /// reads zeros, as P&E does.
    #[test]
    fn registers_while_running_read_as_zero() {
        let mut t = FakeTarget::new();
        t.running = true;
        t.regs.insert(64, 0x1234);
        let (r, _) = session(&mut t, &[b"?", b"p40", b"g"]);
        assert_eq!(r[0], "S05");
        assert_eq!(r[1], "00000000");
        assert_eq!(r[2], "0".repeat(38 * 8));
    }

    #[test]
    fn resume_address_is_ignored() {
        let mut t = FakeTarget::new();
        let (r, _) = session(&mut t, &[b"s200"]);
        assert_eq!(r, ["T05"]);
        assert_eq!(t.regs[&64], 4);
    }

    #[test]
    fn disconnect_while_running() {
        let mut t = FakeTarget::new();
        let (r, end) = session(&mut t, &[b"c"]);
        assert!(r.is_empty());
        assert_eq!(end, SessionEnd::Disconnected);
    }

    #[test]
    fn monitor_commands_match_pe() {
        let mut t = FakeTarget::new();
        let (r, end) = session(
            &mut t,
            &[
                &mon("_reset"), &mon("RESET extra"), &mon(" _reset"), &mon("preserve1 0"), &mon("selectcore 1"),
                &mon("delay 1"), &mon("halt"), &mon("help"), &mon("setpc 0"), b"qRcmd,", &mon("preserve"), b"D",
            ],
        );
        assert_eq!(unmon(&r[0]), "Command Executed successfully: _reset\r\n");
        assert_eq!(unmon(&r[1]), "Command Executed successfully: RESET extra\r\n");
        assert_eq!(unmon(&r[2]), "Command Executed successfully:  _reset\r\n");
        assert_eq!(unmon(&r[3]), "Command Executed successfully: preserve1 0\r\n");
        assert_eq!(unmon(&r[4]), "Command Executed successfully: selectcore 1\r\n");
        assert_eq!(unmon(&r[5]), "Command Executed successfully: delay 1\r\n");
        assert_eq!(unmon(&r[6]), "Unrecognized Command: halt\r\n");
        assert_eq!(unmon(&r[7]), "Unrecognized Command: help\r\n");
        assert_eq!(unmon(&r[8]), "Unrecognized Command: setpc 0\r\n");
        assert_eq!(r[9], "E02");
        assert_eq!(unmon(&r[10]), "Error Executing Command: preserve\r\n");
        // Upper-case hex, as P&E sends it.
        assert!(r[0].starts_with("436F6D6D616E64"));
        assert_eq!(r[11], "OK");
        assert_eq!(end, SessionEnd::Detached);
        assert_eq!(t.resets, 3);
    }

    #[test]
    fn regnums_from_xml() {
        let n = xml_regnums(devices::find("MPC5744P").unwrap().target_xml(0));
        assert_eq!(&n[..3], &[0, 1, 2]);
        assert!(n.contains(&64) && n.contains(&69) && n.contains(&126) && n.contains(&1123));
        assert!(!n.contains(&70));
    }
}
