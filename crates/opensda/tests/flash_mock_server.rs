//! End-to-end tests: run the `opensda` binary against a mock GDB server.
//!
//! The mock is written independently of the client's RSP code. It enforces
//! what a real flash back end needs (writes only to erased, block-aligned
//! erases, data inside the memory map) and records what the client did.

use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};
use std::thread::{self, JoinHandle};

const FLASH: (u32, u32) = (0x0000_1000, 0x4000);
const BLOCK: u32 = 0x400;
const RAM: (u32, u32) = (0x2000_0000, 0x1000);

#[derive(Clone, Copy, Default)]
struct Config {
    no_ack: bool,
    x_packets: bool,
    qcrc: bool,
    /// Flip one bit of the byte written at this address.
    corrupt_at: Option<u32>,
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
            let mut r = format!("PacketSize={PACKET_SIZE:x};qXfer:memory-map:read+");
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
            for blk in (a - FLASH.0) / BLOCK..(a - FLASH.0 + l) / BLOCK {
                erased[blk as usize] = true;
            }
            s.erases.push((a, l));
            b"OK".to_vec()
        } else if let Some(a) = p.strip_prefix(b"vFlashWrite:") {
            let colon = a.iter().position(|&c| c == b':').unwrap();
            let addr = num(&a[..colon]);
            let data = unescape(&a[colon + 1..]);
            let mut ok = true;
            for (i, &b) in data.iter().enumerate() {
                let x = addr + i as u32;
                if x < FLASH.0
                    || x >= FLASH.0 + FLASH.1
                    || !erased[((x - FLASH.0) / BLOCK) as usize]
                {
                    ok = false;
                    break;
                }
                let b = if cfg.corrupt_at == Some(x) { b ^ 1 } else { b };
                s.mem.insert(x, b);
            }
            if ok {
                b"OK".to_vec()
            } else {
                b"E.not erased".to_vec()
            }
        } else if p == b"vFlashDone" {
            s.flash_done = true;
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
            let bytes: Vec<u8> = (a..a + l)
                .map(|x| *s.mem.get(&x).unwrap_or(&0xff))
                .collect();
            hex(&bytes).into_bytes()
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
            s.monitor.push(cmd);
            // Console output first, as an O packet, then the final OK.
            m.send(format!("O{}", hex(b"Resetting target\n")).as_bytes());
            b"OK".to_vec()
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
    let help = opensda(&["help", "flash"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("opensda flash [OPTIONS] <FILE.hex>"));
}
