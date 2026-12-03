//! Probe-independent JTAG abstraction.
//!
//! A [`JtagProbe`] performs whole IR or DR scans. Every scan starts and ends in
//! Run-Test/Idle. Bit vectors are packed LSB first: bit `i` lives in
//! `bytes[i / 8] >> (i % 8)` and bit 0 is the first bit shifted onto TDI (and
//! the first bit captured from TDO).

use std::fmt;

/// Errors raised by probes and by the targets driven over them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JtagError {
    /// Transport failure (USB, OS error, ...).
    Io(String),
    /// A poll loop gave up waiting for the named condition.
    Timeout(&'static str),
    /// The probe or target answered something unexpected.
    Protocol(String),
    /// The operation needs the core halted in debug mode.
    NotHalted,
    /// Target-side failure (flash error, bus error, bad argument).
    Target(String),
}

impl fmt::Display for JtagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JtagError::Io(s) => write!(f, "I/O error: {s}"),
            JtagError::Timeout(s) => write!(f, "timed out waiting for {s}"),
            JtagError::Protocol(s) => write!(f, "protocol error: {s}"),
            JtagError::NotHalted => write!(f, "core is not halted"),
            JtagError::Target(s) => write!(f, "target error: {s}"),
        }
    }
}

impl std::error::Error for JtagError {}

impl From<std::io::Error> for JtagError {
    fn from(e: std::io::Error) -> Self {
        JtagError::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, JtagError>;

/// LSB-first packed bit vector of explicit length.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Bits {
    pub data: Vec<u8>,
    pub len: usize,
}

impl Bits {
    pub fn zeros(len: usize) -> Self {
        Bits { data: vec![0; len.div_ceil(8)], len }
    }

    pub fn from_bytes(data: &[u8], len: usize) -> Self {
        let mut b = Bits::zeros(len);
        let n = b.data.len().min(data.len());
        b.data[..n].copy_from_slice(&data[..n]);
        b.mask_tail();
        b
    }

    /// `len` low bits of `v` (len <= 64).
    pub fn from_u64(v: u64, len: usize) -> Self {
        let mut b = Bits::zeros(len);
        b.set_field(0, len.min(64), v);
        b
    }

    /// Concatenate 32-bit words: `words[0]` occupies bits 0..32.
    pub fn from_words(words: &[u32]) -> Self {
        let mut b = Bits::zeros(words.len() * 32);
        for (i, w) in words.iter().enumerate() {
            b.set_field(i * 32, 32, *w as u64);
        }
        b
    }

    pub fn get(&self, i: usize) -> bool {
        i < self.len && (self.data[i / 8] >> (i % 8)) & 1 != 0
    }

    pub fn set(&mut self, i: usize, v: bool) {
        assert!(i < self.len, "bit {i} out of range {}", self.len);
        if v {
            self.data[i / 8] |= 1 << (i % 8);
        } else {
            self.data[i / 8] &= !(1 << (i % 8));
        }
    }

    /// Read `n` (<= 64) bits starting at `start`; bit `start` becomes bit 0.
    pub fn field(&self, start: usize, n: usize) -> u64 {
        assert!(n <= 64);
        (0..n).fold(0u64, |acc, i| acc | ((self.get(start + i) as u64) << i))
    }

    pub fn set_field(&mut self, start: usize, n: usize, v: u64) {
        assert!(n <= 64);
        for i in 0..n {
            self.set(start + i, (v >> i) & 1 != 0);
        }
    }

    pub fn to_u64(&self) -> u64 {
        self.field(0, self.len.min(64))
    }

    /// 32-bit word `idx` (bits `idx*32 .. idx*32+32`).
    pub fn word(&self, idx: usize) -> u32 {
        self.field(idx * 32, 32) as u32
    }

    fn mask_tail(&mut self) {
        if self.len % 8 != 0 {
            if let Some(last) = self.data.last_mut() {
                *last &= (1u8 << (self.len % 8)) - 1;
            }
        }
    }
}

/// A JTAG adapter.
pub trait JtagProbe {
    /// Drive TMS high for >= 5 clocks (Test-Logic-Reset), then go to Run-Test/Idle.
    fn tms_reset(&mut self) -> Result<()>;
    /// Shift `len` bits of `bits` through IR; returns the `len` captured bits.
    fn shift_ir(&mut self, bits: &[u8], len: usize) -> Result<Vec<u8>>;
    /// Shift `len` bits of `bits` through DR; returns the `len` captured bits.
    fn shift_dr(&mut self, bits: &[u8], len: usize) -> Result<Vec<u8>>;
    /// Drive the target reset line (`true` = asserted).
    fn reset_target(&mut self, assert: bool) -> Result<()>;
    /// Request a TCK frequency; returns the frequency actually set.
    fn set_speed_khz(&mut self, khz: u32) -> Result<u32>;
}

impl<P: JtagProbe + ?Sized> JtagProbe for Box<P> {
    fn tms_reset(&mut self) -> Result<()> {
        (**self).tms_reset()
    }
    fn shift_ir(&mut self, bits: &[u8], len: usize) -> Result<Vec<u8>> {
        (**self).shift_ir(bits, len)
    }
    fn shift_dr(&mut self, bits: &[u8], len: usize) -> Result<Vec<u8>> {
        (**self).shift_dr(bits, len)
    }
    fn reset_target(&mut self, assert: bool) -> Result<()> {
        (**self).reset_target(assert)
    }
    fn set_speed_khz(&mut self, khz: u32) -> Result<u32> {
        (**self).set_speed_khz(khz)
    }
}

/// [`Bits`]-typed convenience wrappers for every probe.
pub trait JtagExt: JtagProbe {
    fn scan_ir(&mut self, b: &Bits) -> Result<Bits> {
        let out = self.shift_ir(&b.data, b.len)?;
        Ok(Bits::from_bytes(&out, b.len))
    }
    fn scan_dr(&mut self, b: &Bits) -> Result<Bits> {
        let out = self.shift_dr(&b.data, b.len)?;
        Ok(Bits::from_bytes(&out, b.len))
    }
}

impl<P: JtagProbe + ?Sized> JtagExt for P {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_roundtrip() {
        let b = Bits::from_u64(0x2AB, 10);
        assert_eq!(b.data, vec![0xAB, 0x02]);
        assert_eq!(b.to_u64(), 0x2AB);
        assert!(b.get(0) && !b.get(2) && b.get(9));
        let w = Bits::from_words(&[0xDEAD_BEEF, 0x1234_5678]);
        assert_eq!(w.word(1), 0x1234_5678);
        assert_eq!(w.field(28, 8), 0x8D);
        assert_eq!(Bits::from_bytes(&[0xFF], 3).data, vec![0x07]);
    }
}
