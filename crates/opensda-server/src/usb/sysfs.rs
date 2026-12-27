//! Linux USB enumeration through sysfs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::PE_VID;

pub const SYSFS_USB_DEVICES: &str = "/sys/bus/usb/devices";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDeviceInfo {
    pub bus: u8,
    pub dev: u8,
    pub vid: u16,
    pub pid: u16,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
    pub sysfs_path: PathBuf,
}

impl UsbDeviceInfo {
    /// `/dev/bus/usb/BBB/DDD`
    pub fn devnode(&self) -> PathBuf {
        PathBuf::from(format!("/dev/bus/usb/{:03}/{:03}", self.bus, self.dev))
    }

    pub fn bcd_device(&self) -> u16 {
        attr(&self.sysfs_path, "bcdDevice").and_then(|s| u16::from_str_radix(&s, 16).ok()).unwrap_or(0)
    }

    /// Name and access hint for "cannot open" messages.
    pub fn open_error(&self, e: &io::Error) -> String {
        format!("{}: {e} (check udev permissions for VID 1357)", self.devnode().display())
    }
}

fn attr(dir: &Path, name: &str) -> Option<String> {
    fs::read_to_string(dir.join(name)).ok().map(|s| s.trim().to_string())
}

fn parse_device(dir: &Path) -> Option<UsbDeviceInfo> {
    Some(UsbDeviceInfo {
        bus: attr(dir, "busnum")?.parse().ok()?,
        dev: attr(dir, "devnum")?.parse().ok()?,
        vid: u16::from_str_radix(&attr(dir, "idVendor")?, 16).ok()?,
        pid: u16::from_str_radix(&attr(dir, "idProduct")?, 16).ok()?,
        manufacturer: attr(dir, "manufacturer"),
        product: attr(dir, "product"),
        serial: attr(dir, "serial"),
        sysfs_path: dir.to_path_buf(),
    })
}

/// Enumerate USB devices below a sysfs `devices` directory. Interface nodes
/// (`1-2:1.0`) are skipped.
pub fn enumerate_in(root: &Path) -> io::Result<Vec<UsbDeviceInfo>> {
    let mut v = Vec::new();
    for e in fs::read_dir(root)? {
        let e = e?;
        if e.file_name().to_string_lossy().contains(':') {
            continue;
        }
        if let Some(d) = parse_device(&e.path()) {
            v.push(d);
        }
    }
    v.sort_by_key(|d| (d.bus, d.dev));
    Ok(v)
}

pub fn enumerate() -> io::Result<Vec<UsbDeviceInfo>> {
    enumerate_in(Path::new(SYSFS_USB_DEVICES))
}

/// All attached P&E devices (OpenSDA, Multilink, ...).
pub fn find_pe_probes() -> io::Result<Vec<UsbDeviceInfo>> {
    Ok(enumerate()?.into_iter().filter(|d| d.vid == PE_VID).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_fake_sysfs() {
        let root = std::env::temp_dir().join(format!("opensda-sysfs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mk = |name: &str, kv: &[(&str, &str)]| {
            let d = root.join(name);
            fs::create_dir_all(&d).unwrap();
            for (k, v) in kv {
                fs::write(d.join(k), format!("{v}\n")).unwrap();
            }
        };
        mk(
            "1-2",
            &[
                ("busnum", "1"),
                ("devnum", "7"),
                ("idVendor", "1357"),
                ("idProduct", "0089"),
                ("product", "OpenSDA"),
            ],
        );
        mk("1-2:1.0", &[("bInterfaceNumber", "00")]);
        mk("usb1", &[("busnum", "1"), ("devnum", "1"), ("idVendor", "1d6b"), ("idProduct", "0002")]);
        let v = enumerate_in(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].vid, PE_VID);
        assert_eq!(v[1].pid, 0x0089);
        assert_eq!(v[1].product.as_deref(), Some("OpenSDA"));
        assert_eq!(v[1].serial, None);
        assert_eq!(v[1].devnode(), PathBuf::from("/dev/bus/usb/001/007"));
    }
}
