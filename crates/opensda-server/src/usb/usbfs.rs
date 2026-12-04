//! Linux usbfs (`/dev/bus/usb/BBB/DDD`) device handle using raw ioctls.
//!
//! ioctl numbers follow `<linux/usbdevice_fs.h>` and the generic `_IOC`
//! encoding (x86, ARM, RISC-V; not MIPS/PowerPC/SPARC hosts).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use libc::{c_int, c_uint, c_ulong, c_void};

use super::UsbDeviceInfo;

const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, nr: u32, size: usize) -> c_ulong {
    ((dir << 30) | ((size as u32) << 16) | ((b'U' as u32) << 8) | nr) as c_ulong
}

#[repr(C)]
struct BulkTransfer {
    ep: c_uint,
    len: c_uint,
    timeout: c_uint,
    data: *mut c_void,
}

#[repr(C)]
struct UsbIoctl {
    ifno: c_int,
    ioctl_code: c_int,
    data: *mut c_void,
}

pub const USBDEVFS_BULK: c_ulong = ioc(IOC_READ | IOC_WRITE, 2, std::mem::size_of::<BulkTransfer>());
pub const USBDEVFS_IOCTL: c_ulong = ioc(IOC_READ | IOC_WRITE, 18, std::mem::size_of::<UsbIoctl>());
pub const USBDEVFS_CLAIMINTERFACE: c_ulong = ioc(IOC_READ, 15, std::mem::size_of::<c_uint>());
pub const USBDEVFS_RELEASEINTERFACE: c_ulong = ioc(IOC_READ, 16, std::mem::size_of::<c_uint>());
pub const USBDEVFS_RESET: c_ulong = ioc(IOC_NONE, 20, 0);
pub const USBDEVFS_CLEAR_HALT: c_ulong = ioc(IOC_READ, 21, std::mem::size_of::<c_uint>());
pub const USBDEVFS_DISCONNECT: c_ulong = ioc(IOC_NONE, 22, 0);

/// Open usbfs device.
pub struct UsbDevice {
    file: File,
    claimed: Vec<u32>,
}

fn check(r: c_int) -> io::Result<c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

impl UsbDevice {
    pub fn open_path(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(UsbDevice { file, claimed: Vec::new() })
    }

    pub fn open(info: &UsbDeviceInfo) -> io::Result<Self> {
        Self::open_path(&info.devnode())
    }

    /// # Safety
    /// `arg` must match what the kernel expects for `req`.
    unsafe fn ioctl(&self, req: c_ulong, arg: *mut c_void) -> io::Result<c_int> {
        check(libc::ioctl(self.file.as_raw_fd(), req as _, arg))
    }

    /// Detach any kernel driver bound to interface `ifno` (ENODATA = none bound).
    pub fn detach_kernel_driver(&self, ifno: u32) -> io::Result<()> {
        let mut cmd =
            UsbIoctl { ifno: ifno as c_int, ioctl_code: USBDEVFS_DISCONNECT as c_int, data: std::ptr::null_mut() };
        match unsafe { self.ioctl(USBDEVFS_IOCTL, &mut cmd as *mut _ as *mut c_void) } {
            Ok(_) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::ENODATA) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub fn claim_interface(&mut self, ifno: u32) -> io::Result<()> {
        self.detach_kernel_driver(ifno)?;
        let mut n: c_uint = ifno;
        unsafe { self.ioctl(USBDEVFS_CLAIMINTERFACE, &mut n as *mut _ as *mut c_void)? };
        self.claimed.push(ifno);
        Ok(())
    }

    pub fn release_interface(&mut self, ifno: u32) -> io::Result<()> {
        let mut n: c_uint = ifno;
        unsafe { self.ioctl(USBDEVFS_RELEASEINTERFACE, &mut n as *mut _ as *mut c_void)? };
        self.claimed.retain(|&i| i != ifno);
        Ok(())
    }

    fn bulk(&self, ep: u8, data: *mut u8, len: usize, timeout_ms: u32) -> io::Result<usize> {
        let mut x = BulkTransfer {
            ep: ep as c_uint,
            len: len as c_uint,
            timeout: timeout_ms,
            data: data as *mut c_void,
        };
        let n = unsafe { self.ioctl(USBDEVFS_BULK, &mut x as *mut _ as *mut c_void)? };
        Ok(n as usize)
    }

    /// Bulk OUT on endpoint `ep` (e.g. 0x02). Returns bytes written.
    pub fn bulk_write(&self, ep: u8, data: &[u8], timeout_ms: u32) -> io::Result<usize> {
        // The kernel only reads from the buffer for OUT endpoints.
        self.bulk(ep & 0x7F, data.as_ptr() as *mut u8, data.len(), timeout_ms)
    }

    /// Bulk IN on endpoint `ep` (e.g. 0x81). Returns bytes read.
    pub fn bulk_read(&self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        self.bulk(ep | 0x80, buf.as_mut_ptr(), buf.len(), timeout_ms)
    }

    pub fn clear_halt(&self, ep: u8) -> io::Result<()> {
        let mut e: c_uint = ep as c_uint;
        unsafe { self.ioctl(USBDEVFS_CLEAR_HALT, &mut e as *mut _ as *mut c_void).map(drop) }
    }

    pub fn reset(&self) -> io::Result<()> {
        unsafe { self.ioctl(USBDEVFS_RESET, std::ptr::null_mut()).map(drop) }
    }
}

impl Drop for UsbDevice {
    fn drop(&mut self) {
        for ifno in std::mem::take(&mut self.claimed) {
            let mut n: c_uint = ifno;
            let _ = unsafe { self.ioctl(USBDEVFS_RELEASEINTERFACE, &mut n as *mut _ as *mut c_void) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_linux_headers() {
        assert_eq!(USBDEVFS_CLAIMINTERFACE, 0x8004_550F);
        assert_eq!(USBDEVFS_RELEASEINTERFACE, 0x8004_5510);
        assert_eq!(USBDEVFS_RESET, 0x5514);
        assert_eq!(USBDEVFS_DISCONNECT, 0x5516);
        assert_eq!(USBDEVFS_CLEAR_HALT, 0x8004_5515);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(USBDEVFS_BULK, 0xC018_5502);
            assert_eq!(USBDEVFS_IOCTL, 0xC010_5512);
        }
    }

    #[test]
    fn open_missing_node_fails() {
        assert!(UsbDevice::open_path(Path::new("/dev/bus/usb/999/999")).is_err());
    }
}
