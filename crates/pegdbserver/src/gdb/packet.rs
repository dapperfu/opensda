//! RSP framing: `$data#cs`, acks, binary escaping, Ctrl-C, connection I/O.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// Byte-level transport. `read_byte(Some(t))` returns `Ok(None)` on timeout;
/// end of stream is `Err(UnexpectedEof)`.
pub trait Conn {
    fn read_byte(&mut self, timeout: Option<Duration>) -> io::Result<Option<u8>>;
    fn write_all(&mut self, data: &[u8]) -> io::Result<()>;
}

pub struct TcpConn {
    s: TcpStream,
    buf: [u8; 4096],
    pos: usize,
    end: usize,
    cur_timeout: Option<Option<Duration>>,
}

impl TcpConn {
    pub fn new(s: TcpStream) -> Self {
        let _ = s.set_nodelay(true);
        TcpConn { s, buf: [0; 4096], pos: 0, end: 0, cur_timeout: None }
    }
}

impl Conn for TcpConn {
    fn read_byte(&mut self, timeout: Option<Duration>) -> io::Result<Option<u8>> {
        if self.pos < self.end {
            self.pos += 1;
            return Ok(Some(self.buf[self.pos - 1]));
        }
        if self.cur_timeout != Some(timeout) {
            self.s.set_read_timeout(timeout)?;
            self.cur_timeout = Some(timeout);
        }
        match self.s.read(&mut self.buf) {
            Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                self.pos = 1;
                self.end = n;
                Ok(Some(self.buf[0]))
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        Write::write_all(&mut self.s, data)?;
        self.s.flush()
    }
}

/// What arrived from GDB.
#[derive(Debug, PartialEq, Eq)]
pub enum Incoming {
    Packet(Vec<u8>),
    Interrupt,
    /// Timed out (only with a timeout).
    Idle,
}

pub fn checksum(d: &[u8]) -> u8 {
    d.iter().fold(0u8, |a, &b| a.wrapping_add(b))
}

/// Frame a reply, escaping `$#}*` so any payload (binary too) is safe.
pub fn frame(data: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(data.len() + 4);
    for &b in data {
        if matches!(b, b'$' | b'#' | b'}' | b'*') {
            body.push(b'}');
            body.push(b ^ 0x20);
        } else {
            body.push(b);
        }
    }
    let mut out = Vec::with_capacity(body.len() + 4);
    out.push(b'$');
    out.extend_from_slice(&body);
    out.extend_from_slice(format!("#{:02x}", checksum(&body)).as_bytes());
    out
}

/// Undo `}` escaping (for X and vFlashWrite payloads).
pub fn unescape(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(d.len());
    let mut it = d.iter();
    while let Some(&b) = it.next() {
        if b == b'}' {
            if let Some(&n) = it.next() {
                out.push(n ^ 0x20);
            }
        } else {
            out.push(b);
        }
    }
    out
}

pub struct PacketIo<C: Conn> {
    pub conn: C,
    pub no_ack: bool,
}

impl<C: Conn> PacketIo<C> {
    pub fn new(conn: C) -> Self {
        PacketIo { conn, no_ack: false }
    }

    /// Read the next packet or interrupt. Bad checksums are NAKed and
    /// retried; stray `+`/`-` are skipped. Payload is returned still
    /// escaped (raw), as checksums cover the escaped form.
    pub fn recv(&mut self, timeout: Option<Duration>) -> io::Result<Incoming> {
        loop {
            let b = match self.conn.read_byte(timeout)? {
                Some(b) => b,
                None => return Ok(Incoming::Idle),
            };
            match b {
                0x03 => return Ok(Incoming::Interrupt),
                b'$' => {}
                _ => continue,
            }
            let mut data = Vec::new();
            loop {
                match self.conn.read_byte(None)? {
                    Some(b'#') => break,
                    Some(c) => data.push(c),
                    None => {}
                }
            }
            let mut cs = [0u8; 2];
            for c in cs.iter_mut() {
                *c = self.conn.read_byte(None)?.unwrap_or(b'0');
            }
            let ok = std::str::from_utf8(&cs)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
                .map(|v| v == checksum(&data))
                .unwrap_or(false);
            if self.no_ack {
                return Ok(Incoming::Packet(data));
            }
            if ok {
                self.conn.write_all(b"+")?;
                return Ok(Incoming::Packet(data));
            }
            crate::gdb::vlog!("bad checksum, NAK");
            self.conn.write_all(b"-")?;
        }
    }

    pub fn send(&mut self, data: &[u8]) -> io::Result<()> {
        crate::gdb::vlog!("-> {}", String::from_utf8_lossy(&data[..data.len().min(200)]));
        let f = frame(data);
        for _ in 0..5 {
            self.conn.write_all(&f)?;
            if self.no_ack {
                return Ok(());
            }
            // Wait for ack; tolerate a lone Ctrl-C or junk.
            loop {
                match self.conn.read_byte(Some(Duration::from_secs(5)))? {
                    Some(b'+') => return Ok(()),
                    Some(b'-') => break,
                    Some(_) => continue,
                    None => return Ok(()),
                }
            }
        }
        Ok(())
    }
}
