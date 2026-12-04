//! P&E OpenSDA / Multilink USB packet transport.
//!
//! Recovered from `eclipse_icdppcnexus_dll.so` (P&E v7.94) and confirmed by
//! running the original server against `tools/pe-usbshim` in emulate mode,
//! where the fake probe below was listed exactly like a real DEVKIT-MPC5744P
//! (`USB1 : OpenSDA (51746E56)[PortNum=181]`):
//!
//! * VID `0x1357`. PIDs `0x80..=0x8F` are composite OpenSDA devices whose debug
//!   pipe is interface 2; other PIDs use interface 0.
//! * Bulk OUT EP `0x02`, bulk IN EP `0x81`.
//! * Host→probe: one 256-byte transfer `AA 55 lenHi lenLo payload… 00…`
//!   (payload ≤ 252). Payloads up to 1276 bytes use a 1280-byte `BB 66` frame,
//!   sent as one transfer for PIDs 1..=8 / 0x88..=0x8D and as five 256-byte
//!   transfers otherwise. Firmware with bcdDevice 0x910..=0x939 uses keys
//!   `AB 56` / `BC 67`.
//! * Probe→host: 256-byte `99 66 lenHi lenLo payload…`, or `88 A5` followed by
//!   0x400 more bytes for a 1280-byte reply.
//! * `01 0B` returns ASCII `"<vendor>,<type>,<serial>"`; type `3` = OpenSDA,
//!   `2` = USB Multilink. `01 20` returns a `"P&E…"` hardware-info record.
//!
//! * `01 1D` returns the firmware version (`"1.10"`).
//! * `0F 69 nH nL` + n five-byte tokens clocks raw JTAG: token `[k d0 d1 d2 d3]`
//!   runs k (1..=16) TCK cycles; the first min(k,8) take TDI from `d2` and TMS
//!   from `d3`, the rest TDI from `d0` and TMS from `d1`, MSB first. The reply
//!   is two TDO bytes per token (`t0 t1`: k<=8 -> `t1` holds the bits
//!   LSB-aligned; k>8 -> `t0` holds the first 8 MSB-first, `t1` the rest
//!   LSB-aligned) followed by status `EE`. The TAP state persists between
//!   batches. See [`crate::target::pe`] for the scans P&E's server sends.
//! * `0F 65 xx` drives the target control lines (`74` = RESET asserted,
//!   `7C` = released), `0F 66 xx`, `0F 87 xx` and `02 1D xx 00` are part of
//!   P&E's connect/reset sequence and are replayed as captured.

use super::usbfs::UsbDevice;
use super::{find_pe_probes, UsbDeviceInfo};
use crate::jtag::{JtagError, Result};

pub const EP_OUT: u8 = 0x02;
pub const EP_IN: u8 = 0x81;
const SMALL: usize = 0x100;
const LARGE: usize = 0x500;
const MAX_SMALL_PAYLOAD: usize = 0xFC;
const MAX_LARGE_PAYLOAD: usize = 0x4FC;
const TIMEOUT_MS: u32 = 1000;
/// Most JTAG tokens P&E's server puts in one `0F 69` batch.
pub const MAX_JTAG_TOKENS: usize = 239;

/// Read the probe identification string.
pub const CMD_IDENTIFY: [u8; 2] = [0x01, 0x0B];
/// Read the `"P&E…"` hardware/firmware information record.
#[allow(dead_code)] // P&E sends it on connect; we have no use for it yet
pub const CMD_HW_INFO: [u8; 2] = [0x01, 0x20];
/// Read the debug firmware version (`"1.10"`).
pub const CMD_FW_VERSION: [u8; 2] = [0x01, 0x1D];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeKind {
    OpenSda,
    UsbMultilink,
    Other(String),
}

impl ProbeKind {
    /// Value used with `-interface=`.
    pub fn interface_name(&self) -> &str {
        match self {
            ProbeKind::OpenSda => "OPENSDA",
            ProbeKind::UsbMultilink => "USBMULTILINK",
            ProbeKind::Other(_) => "UNKNOWN",
        }
    }

    pub fn pretty(&self) -> String {
        match self {
            ProbeKind::OpenSda => "OpenSDA".into(),
            ProbeKind::UsbMultilink => "USB Multilink".into(),
            ProbeKind::Other(t) => format!("P&E type {t}"),
        }
    }
}

/// Parse the `01 0B` reply: field 2 is the hardware type, field 3 the serial number.
pub fn parse_identity(id: &str) -> (ProbeKind, String) {
    let fields: Vec<&str> = id.split(',').map(str::trim).collect();
    let kind = match fields.get(1).copied().unwrap_or("") {
        t if t.starts_with('3') => ProbeKind::OpenSda,
        t if t.starts_with('2') => ProbeKind::UsbMultilink,
        t => ProbeKind::Other(t.to_string()),
    };
    (kind, fields.get(2).copied().unwrap_or("").to_string())
}

/// Interface number that carries the debug pipe for `pid`.
pub fn debug_interface(pid: u16) -> u32 {
    if (0x80..0x90).contains(&pid) {
        2
    } else {
        0
    }
}

fn alternate_keys(bcd: u16) -> bool {
    (0x910..=0x939).contains(&bcd)
}

/// Whether 1280-byte frames travel as a single bulk transfer.
fn large_single_transfer(pid: u16, bcd: u16) -> bool {
    (1..=8).contains(&pid) || (0x88..=0x8D).contains(&pid) || alternate_keys(bcd)
}

/// Build the complete OUT frame for `payload`.
pub fn frame_out(payload: &[u8], bcd: u16) -> Result<Vec<u8>> {
    let alt = alternate_keys(bcd);
    let (size, k0, k1) = if payload.len() <= MAX_SMALL_PAYLOAD {
        (SMALL, if alt { 0xAB } else { 0xAA }, if alt { 0x56 } else { 0x55 })
    } else if payload.len() <= MAX_LARGE_PAYLOAD {
        (LARGE, if alt { 0xBC } else { 0xBB }, if alt { 0x67 } else { 0x66 })
    } else {
        return Err(JtagError::Protocol(format!("{}-byte payload exceeds the P&E frame limit", payload.len())));
    };
    let mut f = vec![0u8; size];
    f[0] = k0;
    f[1] = k1;
    f[2] = (payload.len() >> 8) as u8;
    f[3] = payload.len() as u8;
    f[4..4 + payload.len()].copy_from_slice(payload);
    Ok(f)
}

/// Extract the payload of a complete IN frame (256 or 1280 bytes).
pub fn parse_in(frame: &[u8]) -> Result<Vec<u8>> {
    if frame.len() < 4 {
        return Err(JtagError::Protocol("short reply frame".into()));
    }
    match (frame[0], frame[1]) {
        (0x99, 0x66) | (0x88, 0xA5) => {}
        (a, b) => return Err(JtagError::Protocol(format!("bad reply key {a:02x} {b:02x}"))),
    }
    let len = ((frame[2] as usize) << 8) | frame[3] as usize;
    if 4 + len > frame.len() {
        return Err(JtagError::Protocol(format!("reply length {len} exceeds {}-byte frame", frame.len())));
    }
    Ok(frame[4..4 + len].to_vec())
}

fn read_bcd_device(info: &UsbDeviceInfo) -> u16 {
    std::fs::read_to_string(info.sysfs_path.join("bcdDevice"))
        .ok()
        .and_then(|s| u16::from_str_radix(s.trim(), 16).ok())
        .unwrap_or(0)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")
}

/// An open P&E probe link.
pub struct PeLink {
    dev: UsbDevice,
    pid: u16,
    bcd: u16,
    pub kind: ProbeKind,
    pub serial: String,
    pub identity: String,
    /// Firmware version from `01 1D`, printed as `OpenSDA detected - Flash Version …`.
    pub firmware: String,
    pub verbose: bool,
}

impl PeLink {
    /// Open the probe, claim its debug interface and read its identity (`01 0B`).
    pub fn open(info: &UsbDeviceInfo, verbose: bool) -> Result<PeLink> {
        let bcd = read_bcd_device(info);
        if (0x913..=0x939).contains(&bcd) {
            return Err(JtagError::Protocol(format!(
                "probe firmware bcdDevice {bcd:04x} uses P&E's alternate (A1) transport, which is not implemented"
            )));
        }
        let mut dev = UsbDevice::open(info).map_err(|e| {
            JtagError::Io(format!("{}: {e} (check udev permissions for VID 1357)", info.devnode().display()))
        })?;
        let ifno = debug_interface(info.pid);
        dev.claim_interface(ifno).map_err(|e| JtagError::Io(format!("claim interface {ifno}: {e}")))?;
        let mut link = PeLink {
            dev,
            pid: info.pid,
            bcd,
            kind: ProbeKind::Other(String::new()),
            serial: String::new(),
            identity: String::new(),
            firmware: String::new(),
            verbose,
        };
        link.drain();
        let mut last = None;
        for _ in 0..3 {
            match link.transact(&CMD_IDENTIFY) {
                Ok(id) => {
                    link.identity = String::from_utf8_lossy(&id).into_owned();
                    let (kind, serial) = parse_identity(&link.identity);
                    link.kind = kind;
                    link.serial = if serial.is_empty() { info.serial.clone().unwrap_or_default() } else { serial };
                    if let Ok(v) = link.transact(&CMD_FW_VERSION) {
                        link.firmware = String::from_utf8_lossy(&v).trim_end_matches('\0').to_string();
                    }
                    return Ok(link);
                }
                Err(e) => {
                    let _ = link.dev.clear_halt(EP_OUT);
                    let _ = link.dev.clear_halt(EP_IN);
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| JtagError::Protocol("no reply to identify".into())))
    }

    /// Throw away any stale reply sitting in the IN pipe.
    fn drain(&self) {
        let mut buf = vec![0u8; SMALL];
        while self.dev.bulk_read(EP_IN, &mut buf, 10).unwrap_or(0) > 0 {}
    }

    fn write_all(&self, chunk: &[u8]) -> Result<()> {
        let n = self.dev.bulk_write(EP_OUT, chunk, TIMEOUT_MS)?;
        if n != chunk.len() {
            return Err(JtagError::Io(format!("short USB write {n}/{}", chunk.len())));
        }
        Ok(())
    }

    fn read_exact(&self, buf: &mut [u8]) -> Result<()> {
        let n = self.dev.bulk_read(EP_IN, buf, TIMEOUT_MS)?;
        if n != buf.len() {
            return Err(JtagError::Io(format!("short USB read {n}/{}", buf.len())));
        }
        Ok(())
    }

    pub fn send(&self, payload: &[u8]) -> Result<()> {
        let frame = frame_out(payload, self.bcd)?;
        if self.verbose {
            eprintln!("USB> {}", hex(payload));
        }
        if frame.len() == LARGE && !large_single_transfer(self.pid, self.bcd) {
            frame.chunks(SMALL).try_for_each(|c| self.write_all(c))
        } else {
            self.write_all(&frame)
        }
    }

    pub fn recv(&self) -> Result<Vec<u8>> {
        let mut frame = vec![0u8; SMALL];
        self.read_exact(&mut frame)?;
        if frame[0] == 0x88 && frame[1] == 0xA5 {
            let mut rest = vec![0u8; LARGE - SMALL];
            if large_single_transfer(self.pid, self.bcd) {
                self.read_exact(&mut rest)?;
            } else {
                for c in rest.chunks_mut(SMALL) {
                    self.read_exact(c)?;
                }
            }
            frame.extend_from_slice(&rest);
        }
        let payload = parse_in(&frame)?;
        if self.verbose {
            eprintln!("USB< {}", hex(&payload));
        }
        Ok(payload)
    }

    /// Send one command and return its reply payload.
    pub fn transact(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        self.send(payload)?;
        self.recv()
    }

    /// Clock a list of `0F 69` tokens; returns the two TDO bytes of each.
    pub fn jtag(&mut self, tokens: &[[u8; 5]]) -> Result<Vec<[u8; 2]>> {
        let mut out = Vec::with_capacity(tokens.len());
        for chunk in tokens.chunks(MAX_JTAG_TOKENS) {
            let mut p = Vec::with_capacity(4 + 5 * chunk.len());
            p.extend_from_slice(&[0x0F, 0x69, (chunk.len() >> 8) as u8, chunk.len() as u8]);
            for t in chunk {
                p.extend_from_slice(t);
            }
            let r = self.transact(&p)?;
            if r.len() != 2 * chunk.len() + 1 || r[r.len() - 1] != 0xEE {
                return Err(JtagError::Protocol(format!(
                    "JTAG batch of {} tokens answered {} bytes (status {:02x?})",
                    chunk.len(),
                    r.len(),
                    r.last()
                )));
            }
            out.extend(r[..2 * chunk.len()].chunks(2).map(|c| [c[0], c[1]]));
        }
        Ok(out)
    }
}

/// One `-showhardware` row.
#[derive(Debug, Clone)]
pub struct PortListing {
    pub interface: String,
    /// `USB1`, `USB2`, ...
    pub port: String,
    pub serial: String,
    pub description: String,
    /// P&E's internal port number, printed as `[PortNum=nnn]`.
    pub port_num: u32,
}

impl PortListing {
    /// `USB1 : OpenSDA (51746E56)`, as in P&E's `HW Auto-Selected` line.
    pub fn label(&self) -> String {
        format!("{} : {} ({})", self.port, self.description, self.serial)
    }

    /// The two lines P&E prints per probe: by serial, then by `USBn`.
    pub fn lines(&self) -> [String; 2] {
        let label = format!("{}[PortNum={}]", self.label(), self.port_num);
        [
            format!("{:<26}{:<31}; {label}", format!("-INTERFACE={}", self.interface), format!("-PORT={}", self.serial)),
            format!("{:<26}{:<31}; {label}[DUPLICATE]", format!("-INTERFACE={}", self.interface), format!("-PORT={}", self.port)),
        ]
    }
}

/// Find every P&E probe, opening each briefly to read its identity as P&E does.
pub fn list_ports() -> Vec<PortListing> {
    let Ok(devs) = find_pe_probes() else { return Vec::new() };
    devs.iter()
        .enumerate()
        .map(|(i, info)| {
            let index = i + 1;
            match PeLink::open(info, false) {
                Ok(link) => PortListing {
                    interface: link.kind.interface_name().into(),
                    port: format!("USB{index}"),
                    serial: link.serial.clone(),
                    description: link.kind.pretty(),
                    port_num: 180 + index as u32,
                },
                Err(e) => PortListing {
                    interface: "OPENSDA".into(),
                    port: format!("USB{index}"),
                    serial: info.serial.clone().unwrap_or_default(),
                    description: format!("{} (not accessible: {e})", info.product.as_deref().unwrap_or("P&E probe")),
                    port_num: 180 + index as u32,
                },
            }
        })
        .collect()
}

/// Open the probe selected by `-port=` (`USBn` index or serial number).
/// Like P&E, a port that does not exist falls back to the first probe.
pub fn open_port(port: &str, verbose: bool) -> Result<PeLink> {
    let devs = find_pe_probes()?;
    if devs.is_empty() {
        return Err(JtagError::Io("no P&E (VID 1357) USB device found".into()));
    }
    let up = port.trim().to_ascii_uppercase();
    if let Some(n) = up.strip_prefix("USB").and_then(|s| s.parse::<usize>().ok()) {
        let info = devs.get(n.wrapping_sub(1)).unwrap_or(&devs[0]);
        return PeLink::open(info, verbose);
    }
    for info in &devs {
        if info.serial.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(port)) {
            return PeLink::open(info, verbose);
        }
        if let Ok(link) = PeLink::open(info, verbose) {
            if link.serial.eq_ignore_ascii_case(port) {
                return Ok(link);
            }
        }
    }
    PeLink::open(&devs[0], verbose)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_frame_layout() {
        let f = frame_out(&CMD_IDENTIFY, 0x0100).unwrap();
        assert_eq!(f.len(), 256);
        assert_eq!(&f[..6], &[0xAA, 0x55, 0x00, 0x02, 0x01, 0x0B]);
        assert!(f[6..].iter().all(|&b| b == 0));
    }

    #[test]
    fn large_and_alternate_frames() {
        let f = frame_out(&[0x5A; 300], 0x0100).unwrap();
        assert_eq!(f.len(), 1280);
        assert_eq!(&f[..4], &[0xBB, 0x66, 0x01, 0x2C]);
        assert_eq!(&frame_out(&[1], 0x0915).unwrap()[..2], &[0xAB, 0x56]);
        assert!(frame_out(&[0; 1277], 0).is_err());
    }

    #[test]
    fn reply_parsing() {
        let mut f = vec![0u8; 256];
        f[..4].copy_from_slice(&[0x99, 0x66, 0x00, 0x03]);
        f[4..7].copy_from_slice(b"abc");
        assert_eq!(parse_in(&f).unwrap(), b"abc");
        f[0] = 0x12;
        assert!(parse_in(&f).is_err());
    }

    #[test]
    fn identity_parsing() {
        let (k, s) = parse_identity("PE,3,51746E56");
        assert_eq!(k, ProbeKind::OpenSda);
        assert_eq!(s, "51746E56");
        assert_eq!(parse_identity("PE,2,ML1").0, ProbeKind::UsbMultilink);
    }

    #[test]
    fn listing_matches_pe_format() {
        let l = PortListing {
            interface: "OPENSDA".into(),
            port: "USB1".into(),
            serial: "51746E56".into(),
            description: "OpenSDA".into(),
            port_num: 181,
        };
        let [a, b] = l.lines();
        assert_eq!(a, "-INTERFACE=OPENSDA        -PORT=51746E56                 ; USB1 : OpenSDA (51746E56)[PortNum=181]");
        assert_eq!(b, "-INTERFACE=OPENSDA        -PORT=USB1                     ; USB1 : OpenSDA (51746E56)[PortNum=181][DUPLICATE]");
    }

    #[test]
    fn interface_selection() {
        assert_eq!(debug_interface(0x0089), 2);
        assert_eq!(debug_interface(0x0503), 0);
    }
}
