//! A small GDB Remote Serial Protocol (RSP) client over TCP.
//!
//! It implements only what loading an image needs: the handshake
//! (`qSupported`, `QStartNoAckMode`, `?`), the memory map (`qXfer:memory-map`),
//! the flash packets (`vFlashErase`, `vFlashWrite`, `vFlashDone`), plain memory
//! access (`X`, `M`, `m`), `qCRC`, monitor commands (`qRcmd`) and `D`. These are
//! the same packets GDB's `load` and `compare-sections` commands send, so any
//! server that GDB can load through works here.

use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// GDB's assumption when the server does not report `PacketSize`.
const DEFAULT_PACKET_SIZE: usize = 400;
/// Retransmissions of one packet after a NAK before giving up.
const MAX_RETRIES: usize = 5;
/// Bulk writes end on this boundary when they can, so flash back ends
/// receive whole C55 pages.
const WRITE_ALIGN: u64 = 32;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The server broke the protocol or does not support a packet.
    Protocol(String),
    /// The server answered with an error reply (`Exx` or `E.msg`).
    Remote(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Protocol(m) | Error::Remote(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub struct Client {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    ack_mode: bool,
    packet_size: usize,
    features: Vec<String>,
    /// `None` until the first `X` packet shows whether the server takes them.
    x_supported: Option<bool>,
    trace: bool,
}

impl Client {
    /// Connect to `addr` (`host:port`) and run the GDB connection handshake.
    pub fn connect(addr: &str, reply_timeout: Duration, trace: bool) -> Result<Client> {
        let mut last_err = None;
        let mut stream = None;
        for sa in addr.to_socket_addrs()? {
            match TcpStream::connect_timeout(&sa, Duration::from_secs(5)) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let stream = match stream {
            Some(s) => s,
            None => {
                return Err(last_err
                    .unwrap_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, "address did not resolve")
                    })
                    .into())
            }
        };
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(reply_timeout))?;
        let mut client = Client {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            ack_mode: true,
            packet_size: DEFAULT_PACKET_SIZE,
            features: Vec::new(),
            x_supported: None,
            trace,
        };
        client.handshake()?;
        Ok(client)
    }

    fn handshake(&mut self) -> Result<()> {
        // Like GDB, acknowledge anything the server sent before we connected.
        self.writer.write_all(b"+")?;

        let reply = self.request_str("qSupported:swbreak+;hwbreak+")?;
        self.features = reply.split(';').map(str::to_owned).collect();
        if let Some(v) = self.feature_value("PacketSize") {
            match usize::from_str_radix(v, 16) {
                Ok(n) if n >= 32 => self.packet_size = n,
                _ => return Err(Error::Protocol(format!("server sent bad PacketSize={v}"))),
            }
        }

        if self.supports("QStartNoAckMode") && self.request_str("QStartNoAckMode")? == "OK" {
            self.ack_mode = false;
        }

        let status = self.request_str("?")?;
        if status.starts_with('W') || status.starts_with('X') {
            return Err(Error::Protocol(format!(
                "target has exited (stop reply {status:?})"
            )));
        }
        Ok(())
    }

    /// True when `qSupported` listed `name+`.
    pub fn supports(&self, name: &str) -> bool {
        self.features
            .iter()
            .any(|f| f.strip_suffix('+') == Some(name))
    }

    fn feature_value(&self, name: &str) -> Option<&str> {
        self.features
            .iter()
            .find_map(|f| f.strip_prefix(name).and_then(|r| r.strip_prefix('=')))
    }

    // -----------------------------------------------------------------
    // Framing
    // -----------------------------------------------------------------

    fn send_packet(&mut self, payload: &[u8]) -> Result<()> {
        if self.trace {
            eprintln!("-> {}", printable(payload));
        }
        let sum = payload.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        let mut frame = Vec::with_capacity(payload.len() + 4);
        frame.push(b'$');
        frame.extend_from_slice(payload);
        frame.extend_from_slice(format!("#{sum:02x}").as_bytes());

        for _ in 0..=MAX_RETRIES {
            self.writer.write_all(&frame)?;
            if !self.ack_mode {
                return Ok(());
            }
            loop {
                let c = self.fill()?[0];
                match c {
                    b'+' => {
                        self.reader.consume(1);
                        return Ok(());
                    }
                    b'-' => {
                        self.reader.consume(1);
                        break;
                    }
                    // A reply arriving without an ack implies the ack.
                    b'$' => return Ok(()),
                    _ => self.reader.consume(1),
                }
            }
        }
        Err(Error::Protocol(format!(
            "server rejected packet {} times: {}",
            MAX_RETRIES + 1,
            printable(payload)
        )))
    }

    fn fill(&mut self) -> Result<&[u8]> {
        match self.reader.fill_buf().map(|b| b.is_empty()) {
            Ok(true) => Err(Error::Protocol("server closed the connection".into())),
            Ok(false) => Ok(self.reader.buffer()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Err(Error::Protocol("timed out waiting for the server".into()))
            }
            Err(e) => Err(e.into()),
        }
    }

    fn read_byte(&mut self) -> Result<u8> {
        let b = self.fill()?[0];
        self.reader.consume(1);
        Ok(b)
    }

    fn read_packet(&mut self) -> Result<Vec<u8>> {
        loop {
            while self.read_byte()? != b'$' {}
            let mut body = Vec::new();
            loop {
                match self.read_byte()? {
                    b'#' => break,
                    b => body.push(b),
                }
            }
            let mut cs = [0u8; 2];
            cs[0] = self.read_byte()?;
            cs[1] = self.read_byte()?;
            let sum = body.iter().fold(0u8, |a, &b| a.wrapping_add(b));
            let ok = std::str::from_utf8(&cs)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
                == Some(sum);
            if !ok {
                if self.ack_mode {
                    self.writer.write_all(b"-")?;
                    continue;
                }
                return Err(Error::Protocol("reply failed its checksum".into()));
            }
            if self.ack_mode {
                self.writer.write_all(b"+")?;
            }
            let body = expand_rle(&body)?;
            if self.trace {
                eprintln!("<- {}", printable(&body));
            }
            return Ok(body);
        }
    }

    /// Send one packet and return the reply payload.
    pub fn request(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        self.send_packet(payload)?;
        self.read_packet()
    }

    fn request_str(&mut self, payload: &str) -> Result<String> {
        let r = self.request(payload.as_bytes())?;
        Ok(String::from_utf8_lossy(&r).into_owned())
    }

    fn request_ok(&mut self, payload: &[u8], what: &str) -> Result<()> {
        let r = self.request(payload)?;
        expect_ok(&r, what)
    }

    // -----------------------------------------------------------------
    // Queries
    // -----------------------------------------------------------------

    /// The target memory map XML, or `None` when the server has none.
    pub fn memory_map(&mut self) -> Result<Option<String>> {
        if !self.supports("qXfer:memory-map:read") {
            return Ok(None);
        }
        let chunk = self.packet_size.saturating_sub(16).max(64);
        let mut xml = Vec::new();
        loop {
            let req = format!("qXfer:memory-map:read::{:x},{chunk:x}", xml.len());
            let r = self.request(req.as_bytes())?;
            match r.first() {
                None if xml.is_empty() => return Ok(None),
                Some(b'm') if r.len() > 1 => xml.extend(unescape(&r[1..])),
                Some(b'm') | Some(b'l') => {
                    xml.extend(unescape(&r[1..]));
                    break;
                }
                _ => {
                    expect_ok(&r, "reading the memory map")?;
                    return Err(Error::Protocol(format!(
                        "unexpected memory map reply {}",
                        printable(&r)
                    )));
                }
            }
        }
        String::from_utf8(xml)
            .map(Some)
            .map_err(|_| Error::Protocol("memory map is not UTF-8".into()))
    }

    /// Run a monitor command. `Ok(None)` means the server has no `qRcmd`.
    pub fn monitor(&mut self, cmd: &str) -> Result<Option<String>> {
        let req = format!("qRcmd,{}", to_hex(cmd.as_bytes()));
        self.send_packet(req.as_bytes())?;
        let mut out = Vec::new();
        loop {
            let r = self.read_packet()?;
            match r.as_slice() {
                b"" => return Ok(None),
                b"OK" => break,
                [b'O', hex @ ..] if !hex.is_empty() => out.extend(from_hex(hex)?),
                [b'E', ..] => return Err(expect_ok(&r, &format!("monitor {cmd}")).unwrap_err()),
                // Final output as hex; some servers send plain text instead.
                other => {
                    out.extend(from_hex(other).unwrap_or_else(|_| other.to_vec()));
                    break;
                }
            }
        }
        Ok(Some(String::from_utf8_lossy(&out).into_owned()))
    }

    /// GDB's CRC-32 of target memory, or `None` when `qCRC` is unsupported.
    pub fn crc(&mut self, addr: u64, len: u64) -> Result<Option<u32>> {
        let r = self.request(format!("qCRC:{addr:x},{len:x}").as_bytes())?;
        match r.first() {
            None => Ok(None),
            Some(b'C') => {
                let txt = String::from_utf8_lossy(&r[1..]);
                u32::from_str_radix(&txt, 16)
                    .map(Some)
                    .map_err(|_| Error::Protocol(format!("bad qCRC reply {txt:?}")))
            }
            _ => {
                expect_ok(&r, &format!("qCRC at 0x{addr:08x}"))?;
                Err(Error::Protocol(format!(
                    "unexpected qCRC reply {}",
                    printable(&r)
                )))
            }
        }
    }

    // -----------------------------------------------------------------
    // Memory and flash
    // -----------------------------------------------------------------

    pub fn read_memory(&mut self, addr: u64, len: usize) -> Result<Vec<u8>> {
        let max = (self.packet_size.saturating_sub(4) / 2).clamp(16, 0x1000);
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let a = addr + out.len() as u64;
            let n = (len - out.len()).min(max);
            let r = self.request(format!("m{a:x},{n:x}").as_bytes())?;
            if r.first() == Some(&b'E') || r.is_empty() {
                expect_ok(&r, &format!("reading memory at 0x{a:08x}"))?;
            }
            let bytes = from_hex(&r)?;
            if bytes.is_empty() || bytes.len() > n {
                return Err(Error::Protocol(format!(
                    "bad read reply at 0x{a:08x}: {}",
                    printable(&r)
                )));
            }
            out.extend(bytes);
        }
        Ok(out)
    }

    /// Plain memory write: `X` when the server takes it, `M` otherwise.
    pub fn write_memory(
        &mut self,
        addr: u64,
        data: &[u8],
        progress: &mut dyn FnMut(usize),
    ) -> Result<()> {
        let mut done = 0;
        while done < data.len() {
            let a = addr + done as u64;
            let n = if self.x_supported != Some(false) {
                let mut pkt = format!("X{a:x},").into_bytes();
                // Reserve room for the length field, which we only know after fitting.
                let budget = self.packet_size.saturating_sub(pkt.len() + 9);
                let mut esc = Vec::new();
                let n = fit_escaped(&mut esc, a, &data[done..], budget);
                if n == 0 {
                    return Err(Error::Protocol(format!(
                        "PacketSize {} is too small for X",
                        self.packet_size
                    )));
                }
                pkt.extend(format!("{n:x}:").as_bytes());
                pkt.extend(esc);
                let r = self.request(&pkt)?;
                if r.is_empty() && self.x_supported.is_none() {
                    self.x_supported = Some(false);
                    continue;
                }
                self.x_supported = Some(true);
                expect_ok(&r, &format!("writing memory at 0x{a:08x}"))?;
                n
            } else {
                let header = format!("M{a:x},");
                let budget = self.packet_size.saturating_sub(header.len() + 9) / 2;
                let n = aligned_len(a, data.len() - done, budget);
                if n == 0 {
                    return Err(Error::Protocol(format!(
                        "PacketSize {} is too small for M",
                        self.packet_size
                    )));
                }
                let pkt = format!("{header}{n:x}:{}", to_hex(&data[done..done + n]));
                self.request_ok(pkt.as_bytes(), &format!("writing memory at 0x{a:08x}"))?;
                n
            };
            done += n;
            progress(n);
        }
        Ok(())
    }

    pub fn flash_erase(&mut self, addr: u64, len: u64) -> Result<()> {
        self.request_ok(
            format!("vFlashErase:{addr:x},{len:x}").as_bytes(),
            &format!("erasing flash at 0x{addr:08x}+0x{len:x}"),
        )
    }

    pub fn flash_write(
        &mut self,
        addr: u64,
        data: &[u8],
        progress: &mut dyn FnMut(usize),
    ) -> Result<()> {
        let mut done = 0;
        while done < data.len() {
            let a = addr + done as u64;
            let mut pkt = format!("vFlashWrite:{a:x}:").into_bytes();
            let budget = self.packet_size.saturating_sub(pkt.len());
            let n = fit_escaped(&mut pkt, a, &data[done..], budget);
            if n == 0 {
                return Err(Error::Protocol(format!(
                    "PacketSize {} is too small for vFlashWrite",
                    self.packet_size
                )));
            }
            self.request_ok(&pkt, &format!("writing flash at 0x{a:08x}"))?;
            done += n;
            progress(n);
        }
        Ok(())
    }

    pub fn flash_done(&mut self) -> Result<()> {
        self.request_ok(b"vFlashDone", "finishing the flash write")
    }

    /// Detach so the target runs freely. A server that closes the
    /// connection instead of replying counts as success.
    pub fn detach(&mut self) -> Result<()> {
        self.send_packet(b"D")?;
        match self.read_packet() {
            Ok(r) if r.is_empty() || r == b"OK" => Ok(()),
            Ok(r) => expect_ok(&r, "detaching"),
            Err(Error::Protocol(_)) | Err(Error::Io(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------------
// Encoding helpers
// ---------------------------------------------------------------------

/// Map a reply to `Ok(())` when it is `OK`, or to a descriptive error.
fn expect_ok(reply: &[u8], what: &str) -> Result<()> {
    match reply {
        b"OK" => Ok(()),
        b"" => Err(Error::Protocol(format!(
            "{what}: the server does not support this request"
        ))),
        [b'E', b'.', msg @ ..] => Err(Error::Remote(format!(
            "{what}: {}",
            String::from_utf8_lossy(msg)
        ))),
        [b'E', code @ ..] => Err(Error::Remote(format!(
            "{what}: server error E{}",
            String::from_utf8_lossy(code)
        ))),
        other => Err(Error::Protocol(format!(
            "{what}: unexpected reply {}",
            printable(other)
        ))),
    }
}

fn needs_escape(b: u8) -> bool {
    matches!(b, b'#' | b'$' | b'}' | b'*')
}

/// Append as many bytes of `data` as fit in `budget` escaped bytes and return
/// how many were taken. When the data does not all fit, the chunk is cut at a
/// [`WRITE_ALIGN`] boundary of the target address if that leaves any bytes.
fn fit_escaped(out: &mut Vec<u8>, addr: u64, data: &[u8], budget: usize) -> usize {
    let mut used = 0;
    let mut n = 0;
    for &b in data {
        let cost = if needs_escape(b) { 2 } else { 1 };
        if used + cost > budget {
            break;
        }
        used += cost;
        n += 1;
    }
    let n = if n < data.len() {
        aligned_len(addr, data.len(), n)
    } else {
        n
    };
    for &b in &data[..n] {
        if needs_escape(b) {
            out.push(b'}');
            out.push(b ^ 0x20);
        } else {
            out.push(b);
        }
    }
    n
}

/// `min(remaining, max)`, shortened to end on a [`WRITE_ALIGN`] boundary
/// when it is cut short and the boundary leaves a non-empty chunk.
fn aligned_len(addr: u64, remaining: usize, max: usize) -> usize {
    if remaining <= max {
        return remaining;
    }
    let end = (addr + max as u64) & !(WRITE_ALIGN - 1);
    if end > addr {
        (end - addr) as usize
    } else {
        max
    }
}

pub fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut it = data.iter();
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

/// Expand GDB run-length encoding: `X*n` repeats `X` another `n - 29` times.
fn expand_rle(data: &[u8]) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'*' {
            let (Some(&prev), Some(&n)) = (out.last(), data.get(i + 1)) else {
                return Err(Error::Protocol("malformed run-length encoding".into()));
            };
            let count = (n as usize)
                .checked_sub(29)
                .ok_or_else(|| Error::Protocol("malformed run-length encoding".into()))?;
            out.extend(std::iter::repeat_n(prev, count));
            i += 2;
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    Ok(out)
}

pub fn to_hex(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn from_hex(hex: &[u8]) -> Result<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return Err(Error::Protocol(format!(
            "odd-length hex in reply {}",
            printable(hex)
        )));
    }
    hex.chunks(2)
        .map(|p| {
            std::str::from_utf8(p)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
                .ok_or_else(|| Error::Protocol(format!("bad hex in reply {}", printable(hex))))
        })
        .collect()
}

/// A short, printable rendering of a packet for logs and errors.
fn printable(data: &[u8]) -> String {
    const MAX: usize = 96;
    let mut s = String::new();
    for &b in data.iter().take(MAX) {
        if (0x20..0x7f).contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("\\x{b:02x}"));
        }
    }
    if data.len() > MAX {
        s.push_str(&format!("... ({} bytes)", data.len()));
    }
    s
}

/// GDB's CRC-32 (`qCRC`): polynomial 0x04C11DB7, MSB first, initial value
/// 0xFFFFFFFF, no final inversion.
pub fn gdb_crc32(data: &[u8], mut crc: u32) -> u32 {
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_and_unescapes_special_bytes() {
        let data = [b'#', b'$', b'}', b'*', 0x00, 0x41];
        let mut out = Vec::new();
        assert_eq!(fit_escaped(&mut out, 0, &data, 100), data.len());
        assert_eq!(out, b"}\x03}\x04}]}\x0a\x00A");
        assert_eq!(unescape(&out), data);
    }

    #[test]
    fn fit_respects_budget_and_alignment() {
        let data = vec![0u8; 100];
        let mut out = Vec::new();
        // 50 bytes fit; cut back to the 32-byte boundary at 0x20 + 32 = 0x40.
        assert_eq!(fit_escaped(&mut out, 0x20, &data, 50), 32);
        assert_eq!(out.len(), 32);
        // An escaped byte costs two.
        let mut out = Vec::new();
        assert_eq!(fit_escaped(&mut out, 0, b"##", 3), 1);
    }

    #[test]
    fn rle_expansion() {
        assert_eq!(expand_rle(b"0* ").unwrap(), b"0000");
        assert_eq!(expand_rle(b"ab*\"c").unwrap(), b"abbbbbbc");
        assert!(expand_rle(b"*a").is_err());
    }

    #[test]
    fn crc_matches_gdb() {
        // GDB's crc32 of "123456789" (CRC-32/MPEG-2).
        assert_eq!(gdb_crc32(b"123456789", 0xffff_ffff), 0x0376_E6E7);
    }

    #[test]
    fn ok_reply_mapping() {
        assert!(expect_ok(b"OK", "x").is_ok());
        assert!(matches!(expect_ok(b"E01", "x"), Err(Error::Remote(_))));
        assert!(
            matches!(expect_ok(b"E.flash locked", "x"), Err(Error::Remote(m)) if m.contains("flash locked"))
        );
        assert!(matches!(expect_ok(b"", "x"), Err(Error::Protocol(_))));
    }
}
