//! End-to-end tests: run the `opensda` binary against a mock GDB server.
//!
//! The mock is written independently of the client's RSP code. It enforces
//! what a real flash back end needs (writes only to erased, block-aligned
//! erases, data inside the memory map) and records what the client did.
//!
//! With `pe_style` it answers the way P&E's pegdbserver_power_console did on
//! a real MPC5744P: uppercase hex, `QC0` for `qCRC`, monitor results as one
//! hex text packet, and flash requests queued until `vFlashDone`, which
//! erases the whole flash region unless the queued data already matches.

use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const FLASH: (u32, u32) = (0x0000_1000, 0x4000);
const BLOCK: u32 = 0x400;
const RAM: (u32, u32) = (0x2000_0000, 0x1000);

#[derive(Clone)]
struct Config {
    no_ack: bool,
    x_packets: bool,
    qcrc: bool,
    /// Flip one bit of the byte written at this address.
    corrupt_at: Option<u32>,
    packet_size: usize,
    /// Answer like P&E's server (see the module comment).
    pe_style: bool,
    /// With `pe_style`: acknowledge vFlashDone without erasing or writing.
    lie_erase: bool,
    /// Memory contents before the session.
    preload: Vec<(u32, Vec<u8>)>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            no_ack: true,
            x_packets: true,
            qcrc: false,
            corrupt_at: None,
            packet_size: PACKET_SIZE,
            pe_style: false,
            lie_erase: false,
            preload: Vec::new(),
        }
    }
}

/// P&E's server as seen on the board: PacketSize=480, no qCRC.
fn pe() -> Config {
    Config {
        packet_size: 0x480,
        pe_style: true,
        ..Config::default()
    }
}

#[derive(Default, Debug)]
struct Seen {
    mem: BTreeMap<u32, u8>,
    erases: Vec<(u32, u32)>,
    monitor: Vec<String>,
    used_x: bool,
    used_m: bool,
    used_qcrc: bool,
    flash_done: bool,
    detached: bool,
    max_packet: usize,
    /// Longest `m` read requested.
    max_read: u32,
    /// Bytes received in vFlashWrite packets.
    flash_written: usize,
    /// `pe_style`: whole-region erases done at vFlashDone.
    module_erases: usize,
}

struct Mock {
    r: BufReader<TcpStream>,
    w: TcpStream,
    ack: bool,
}

impl Mock {
    fn byte(&mut self) -> Option<u8> {
        let mut b = [0u8];
        self.r.read_exact(&mut b).ok().map(|_| b[0])
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        while self.byte()? != b'$' {}
        let mut body = Vec::new();
        loop {
            match self.byte()? {
                b'#' => break,
                b => body.push(b),
            }
        }
        let cs = [self.byte()?, self.byte()?];
        let want = body.iter().fold(0u8, |a, b| a.wrapping_add(*b));
        let got = u8::from_str_radix(std::str::from_utf8(&cs).unwrap(), 16).unwrap();
        assert_eq!(got, want, "client sent a bad checksum");
        if self.ack {
            self.w.write_all(b"+").unwrap();
        }
        Some(body)
    }

    fn send(&mut self, body: &[u8]) {
        let sum = body.iter().fold(0u8, |a, b| a.wrapping_add(*b));
        let mut f = vec![b'$'];
        f.extend_from_slice(body);
        f.extend_from_slice(format!("#{sum:02x}").as_bytes());
        self.w.write_all(&f).unwrap();
        if self.ack {
            // The client must acknowledge every reply in ack mode.
            assert_eq!(
                self.byte(),
                Some(b'+'),
                "client did not ack {:?}",
                String::from_utf8_lossy(body)
            );
        }
    }
}

fn unescape(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < d.len() {
        if d[i] == b'}' {
            out.push(d[i + 1] ^ 0x20);
            i += 2;
        } else {
            out.push(d[i]);
            i += 1;
        }
    }
    out
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &[u8]) -> Vec<u8> {
    s.chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect()
}

fn num(s: &[u8]) -> u32 {
    u32::from_str_radix(std::str::from_utf8(s).unwrap(), 16).unwrap()
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04c1_1db7
            } else {
                crc << 1
            };
        }
    }
    crc
}

const PACKET_SIZE: usize = 0x80;

fn serve(listener: TcpListener, cfg: Config) -> Seen {
    let (sock, _) = listener.accept().unwrap();
    sock.set_nodelay(true).unwrap();
    let mut m = Mock {
        r: BufReader::new(sock.try_clone().unwrap()),
        w: sock,
        ack: true,
    };
    let mut s = Seen::default();
    for (base, data) in &cfg.preload {
        for (i, &b) in data.iter().enumerate() {
            s.mem.insert(base + i as u32, b);
        }
    }
    let in_flash = |a: u32| a >= FLASH.0 && a < FLASH.0 + FLASH.1;
    // pe_style: vFlashWrite data waiting for vFlashDone.
    let mut queue: BTreeMap<u32, u8> = BTreeMap::new();
    let mut erased = vec![false; (FLASH.1 / BLOCK) as usize];
    let map = format!(
        "<?xml version=\"1.0\"?><memory-map>\
         <memory type=\"flash\" start=\"{:#x}\" length=\"{:#x}\"><property name=\"blocksize\">{BLOCK:#x}</property></memory>\
         <memory type=\"ram\" start=\"{:#x}\" length=\"{:#x}\"/></memory-map>",
        FLASH.0, FLASH.1, RAM.0, RAM.1
    );
    let in_ram = |a: u32, n: usize| a >= RAM.0 && a as u64 + n as u64 <= (RAM.0 + RAM.1) as u64;

    while let Some(p) = m.recv() {
        s.max_packet = s.max_packet.max(p.len());
        let reply: Vec<u8> = if p.starts_with(b"qSupported") {
            let mut r = format!("PacketSize={:x};qXfer:memory-map:read+", cfg.packet_size);
            if cfg.no_ack {
                r.push_str(";QStartNoAckMode+");
            }
            r.into_bytes()
        } else if p == b"QStartNoAckMode" {
            m.send(b"OK");
            m.ack = false;
            continue;
        } else if p == b"?" {
            b"S05".to_vec()
        } else if let Some(a) = p.strip_prefix(b"qXfer:memory-map:read::") {
            let a = std::str::from_utf8(a).unwrap();
            let (off, len) = a.split_once(',').unwrap();
            let off = usize::from_str_radix(off, 16).unwrap().min(map.len());
            let end = (off + usize::from_str_radix(len, 16).unwrap()).min(map.len());
            let mut r = vec![if end == map.len() { b'l' } else { b'm' }];
            r.extend_from_slice(&map.as_bytes()[off..end]);
            r
        } else if let Some(a) = p.strip_prefix(b"vFlashErase:") {
            let (a, l) = a.split_at(a.iter().position(|&c| c == b',').unwrap());
            let (a, l) = (num(a), num(&l[1..]));
            assert_eq!((a - FLASH.0) % BLOCK, 0, "erase start not block aligned");
            assert_eq!(l % BLOCK, 0, "erase length not block aligned");
            assert!(a >= FLASH.0 && a + l <= FLASH.0 + FLASH.1);
            s.erases.push((a, l));
            // pe_style only queues; the erase happens at vFlashDone.
            if !cfg.pe_style {
                for blk in (a - FLASH.0) / BLOCK..(a - FLASH.0 + l) / BLOCK {
                    erased[blk as usize] = true;
                }
                s.mem.retain(|&x, _| x < a || x >= a + l);
            }
            b"OK".to_vec()
        } else if let Some(a) = p.strip_prefix(b"vFlashWrite:") {
            let colon = a.iter().position(|&c| c == b':').unwrap();
            let addr = num(&a[..colon]);
            let data = unescape(&a[colon + 1..]);
            s.flash_written += data.len();
            let mut ok = true;
            for (i, &b) in data.iter().enumerate() {
                let x = addr + i as u32;
                if !in_flash(x) || (!cfg.pe_style && !erased[((x - FLASH.0) / BLOCK) as usize]) {
                    ok = false;
                    break;
                }
                let b = if cfg.corrupt_at == Some(x) { b ^ 1 } else { b };
                if cfg.pe_style {
                    queue.insert(x, b);
                } else {
                    s.mem.insert(x, b);
                }
            }
            if ok {
                b"OK".to_vec()
            } else {
                b"E.not erased".to_vec()
            }
        } else if p == b"vFlashDone" {
            s.flash_done = true;
            // Like P&E: nothing queued does nothing; queued data that already
            // matches the flash is skipped; otherwise the whole region is
            // erased and the queued data programmed.
            if cfg.pe_style && !queue.is_empty() && !cfg.lie_erase {
                let same = queue
                    .iter()
                    .all(|(a, b)| s.mem.get(a).copied().unwrap_or(0xff) == *b);
                if !same {
                    s.module_erases += 1;
                    s.mem.retain(|&x, _| !in_flash(x));
                    for (&a, &b) in &queue {
                        if b != 0xff {
                            s.mem.insert(a, b);
                        }
                    }
                }
            }
            queue.clear();
            b"OK".to_vec()
        } else if let Some(a) = p.strip_prefix(b"X") {
            if !cfg.x_packets {
                Vec::new()
            } else {
                s.used_x = true;
                let colon = a.iter().position(|&c| c == b':').unwrap();
                let (al, data) = (&a[..colon], unescape(&a[colon + 1..]));
                let addr = num(&al[..al.iter().position(|&c| c == b',').unwrap()]);
                assert!(in_ram(addr, data.len()), "X outside RAM at {addr:#x}");
                for (i, b) in data.into_iter().enumerate() {
                    s.mem.insert(addr + i as u32, b);
                }
                b"OK".to_vec()
            }
        } else if let Some(a) = p.strip_prefix(b"M") {
            s.used_m = true;
            let colon = a.iter().position(|&c| c == b':').unwrap();
            let addr = num(&a[..a.iter().position(|&c| c == b',').unwrap()]);
            let data = unhex(&a[colon + 1..]);
            assert!(in_ram(addr, data.len()), "M outside RAM at {addr:#x}");
            for (i, b) in data.into_iter().enumerate() {
                s.mem.insert(addr + i as u32, b);
            }
            b"OK".to_vec()
        } else if let Some(a) = p.strip_prefix(b"m") {
            let (a, l) = a.split_at(a.iter().position(|&c| c == b',').unwrap());
            let (a, l) = (num(a), num(&l[1..]));
            s.max_read = s.max_read.max(l);
            let bytes: Vec<u8> = (a..a + l)
                .map(|x| *s.mem.get(&x).unwrap_or(&0xff))
                .collect();
            if cfg.pe_style {
                hex(&bytes).to_uppercase().into_bytes()
            } else {
                hex(&bytes).into_bytes()
            }
        } else if p.starts_with(b"qCRC:") && cfg.pe_style {
            // P&E parses qCRC as qC.
            b"QC0".to_vec()
        } else if let Some(a) = p.strip_prefix(b"qCRC:") {
            if !cfg.qcrc {
                Vec::new()
            } else {
                s.used_qcrc = true;
                let (a, l) = a.split_at(a.iter().position(|&c| c == b',').unwrap());
                let (a, l) = (num(a), num(&l[1..]));
                let bytes: Vec<u8> = (a..a + l)
                    .map(|x| *s.mem.get(&x).unwrap_or(&0xff))
                    .collect();
                format!("C{:x}", crc32(&bytes)).into_bytes()
            }
        } else if let Some(h) = p.strip_prefix(b"qRcmd,") {
            let cmd = String::from_utf8(unhex(h)).unwrap();
            s.monitor.push(cmd.clone());
            if cfg.pe_style {
                // One hex text packet, never OK, success or not.
                let txt = if matches!(cmd.as_str(), "reset" | "_reset" | "reset run") {
                    format!("Command Executed successfully: {cmd}\r\n")
                } else {
                    format!("Unrecognized Command: {cmd}\r\n")
                };
                hex(txt.as_bytes()).to_uppercase().into_bytes()
            } else {
                // Console output first, as an O packet, then the final OK.
                m.send(format!("O{}", hex(b"Resetting target\n")).as_bytes());
                b"OK".to_vec()
            }
        } else if p == b"D" {
            s.detached = true;
            m.send(b"OK");
            break;
        } else {
            Vec::new()
        };
        m.send(&reply);
    }
    s
}

fn start(cfg: Config) -> (String, JoinHandle<Seen>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    (addr, thread::spawn(move || serve(l, cfg)))
}

/// Build an Intel HEX file from `(address, data)` pairs.
fn ihex(parts: &[(u32, Vec<u8>)]) -> String {
    fn rec(out: &mut String, t: u8, addr: u16, data: &[u8]) {
        let mut b = vec![data.len() as u8, (addr >> 8) as u8, addr as u8, t];
        b.extend_from_slice(data);
        let sum = b.iter().fold(0u8, |a, x| a.wrapping_add(*x)).wrapping_neg();
        b.push(sum);
        out.push(':');
        out.push_str(&b.iter().map(|x| format!("{x:02X}")).collect::<String>());
        out.push('\n');
    }
    let mut s = String::new();
    for (base, data) in parts {
        for (i, chunk) in data.chunks(16).enumerate() {
            let a = base + (i * 16) as u32;
            rec(&mut s, 4, 0, &((a >> 16) as u16).to_be_bytes());
            rec(&mut s, 0, a as u16, chunk);
        }
    }
    rec(&mut s, 1, 0, &[]);
    s
}

fn image() -> Vec<(u32, Vec<u8>)> {
    // Every byte value, so all escaped characters appear; spans three blocks
    // without starting or ending on a block boundary.
    let flash: Vec<u8> = (0..0x900u32).map(|i| (i * 7 + i / 256) as u8).collect();
    vec![
        (FLASH.0 + 0x210, flash),
        (RAM.0 + 0x40, b"$#}*ram data".to_vec()),
    ]
}

fn write_hex(name: &str, text: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("opensda-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, text).unwrap();
    p
}

fn opensda(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_opensda"))
        .args(args)
        .output()
        .unwrap()
}

fn assert_programmed(s: &Seen) {
    for (base, data) in image() {
        for (i, &b) in data.iter().enumerate() {
            assert_eq!(
                s.mem.get(&(base + i as u32)),
                Some(&b),
                "byte at {:#x}",
                base + i as u32
            );
        }
    }
}

#[test]
fn flashes_in_ack_mode_with_plain_m_writes_and_qcrc_verify() {
    let (addr, h) = start(Config {
        no_ack: false,
        x_packets: false,
        qcrc: true,
        corrupt_at: None,
        ..Config::default()
    });
    let file = write_hex("ack.hex", &ihex(&image()));
    let out = opensda(&[
        "flash",
        file.to_str().unwrap(),
        "--server",
        &addr,
        "--verify",
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let s = h.join().unwrap();

    assert_programmed(&s);
    // 0x1210..0x1B10 covers blocks 0x1000, 0x1400 and 0x1800.
    assert_eq!(s.erases, vec![(0x1000, 0xC00)]);
    assert!(s.flash_done && s.detached && s.used_m && !s.used_x && s.used_qcrc);
    assert_eq!(s.monitor, vec!["reset"]);
    assert!(
        s.max_packet <= PACKET_SIZE,
        "packet of {} bytes",
        s.max_packet
    );
    assert!(stderr.contains("Resetting target"), "{stderr}");
}

#[test]
fn flashes_in_no_ack_mode_with_x_writes_and_readback_verify() {
    let (addr, h) = start(Config {
        no_ack: true,
        x_packets: true,
        qcrc: false,
        corrupt_at: None,
        ..Config::default()
    });
    let file = write_hex("noack.hex", &ihex(&image()));
    let out = opensda(&[
        "flash",
        file.to_str().unwrap(),
        "-s",
        &addr,
        "--verify",
        "--reset-cmd",
        "reset run",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = h.join().unwrap();
    assert_programmed(&s);
    assert!(s.used_x && !s.used_m);
    assert_eq!(s.monitor, vec!["reset run"]);
}

#[test]
fn verify_catches_a_bad_byte() {
    for qcrc in [true, false] {
        let bad = FLASH.0 + 0x400;
        let (addr, h) = start(Config {
            no_ack: true,
            x_packets: true,
            qcrc,
            corrupt_at: Some(bad),
            ..Config::default()
        });
        let file = write_hex(&format!("bad{qcrc}.hex"), &ihex(&image()));
        let out = opensda(&["flash", file.to_str().unwrap(), "-s", &addr, "--verify"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("verify failed"), "{stderr}");
        if !qcrc {
            assert!(stderr.contains(&format!("0x{bad:08X}")), "{stderr}");
        }
        drop(h); // the client hung up without detaching; the mock just ends
    }
}

#[test]
fn no_reset_leaves_target_halted() {
    let (addr, h) = start(Config {
        no_ack: true,
        x_packets: true,
        qcrc: false,
        corrupt_at: None,
        ..Config::default()
    });
    let file = write_hex("noreset.hex", &ihex(&image()));
    let out = opensda(&["flash", file.to_str().unwrap(), "-s", &addr, "--no-reset"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = h.join().unwrap();
    assert!(s.monitor.is_empty() && !s.detached);
    assert_programmed(&s);
}

#[test]
fn rejects_data_outside_the_memory_map_before_writing() {
    let (addr, h) = start(Config {
        no_ack: true,
        x_packets: true,
        qcrc: false,
        corrupt_at: None,
        ..Config::default()
    });
    let file = write_hex("outside.hex", &ihex(&[(0x3000_0000, vec![1, 2, 3])]));
    let out = opensda(&["flash", file.to_str().unwrap(), "-s", &addr]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("outside the target memory map"), "{stderr}");
    let s = h.join().unwrap();
    assert!(s.erases.is_empty() && s.mem.is_empty());
}

#[test]
fn bad_hex_fails_before_connecting() {
    let file = write_hex("broken.hex", ":0100000042BE\n:00000001FF\n");
    // Port 1 is never a GDB server; the parse error must come first.
    let out = opensda(&["flash", file.to_str().unwrap(), "-s", "127.0.0.1:1"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("line 1: checksum mismatch"), "{stderr}");
}

#[test]
fn usage_errors_exit_2() {
    assert_eq!(opensda(&[]).status.code(), Some(2));
    assert_eq!(opensda(&["flash"]).status.code(), Some(2));
    assert_eq!(opensda(&["frobnicate"]).status.code(), Some(2));
    assert_eq!(opensda(&["verify"]).status.code(), Some(2));
    assert_eq!(opensda(&["erase", "0x1000"]).status.code(), Some(2));
    assert_eq!(opensda(&["reset", "app.hex"]).status.code(), Some(2));
    assert_eq!(opensda(&["reset", "--no-reset"]).status.code(), Some(2));
    for (cmd, usage) in [
        ("flash", "opensda flash [OPTIONS] <FILE>"),
        ("verify", "opensda verify [OPTIONS] <FILE>"),
        ("erase", "opensda erase [OPTIONS] [RANGE...]"),
        ("reset", "opensda reset [OPTIONS]"),
    ] {
        let help = opensda(&["help", cmd]);
        assert!(help.status.success());
        let text = String::from_utf8_lossy(&help.stdout);
        assert!(text.contains(usage), "{text}");
        assert!(text.contains("--server <HOST:PORT>"), "{text}");
    }
}

/// Flash data whose every byte is 0xE0..0xEF, so every `m` reply starts with
/// 'E', like the read that broke read-back verify against P&E's server.
fn e_image() -> Vec<(u32, Vec<u8>)> {
    vec![(
        FLASH.0 + 0x200,
        (0..0x600u32).map(|i| 0xE0 | (i % 16) as u8).collect(),
    )]
}

fn holds(s: &Seen, parts: &[(u32, Vec<u8>)]) -> bool {
    parts.iter().all(|(base, data)| {
        data.iter()
            .enumerate()
            .all(|(i, b)| s.mem.get(&(base + i as u32)) == Some(b))
    })
}

fn flash_is_blank(s: &Seen) -> bool {
    s.mem
        .iter()
        .all(|(&a, &b)| a < FLASH.0 || a >= FLASH.0 + FLASH.1 || b == 0xff)
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn flashes_and_verifies_against_a_pe_style_server() {
    let (addr, h) = start(pe());
    let file = write_hex("pe.hex", &ihex(&e_image()));
    let out = opensda(&["flash", file.to_str().unwrap(), "-s", &addr, "--verify"]);
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{stderr}");
    let s = h.join().unwrap();
    assert!(holds(&s, &e_image()));
    assert_eq!(s.module_erases, 1);
    // A read's hex reply plus framing must fit PacketSize: P&E breaks otherwise.
    assert!(
        s.max_read > 0 && s.max_read as usize * 2 + 4 <= 0x480,
        "read of {:#x} bytes",
        s.max_read
    );
    assert!(stderr.contains("read back"), "{stderr}");
    assert!(stderr.contains("Command Executed successfully: reset"), "{stderr}");
    assert_eq!(s.monitor, vec!["reset"]);
    assert!(s.detached);
}

#[test]
fn unrecognized_reset_command_fails_after_programming() {
    let (addr, h) = start(pe());
    let file = write_hex("pe-rset.hex", &ihex(&e_image()));
    let out = opensda(&["flash", file.to_str().unwrap(), "-s", &addr, "--reset-cmd", "rset"]);
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("flash succeeded, but monitor rset failed: Unrecognized Command: rset"),
        "{stderr}"
    );
    assert!(holds(&h.join().unwrap(), &e_image()));
}

#[test]
fn verify_command_reads_without_writing() {
    let file = write_hex("verify.hex", &ihex(&e_image()));
    let (addr, h) = start(Config {
        preload: e_image(),
        ..pe()
    });
    let out = opensda(&["verify", file.to_str().unwrap(), "-s", &addr]);
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Verifying"), "{stderr}");
    let s = h.join().unwrap();
    assert!(s.erases.is_empty() && s.flash_written == 0 && !s.flash_done);
    assert!(!s.used_x && !s.used_m);
    assert_eq!(s.monitor, vec!["reset"]);

    let mut bad = e_image();
    bad[0].1[0x123] ^= 0x10;
    let (addr, h) = start(Config {
        preload: bad,
        ..pe()
    });
    let out = opensda(&["verify", file.to_str().unwrap(), "-s", &addr]);
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!("verify failed at 0x{:08X}", FLASH.0 + 0x200 + 0x123)),
        "{stderr}"
    );
    h.join().unwrap();
}

#[test]
fn erase_makes_a_deferred_erase_server_erase() {
    let (addr, h) = start(Config {
        preload: image(),
        ..pe()
    });
    let out = opensda(&["erase", "-s", &addr]);
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("No range given"), "{stderr}");
    assert!(stderr.contains("Erasing 0x00001000..0x00005000"), "{stderr}");
    assert!(stderr.contains("sampled pages read back"), "{stderr}");
    let s = h.join().unwrap();
    assert!(flash_is_blank(&s));
    assert_eq!(s.module_erases, 1);
    assert_eq!(s.erases, vec![(FLASH.0, FLASH.1)]);
    assert_eq!(s.flash_written, FLASH.1 as usize);
    // RAM is not touched.
    assert_eq!(s.mem.get(&(RAM.0 + 0x40)), Some(&b'$'));
}

#[test]
fn erase_of_blank_flash_is_skipped_by_a_deferred_erase_server() {
    let (addr, h) = start(pe());
    let out = opensda(&["erase", "-s", &addr, "--no-reset"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let s = h.join().unwrap();
    assert!(s.flash_done && s.module_erases == 0 && s.monitor.is_empty());
}

#[test]
fn erase_catches_a_server_that_acknowledges_but_does_not_erase() {
    let (addr, h) = start(Config {
        preload: image(),
        lie_erase: true,
        ..pe()
    });
    let out = opensda(&["erase", "-s", &addr]);
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("blank check failed"), "{stderr}");
    assert!(stderr.contains("not blank"), "{stderr}");
    h.join().unwrap();
}

#[test]
fn erase_range_on_an_immediate_erase_server_with_qcrc() {
    let (addr, h) = start(Config {
        qcrc: true,
        preload: image(),
        ..Config::default()
    });
    let out = opensda(&["erase", "0x1200+0x10", "-s", &addr]);
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("qCRC"), "{stderr}");
    let s = h.join().unwrap();
    // 0x1200..0x1210 widens to the whole 0x400 block.
    assert_eq!(s.erases, vec![(0x1000, 0x400)]);
    assert!(s.used_qcrc);
    assert!((0x1000..0x1400).all(|a| *s.mem.get(&a).unwrap_or(&0xff) == 0xff));
    // The next block keeps its data.
    let (base, data) = &image()[0];
    assert_eq!(s.mem.get(&0x1400), Some(&data[(0x1400 - base) as usize]));
}

#[test]
fn erase_rejects_ram() {
    let (addr, h) = start(Config::default());
    let out = opensda(&["erase", "0x20000000+0x10", "-s", &addr]);
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("RAM"), "{stderr}");
    let s = h.join().unwrap();
    assert!(s.erases.is_empty() && s.flash_written == 0);
}

#[test]
fn a_server_that_never_answers_fails_fast() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let t = thread::spawn(move || {
        let (sock, _) = l.accept().unwrap();
        let accepted = Instant::now();
        thread::sleep(Duration::from_secs(3));
        drop(sock);
        accepted
    });
    let file = write_hex("silent.hex", &ihex(&image()));
    let out = opensda(&["flash", file.to_str().unwrap(), "-s", &addr, "--timeout", "1"]);
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("did not answer within 1s"), "{stderr}");
    // Timed from the connection: Windows can take seconds to start a new .exe.
    let finished = Instant::now();
    assert!(finished - t.join().unwrap() < Duration::from_secs(3));
}

#[test]
fn reset_command_resets_and_detaches_on_a_pe_style_server() {
    let (addr, h) = start(pe());
    let out = opensda(&["reset", "-s", &addr]);
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Command Executed successfully: reset"), "{stderr}");
    let s = h.join().unwrap();
    assert_eq!(s.monitor, vec!["reset"]);
    assert!(s.detached);
    // Nothing but the reset: no flash or memory traffic.
    assert!(s.erases.is_empty() && s.mem.is_empty() && !s.flash_done);
}

#[test]
fn reset_halt_leaves_the_target_halted() {
    let (addr, h) = start(pe());
    let out = opensda(&["reset", "--halt", "-s", &addr, "--reset-cmd", "_reset"]);
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Target left halted"), "{stderr}");
    let s = h.join().unwrap();
    assert_eq!(s.monitor, vec!["_reset"]);
    assert!(!s.detached, "D would let the target run");
}

#[test]
fn reset_command_fails_on_an_unrecognized_monitor_command() {
    let (addr, h) = start(pe());
    let out = opensda(&["reset", "-s", &addr, "--reset-cmd", "rset"]);
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        !stderr.contains("succeeded, but")
            && stderr.contains("monitor rset failed: Unrecognized Command: rset"),
        "{stderr}"
    );
    let s = h.join().unwrap();
    assert_eq!(s.monitor, vec!["rset"]);
    assert!(!s.detached);
}

#[test]
fn reset_command_works_with_console_output_and_ok() {
    let (addr, h) = start(Config::default());
    let out = opensda(&["reset", "-s", &addr]);
    let stderr = stderr_of(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Reset target (monitor reset)"), "{stderr}");
    let s = h.join().unwrap();
    assert_eq!(s.monitor, vec!["reset"]);
    assert!(s.detached);
}
