// SPDX-License-Identifier: GPL-3.0-or-later

//! ASUS USB/I2C HID devices and the extras some of them stand for.
//!
//! Besides the keyboard's lighting controller ([`crate::aura`]) some models
//! carry an AniMe Matrix display or a Slash light bar on the lid. Those are
//! only detected and named here so that the status and the hardware report
//! can say that they exist: there is no control for them yet.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::aura::{self, ReportInfo, ASUS_VENDOR, HIDRAW_CLASS};
use crate::sysfs::SysFs;

pub const DMI_BOARD_NAME: &str = "/sys/class/dmi/id/board_name";
/// USB product ID of the AniMe Matrix display controller. The first Slash
/// light bars (GA403) answer under the same ID.
const PRODUCT_ANIME: u16 = 0x193b;
/// Boards whose Slash light bar has a controller of its own.
const SLASH_BOARDS_OWN_DEVICE: &[&str] = &["GA403"];
/// Boards whose Slash light bar is driven by the keyboard's controller.
const SLASH_BOARDS_ON_KEYBOARD: &[&str] = &["GA605", "GU605"];

/// A HID device as far as `/sys/class/hidraw` describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidDevice {
    /// Name of the hidraw node (`hidraw0`).
    pub node: String,
    pub vendor: u16,
    pub product: u16,
    pub name: Option<String>,
    /// Reports from the device's descriptor, per usage page.
    pub reports: Vec<ReportInfo>,
}

impl HidDevice {
    /// `0b05:19b6`
    pub fn id(&self) -> String {
        format!("{:04x}:{:04x}", self.vendor, self.product)
    }

    /// Whether the device declares `report_id` on the ASUS vendor page.
    pub fn has_vendor_report(&self, report_id: u8) -> bool {
        self.reports
            .iter()
            .any(|r| r.id == report_id && r.usage_page == aura::USAGE_PAGE)
    }
}

/// Every HID device with a hidraw node, in node order.
pub fn hid_devices(fs: &SysFs) -> Vec<HidDevice> {
    let mut nodes: Vec<String> = fs
        .list_dir(HIDRAW_CLASS)
        .unwrap_or_default()
        .into_iter()
        .filter(|n| n.starts_with("hidraw"))
        .collect();
    // hidraw2 before hidraw10.
    nodes.sort_by_key(|n| (n.len(), n.clone()));
    nodes
        .into_iter()
        .filter_map(|node| {
            let dir = format!("{HIDRAW_CLASS}/{node}/device");
            let (vendor, product, name) =
                aura::parse_uevent(&fs.read_opt(&format!("{dir}/uevent"))?)?;
            let reports = fs
                .read_bytes(&format!("{dir}/report_descriptor"))
                .map(|d| aura::reports(&d))
                .unwrap_or_default();
            Some(HidDevice {
                node,
                vendor: u16::try_from(vendor).ok()?,
                product: u16::try_from(product).ok()?,
                name,
                reports,
            })
        })
        .collect()
}

/// The ASUS devices among them.
pub fn asus_hid_devices(fs: &SysFs) -> Vec<HidDevice> {
    hid_devices(fs)
        .into_iter()
        .filter(|d| d.vendor == ASUS_VENDOR)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessoryKind {
    /// The LED matrix on the lid of some Zephyrus models.
    AnimeMatrix,
    /// The diagonal light bar on the lid of the 2024 and later Zephyrus.
    Slash,
}

impl AccessoryKind {
    pub fn label(self) -> &'static str {
        match self {
            AccessoryKind::AnimeMatrix => "AniMe Matrix display",
            AccessoryKind::Slash => "Slash lighting",
        }
    }
}

/// Hardware that was recognised but cannot be controlled yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accessory {
    pub kind: AccessoryKind,
    /// The device behind it (`0b05:193b on hidraw2`).
    pub device: String,
}

impl fmt::Display for Accessory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}): not supported yet",
            self.kind.label(),
            self.device
        )
    }
}

/// DMI board name (`GU605CR`), without anything that identifies the unit.
pub fn board_name(fs: &SysFs) -> Option<String> {
    fs.read_opt(DMI_BOARD_NAME).filter(|b| !b.is_empty())
}

fn board_is(board: Option<&str>, prefixes: &[&str]) -> bool {
    board.is_some_and(|b| {
        prefixes
            .iter()
            .any(|p| b.to_ascii_uppercase().starts_with(p))
    })
}

/// AniMe Matrix and Slash hardware of this machine.
///
/// The USB IDs alone do not tell the two apart, and the newer Slash bars
/// have no device of their own, so the DMI board name decides.
pub fn accessories(fs: &SysFs) -> Vec<Accessory> {
    let board = board_name(fs);
    let board = board.as_deref();
    let mut found = Vec::new();
    for device in asus_hid_devices(fs) {
        let kind = if device.product == PRODUCT_ANIME {
            if board_is(board, SLASH_BOARDS_OWN_DEVICE) {
                AccessoryKind::Slash
            } else {
                AccessoryKind::AnimeMatrix
            }
        } else if board_is(board, SLASH_BOARDS_ON_KEYBOARD)
            && device.has_vendor_report(aura::REPORT_ID)
        {
            AccessoryKind::Slash
        } else {
            continue;
        };
        if found.iter().any(|a: &Accessory| a.kind == kind) {
            continue;
        }
        found.push(Accessory {
            kind,
            device: format!("{} on {}", device.id(), device.node),
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeMachine, FakeModel};

    fn machine(model: FakeModel) -> (tempfile::TempDir, SysFs) {
        let dir = tempfile::tempdir().unwrap();
        let machine = FakeMachine::create_model(dir.path(), model).unwrap();
        let fs = machine.fs();
        (dir, fs)
    }

    #[test]
    fn hid_devices_are_listed_with_their_reports() {
        let (_dir, fs) = machine(FakeModel::ZephyrusG16);
        let all = hid_devices(&fs);
        assert_eq!(all.len(), 2);
        let asus = asus_hid_devices(&fs);
        assert_eq!(asus.len(), 1);
        let keyboard = &asus[0];
        assert_eq!(keyboard.id(), "0b05:19b6");
        assert_eq!(keyboard.node, "hidraw0");
        assert!(keyboard.has_vendor_report(0x5d));
        assert!(keyboard.has_vendor_report(0x5a));
        assert!(!keyboard.has_vendor_report(0x5e));
        let lighting = keyboard
            .reports
            .iter()
            .find(|r| r.id == 0x5d && r.usage_page == 0xff31)
            .unwrap();
        assert_eq!(lighting.sizes.feature, 127);
    }

    #[test]
    fn the_anime_matrix_is_recognised_by_its_usb_id() {
        let (_dir, fs) = machine(FakeModel::ZephyrusG14);
        let found = accessories(&fs);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, AccessoryKind::AnimeMatrix);
        assert_eq!(found[0].device, "0b05:193b on hidraw2");
        assert_eq!(
            found[0].to_string(),
            "AniMe Matrix display (0b05:193b on hidraw2): not supported yet"
        );
    }

    #[test]
    fn slash_lighting_is_recognised_by_board_and_device() {
        // The G16 drives it through the keyboard's controller.
        let (_dir, fs) = machine(FakeModel::ZephyrusG16);
        let found = accessories(&fs);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, AccessoryKind::Slash);
        assert_eq!(found[0].device, "0b05:19b6 on hidraw0");

        // A GA403 has a device of its own under the AniMe ID.
        let dir = tempfile::tempdir().unwrap();
        let machine = FakeMachine::create_model(dir.path(), FakeModel::ZephyrusG14).unwrap();
        machine.set(DMI_BOARD_NAME, "GA403UV\n");
        let found = accessories(&machine.fs());
        assert_eq!(found[0].kind, AccessoryKind::Slash);
        assert_eq!(found[0].device, "0b05:193b on hidraw2");
    }

    #[test]
    fn other_models_have_no_accessories() {
        for model in [
            FakeModel::StrixScar,
            FakeModel::TufA15,
            FakeModel::Zenbook14,
        ] {
            let (_dir, fs) = machine(model);
            assert!(accessories(&fs).is_empty(), "{model}");
        }
        // The Zenbook's hotkey device is an ASUS HID device, but not a
        // lighting controller.
        let (_dir, fs) = machine(FakeModel::Zenbook14);
        let asus = asus_hid_devices(&fs);
        assert_eq!(asus.len(), 1);
        assert!(asus[0].has_vendor_report(0x5a) && !asus[0].has_vendor_report(0x5d));
        assert!(crate::aura::AuraDevice::discover(&fs).is_none());
    }
}
