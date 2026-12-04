//! Target-side debug logic driven over a [`crate::jtag::JtagProbe`].

pub mod c55flash;
pub mod pe;
pub mod e200;
pub mod sim;

use crate::jtag::Result;

/// Byte-addressed target memory (big-endian Power Architecture bus).
pub trait MemAccess {
    fn read_memory(&mut self, addr: u32, buf: &mut [u8]) -> Result<()>;
    fn write_memory(&mut self, addr: u32, data: &[u8]) -> Result<()>;

    fn read_u32(&mut self, addr: u32) -> Result<u32> {
        let mut b = [0u8; 4];
        self.read_memory(addr, &mut b)?;
        Ok(u32::from_be_bytes(b))
    }

    fn write_u32(&mut self, addr: u32, v: u32) -> Result<()> {
        self.write_memory(addr, &v.to_be_bytes())
    }
}
