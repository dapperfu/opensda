//! One GDB client session over a [`Conn`], driving a [`Target`].

use super::packet::{unescape, Conn, Incoming, PacketIo};
use super::target::{BpKind, StopReason, TResult, Target, TargetError};
use super::vlog;
use crate::devices::Device;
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

const PACKET_SIZE: usize = 0x4000;
const POLL: Duration = Duration::from_millis(10);

/// How a session ended.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionEnd {
    Detached,
    Killed,
    Disconnected,
}

pub struct Session<'a, C: Conn> {
    io: PacketIo<C>,
    target: &'a mut dyn Target,
    device: &'a Device,
    last_stop: String,
    flashing: bool,
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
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

fn err_code(e: &TargetError) -> Vec<u8> {
    match e {
        TargetError::Unsupported => Vec::new(),
        _ => b"E01".to_vec(),
    }
}

/// Serve a qXfer read of `doc` at `off,len`.
fn xfer(doc: &[u8], args: &[u8]) -> Vec<u8> {
    let Some((off, len)) = addr_len(args) else { return b"E00".to_vec() };
    let off = (off as usize).min(doc.len());
    let end = (off + len as usize).min(doc.len());
    let mut r = vec![if end == doc.len() { b'l' } else { b'm' }];
    r.extend_from_slice(&doc[off..end]);
    r
}

enum Flow {
    Reply(Vec<u8>),
    NoReply,
    End(SessionEnd),
}

impl<'a, C: Conn> Session<'a, C> {
    pub fn new(conn: C, target: &'a mut dyn Target, device: &'a Device) -> Self {
        Session { io: PacketIo::new(conn), target, device, last_stop: "S05".into(), flashing: false }
    }

    /// Run until GDB detaches, kills or disconnects.
    pub fn run(mut self) -> io::Result<SessionEnd> {
        loop {
            let pkt = match self.io.recv(None) {
                Ok(Incoming::Packet(p)) => p,
                Ok(Incoming::Interrupt) => {
                    // Already halted: just report the stop again.
                    let s = self.last_stop.clone();
                    self.io.send(s.as_bytes())?;
                    continue;
                }
                Ok(Incoming::Idle) => continue,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(SessionEnd::Disconnected),
                Err(e) => return Err(e),
            };
            vlog!("<- {}", String::from_utf8_lossy(&pkt[..pkt.len().min(200)]));
            let pkt = unescape(&pkt);
            match self.handle(&pkt) {
                Ok(Flow::Reply(r)) => self.io.send(&r)?,
                Ok(Flow::NoReply) => {}
                Ok(Flow::End(e)) => return Ok(e),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(SessionEnd::Disconnected),
                Err(e) => return Err(e),
            }
        }
    }

    fn handle(&mut self, p: &[u8]) -> io::Result<Flow> {
        let reply = |v: &[u8]| Ok(Flow::Reply(v.to_vec()));
        let tr = |r: TResult<()>| -> io::Result<Flow> {
            Ok(Flow::Reply(match r {
                Ok(()) => b"OK".to_vec(),
                Err(e) => {
                    vlog!("target error: {e}");
                    err_code(&e)
                }
            }))
        };
        let Some(&cmd) = p.first() else { return reply(b"") };
        let rest = &p[1..];
        match cmd {
            b'?' => reply(self.last_stop.clone().as_bytes()),
            b'g' => {
                let mut out = String::new();
                for &r in G_REGS.iter() {
                    match self.target.read_reg(r) {
                        Ok(v) => out.push_str(&format!("{v:08x}")),
                        Err(_) => out.push_str("xxxxxxxx"),
                    }
                }
                reply(out.as_bytes())
            }
            b'G' => {
                let Some(d) = unhex(rest) else { return reply(b"E00") };
                for (i, c) in d.chunks_exact(4).enumerate().take(G_REGS.len()) {
                    let v = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
                    if let Err(e) = self.target.write_reg(G_REGS[i], v) {
                        return Ok(Flow::Reply(err_code(&e)));
                    }
                }
                reply(b"OK")
            }
            b'p' => {
                let Some(r) = num(rest) else { return reply(b"E00") };
                match self.target.read_reg(r) {
                    Ok(v) => reply(format!("{v:08x}").as_bytes()),
                    Err(_) => reply(b"xxxxxxxx"),
                }
            }
            b'P' => {
                let Some((r, v)) = split(rest, b'=') else { return reply(b"E00") };
                let (Some(r), Some(v)) = (num(r), unhex(v)) else { return reply(b"E00") };
                if v.len() != 4 {
                    return reply(b"E00");
                }
                tr(self.target.write_reg(r, u32::from_be_bytes([v[0], v[1], v[2], v[3]])))
            }
            b'm' => {
                let Some((a, l)) = addr_len(rest) else { return reply(b"E00") };
                let l = (l as usize).min(PACKET_SIZE / 2);
                let mut buf = vec![0u8; l];
                match self.target.read_mem(a, &mut buf) {
                    Ok(()) => reply(hex(&buf).as_bytes()),
                    Err(e) => Ok(Flow::Reply(err_code(&e))),
                }
            }
            b'M' => {
                let Some((al, d)) = split(rest, b':') else { return reply(b"E00") };
                let (Some((a, _)), Some(d)) = (addr_len(al), unhex(d)) else { return reply(b"E00") };
                tr(self.target.write_mem(a, &d))
            }
            b'X' => {
                let Some((al, d)) = split(rest, b':') else { return reply(b"E00") };
                let Some((a, l)) = addr_len(al) else { return reply(b"E00") };
                if l == 0 {
                    return reply(b"OK");
                }
                tr(self.target.write_mem(a, &d[..d.len().min(l as usize)]))
            }
            b'c' | b'C' | b's' | b'S' => {
                // c[addr] / Csig[;addr]
                let addr = if cmd.is_ascii_uppercase() { split(rest, b';').map(|x| x.1) } else { Some(rest) };
                if let Some(a) = addr.filter(|a| !a.is_empty()).and_then(num) {
                    if let Err(e) = self.target.write_reg(64, a) {
                        return Ok(Flow::Reply(err_code(&e)));
                    }
                }
                self.run_target(cmd.to_ascii_lowercase() == b's')
            }
            b'Z' | b'z' => {
                let mut parts = rest.splitn(3, |&c| c == b',');
                let (Some(t), Some(a), Some(l)) = (parts.next(), parts.next(), parts.next()) else {
                    return reply(b"E00");
                };
                let l = split(l, b';').map(|x| x.0).unwrap_or(l);
                let kind = t.first().and_then(|c| c.checked_sub(b'0')).and_then(BpKind::from_z);
                let (Some(kind), Some(a), Some(l)) = (kind, num(a), num(l)) else { return reply(b"") };
                if cmd == b'Z' {
                    tr(self.target.add_breakpoint(kind, a, l))
                } else {
                    tr(self.target.remove_breakpoint(kind, a, l))
                }
            }
            b'D' => {
                let _ = self.target.resume();
                self.io.send(b"OK")?;
                Ok(Flow::End(SessionEnd::Detached))
            }
            b'k' => Ok(Flow::End(SessionEnd::Killed)),
            b'H' | b'T' => reply(b"OK"),
            b'q' | b'Q' => self.query(p),
            b'v' => self.v_packet(p),
            _ => reply(b""),
        }
    }

    fn query(&mut self, p: &[u8]) -> io::Result<Flow> {
        let reply = |v: &[u8]| Ok(Flow::Reply(v.to_vec()));
        if p.starts_with(b"qSupported") {
            return reply(
                format!(
                    "PacketSize={PACKET_SIZE:x};qXfer:features:read+;qXfer:memory-map:read+;QStartNoAckMode+;vContSupported+"
                )
                .as_bytes(),
            );
        }
        if p == b"QStartNoAckMode" {
            self.io.send(b"OK")?;
            self.io.no_ack = true;
            return Ok(Flow::NoReply);
        }
        if let Some(a) = p.strip_prefix(b"qXfer:features:read:target.xml:") {
            return Ok(Flow::Reply(xfer(self.device.target_xml.as_bytes(), a)));
        }
        if p.starts_with(b"qXfer:features:read:") {
            return reply(b"E00");
        }
        if let Some(a) = p.strip_prefix(b"qXfer:memory-map:read::") {
            return Ok(Flow::Reply(xfer(self.device.memory_map_xml().as_bytes(), a)));
        }
        if let Some(h) = p.strip_prefix(b"qRcmd,") {
            let Some(cmd) = unhex(h) else { return reply(b"E00") };
            return self.monitor(&String::from_utf8_lossy(&cmd));
        }
        match p {
            b"qAttached" => reply(b"1"),
            b"qSymbol::" => reply(b"OK"),
            b"qOffsets" => reply(b"Text=0;Data=0;Bss=0"),
            _ => reply(b""),
        }
    }

    fn v_packet(&mut self, p: &[u8]) -> io::Result<Flow> {
        let reply = |v: &[u8]| Ok(Flow::Reply(v.to_vec()));
        if p == b"vCont?" {
            return reply(b"vCont;c;C;s;S;t");
        }
        if let Some(acts) = p.strip_prefix(b"vCont;") {
            // Single core: the first action decides.
            return match acts.first() {
                Some(b'c') | Some(b'C') => self.run_target(false),
                Some(b's') | Some(b'S') => self.run_target(true),
                Some(b't') => {
                    let _ = self.target.halt();
                    let _ = self.target.poll_stop();
                    self.last_stop = "T02".into();
                    reply(b"T02")
                }
                _ => reply(b"E00"),
            };
        }
        if let Some(a) = p.strip_prefix(b"vFlashErase:") {
            let Some((a, l)) = addr_len(a) else { return reply(b"E00") };
            if self.device.flash_region(a).is_none() {
                return reply(b"E01");
            }
            self.flashing = true;
            return Ok(Flow::Reply(self.flash_result(|t| t.flash_erase(a, l))));
        }
        if let Some(a) = p.strip_prefix(b"vFlashWrite:") {
            let Some((a, d)) = split(a, b':') else { return reply(b"E00") };
            let Some(a) = num(a) else { return reply(b"E00") };
            let d = d.to_vec();
            self.flashing = true;
            return Ok(Flow::Reply(self.flash_result(|t| t.flash_program(a, &d))));
        }
        if p == b"vFlashDone" {
            self.flashing = false;
            return Ok(Flow::Reply(self.flash_result(|t| t.flash_done())));
        }
        if p == b"vMustReplyEmpty" {
            return reply(b"");
        }
        reply(b"")
    }

    fn flash_result(&mut self, f: impl FnOnce(&mut dyn Target) -> TResult<()>) -> Vec<u8> {
        match f(self.target) {
            Ok(()) => b"OK".to_vec(),
            Err(TargetError::Memory(_)) => b"E.memtype".to_vec(),
            Err(e) => {
                eprintln!("Flash programming error: {e}");
                b"E01".to_vec()
            }
        }
    }

    /// `monitor` commands as issued by S32DS / opensda_flasher.
    fn monitor(&mut self, cmd: &str) -> io::Result<Flow> {
        vlog!("monitor {cmd}");
        let words: Vec<String> = cmd.split_whitespace().map(|w| w.to_ascii_lowercase()).collect();
        let w: Vec<&str> = words.iter().map(String::as_str).collect();
        let r = match w.as_slice() {
            ["preserve1", ..] | ["preserve0", ..] | ["preserve2", ..] => Ok(()),
            ["selectcore", n] => match n.parse::<u32>() {
                Ok(n) if n < self.device.cores => self.target.select_core(n),
                _ => Err(TargetError::Other(format!("invalid core {n}"))),
            },
            ["_reset"] | ["reset"] | ["reset", "halt"] => {
                let r = self.target.reset(true);
                self.last_stop = "S05".into();
                r
            }
            ["reset", "run"] | ["reset", "go"] => self.target.reset(false),
            ["halt"] => {
                let r = self.target.halt();
                let _ = self.target.poll_stop();
                r
            }
            ["go"] => self.target.resume(),
            _ => {
                let msg = format!("Unknown monitor command: {cmd}\n");
                return Ok(Flow::Reply(hex(msg.as_bytes()).into_bytes()));
            }
        };
        Ok(Flow::Reply(match r {
            Ok(()) => b"OK".to_vec(),
            Err(e) => hex(format!("Error: {e}\n").as_bytes()).into_bytes(),
        }))
    }

    /// Resume or step, then wait for a stop (or Ctrl-C / disconnect).
    fn run_target(&mut self, step: bool) -> io::Result<Flow> {
        let r = if step { self.target.step() } else { self.target.resume() };
        if let Err(e) = r {
            vlog!("resume/step failed: {e}");
            return Ok(Flow::Reply(b"E01".to_vec()));
        }
        let mut interrupted = false;
        loop {
            match self.target.poll_stop() {
                Ok(Some(reason)) => {
                    let s = stop_reply(reason);
                    self.last_stop = s.clone();
                    return Ok(Flow::Reply(s.into_bytes()));
                }
                Ok(None) if interrupted => {
                    self.last_stop = "T02".into();
                    return Ok(Flow::Reply(b"T02".to_vec()));
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!("Target error while running: {e}");
                    self.last_stop = "S05".into();
                    return Ok(Flow::Reply(b"S05".to_vec()));
                }
            }
            match self.io.recv(Some(POLL)) {
                Ok(Incoming::Interrupt) => {
                    if let Err(e) = self.target.halt() {
                        eprintln!("Halt failed: {e}");
                    }
                    interrupted = true;
                }
                Ok(Incoming::Packet(p)) => vlog!("ignoring packet while running: {}", String::from_utf8_lossy(&p)),
                Ok(Incoming::Idle) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    // GDB vanished; leave the core running.
                    return Ok(Flow::End(SessionEnd::Disconnected));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

fn stop_reply(r: StopReason) -> String {
    match r {
        StopReason::Halted => "T02".into(),
        StopReason::Watchpoint { kind, addr } => {
            let k = match kind {
                BpKind::WatchRead => "rwatch",
                BpKind::WatchAccess => "awatch",
                _ => "watch",
            };
            format!("T05{k}:{addr:x};")
        }
        _ => "T05".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::FakeTarget;
    use super::super::packet::{checksum, frame};
    use super::*;
    use crate::devices;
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

    fn pkt(s: &[u8]) -> Vec<u8> {
        let mut v = vec![b'$'];
        v.extend_from_slice(s);
        v.extend_from_slice(format!("#{:02x}", checksum(s)).as_bytes());
        v
    }

    /// Run a no-ack session with the given packets; return replies.
    fn session(t: &mut FakeTarget, pkts: &[&[u8]]) -> (Vec<String>, SessionEnd) {
        let mut input = Vec::new();
        input.extend(pkt(b"QStartNoAckMode"));
        input.push(b'+'); // ack for the OK
        for p in pkts {
            if *p == b"\x03" {
                input.push(3);
            } else {
                input.extend(pkt(p));
            }
        }
        let dev = devices::find("MPC5744P").unwrap();
        let mut conn = Script { input: input.into(), out: Vec::new() };
        let end = {
            let s = Session::new(&mut conn as &mut Script, t, dev);
            s.run().unwrap()
        };
        (parse_out(&conn.out), end)
    }

    impl Conn for &mut Script {
        fn read_byte(&mut self, t: Option<Duration>) -> io::Result<Option<u8>> {
            (**self).read_byte(t)
        }
        fn write_all(&mut self, d: &[u8]) -> io::Result<()> {
            (**self).write_all(d)
        }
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
        v.remove(0); // OK for QStartNoAckMode
        v
    }

    fn mon(c: &str) -> Vec<u8> {
        format!("qRcmd,{}", hex(c.as_bytes())).into_bytes()
    }

    #[test]
    fn framing_escape() {
        let f = frame(b"a#b");
        assert_eq!(&f[..5], b"$a}\x03b");
        assert_eq!(unescape(b"a}\x03b"), b"a#b");
    }

    #[test]
    fn ack_mode_and_bad_checksum() {
        let mut input = b"$?#00".to_vec(); // bad checksum
        input.extend(pkt(b"?"));
        input.push(b'+');
        let dev = devices::find("MPC5744P").unwrap();
        let mut t = FakeTarget::new();
        let mut conn = Script { input: input.into(), out: Vec::new() };
        Session::new(&mut conn as &mut Script, &mut t, dev).run().unwrap();
        assert!(conn.out.starts_with(b"-+$S05#"));
    }

    #[test]
    fn handshake() {
        let mut t = FakeTarget::new();
        let (r, end) = session(
            &mut t,
            &[b"qSupported:multiprocess+;xmlRegisters=i386", b"?", b"vCont?", b"qAttached", b"Hg0", b"k"],
        );
        assert!(r[0].contains("qXfer:features:read+") && r[0].contains("PacketSize=4000"));
        assert_eq!(&r[1..], ["S05", "vCont;c;C;s;S;t", "1", "OK"]);
        assert_eq!(end, SessionEnd::Killed);
    }

    #[test]
    fn xfer_docs() {
        let mut t = FakeTarget::new();
        let (r, _) = session(
            &mut t,
            &[b"qXfer:features:read:target.xml:0,40", b"qXfer:features:read:target.xml:0,ffff", b"qXfer:memory-map:read::0,fff"],
        );
        assert!(r[0].starts_with("m<?xml") && r[0].len() == 0x41);
        assert!(r[1].starts_with('l') && r[1].contains("e200sprs"));
        assert!(r[2].starts_with('l') && r[2].contains("type=\"flash\" start=\"0xf98000\""));
    }

    #[test]
    fn registers() {
        let mut t = FakeTarget::new();
        t.regs.insert(64, 0x1234_5678);
        let (r, _) = session(&mut t, &[b"g", b"p40", b"P41=deadbeef", b"p41", b"p3f3"]);
        assert_eq!(r[0].len(), 38 * 8);
        assert_eq!(&r[0][32 * 8..33 * 8], "12345678");
        assert_eq!(&r[0][8..16], "00000001");
        assert_eq!(r[1], "12345678");
        assert_eq!(r[2], "OK");
        assert_eq!(r[3], "deadbeef");
        assert_eq!(r[4], "000003f3");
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
            &[b"M40000000,4:01020304", b"m40000000,6", b"X40000010,3:a}\x03b", b"m40000010,3", b"X40000000,0:"],
        );
        assert_eq!(r, ["OK", "010203040000", "OK", "612362", "OK"]);
    }

    #[test]
    fn flash_sequence() {
        let mut t = FakeTarget::new();
        t.flash = vec![(0xf9_8000, 0x26_8000)];
        let (r, _) = session(
            &mut t,
            &[
                b"vFlashErase:00f98000,00000800",
                b"vFlashWrite:f98000:\x11\x22}\x03",
                b"vFlashDone",
                b"mf98000,4",
                b"vFlashErase:40000000,800",
                b"vFlashWrite:f98000:\x55",
            ],
        );
        assert_eq!(&r[..4], ["OK", "OK", "OK", "112223ff"]);
        assert_eq!(r[4], "E01"); // not flash
        assert_eq!(r[5], "E.memtype"); // not erased
        assert_eq!(t.flash_done_calls, 1);
    }

    #[test]
    fn breakpoints_and_continue() {
        let mut t = FakeTarget::new();
        t.regs.insert(64, 0x100);
        let (r, _) = session(&mut t, &[b"Z1,104,4", b"c", b"z1,104,4", b"s", b"Z9,0,0"]);
        assert_eq!(r, ["OK", "T05", "OK", "T05", ""]);
        assert_eq!(t.regs[&64], 0x108);
        assert!(t.bps.is_empty());
    }

    #[test]
    fn ctrl_c_interrupts_running() {
        let mut t = FakeTarget::new();
        let (r, _) = session(&mut t, &[b"vCont;c", b"\x03", b"?"]);
        assert_eq!(r, ["T02", "T02"]);
        assert!(t.log.contains(&"halt".to_string()));
    }

    #[test]
    fn continue_with_address() {
        let mut t = FakeTarget::new();
        let (r, _) = session(&mut t, &[b"s200"]);
        assert_eq!(r, ["T05"]);
        assert_eq!(t.regs[&64], 0x204);
    }

    #[test]
    fn disconnect_while_running() {
        let mut t = FakeTarget::new();
        let (r, end) = session(&mut t, &[b"c"]);
        assert!(r.is_empty());
        assert_eq!(end, SessionEnd::Disconnected);
    }

    #[test]
    fn monitor_commands() {
        let mut t = FakeTarget::new();
        let (r, end) = session(
            &mut t,
            &[&mon("preserve1 0"), &mon("selectcore 0"), &mon("_reset"), &mon("reset"), &mon("halt"), &mon("go"), &mon("selectcore 5"), &mon("frob"), b"D"],
        );
        assert_eq!(&r[..6], ["OK"; 6]);
        assert!(String::from_utf8(unhex(r[6].as_bytes()).unwrap()).unwrap().starts_with("Error"));
        assert!(String::from_utf8(unhex(r[7].as_bytes()).unwrap()).unwrap().starts_with("Unknown"));
        assert_eq!(r[8], "OK");
        assert_eq!(end, SessionEnd::Detached);
        assert_eq!(t.resets, 2);
    }

    #[test]
    fn watchpoint_reply() {
        assert_eq!(stop_reply(StopReason::Watchpoint { kind: BpKind::WatchRead, addr: 0x4000_0000 }), "T05rwatch:40000000;");
    }
}
