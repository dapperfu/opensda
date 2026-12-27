//! `pe-usbshim` — a drop-in replacement for `libusb-0.1.so.4` used to observe
//! (MITM) or emulate the USB traffic between P&E's proprietary GDB server and an
//! OpenSDA / Multilink debug probe.
//!
//! P&E's `pemicro_j08h.so` / `eclipse_icdppcnexus_dll.so` try to `dlopen()`
//! `libp64-0.1.so.4` *before* the system `libusb-0.1.so.4`, so placing this
//! library under that name in a directory on `LD_LIBRARY_PATH` intercepts every
//! USB call without root privileges and without modifying the P&E binaries.
//!
//! Environment variables:
//! * `PEUSB_MODE`   – `mitm` (default): forward to the real libusb and log;
//!                    `emulate`: present a fake OpenSDA probe and answer from a script.
//! * `PEUSB_LOG`    – log file path (default `pe-usbshim.log` in the CWD).
//! * `PEUSB_REAL`   – path of the real libusb-0.1 (default system path).
//! * `PEUSB_RAW`    – when set, also log the raw (padded) transfer bytes.
//! * `PEUSB_SCRIPT` – emulation rules file (see `docs/usbshim.md`).
//! * `PEUSB_VID`, `PEUSB_PID`, `PEUSB_BCD` – emulated descriptor values (hex).
//! * `PEUSB_PRODUCT`, `PEUSB_SERIAL`, `PEUSB_MANUFACTURER` – emulated strings.
//! * `PEUSB_STALL_RELEASE` – path of a gate file. The first `0F 65 7C` (RESET
//!   release) that follows `0F 65 74` (RESET assert) is held until that file
//!   exists, or for 900 s. The assert is forwarded immediately, so the probe
//!   keeps RESET low while a reset button is let go. Unset: no stall.

// Interposes on Linux host tools; an empty library elsewhere.
#![cfg(target_os = "linux")]
#![allow(non_camel_case_types, non_snake_case, clippy::missing_safety_doc)]

use libc::{c_char, c_int, c_uint, c_void, size_t};
use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const PATH_MAX: usize = 4096;

// ---------------------------------------------------------------------------
// libusb-0.1 ABI structures (x86-64 Linux layout, matches libusb-compat usb.h)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct usb_device_descriptor {
    pub bLength: u8,
    pub bDescriptorType: u8,
    pub bcdUSB: u16,
    pub bDeviceClass: u8,
    pub bDeviceSubClass: u8,
    pub bDeviceProtocol: u8,
    pub bMaxPacketSize0: u8,
    pub idVendor: u16,
    pub idProduct: u16,
    pub bcdDevice: u16,
    pub iManufacturer: u8,
    pub iProduct: u8,
    pub iSerialNumber: u8,
    pub bNumConfigurations: u8,
}

#[repr(C)]
pub struct usb_endpoint_descriptor {
    pub bLength: u8,
    pub bDescriptorType: u8,
    pub bEndpointAddress: u8,
    pub bmAttributes: u8,
    pub wMaxPacketSize: u16,
    pub bInterval: u8,
    pub bRefresh: u8,
    pub bSynchAddress: u8,
    pub extra: *mut u8,
    pub extralen: c_int,
}

#[repr(C)]
pub struct usb_interface_descriptor {
    pub bLength: u8,
    pub bDescriptorType: u8,
    pub bInterfaceNumber: u8,
    pub bAlternateSetting: u8,
    pub bNumEndpoints: u8,
    pub bInterfaceClass: u8,
    pub bInterfaceSubClass: u8,
    pub bInterfaceProtocol: u8,
    pub iInterface: u8,
    pub endpoint: *mut usb_endpoint_descriptor,
    pub extra: *mut u8,
    pub extralen: c_int,
}

#[repr(C)]
pub struct usb_interface {
    pub altsetting: *mut usb_interface_descriptor,
    pub num_altsetting: c_int,
}

#[repr(C)]
pub struct usb_config_descriptor {
    pub bLength: u8,
    pub bDescriptorType: u8,
    pub wTotalLength: u16,
    pub bNumInterfaces: u8,
    pub bConfigurationValue: u8,
    pub iConfiguration: u8,
    pub bmAttributes: u8,
    pub MaxPower: u8,
    pub interface: *mut usb_interface,
    pub extra: *mut u8,
    pub extralen: c_int,
}

#[repr(C)]
pub struct usb_device {
    pub next: *mut usb_device,
    pub prev: *mut usb_device,
    pub filename: [c_char; PATH_MAX + 1],
    pub bus: *mut usb_bus,
    pub descriptor: usb_device_descriptor,
    pub config: *mut usb_config_descriptor,
    pub dev: *mut c_void,
    pub devnum: u8,
    pub num_children: u8,
    pub children: *mut *mut usb_device,
}

#[repr(C)]
pub struct usb_bus {
    pub next: *mut usb_bus,
    pub prev: *mut usb_bus,
    pub dirname: [c_char; PATH_MAX + 1],
    pub devices: *mut usb_device,
    pub location: u32,
    pub root_dev: *mut usb_device,
}

// Compile-time layout checks against the offsets observed in P&E's code
// (bus->devices at 0x1018, device->descriptor at 0x1020).
const _: () = assert!(std::mem::offset_of!(usb_bus, devices) == 0x1018);
const _: () = assert!(std::mem::offset_of!(usb_device, descriptor) == 0x1020);
const _: () = assert!(std::mem::size_of::<usb_device_descriptor>() == 18);

// ---------------------------------------------------------------------------
// Logging
// ---------------------------------------------------------------------------

struct Logger {
    file: std::fs::File,
    t0: Instant,
    raw: bool,
}

fn logger() -> &'static Mutex<Logger> {
    static L: OnceLock<Mutex<Logger>> = OnceLock::new();
    L.get_or_init(|| {
        let path = std::env::var("PEUSB_LOG").unwrap_or_else(|_| "pe-usbshim.log".into());
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap_or_else(|_| OpenOptions::new().write(true).open("/dev/null").unwrap());
        Mutex::new(Logger {
            file,
            t0: Instant::now(),
            raw: std::env::var_os("PEUSB_RAW").is_some(),
        })
    })
}

fn log_line(s: &str) {
    if let Ok(mut l) = logger().lock() {
        let t = l.t0.elapsed().as_secs_f64();
        let _ = writeln!(l.file, "{t:12.6} {s}");
        let _ = l.file.flush();
    }
}

fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 3);
    for (i, x) in b.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// Decode a P&E framed packet: `[k0 k1 lenHi lenLo payload...]`.
fn describe_frame(dir: &str, ep: c_int, data: &[u8]) -> String {
    let raw = logger().lock().map(|l| l.raw).unwrap_or(false);
    let mut s = format!("{dir} ep={:02x} n={}", ep as u8, data.len());
    if data.len() >= 4 {
        let key = (data[0], data[1]);
        let tag = match key {
            (0xaa, 0x55) => Some("AA55"),
            (0xab, 0x56) => Some("AB56"),
            (0xbb, 0x66) => Some("BB66"),
            (0xbc, 0x67) => Some("BC67"),
            (0x99, 0x66) => Some("9966"),
            (0x88, 0xa5) => Some("88A5"),
            _ => None,
        };
        if let Some(tag) = tag {
            let len = ((data[2] as usize) << 8) | data[3] as usize;
            let end = (4 + len).min(data.len());
            s.push_str(&format!(" {tag} len={len} : {}", hex(&data[4..end])));
            if raw {
                s.push_str(&format!("\n             raw: {}", hex(data)));
            }
            return s;
        }
    }
    let end = if raw { data.len() } else { data.len().min(64) };
    s.push_str(&format!(" : {}", hex(&data[..end])));
    if end < data.len() {
        s.push_str(" ...");
    }
    s
}

// ---------------------------------------------------------------------------
// Mode selection and real-library forwarding
// ---------------------------------------------------------------------------

#[derive(PartialEq, Eq, Clone, Copy)]
enum Mode {
    Mitm,
    Emulate,
}

fn mode() -> Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    *M.get_or_init(|| match std::env::var("PEUSB_MODE").as_deref() {
        Ok("emulate") | Ok("emu") => Mode::Emulate,
        _ => Mode::Mitm,
    })
}

struct Real(*mut c_void);
unsafe impl Send for Real {}
unsafe impl Sync for Real {}

fn real() -> &'static Real {
    static R: OnceLock<Real> = OnceLock::new();
    R.get_or_init(|| {
        let path = std::env::var("PEUSB_REAL")
            .unwrap_or_else(|_| "/usr/lib/x86_64-linux-gnu/libusb-0.1.so.4".into());
        let c = CString::new(path.clone()).unwrap();
        let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if h.is_null() {
            log_line(&format!("FATAL cannot dlopen real libusb '{path}'"));
        } else {
            log_line(&format!("MITM forwarding to {path}"));
        }
        Real(h)
    })
}

fn sym(name: &str) -> *mut c_void {
    let h = real().0;
    if h.is_null() {
        return std::ptr::null_mut();
    }
    let c = CString::new(name).unwrap();
    unsafe { libc::dlsym(h, c.as_ptr()) }
}

macro_rules! fwd {
    ($name:literal, fn($($t:ty),*) -> $r:ty, $($a:expr),*) => {{
        let p = sym($name);
        if p.is_null() {
            log_line(concat!("missing real symbol ", $name));
            Default::default()
        } else {
            let f: unsafe extern "C" fn($($t),*) -> $r = unsafe { std::mem::transmute(p) };
            unsafe { f($($a),*) }
        }
    }};
}

// ---------------------------------------------------------------------------
// Emulated device
// ---------------------------------------------------------------------------

struct Rule {
    prefix: Vec<u8>,
    responses: Vec<Vec<u8>>,
    next: usize,
}

struct Emu {
    bus: *mut usb_bus,
    dev: *mut usb_device,
    out_buf: Vec<u8>,
    out_expect: usize,
    in_queue: VecDeque<u8>,
    rules: Vec<Rule>,
    default_resp: Vec<u8>,
    strings: [String; 3],
}
unsafe impl Send for Emu {}

fn env_hex(name: &str, dflt: u16) -> u16 {
    std::env::var(name)
        .ok()
        .and_then(|s| u16::from_str_radix(s.trim_start_matches("0x"), 16).ok())
        .unwrap_or(dflt)
}

/// Parse a token list of hex bytes and "quoted strings".
fn parse_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            out.extend_from_slice(r[..end].as_bytes());
            rest = r.get(end + 1..).unwrap_or("").trim_start();
            continue;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let tok = &rest[..end];
        let mut i = 0;
        while i < tok.len() {
            let pair = &tok[i..(i + 2).min(tok.len())];
            if let Ok(v) = u8::from_str_radix(pair, 16) {
                out.push(v);
            }
            i += 2;
        }
        rest = rest[end..].trim_start();
    }
    out
}

fn load_rules() -> (Vec<Rule>, Vec<u8>) {
    let mut rules = Vec::new();
    let mut dflt = vec![0x00];
    if let Ok(path) = std::env::var("PEUSB_SCRIPT") {
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                let line = line.split('#').next().unwrap_or("").trim();
                if line.is_empty() {
                    continue;
                }
                let Some((lhs, rhs)) = line.split_once("=>") else { continue };
                let resps: Vec<Vec<u8>> = rhs.split('|').map(parse_bytes).collect();
                if lhs.trim() == "*" {
                    dflt = resps.into_iter().next().unwrap_or_default();
                } else {
                    rules.push(Rule { prefix: parse_bytes(lhs), responses: resps, next: 0 });
                }
            }
            log_line(&format!("EMU loaded {} rules from {path}", rules.len()));
        } else {
            log_line(&format!("EMU cannot read script {path}"));
        }
    }
    (rules, dflt)
}

fn leak<T>(v: T) -> *mut T {
    Box::into_raw(Box::new(v))
}

fn emu() -> &'static Mutex<Emu> {
    static E: OnceLock<Mutex<Emu>> = OnceLock::new();
    E.get_or_init(|| {
        let vid = env_hex("PEUSB_VID", 0x1357);
        let pid = env_hex("PEUSB_PID", 0x0089);
        let bcd = env_hex("PEUSB_BCD", 0x0100);
        // Interface 2 (vendor specific) carries the debug bulk pipe: EP 0x02 OUT / EP 0x81 IN.
        let eps = Box::leak(Box::new([
            usb_endpoint_descriptor {
                bLength: 7, bDescriptorType: 5, bEndpointAddress: 0x81, bmAttributes: 2,
                wMaxPacketSize: 64, bInterval: 0, bRefresh: 0, bSynchAddress: 0,
                extra: std::ptr::null_mut(), extralen: 0,
            },
            usb_endpoint_descriptor {
                bLength: 7, bDescriptorType: 5, bEndpointAddress: 0x02, bmAttributes: 2,
                wMaxPacketSize: 64, bInterval: 0, bRefresh: 0, bSynchAddress: 0,
                extra: std::ptr::null_mut(), extralen: 0,
            },
        ]));
        let mk_if = |num: u8, class: u8, neps: u8, ep: *mut usb_endpoint_descriptor| {
            leak(usb_interface_descriptor {
                bLength: 9, bDescriptorType: 4, bInterfaceNumber: num, bAlternateSetting: 0,
                bNumEndpoints: neps, bInterfaceClass: class, bInterfaceSubClass: 0,
                bInterfaceProtocol: 0, iInterface: 0, endpoint: ep,
                extra: std::ptr::null_mut(), extralen: 0,
            })
        };
        let ifaces = Box::leak(Box::new([
            usb_interface { altsetting: mk_if(0, 0x02, 0, std::ptr::null_mut()), num_altsetting: 1 },
            usb_interface { altsetting: mk_if(1, 0x0a, 0, std::ptr::null_mut()), num_altsetting: 1 },
            usb_interface { altsetting: mk_if(2, 0xff, 2, eps.as_mut_ptr()), num_altsetting: 1 },
        ]));
        let cfg = leak(usb_config_descriptor {
            bLength: 9, bDescriptorType: 2, wTotalLength: 0, bNumInterfaces: 3,
            bConfigurationValue: 1, iConfiguration: 0, bmAttributes: 0x80, MaxPower: 250,
            interface: ifaces.as_mut_ptr(), extra: std::ptr::null_mut(), extralen: 0,
        });
        let bus = leak(usb_bus {
            next: std::ptr::null_mut(), prev: std::ptr::null_mut(), dirname: [0; PATH_MAX + 1],
            devices: std::ptr::null_mut(), location: 1, root_dev: std::ptr::null_mut(),
        });
        let dev = leak(usb_device {
            next: std::ptr::null_mut(), prev: std::ptr::null_mut(), filename: [0; PATH_MAX + 1],
            bus,
            descriptor: usb_device_descriptor {
                bLength: 18, bDescriptorType: 1, bcdUSB: 0x0200, bDeviceClass: 0xef,
                bDeviceSubClass: 2, bDeviceProtocol: 1, bMaxPacketSize0: 64,
                idVendor: vid, idProduct: pid, bcdDevice: bcd,
                iManufacturer: 1, iProduct: 2, iSerialNumber: 3, bNumConfigurations: 1,
            },
            config: cfg, dev: std::ptr::null_mut(), devnum: 2, num_children: 0,
            children: std::ptr::null_mut(),
        });
        unsafe {
            for (i, b) in b"001".iter().enumerate() {
                (*bus).dirname[i] = *b as c_char;
            }
            for (i, b) in b"002".iter().enumerate() {
                (*dev).filename[i] = *b as c_char;
            }
            (*bus).devices = dev;
        }
        let (rules, default_resp) = load_rules();
        let strings = [
            std::env::var("PEUSB_MANUFACTURER").unwrap_or_else(|_| "P&E Microcomputer Systems".into()),
            std::env::var("PEUSB_PRODUCT").unwrap_or_else(|_| "OpenSDA - CDC Serial Port".into()),
            std::env::var("PEUSB_SERIAL").unwrap_or_else(|_| "PEEMU0000001".into()),
        ];
        log_line(&format!("EMU device {vid:04x}:{pid:04x} bcd={bcd:04x}"));
        Mutex::new(Emu {
            bus, dev, out_buf: Vec::new(), out_expect: 0, in_queue: VecDeque::new(),
            rules, default_resp, strings,
        })
    })
}

impl Emu {
    fn respond(&mut self, payload: &[u8]) -> Vec<u8> {
        let mut best: Option<usize> = None;
        for (i, r) in self.rules.iter().enumerate() {
            if payload.starts_with(&r.prefix)
                && best.is_none_or(|b| self.rules[b].prefix.len() < r.prefix.len())
            {
                best = Some(i);
            }
        }
        match best {
            Some(i) => {
                let r = &mut self.rules[i];
                let resp = r.responses[r.next.min(r.responses.len() - 1)].clone();
                if r.next + 1 < r.responses.len() {
                    r.next += 1;
                }
                resp
            }
            None => self.default_resp.clone(),
        }
    }

    fn out(&mut self, data: &[u8]) {
        if self.out_expect == 0 {
            self.out_buf.clear();
            self.out_expect = match (data.first(), data.get(1)) {
                (Some(0xbb), Some(0x66)) | (Some(0xbc), Some(0x67)) => 0x500,
                _ => data.len().max(1),
            };
        }
        self.out_buf.extend_from_slice(data);
        if self.out_buf.len() < self.out_expect {
            return;
        }
        self.out_expect = 0;
        let buf = std::mem::take(&mut self.out_buf);
        if buf.len() < 4 {
            return;
        }
        let len = ((buf[2] as usize) << 8) | buf[3] as usize;
        let payload = &buf[4..(4 + len).min(buf.len())];
        let resp = self.respond(payload);
        let big = resp.len() > 0xfc;
        let total = if big { 0x500 } else { 0x100 };
        let mut frame = vec![0u8; total];
        frame[0] = if big { 0x88 } else { 0x99 };
        frame[1] = if big { 0xa5 } else { 0x66 };
        let n = resp.len().min(total - 4);
        frame[2] = (n >> 8) as u8;
        frame[3] = n as u8;
        frame[4..4 + n].copy_from_slice(&resp[..n]);
        log_line(&format!("EMU reply {}", describe_frame("IN ", 0x81, &frame)));
        self.in_queue.extend(frame);
    }
}

// ---------------------------------------------------------------------------
// Exported libusb-0.1 API
// ---------------------------------------------------------------------------

pub type usb_dev_handle = c_void;

#[no_mangle]
pub extern "C" fn usb_init() {
    log_line(&format!("usb_init mode={}", if mode() == Mode::Emulate { "emulate" } else { "mitm" }));
    if mode() == Mode::Mitm {
        fwd!("usb_init", fn() -> (),)
    } else {
        let _ = emu();
    }
}

#[no_mangle]
pub extern "C" fn usb_set_debug(level: c_int) {
    if mode() == Mode::Mitm {
        fwd!("usb_set_debug", fn(c_int) -> (), level)
    }
}

#[no_mangle]
pub extern "C" fn usb_find_busses() -> c_int {
    if mode() == Mode::Mitm { fwd!("usb_find_busses", fn() -> c_int,) } else { 1 }
}

#[no_mangle]
pub extern "C" fn usb_find_devices() -> c_int {
    if mode() == Mode::Mitm { fwd!("usb_find_devices", fn() -> c_int,) } else { 1 }
}

#[no_mangle]
pub extern "C" fn usb_get_busses() -> *mut usb_bus {
    if mode() == Mode::Mitm {
        let p: *mut usb_bus = {
            let s = sym("usb_get_busses");
            if s.is_null() {
                std::ptr::null_mut()
            } else {
                let f: unsafe extern "C" fn() -> *mut usb_bus = unsafe { std::mem::transmute(s) };
                unsafe { f() }
            }
        };
        // Log every device seen so the capture records VID/PID/bcdDevice.
        let mut b = p;
        while !b.is_null() {
            let mut d = unsafe { (*b).devices };
            while !d.is_null() {
                let dd = unsafe { (*d).descriptor };
                if dd.idVendor == 0x1357 {
                    log_line(&format!(
                        "device {}:{} {:04x}:{:04x} bcd={:04x}",
                        unsafe { CStr::from_ptr((*b).dirname.as_ptr()) }.to_string_lossy(),
                        unsafe { CStr::from_ptr((*d).filename.as_ptr()) }.to_string_lossy(),
                        { dd.idVendor }, { dd.idProduct }, { dd.bcdDevice }
                    ));
                }
                d = unsafe { (*d).next };
            }
            b = unsafe { (*b).next };
        }
        p
    } else {
        emu().lock().unwrap().bus
    }
}

#[no_mangle]
pub extern "C" fn usb_open(dev: *mut usb_device) -> *mut usb_dev_handle {
    if mode() == Mode::Mitm {
        let h: *mut usb_dev_handle = fwd!("usb_open", fn(*mut usb_device) -> *mut usb_dev_handle, dev);
        let dd = unsafe { (*dev).descriptor };
        log_line(&format!("usb_open {:04x}:{:04x} -> {:p}", { dd.idVendor }, { dd.idProduct }, h));
        h
    } else {
        log_line("usb_open (emulated)");
        emu().lock().unwrap().dev as *mut usb_dev_handle
    }
}

#[no_mangle]
pub extern "C" fn usb_close(h: *mut usb_dev_handle) -> c_int {
    log_line("usb_close");
    if mode() == Mode::Mitm { fwd!("usb_close", fn(*mut usb_dev_handle) -> c_int, h) } else { 0 }
}

#[no_mangle]
pub extern "C" fn usb_device(h: *mut usb_dev_handle) -> *mut usb_device {
    if mode() == Mode::Mitm {
        fwd!("usb_device", fn(*mut usb_dev_handle) -> *mut usb_device, h)
    } else {
        emu().lock().unwrap().dev
    }
}

macro_rules! simple_int {
    ($name:ident, $label:literal) => {
        #[no_mangle]
        pub extern "C" fn $name(h: *mut usb_dev_handle, v: c_int) -> c_int {
            let rc = if mode() == Mode::Mitm {
                fwd!($label, fn(*mut usb_dev_handle, c_int) -> c_int, h, v)
            } else {
                0
            };
            log_line(&format!("{}({v:#x}) = {rc}", $label));
            rc
        }
    };
}
simple_int!(usb_set_configuration, "usb_set_configuration");
simple_int!(usb_claim_interface, "usb_claim_interface");
simple_int!(usb_release_interface, "usb_release_interface");
simple_int!(usb_set_altinterface, "usb_set_altinterface");
simple_int!(usb_detach_kernel_driver_np, "usb_detach_kernel_driver_np");

macro_rules! simple_uint {
    ($name:ident, $label:literal) => {
        #[no_mangle]
        pub extern "C" fn $name(h: *mut usb_dev_handle, v: c_uint) -> c_int {
            let rc = if mode() == Mode::Mitm {
                fwd!($label, fn(*mut usb_dev_handle, c_uint) -> c_int, h, v)
            } else {
                0
            };
            log_line(&format!("{}({v:#x}) = {rc}", $label));
            rc
        }
    };
}
simple_uint!(usb_clear_halt, "usb_clear_halt");
simple_uint!(usb_resetep, "usb_resetep");

#[no_mangle]
pub extern "C" fn usb_reset(h: *mut usb_dev_handle) -> c_int {
    log_line("usb_reset");
    if mode() == Mode::Mitm { fwd!("usb_reset", fn(*mut usb_dev_handle) -> c_int, h) } else { 0 }
}

/// See `PEUSB_STALL_RELEASE` in the module docs. Called before the bytes are
/// written, so a stalled `0F 65 7C` has not reached the probe yet.
fn stall_reset_release(data: &[u8]) {
    let Ok(gate) = std::env::var("PEUSB_STALL_RELEASE") else {
        return;
    };
    if gate.is_empty() || data.len() < 7 || data[0] != 0xAA || data[1] != 0x55 {
        return;
    }
    if data[4] != 0x0F || data[5] != 0x65 {
        return;
    }
    use std::sync::atomic::{AtomicBool, Ordering};
    static ARMED: AtomicBool = AtomicBool::new(false);
    static DID_STALL: AtomicBool = AtomicBool::new(false);
    match data[6] {
        0x74 => ARMED.store(true, Ordering::SeqCst),
        0x7C if ARMED.swap(false, Ordering::SeqCst) && !DID_STALL.swap(true, Ordering::SeqCst) => {
            log_line(&format!("STALL reset-release until {gate} exists"));
            let start = Instant::now();
            let path = std::path::Path::new(&gate);
            loop {
                if path.exists() {
                    log_line("STALL gate open, forwarding reset release");
                    break;
                }
                if start.elapsed() > std::time::Duration::from_secs(900) {
                    log_line("STALL timed out after 900s, forwarding reset release");
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        _ => {}
    }
}

fn do_write(label: &str, h: *mut usb_dev_handle, ep: c_int, bytes: *const c_char, size: c_int, timeout: c_int) -> c_int {
    let data = if bytes.is_null() || size <= 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(bytes as *const u8, size as usize) }
    };
    if mode() == Mode::Mitm {
        stall_reset_release(data);
    }
    let rc = if mode() == Mode::Mitm {
        let s = sym(label);
        if s.is_null() {
            -1
        } else {
            let f: unsafe extern "C" fn(*mut usb_dev_handle, c_int, *const c_char, c_int, c_int) -> c_int =
                unsafe { std::mem::transmute(s) };
            unsafe { f(h, ep, bytes, size, timeout) }
        }
    } else {
        emu().lock().unwrap().out(data);
        size
    };
    log_line(&format!("{} rc={rc} to={timeout}", describe_frame("OUT", ep, data)));
    rc
}

fn do_read(label: &str, h: *mut usb_dev_handle, ep: c_int, bytes: *mut c_char, size: c_int, timeout: c_int) -> c_int {
    let rc = if mode() == Mode::Mitm {
        let s = sym(label);
        if s.is_null() {
            -1
        } else {
            let f: unsafe extern "C" fn(*mut usb_dev_handle, c_int, *mut c_char, c_int, c_int) -> c_int =
                unsafe { std::mem::transmute(s) };
            unsafe { f(h, ep, bytes, size, timeout) }
        }
    } else {
        let mut e = emu().lock().unwrap();
        let n = (size.max(0) as usize).min(e.in_queue.len());
        for i in 0..n {
            unsafe { *bytes.add(i) = e.in_queue.pop_front().unwrap() as c_char };
        }
        if n == 0 { -110 } else { n as c_int }
    };
    if rc > 0 {
        let data = unsafe { std::slice::from_raw_parts(bytes as *const u8, rc as usize) };
        log_line(&format!("{} rc={rc} to={timeout}", describe_frame("IN ", ep, data)));
    } else {
        log_line(&format!("IN  ep={:02x} req={size} rc={rc} to={timeout}", ep as u8));
    }
    rc
}

#[no_mangle]
pub extern "C" fn usb_bulk_write(h: *mut usb_dev_handle, ep: c_int, bytes: *const c_char, size: c_int, timeout: c_int) -> c_int {
    do_write("usb_bulk_write", h, ep, bytes, size, timeout)
}

#[no_mangle]
pub extern "C" fn usb_interrupt_write(h: *mut usb_dev_handle, ep: c_int, bytes: *const c_char, size: c_int, timeout: c_int) -> c_int {
    do_write("usb_interrupt_write", h, ep, bytes, size, timeout)
}

#[no_mangle]
pub extern "C" fn usb_bulk_read(h: *mut usb_dev_handle, ep: c_int, bytes: *mut c_char, size: c_int, timeout: c_int) -> c_int {
    do_read("usb_bulk_read", h, ep, bytes, size, timeout)
}

#[no_mangle]
pub extern "C" fn usb_interrupt_read(h: *mut usb_dev_handle, ep: c_int, bytes: *mut c_char, size: c_int, timeout: c_int) -> c_int {
    do_read("usb_interrupt_read", h, ep, bytes, size, timeout)
}

#[no_mangle]
pub extern "C" fn usb_control_msg(
    h: *mut usb_dev_handle, rt: c_int, req: c_int, val: c_int, idx: c_int,
    bytes: *mut c_char, size: c_int, timeout: c_int,
) -> c_int {
    let rc = if mode() == Mode::Mitm {
        fwd!("usb_control_msg",
            fn(*mut usb_dev_handle, c_int, c_int, c_int, c_int, *mut c_char, c_int, c_int) -> c_int,
            h, rt, req, val, idx, bytes, size, timeout)
    } else {
        0
    };
    let shown = if rc > 0 && !bytes.is_null() {
        hex(unsafe { std::slice::from_raw_parts(bytes as *const u8, rc as usize) })
    } else {
        String::new()
    };
    log_line(&format!(
        "CTRL rt={rt:#04x} req={req:#04x} val={val:#06x} idx={idx:#06x} len={size} rc={rc} : {shown}"
    ));
    rc
}

fn emu_string(index: c_int) -> Option<String> {
    let e = emu().lock().unwrap();
    match index {
        1..=3 => Some(e.strings[(index - 1) as usize].clone()),
        _ => None,
    }
}

#[no_mangle]
pub extern "C" fn usb_get_string_simple(h: *mut usb_dev_handle, index: c_int, buf: *mut c_char, buflen: size_t) -> c_int {
    let rc = if mode() == Mode::Mitm {
        fwd!("usb_get_string_simple", fn(*mut usb_dev_handle, c_int, *mut c_char, size_t) -> c_int, h, index, buf, buflen)
    } else if let Some(s) = emu_string(index) {
        let n = s.len().min(buflen.saturating_sub(1));
        unsafe {
            std::ptr::copy_nonoverlapping(s.as_ptr() as *const c_char, buf, n);
            *buf.add(n) = 0;
        }
        n as c_int
    } else {
        -1
    };
    let s = if rc > 0 { unsafe { CStr::from_ptr(buf) }.to_string_lossy().into_owned() } else { String::new() };
    log_line(&format!("usb_get_string_simple({index}) = {rc} '{s}'"));
    rc
}

#[no_mangle]
pub extern "C" fn usb_get_string(h: *mut usb_dev_handle, index: c_int, langid: c_int, buf: *mut c_char, buflen: size_t) -> c_int {
    let rc = if mode() == Mode::Mitm {
        fwd!("usb_get_string", fn(*mut usb_dev_handle, c_int, c_int, *mut c_char, size_t) -> c_int, h, index, langid, buf, buflen)
    } else if let Some(s) = emu_string(index) {
        // Build a UTF-16LE string descriptor.
        let mut d = vec![0u8, 3u8];
        for c in s.encode_utf16() {
            d.extend_from_slice(&c.to_le_bytes());
        }
        d[0] = d.len() as u8;
        let n = d.len().min(buflen);
        unsafe { std::ptr::copy_nonoverlapping(d.as_ptr() as *const c_char, buf, n) };
        n as c_int
    } else {
        -1
    };
    log_line(&format!("usb_get_string({index},{langid:#x}) = {rc}"));
    rc
}

#[no_mangle]
pub extern "C" fn usb_get_descriptor(h: *mut usb_dev_handle, ty: u8, index: u8, buf: *mut c_void, size: c_int) -> c_int {
    let rc = if mode() == Mode::Mitm {
        fwd!("usb_get_descriptor", fn(*mut usb_dev_handle, u8, u8, *mut c_void, c_int) -> c_int, h, ty, index, buf, size)
    } else {
        -1
    };
    log_line(&format!("usb_get_descriptor(type={ty},idx={index}) = {rc}"));
    rc
}

#[no_mangle]
pub extern "C" fn usb_get_descriptor_by_endpoint(h: *mut usb_dev_handle, ep: c_int, ty: u8, index: u8, buf: *mut c_void, size: c_int) -> c_int {
    let rc = if mode() == Mode::Mitm {
        fwd!("usb_get_descriptor_by_endpoint", fn(*mut usb_dev_handle, c_int, u8, u8, *mut c_void, c_int) -> c_int, h, ep, ty, index, buf, size)
    } else {
        -1
    };
    log_line(&format!("usb_get_descriptor_by_endpoint(ep={ep:#x},type={ty},idx={index}) = {rc}"));
    rc
}

#[no_mangle]
pub extern "C" fn usb_get_driver_np(h: *mut usb_dev_handle, iface: c_int, name: *mut c_char, namelen: c_uint) -> c_int {
    if mode() == Mode::Mitm {
        fwd!("usb_get_driver_np", fn(*mut usb_dev_handle, c_int, *mut c_char, c_uint) -> c_int, h, iface, name, namelen)
    } else {
        -61 // -ENODATA: no kernel driver bound
    }
}

#[no_mangle]
pub extern "C" fn usb_strerror() -> *const c_char {
    if mode() == Mode::Mitm {
        let s = sym("usb_strerror");
        if !s.is_null() {
            let f: unsafe extern "C" fn() -> *const c_char = unsafe { std::mem::transmute(s) };
            return unsafe { f() };
        }
    }
    c"emulated".as_ptr()
}
