//! Pure-Rust USB access: sysfs + usbfs ioctls on Linux, WinUSB on Windows.

pub mod pemicro;

#[cfg(target_os = "linux")]
mod sysfs;
#[cfg(target_os = "linux")]
mod usbfs;
#[cfg(target_os = "linux")]
pub use {
    sysfs::{find_pe_probes, UsbDeviceInfo},
    usbfs::UsbDevice,
};

#[cfg(windows)]
mod winusb;
#[cfg(windows)]
pub use winusb::{find_pe_probes, UsbDevice, UsbDeviceInfo};

/// P&E Microcomputer Systems USB vendor ID.
pub const PE_VID: u16 = 0x1357;
