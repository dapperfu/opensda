//! Windows USB access: cfgmgr32 enumeration + WinUSB bulk transfers.
//!
//! Windows only lets a program open the probe's debug interface once the
//! `winusb.sys` driver is bound to it; `packaging/windows/install-driver.ps1`
//! does that once per probe. Drivers bound by Zadig work too, because the
//! interface GUID is read from the device's own registry key.

use std::cell::Cell;
use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_HardwareIds, DEVPKEY_Device_Service,
};
use windows_sys::Win32::Devices::Usb::*;
use windows_sys::Win32::Foundation::{
    CloseHandle, DEVPROPKEY, ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Registry::{RegCloseKey, RegQueryValueExW, HKEY, KEY_READ};

use super::PE_VID;

const DRIVER_HINT: &str = "run install-driver.ps1 once to bind the WinUSB driver (in share\\opensda of an installation, packaging\\windows of the source)";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDeviceInfo {
    pub vid: u16,
    pub pid: u16,
    pub product: Option<String>,
    pub serial: Option<String>,
    /// PnP instance id, e.g. `USB\VID_1357&PID_0089\SDA51746E56`.
    pub instance_id: String,
}

impl UsbDeviceInfo {
    /// `bcdDevice`, from the `REV_xxxx` field of the hardware ids.
    pub fn bcd_device(&self) -> u16 {
        locate(&self.instance_id)
            .ok()
            .and_then(|node| property(node, &DEVPKEY_Device_HardwareIds))
            .and_then(|ids| hex_field(&ids, "REV_"))
            .unwrap_or(0)
    }

    /// Name and access hint for "cannot open" messages.
    pub fn open_error(&self, e: &io::Error) -> String {
        format!("{}: {e}", self.instance_id)
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Split a REG_MULTI_SZ-style buffer.
fn multi_sz(buf: &[u16]) -> Vec<String> {
    buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

/// The four hex digits after `tag` in a hardware or instance id.
fn hex_field(id: &str, tag: &str) -> Option<u16> {
    let at = id.find(tag)? + tag.len();
    u16::from_str_radix(id.get(at..at + 4)?, 16).ok()
}

fn cm(r: CONFIGRET, what: &str) -> io::Result<()> {
    if r == CR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::other(format!("{what} failed (CONFIGRET {r:#x})")))
    }
}

fn locate(instance_id: &str) -> io::Result<u32> {
    let id = wide(instance_id);
    let mut node = 0;
    cm(unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) }, "CM_Locate_DevNode")?;
    Ok(node)
}

/// First string of a string or string-list device property.
fn property(node: u32, key: &DEVPROPKEY) -> Option<String> {
    let mut kind = 0;
    let mut buf = [0u16; 1024];
    let mut size = std::mem::size_of_val(&buf) as u32;
    let r = unsafe { CM_Get_DevNode_PropertyW(node, key, &mut kind, buf.as_mut_ptr().cast(), &mut size, 0) };
    if r != CR_SUCCESS {
        return None;
    }
    multi_sz(&buf[..size as usize / 2]).into_iter().next()
}

fn node_id(node: u32) -> io::Result<String> {
    let mut buf = [0u16; 201]; // MAX_DEVICE_ID_LEN + NUL
    cm(unsafe { CM_Get_Device_IDW(node, buf.as_mut_ptr(), buf.len() as u32, 0) }, "CM_Get_Device_ID")?;
    Ok(multi_sz(&buf).into_iter().next().unwrap_or_default())
}

/// A whole USB device's instance id -> its description. Interface nodes
/// (`...&MI_02\...`) give `None`.
fn parse_instance(id: &str) -> Option<UsbDeviceInfo> {
    let up = id.to_ascii_uppercase();
    let mut parts = up.splitn(3, '\\');
    let (bus, ids, _) = (parts.next()?, parts.next()?, parts.next()?);
    if bus != "USB" || ids.contains("&MI_") {
        return None;
    }
    // Windows makes up an id containing '&' for devices without a serial number.
    let serial = id.rsplit('\\').next().filter(|s| !s.contains('&')).map(str::to_string);
    Some(UsbDeviceInfo {
        vid: hex_field(ids, "VID_")?,
        pid: hex_field(ids, "PID_")?,
        product: None,
        serial,
        instance_id: id.to_string(),
    })
}

/// All attached P&E devices (OpenSDA, Multilink, ...).
pub fn find_pe_probes() -> io::Result<Vec<UsbDeviceInfo>> {
    let filter = wide("USB");
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0;
    cm(unsafe { CM_Get_Device_ID_List_SizeW(&mut len, filter.as_ptr(), flags) }, "CM_Get_Device_ID_List_Size")?;
    let mut buf = vec![0u16; len as usize];
    cm(unsafe { CM_Get_Device_ID_ListW(filter.as_ptr(), buf.as_mut_ptr(), len, flags) }, "CM_Get_Device_ID_List")?;
    let mut v: Vec<UsbDeviceInfo> =
        multi_sz(&buf).iter().filter_map(|id| parse_instance(id)).filter(|d| d.vid == PE_VID).collect();
    for d in &mut v {
        d.product = locate(&d.instance_id).ok().and_then(|n| property(n, &DEVPKEY_Device_BusReportedDeviceDesc));
    }
    v.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
    Ok(v)
}

/// The devnode carrying interface `ifno`: a child of a composite device, or
/// the device itself.
fn interface_node(device: u32, ifno: u32) -> io::Result<u32> {
    if property(device, &DEVPKEY_Device_Service).is_none_or(|s| !s.eq_ignore_ascii_case("usbccgp")) {
        return Ok(device);
    }
    let tag = format!("&MI_{ifno:02X}\\");
    let mut node = 0;
    let mut r = unsafe { CM_Get_Child(&mut node, device, 0) };
    while r == CR_SUCCESS {
        if node_id(node)?.to_ascii_uppercase().contains(&tag) {
            return Ok(node);
        }
        let prev = node;
        r = unsafe { CM_Get_Sibling(&mut node, prev, 0) };
    }
    Err(io::Error::new(io::ErrorKind::NotFound, format!("the probe has no USB interface {ifno}")))
}

fn read_reg_strings(key: HKEY, name: &str) -> Vec<String> {
    let name = wide(name);
    let mut buf = [0u16; 512];
    let mut size = std::mem::size_of_val(&buf) as u32;
    let r = unsafe { RegQueryValueExW(key, name.as_ptr(), null(), null_mut(), buf.as_mut_ptr().cast(), &mut size) };
    if r == 0 { multi_sz(&buf[..size as usize / 2]) } else { Vec::new() }
}

/// `DeviceInterfaceGUIDs` from the devnode's hardware key.
fn interface_guids(node: u32) -> Vec<GUID> {
    let mut key: HKEY = null_mut();
    let r = unsafe {
        CM_Open_DevNode_Key(node, KEY_READ, 0, RegDisposition_OpenExisting, &mut key, CM_REGISTRY_HARDWARE)
    };
    if r != CR_SUCCESS {
        return Vec::new();
    }
    let mut v = read_reg_strings(key, "DeviceInterfaceGUIDs");
    v.extend(read_reg_strings(key, "DeviceInterfaceGUID"));
    unsafe { RegCloseKey(key) };
    v.iter().filter_map(|s| parse_guid(s)).collect()
}

fn parse_guid(s: &str) -> Option<GUID> {
    let digits: String = s.trim().trim_matches(['{', '}']).chars().filter(|&c| c != '-').collect();
    (digits.len() == 32).then(|| u128::from_str_radix(&digits, 16).ok().map(GUID::from_u128)).flatten()
}

/// `\\?\usb#vid_1357...` path to open for a WinUSB devnode.
fn interface_path(node: u32) -> io::Result<Option<String>> {
    let id = wide(&node_id(node)?);
    for guid in interface_guids(node) {
        let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
        let mut len = 0;
        cm(
            unsafe { CM_Get_Device_Interface_List_SizeW(&mut len, &guid, id.as_ptr(), flags) },
            "CM_Get_Device_Interface_List_Size",
        )?;
        let mut buf = vec![0u16; len as usize];
        cm(
            unsafe { CM_Get_Device_Interface_ListW(&guid, id.as_ptr(), buf.as_mut_ptr(), len, flags) },
            "CM_Get_Device_Interface_List",
        )?;
        if let Some(p) = multi_sz(&buf).into_iter().next() {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

/// Open WinUSB interface.
struct Pipe {
    file: HANDLE,
    usb: WINUSB_INTERFACE_HANDLE,
    /// Timeouts last set on the OUT and IN pipes.
    timeouts: [Cell<Option<u32>>; 2],
}

// WinUSB handles are not tied to the thread that opened them.
unsafe impl Send for Pipe {}

impl Drop for Pipe {
    fn drop(&mut self) {
        unsafe {
            WinUsb_Free(self.usb);
            CloseHandle(self.file);
        }
    }
}

/// A probe; bulk transfers work once an interface is claimed.
pub struct UsbDevice {
    node: u32,
    pipe: Option<Pipe>,
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl UsbDevice {
    pub fn open(info: &UsbDeviceInfo) -> io::Result<Self> {
        Ok(UsbDevice { node: locate(&info.instance_id)?, pipe: None })
    }

    pub fn claim_interface(&mut self, ifno: u32) -> io::Result<()> {
        let node = interface_node(self.node, ifno)?;
        let service = property(node, &DEVPKEY_Device_Service);
        if !service.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("winusb")) {
            let bound = service.map_or("no driver is bound".to_string(), |s| format!("driver '{s}' is bound, not WinUSB"));
            return Err(io::Error::other(format!("{bound}; {DRIVER_HINT}")));
        }
        let path = interface_path(node)?
            .ok_or_else(|| io::Error::other(format!("WinUSB is bound but exposes no interface; {DRIVER_HINT}")))?;
        let path = wide(&path);
        let file = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if file == INVALID_HANDLE_VALUE {
            let e = io::Error::last_os_error();
            let busy = [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION].map(|c| Some(c as i32)).contains(&e.raw_os_error());
            return Err(if busy { io::Error::other(format!("{e} (is another program using the probe?)")) } else { e });
        }
        let mut usb = null_mut();
        if let Err(e) = check(unsafe { WinUsb_Initialize(file, &mut usb) }) {
            unsafe { CloseHandle(file) };
            return Err(e);
        }
        self.pipe = Some(Pipe { file, usb, timeouts: [Cell::new(None), Cell::new(None)] });
        Ok(())
    }

    fn pipe(&self) -> io::Result<&Pipe> {
        self.pipe.as_ref().ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no USB interface claimed"))
    }

    /// The claimed interface with `ep`'s transfer timeout set.
    fn pipe_with_timeout(&self, ep: u8, timeout_ms: u32) -> io::Result<&Pipe> {
        let p = self.pipe()?;
        let set = &p.timeouts[(ep >> 7) as usize];
        if set.get() != Some(timeout_ms) {
            let value: *const u32 = &timeout_ms;
            check(unsafe { WinUsb_SetPipePolicy(p.usb, ep, PIPE_TRANSFER_TIMEOUT, 4, value.cast::<c_void>()) })?;
            set.set(Some(timeout_ms));
        }
        Ok(p)
    }

    /// Bulk OUT on endpoint `ep` (e.g. 0x02). Returns bytes written.
    pub fn bulk_write(&self, ep: u8, data: &[u8], timeout_ms: u32) -> io::Result<usize> {
        let ep = ep & 0x7F;
        let p = self.pipe_with_timeout(ep, timeout_ms)?;
        let mut n = 0;
        check(unsafe { WinUsb_WritePipe(p.usb, ep, data.as_ptr(), data.len() as u32, &mut n, null()) })?;
        Ok(n as usize)
    }

    /// Bulk IN on endpoint `ep` (e.g. 0x81). Returns bytes read.
    pub fn bulk_read(&self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        let ep = ep | 0x80;
        let p = self.pipe_with_timeout(ep, timeout_ms)?;
        let mut n = 0;
        check(unsafe { WinUsb_ReadPipe(p.usb, ep, buf.as_mut_ptr(), buf.len() as u32, &mut n, null()) })?;
        Ok(n as usize)
    }

    pub fn clear_halt(&self, ep: u8) -> io::Result<()> {
        check(unsafe { WinUsb_ResetPipe(self.pipe()?.usb, ep) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_ids() {
        let d = parse_instance(r"USB\VID_1357&PID_0089\SDA51746E56").unwrap();
        assert_eq!((d.vid, d.pid), (0x1357, 0x0089));
        assert_eq!(d.serial.as_deref(), Some("SDA51746E56"));
        assert_eq!(parse_instance(r"USB\VID_1357&PID_0089\6&2DB7847&0&4").unwrap().serial, None);
        assert_eq!(parse_instance(r"USB\VID_1357&PID_0089&MI_02\7&29BC3B73&0&0002"), None);
        assert_eq!(parse_instance(r"USB\ROOT_HUB30\4&2CF982D8&0&0"), None);
    }

    #[test]
    fn hardware_id_revision() {
        assert_eq!(hex_field(r"USB\VID_1357&PID_0089&REV_0800", "REV_"), Some(0x0800));
        assert_eq!(hex_field(r"USB\VID_1357&PID_0089", "REV_"), None);
    }

    #[test]
    fn guids() {
        let g = parse_guid("{F72FE0D4-CBCB-407d-8814-9ED673D0DD6B}").unwrap();
        assert_eq!((g.data1, g.data2, g.data4[7]), (0xF72FE0D4, 0xCBCB, 0x6B));
        assert!(parse_guid("{F72FE0D4}").is_none());
    }

    #[test]
    fn enumeration_runs() {
        assert!(find_pe_probes().unwrap().iter().all(|d| d.vid == PE_VID));
    }
}
