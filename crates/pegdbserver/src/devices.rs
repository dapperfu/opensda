//! Device table: core description and flash/RAM map per supported MCU.
//!
//! Memory maps mirror P&E's `memory_mpc57xx.xml` files so GDB sees the same
//! flash regions (and therefore issues vFlash* packets for the same ranges).

use std::fmt::Write as _;

/// Kind of a memory region as reported in the GDB memory map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    Ram,
    /// Flash with the given erase block size (bytes).
    Flash { block: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub start: u32,
    pub len: u32,
    pub kind: RegionKind,
}

impl Region {
    pub fn contains(&self, addr: u32) -> bool {
        addr >= self.start && (addr - self.start) < self.len
    }
}

const fn ram(start: u32, len: u32) -> Region {
    Region { start, len, kind: RegionKind::Ram }
}
const fn flash(start: u32, len: u32) -> Region {
    Region { start, len, kind: RegionKind::Flash { block: 0x800 } }
}

#[derive(Debug)]
pub struct Device {
    /// Canonical name as accepted by `-device=`.
    pub name: &'static str,
    /// GDB target description XML of the debugged core.
    pub target_xml: &'static str,
    /// Number of cores selectable with `-corenum` / `monitor selectcore`.
    pub cores: u32,
    pub regions: &'static [Region],
    /// False for stub entries whose maps exist but are untested on hardware.
    pub verified: bool,
}

const XML_Z4251N3: &str = include_str!("gdb/e200z4251n3.xml");
const XML_Z4204N3: &str = include_str!("gdb/e200z4204n3.xml");

pub static DEVICES: &[Device] = &[
    Device {
        name: "MPC5744P",
        target_xml: XML_Z4251N3,
        cores: 1,
        regions: &[
            ram(0x0, 0x40_0000),
            ram(0x40_4000, 0x3f_c000),
            ram(0x81_4000, 0x78_4000),
            ram(0x120_0000, 0xfee0_0000),
            flash(0x40_0000, 0x4000),
            flash(0x80_0000, 0x1_4000),
            flash(0xf9_8000, 0x26_8000),
        ],
        verified: true,
    },
    Device {
        name: "MPC5748G",
        target_xml: XML_Z4204N3,
        cores: 3,
        regions: &[
            ram(0x0, 0x40_0000),
            ram(0x40_8000, 0x20_8000),
            ram(0x63_0000, 0x95_0000),
            ram(0xf8_8000, 0x4000),
            ram(0x158_0000, 0xfea8_0000),
            flash(0x40_0000, 0x8000),
            flash(0x61_0000, 0x2_0000),
            flash(0xf8_0000, 0x8000),
            flash(0xf8_c000, 0x5f_4000),
        ],
        verified: false,
    },
    Device {
        name: "MPC5746C",
        target_xml: XML_Z4204N3,
        cores: 2,
        regions: &[
            ram(0x0, 0x40_0000),
            ram(0x40_8000, 0x20_8000),
            ram(0x63_0000, 0x95_0000),
            ram(0xf8_8000, 0x4000),
            ram(0xfb_0000, 0x1_0000),
            ram(0x128_0000, 0xfed8_0000),
            flash(0x40_0000, 0x8000),
            flash(0x61_0000, 0x2_0000),
            flash(0xf8_0000, 0x8000),
            flash(0xf8_c000, 0x2_4000),
            flash(0xfc_0000, 0x2c_0000),
        ],
        verified: false,
    },
];

/// Look up a device by `-device=` value. Case-insensitive; accepts vendor
/// prefixes and suffixes such as `NXP_MPC5744P` or `MPC5744P_2M`.
pub fn find(name: &str) -> Option<&'static Device> {
    let n = name.to_ascii_uppercase();
    DEVICES
        .iter()
        .find(|d| n == d.name)
        .or_else(|| DEVICES.iter().find(|d| n.contains(d.name)))
}

impl Device {
    pub fn flash_region(&self, addr: u32) -> Option<&Region> {
        self.regions
            .iter()
            .find(|r| matches!(r.kind, RegionKind::Flash { .. }) && r.contains(addr))
    }

    /// GDB `memory-map` XML (qXfer:memory-map:read).
    pub fn memory_map_xml(&self) -> String {
        let mut s = String::from(
            "<?xml version=\"1.0\"?>\n<!DOCTYPE memory-map PUBLIC \"+//IDN gnu.org//DTD GDB Memory Map V1.0//EN\" \"http://sourceware.org/gdb/gdb-memory-map.dtd\">\n<memory-map>\n",
        );
        for r in self.regions {
            match r.kind {
                RegionKind::Ram => {
                    let _ = writeln!(s, "<memory type=\"ram\" start=\"{:#x}\" length=\"{:#x}\"/>", r.start, r.len);
                }
                RegionKind::Flash { block } => {
                    let _ = writeln!(
                        s,
                        "<memory type=\"flash\" start=\"{:#x}\" length=\"{:#x}\"><property name=\"blocksize\">{:#x}</property></memory>",
                        r.start, r.len, block
                    );
                }
            }
        }
        s.push_str("</memory-map>\n");
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup() {
        assert_eq!(find("mpc5744p").unwrap().name, "MPC5744P");
        assert_eq!(find("NXP_MPC5748G").unwrap().name, "MPC5748G");
        assert!(find("MK64F").is_none());
    }

    #[test]
    fn map() {
        let d = find("MPC5744P").unwrap();
        assert!(d.flash_region(0xfa_0000).is_some());
        assert!(d.flash_region(0x4000_0000).is_none());
        let x = d.memory_map_xml();
        assert!(x.contains("start=\"0xf98000\" length=\"0x268000\""));
    }
}
