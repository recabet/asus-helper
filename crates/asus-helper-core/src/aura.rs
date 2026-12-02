// SPDX-License-Identifier: GPL-3.0-or-later

//! ASUS Aura keyboard lighting over USB HID.
//!
//! On recent ROG laptops the keyboard LEDs belong to the keyboard's own
//! controller (an ITE chip on the internal USB bus). The WMI calls behind
//! `kbd_rgb_mode` do nothing there; colour and effect are set with vendor
//! reports that carry report ID 0x5d on usage page 0xff31.
//!
//! The protocol is the one other open implementations speak (asusctl's
//! rog-aura, OpenRGB's Aura Core controller, the kernel's hid-asus for the
//! handshake). A packet is 17 bytes, zero padded to the report length the
//! device declares:
//!
//! ```text
//! handshake   5d b9
//!             5d "ASUS Tech.Inc." 00
//!             5d 05 20 31 00 08
//! effect      5d b3 zone mode R G B speed direction 00 R2 G2 B2
//! set         5d b5
//! apply       5d b4
//! power       5d bd 01 keyboard+logo lightbar lid rear-glow
//! ```
//!
//! Everything that decides which bytes go out is a pure function so that it
//! can be tested without a device.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::fd::AsRawFd;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::keyboard::{KbdRgb, LightingZones, PowerStates, RgbSpeed};
use crate::sysfs::SysFs;

pub const HIDRAW_CLASS: &str = "/sys/class/hidraw";
/// USB vendor ID of ASUSTeK.
pub const ASUS_VENDOR: u16 = 0x0b05;
/// Report ID of the Aura lighting reports.
pub const REPORT_ID: u8 = 0x5d;
/// Vendor usage page the lighting reports are declared on.
pub const USAGE_PAGE: u16 = 0xff31;
/// Length of a lighting packet before padding (report ID included).
pub const PACKET_LEN: usize = 17;
/// Upper bound for a report length taken from a descriptor.
const MAX_REPORT_LEN: usize = 4096;
/// Suffix of the file that tells a simulated device node which report type
/// to refuse (see `write_report`).
pub(crate) const REFUSE_SUFFIX: &str = ".refuse";

pub type Packet = [u8; PACKET_LEN];

const CMD_EFFECT: u8 = 0xb3;
const CMD_APPLY: u8 = 0xb4;
const CMD_SET: u8 = 0xb5;
const CMD_INIT: u8 = 0xb9;
const CMD_POWER: u8 = 0xbd;
/// Zone 0 addresses the whole keyboard.
const ZONE_ALL: u8 = 0x00;

/// How a report is handed to the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    /// `HIDIOCSFEATURE` (a SET_REPORT control transfer of type Feature).
    #[default]
    Feature,
    /// A plain `write(2)` on the hidraw node (an Output report).
    Output,
}

impl Transport {
    pub fn label(self) -> &'static str {
        match self {
            Transport::Feature => "feature",
            Transport::Output => "output",
        }
    }

    /// The alternative report type.
    pub fn other(self) -> Self {
        match self {
            Transport::Feature => Transport::Output,
            Transport::Output => Transport::Feature,
        }
    }
}

// ----------------------------------------------------------------------
// Packets
// ----------------------------------------------------------------------

fn packet(head: &[u8]) -> Packet {
    let mut p = [0u8; PACKET_LEN];
    p[..head.len()].copy_from_slice(head);
    p
}

/// Speed byte of an effect packet.
pub fn speed_code(speed: RgbSpeed) -> u8 {
    match speed {
        RgbSpeed::Slow => 0xe1,
        RgbSpeed::Normal => 0xeb,
        RgbSpeed::Fast => 0xf5,
    }
}

/// The three packets that announce a host to the lighting controller.
pub fn handshake_packets() -> [Packet; 3] {
    let mut ident = [0u8; PACKET_LEN];
    ident[0] = REPORT_ID;
    ident[1..15].copy_from_slice(b"ASUS Tech.Inc.");
    [
        packet(&[REPORT_ID, CMD_INIT]),
        ident,
        packet(&[REPORT_ID, 0x05, 0x20, 0x31, 0x00, 0x08]),
    ]
}

/// The packet that selects an effect for the whole keyboard.
pub fn effect_packet(rgb: &KbdRgb) -> Packet {
    packet(&[
        REPORT_ID,
        CMD_EFFECT,
        ZONE_ALL,
        // The USB controller numbers its effects like the WMI interface.
        rgb.mode.code(),
        rgb.color.r,
        rgb.color.g,
        rgb.color.b,
        speed_code(rgb.speed),
        0x00, // direction
        0x00,
        // second colour (unused: black)
        0x00,
        0x00,
        0x00,
    ])
}

/// Makes the selected effect the current one.
pub fn set_packet() -> Packet {
    packet(&[REPORT_ID, CMD_SET])
}

/// Applies (and stores) the current effect.
pub fn apply_packet() -> Packet {
    packet(&[REPORT_ID, CMD_APPLY])
}

/// Everything needed to show an effect: effect, set, apply.
pub fn effect_sequence(rgb: &KbdRgb) -> [Packet; 3] {
    [effect_packet(rgb), set_packet(), apply_packet()]
}

/// The four flag bytes of the power-state packet: which zone is lit in
/// which power state. This is the layout of the controllers in 2021 and
/// later laptops (USB IDs such as 0b05:19b6, 1a30, 18c6):
///
/// ```text
///        bit  7        6        5        4        3        2        1        0
/// byte 0      shutdown shutdown sleep    sleep    awake    awake    boot     boot
///             keyboard logo     keyboard logo     keyboard logo     keyboard logo
/// byte 1      -        -        -        shutdown sleep    awake    boot     -      lightbar
/// byte 2      -        -        -        -        shutdown sleep    awake    boot   lid
/// byte 3      -        -        -        -        shutdown sleep    awake    boot   rear glow
/// ```
pub fn power_flags(zones: &LightingZones) -> [u8; 4] {
    /// Boot, awake, sleep and shutdown as one bit each, `step` bits apart.
    fn bits(states: PowerStates, first: u8, step: u8) -> u8 {
        [states.boot, states.awake, states.sleep, states.shutdown]
            .into_iter()
            .enumerate()
            .filter(|(_, on)| *on)
            .fold(0, |acc, (i, _)| acc | 1 << (first + step * i as u8))
    }
    [
        bits(zones.logo, 0, 2) | bits(zones.keyboard, 1, 2),
        bits(zones.lightbar, 1, 1),
        bits(zones.lid, 0, 1),
        bits(zones.rear_glow, 0, 1),
    ]
}

/// The packet that sets in which power states each zone is lit.
pub fn power_packet(zones: &LightingZones) -> Packet {
    let [keyboard_logo, lightbar, lid, rear_glow] = power_flags(zones);
    packet(&[
        REPORT_ID,
        CMD_POWER,
        0x01,
        keyboard_logo,
        lightbar,
        lid,
        rear_glow,
    ])
}

/// Zero-pad a packet to the report length of the device.
pub fn pad(packet: &[u8], report_len: usize) -> Vec<u8> {
    let mut report = packet.to_vec();
    if report.len() < report_len {
        report.resize(report_len, 0);
    }
    report
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ----------------------------------------------------------------------
// Report descriptor
// ----------------------------------------------------------------------

/// Sizes in bytes, without the report ID, of the reports declared for one
/// report ID. Zero means the device has no report of that type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReportSizes {
    pub input: usize,
    pub output: usize,
    pub feature: usize,
}

/// One report of a HID report descriptor, as far as it lies on one usage
/// page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportInfo {
    /// Report ID (0 when the device does not use report IDs).
    pub id: u8,
    pub usage_page: u16,
    pub sizes: ReportSizes,
}

/// Every report a HID report descriptor declares, per usage page, in order
/// of first appearance.
pub fn reports(descriptor: &[u8]) -> Vec<ReportInfo> {
    #[derive(Clone, Copy, Default)]
    struct Globals {
        usage_page: u32,
        report_size: u32,
        report_count: u32,
        report_id: u32,
    }
    const INPUT: u8 = 0x8;
    const OUTPUT: u8 = 0x9;
    const FEATURE: u8 = 0xb;

    let mut globals = Globals::default();
    let mut stack: Vec<Globals> = Vec::new();
    // (report ID, usage page, bits per report type: input, output, feature)
    let mut found: Vec<(u32, u32, [u64; 3])> = Vec::new();

    let mut i = 0;
    while i < descriptor.len() {
        let prefix = descriptor[i];
        if prefix == 0xfe {
            // Long item: data size, tag, data.
            let Some(&len) = descriptor.get(i + 1) else {
                break;
            };
            i += 3 + usize::from(len);
            continue;
        }
        let len = match prefix & 0x03 {
            3 => 4,
            n => usize::from(n),
        };
        let Some(data) = descriptor.get(i + 1..i + 1 + len) else {
            break;
        };
        let value = data
            .iter()
            .rev()
            .fold(0u32, |acc, byte| (acc << 8) | u32::from(*byte));
        i += 1 + len;

        let item_type = (prefix >> 2) & 0x03;
        let tag = prefix >> 4;
        match (item_type, tag) {
            // Global items
            (1, 0x0) => globals.usage_page = value,
            (1, 0x7) => globals.report_size = value,
            (1, 0x8) => globals.report_id = value,
            (1, 0x9) => globals.report_count = value,
            (1, 0xa) => stack.push(globals),
            (1, 0xb) => {
                if let Some(saved) = stack.pop() {
                    globals = saved;
                }
            }
            // Main items that add fields to a report
            (0, INPUT | OUTPUT | FEATURE) => {
                let key = (globals.report_id, globals.usage_page);
                let index = found
                    .iter()
                    .position(|(id, page, _)| (*id, *page) == key)
                    .unwrap_or_else(|| {
                        found.push((key.0, key.1, [0; 3]));
                        found.len() - 1
                    });
                let slot = match tag {
                    INPUT => 0,
                    OUTPUT => 1,
                    _ => 2,
                };
                let bits = &mut found[index].2[slot];
                *bits = bits.saturating_add(
                    u64::from(globals.report_size) * u64::from(globals.report_count),
                );
            }
            _ => {}
        }
    }

    let bytes = |bits: u64| usize::try_from(bits.div_ceil(8)).unwrap_or(usize::MAX);
    found
        .into_iter()
        .filter_map(|(id, page, bits)| {
            Some(ReportInfo {
                id: u8::try_from(id).ok()?,
                usage_page: u16::try_from(page).ok()?,
                sizes: ReportSizes {
                    input: bytes(bits[0]),
                    output: bytes(bits[1]),
                    feature: bytes(bits[2]),
                },
            })
        })
        .collect()
}

/// Find the reports with `report_id` that a HID report descriptor declares
/// on `usage_page`. `None` when there are none.
pub fn report_sizes(descriptor: &[u8], report_id: u8, usage_page: u16) -> Option<ReportSizes> {
    reports(descriptor)
        .into_iter()
        .find(|r| r.id == report_id && r.usage_page == usage_page)
        .map(|r| r.sizes)
}

/// Bus, vendor and product from the `HID_ID=` line of a HID uevent file,
/// plus the device name when present.
pub(crate) fn parse_uevent(uevent: &str) -> Option<(u32, u32, Option<String>)> {
    let mut ids = None;
    let mut name = None;
    for line in uevent.lines() {
        if let Some(id) = line.strip_prefix("HID_ID=") {
            let mut parts = id.trim().split(':');
            let _bus = parts.next()?;
            let vendor = u32::from_str_radix(parts.next()?, 16).ok()?;
            let product = u32::from_str_radix(parts.next()?, 16).ok()?;
            ids = Some((vendor, product));
        } else if let Some(n) = line.strip_prefix("HID_NAME=") {
            name = Some(n.trim().to_string()).filter(|n| !n.is_empty());
        }
    }
    ids.map(|(vendor, product)| (vendor, product, name))
}

// ----------------------------------------------------------------------
// Device
// ----------------------------------------------------------------------

/// An Aura lighting controller reachable through a hidraw node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuraDevice {
    /// Name of the hidraw node (`hidraw0`).
    pub node: String,
    pub vendor: u16,
    pub product: u16,
    pub name: Option<String>,
    /// Lengths of the 0x5d reports as the device declares them.
    pub sizes: ReportSizes,
}

impl AuraDevice {
    /// Look through the hidraw devices for an ASUS one whose descriptor
    /// declares the lighting report. Neither the node number nor the product
    /// ID is assumed: both differ between models.
    pub fn discover(fs: &SysFs) -> Option<Self> {
        let mut nodes: Vec<String> = fs
            .list_dir(HIDRAW_CLASS)
            .ok()?
            .into_iter()
            .filter(|n| n.starts_with("hidraw"))
            .collect();
        // hidraw2 before hidraw10.
        nodes.sort_by_key(|n| (n.len(), n.clone()));

        nodes.into_iter().find_map(|node| {
            let dir = format!("{HIDRAW_CLASS}/{node}/device");
            let (vendor, product, name) = parse_uevent(&fs.read_opt(&format!("{dir}/uevent"))?)?;
            if vendor != u32::from(ASUS_VENDOR) {
                return None;
            }
            let descriptor = fs.read_bytes(&format!("{dir}/report_descriptor")).ok()?;
            let sizes = report_sizes(&descriptor, REPORT_ID, USAGE_PAGE)?;
            let device = Self {
                node,
                vendor: ASUS_VENDOR,
                product: u16::try_from(product).ok()?,
                name,
                sizes,
            };
            // A report too short for a lighting packet is something else.
            let usable = [Transport::Feature, Transport::Output]
                .into_iter()
                .any(|t| device.report_len(t).is_some());
            if !usable {
                tracing::debug!(node = %device.node, ?sizes, "0x5d report has an unusable size; skipped");
                return None;
            }
            Some(device)
        })
    }

    /// The device node, as a virtual absolute path.
    pub fn dev_path(&self) -> String {
        format!("/dev/{}", self.node)
    }

    /// `0b05:19b6 on hidraw0`
    pub fn describe(&self) -> String {
        format!("{:04x}:{:04x} on {}", self.vendor, self.product, self.node)
    }

    /// Length of a report on the wire (report ID included) for a transport,
    /// when the device has a usable report of that type.
    pub fn report_len(&self, transport: Transport) -> Option<usize> {
        let payload = match transport {
            Transport::Feature => self.sizes.feature,
            Transport::Output => self.sizes.output,
        };
        let len = payload.checked_add(1)?;
        (PACKET_LEN..=MAX_REPORT_LEN).contains(&len).then_some(len)
    }

    /// The preferred transport when the device supports it, the other one
    /// otherwise.
    pub fn transport(&self, preferred: Transport) -> Transport {
        if self.report_len(preferred).is_some() {
            preferred
        } else {
            preferred.other()
        }
    }

    /// The reports a list of packets turns into for this device.
    pub fn reports(&self, transport: Transport, packets: &[Packet]) -> Result<Vec<Vec<u8>>> {
        let len = self.report_len(transport).ok_or_else(|| {
            Error::Unsupported(format!(
                "{} reports on the keyboard lighting controller",
                transport.label()
            ))
        })?;
        Ok(packets.iter().map(|p| pad(p, len)).collect())
    }

    /// Send packets, in order, each as one report.
    pub fn send(&self, fs: &SysFs, transport: Transport, packets: &[Packet]) -> Result<()> {
        let path = self.dev_path();
        for report in self.reports(transport, packets)? {
            write_report(fs, &path, transport, &report).map_err(|e| Error::io(&path, e))?;
            tracing::debug!(
                device = %path,
                transport = transport.label(),
                len = report.len(),
                head = %hex(&report[..PACKET_LEN]),
                "aura report sent"
            );
        }
        Ok(())
    }

    /// Show an effect. `handshake` first announces the host, which the
    /// controller expects once after it was powered up.
    pub fn set_effect(
        &self,
        fs: &SysFs,
        preferred: Transport,
        rgb: &KbdRgb,
        handshake: bool,
    ) -> Result<()> {
        let transport = self.transport(preferred);
        if handshake {
            self.send(fs, transport, &handshake_packets())?;
        }
        self.send(fs, transport, &effect_sequence(rgb))
    }

    /// Set in which power states the lighting zones are on.
    pub fn set_power(
        &self,
        fs: &SysFs,
        preferred: Transport,
        zones: &LightingZones,
        handshake: bool,
    ) -> Result<()> {
        let transport = self.transport(preferred);
        if handshake {
            self.send(fs, transport, &handshake_packets())?;
        }
        self.send(fs, transport, &[power_packet(zones)])
    }
}

/// `HIDIOCSFEATURE(len)`: `_IOC(_IOC_WRITE | _IOC_READ, 'H', 0x06, len)`.
fn hidiocsfeature(len: usize) -> u32 {
    const IOC_WRITE_READ: u32 = 3;
    (IOC_WRITE_READ << 30) | ((len as u32 & 0x3fff) << 16) | (u32::from(b'H') << 8) | 0x06
}

fn write_report(fs: &SysFs, path: &str, transport: Transport, report: &[u8]) -> io::Result<()> {
    let target = fs.resolve(path);
    if !fs.is_real() {
        // Redirected root (tests, `--simulate`): the node is a plain file
        // that collects what would have gone to the device. A file next to
        // it can name a report type the stand-in refuses, the way a
        // controller stalls a request it does not implement.
        let mut refusal = target.clone().into_os_string();
        refusal.push(REFUSE_SUFFIX);
        if std::fs::read_to_string(refusal).is_ok_and(|t| t.trim() == transport.label()) {
            return Err(io::Error::from_raw_os_error(libc::EPIPE));
        }
        let line = format!("{} {}\n", transport.label(), hex(report));
        return OpenOptions::new()
            .append(true)
            .open(target)?
            .write_all(line.as_bytes());
    }

    let mut device = OpenOptions::new().read(true).write(true).open(target)?;
    match transport {
        Transport::Output => {
            // One report per write(2).
            let written = device.write(report)?;
            if written != report.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    format!("short write ({written} of {} bytes)", report.len()),
                ));
            }
            Ok(())
        }
        Transport::Feature => {
            // SAFETY: the descriptor is open for the duration of the call
            // and the pointer and the length encoded in the request describe
            // `report`, which the kernel only reads from.
            let rc = unsafe {
                libc::ioctl(
                    device.as_raw_fd(),
                    hidiocsfeature(report.len()) as libc::Ioctl,
                    report.as_ptr(),
                )
            };
            if rc < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeMachine;
    use crate::keyboard::{Color, RgbMode};

    /// Report descriptor of the GU605CR keyboard (0b05:19b6).
    const DESCRIPTOR_19B6: &[u8] = include_bytes!("../fixtures/aura_0b05_19b6.hid");

    /// The lighting collection as older keyboards (for example 0b05:1866)
    /// declare it: 63-byte feature and output reports.
    const DESCRIPTOR_CLASSIC: &[u8] = &[
        0x06, 0x31, 0xff, 0x09, 0x79, 0xa1, 0x01, 0x85, 0x5d, // page ff31, report 5d
        0x19, 0x00, 0x2a, 0xff, 0x00, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x1f, 0x81,
        0x00, // input, 31 bytes
        0x19, 0x00, 0x2a, 0xff, 0x00, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x3f, 0x91,
        0x00, // output, 63 bytes
        0x19, 0x00, 0x2a, 0xff, 0x00, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x3f, 0xb1,
        0x00, // feature, 63 bytes
        0xc0,
    ];

    fn rgb(mode: RgbMode, color: (u8, u8, u8), speed: RgbSpeed) -> KbdRgb {
        KbdRgb {
            mode,
            color: Color::new(color.0, color.1, color.2),
            speed,
        }
    }

    fn unhex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn handshake_matches_the_known_sequence() {
        let [init, ident, query] = handshake_packets();
        assert_eq!(
            init.to_vec(),
            unhex("5d b9 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00")
        );
        assert_eq!(
            ident.to_vec(),
            unhex("5d 41 53 55 53 20 54 65 63 68 2e 49 6e 63 2e 00 00")
        );
        assert_eq!(&ident[1..15], b"ASUS Tech.Inc.");
        assert_eq!(
            query.to_vec(),
            unhex("5d 05 20 31 00 08 00 00 00 00 00 00 00 00 00 00 00")
        );
    }

    #[test]
    fn effect_packets_carry_mode_colour_and_speed() {
        // Static red at the default speed: the first thing anyone tries.
        assert_eq!(
            effect_packet(&rgb(RgbMode::Static, (0xff, 0, 0), RgbSpeed::Normal)).to_vec(),
            unhex("5d b3 00 00 ff 00 00 eb 00 00 00 00 00 00 00 00 00")
        );
        assert_eq!(
            effect_packet(&rgb(RgbMode::Breathe, (0x12, 0x34, 0x56), RgbSpeed::Slow)).to_vec(),
            unhex("5d b3 00 01 12 34 56 e1 00 00 00 00 00 00 00 00 00")
        );
        assert_eq!(
            effect_packet(&rgb(RgbMode::Cycle, (0, 0xff, 0), RgbSpeed::Fast)).to_vec(),
            unhex("5d b3 00 02 00 ff 00 f5 00 00 00 00 00 00 00 00 00")
        );
        assert_eq!(
            effect_packet(&rgb(RgbMode::Strobe, (1, 2, 3), RgbSpeed::Normal)).to_vec(),
            unhex("5d b3 00 0a 01 02 03 eb 00 00 00 00 00 00 00 00 00")
        );
    }

    #[test]
    fn an_effect_is_followed_by_set_and_apply() {
        let effect = rgb(RgbMode::Static, (0, 0, 0xff), RgbSpeed::Normal);
        let [first, set, apply] = effect_sequence(&effect);
        assert_eq!(first, effect_packet(&effect));
        assert_eq!(
            set.to_vec(),
            unhex("5d b5 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00")
        );
        assert_eq!(
            apply.to_vec(),
            unhex("5d b4 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00")
        );
    }

    #[test]
    fn every_zone_and_power_state_has_its_own_bit() {
        use crate::keyboard::LightZone::{self, *};
        // (zone, [boot, awake, sleep, shutdown] as (byte, mask))
        let layout: [(LightZone, [(usize, u8); 4]); 5] = [
            (Logo, [(0, 0x01), (0, 0x04), (0, 0x10), (0, 0x40)]),
            (Keyboard, [(0, 0x02), (0, 0x08), (0, 0x20), (0, 0x80)]),
            (Lightbar, [(1, 0x02), (1, 0x04), (1, 0x08), (1, 0x10)]),
            (Lid, [(2, 0x01), (2, 0x02), (2, 0x04), (2, 0x08)]),
            (RearGlow, [(3, 0x01), (3, 0x02), (3, 0x04), (3, 0x08)]),
        ];
        let dark = LightingZones {
            keyboard: PowerStates::ALL_OFF,
            logo: PowerStates::ALL_OFF,
            lightbar: PowerStates::ALL_OFF,
            lid: PowerStates::ALL_OFF,
            rear_glow: PowerStates::ALL_OFF,
        };
        assert_eq!(power_flags(&dark), [0, 0, 0, 0]);
        for (zone, bits) in layout {
            for (state, (byte, mask)) in bits.into_iter().enumerate() {
                let mut zones = dark;
                let states = zones.get_mut(zone);
                match state {
                    0 => states.boot = true,
                    1 => states.awake = true,
                    2 => states.sleep = true,
                    _ => states.shutdown = true,
                }
                let mut expected = [0u8; 4];
                expected[byte] = mask;
                assert_eq!(power_flags(&zones), expected, "{zone} state {state}");
            }
        }
    }

    #[test]
    fn power_packets_match_the_expected_bytes() {
        let head = |zones: &LightingZones| hex(&power_packet(zones)[..7]);
        let all = |states| LightingZones {
            keyboard: states,
            logo: states,
            lightbar: states,
            lid: states,
            rear_glow: states,
        };
        assert_eq!(head(&all(PowerStates::ALL_OFF)), "5dbd0100000000");
        assert_eq!(head(&all(PowerStates::ALL_ON)), "5dbd01ff1e0f0f");
        // The default: on during boot and while awake.
        let default = LightingZones::default();
        assert_eq!(head(&default), "5dbd010f060303");
        // The lightbar alone: off, on while awake only, always on.
        let bar = |lightbar| LightingZones {
            lightbar,
            ..default
        };
        assert_eq!(head(&bar(PowerStates::ALL_OFF)), "5dbd010f000303");
        let awake_only = PowerStates {
            awake: true,
            ..PowerStates::ALL_OFF
        };
        assert_eq!(head(&bar(awake_only)), "5dbd010f040303");
        assert_eq!(head(&bar(PowerStates::ALL_ON)), "5dbd010f1e0303");
        // Nothing follows the flags.
        assert!(power_packet(&default)[7..].iter().all(|b| *b == 0));
    }

    #[test]
    fn power_states_go_out_as_one_padded_report() {
        let dir = tempfile::tempdir().unwrap();
        let machine = FakeMachine::create(dir.path()).unwrap();
        let fs = machine.fs();
        let device = AuraDevice::discover(&fs).unwrap();
        let zones = LightingZones {
            lightbar: PowerStates::ALL_OFF,
            ..LightingZones::default()
        };
        device
            .set_power(&fs, Transport::Feature, &zones, false)
            .unwrap();
        let reports = machine.aura_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].len(), 128);
        assert_eq!(reports[0][..7], [0x5d, 0xbd, 0x01, 0x0f, 0x00, 0x03, 0x03]);
        assert!(reports[0][7..].iter().all(|b| *b == 0));
        // With the handshake when the controller has not been greeted yet.
        machine.clear_aura_log();
        device
            .set_power(&fs, Transport::Feature, &zones, true)
            .unwrap();
        assert_eq!(machine.aura_reports().len(), 4);
    }

    #[test]
    fn speeds_use_the_controller_encoding() {
        assert_eq!(speed_code(RgbSpeed::Slow), 0xe1);
        assert_eq!(speed_code(RgbSpeed::Normal), 0xeb);
        assert_eq!(speed_code(RgbSpeed::Fast), 0xf5);
    }

    #[test]
    fn packets_are_padded_to_the_report_length() {
        let padded = pad(&set_packet(), 128);
        assert_eq!(padded.len(), 128);
        assert_eq!(&padded[..2], &[0x5d, 0xb5]);
        assert!(padded[2..].iter().all(|b| *b == 0));
        // Never truncated.
        assert_eq!(pad(&set_packet(), 4).len(), PACKET_LEN);
    }

    #[test]
    fn report_lengths_come_from_the_descriptor() {
        let sizes = report_sizes(DESCRIPTOR_19B6, REPORT_ID, USAGE_PAGE).unwrap();
        assert_eq!(
            sizes,
            ReportSizes {
                input: 32,
                output: 127,
                feature: 127
            }
        );
        let classic = report_sizes(DESCRIPTOR_CLASSIC, REPORT_ID, USAGE_PAGE).unwrap();
        assert_eq!(
            classic,
            ReportSizes {
                input: 31,
                output: 63,
                feature: 63
            }
        );
        // The same descriptor also has report 0x5a on that page...
        let brightness = report_sizes(DESCRIPTOR_19B6, 0x5a, USAGE_PAGE).unwrap();
        assert_eq!(brightness.feature, 62);
        // ...but no 0x5e, and the keyboard report 0x01 lives on other pages.
        assert_eq!(report_sizes(DESCRIPTOR_19B6, 0x5e, USAGE_PAGE), None);
        assert_eq!(report_sizes(DESCRIPTOR_19B6, 0x01, USAGE_PAGE), None);
        assert_eq!(report_sizes(DESCRIPTOR_19B6, REPORT_ID, 0xff00), None);
    }

    #[test]
    fn damaged_descriptors_are_handled() {
        assert_eq!(report_sizes(&[], REPORT_ID, USAGE_PAGE), None);
        // Every truncation of a real descriptor parses without panicking.
        for end in 0..DESCRIPTOR_19B6.len() {
            let _ = report_sizes(&DESCRIPTOR_19B6[..end], REPORT_ID, USAGE_PAGE);
        }
        // Long items and unbalanced pops are skipped.
        let odd = [0xfe, 0x02, 0x10, 0xaa, 0xbb, 0xb4, 0xb4, 0xfe];
        assert_eq!(report_sizes(&odd, REPORT_ID, USAGE_PAGE), None);
        // Push and pop restore the report ID.
        let mut pushed = vec![
            0x06, 0x31, 0xff, 0x85, 0x5d, 0x75, 0x08, 0xa4, 0x85, 0x01, 0xb4,
        ];
        pushed.extend([0x95, 0x10, 0xb1, 0x00]);
        assert_eq!(
            report_sizes(&pushed, REPORT_ID, USAGE_PAGE)
                .unwrap()
                .feature,
            16
        );
    }

    #[test]
    fn uevent_ids_are_parsed() {
        let uevent = "DRIVER=asus\nHID_ID=0003:00000B05:000019B6\nHID_NAME=ITE Device(8910)\n";
        assert_eq!(
            parse_uevent(uevent),
            Some((0x0b05, 0x19b6, Some("ITE Device(8910)".to_string())))
        );
        assert_eq!(parse_uevent("DRIVER=asus\n"), None);
        assert_eq!(parse_uevent("HID_ID=0003:zz:1\n"), None);
    }

    #[test]
    fn feature_ioctl_number_encodes_the_length() {
        assert_eq!(hidiocsfeature(128), 0xc080_4806);
        assert_eq!(hidiocsfeature(64), 0xc040_4806);
        assert_eq!(hidiocsfeature(17), 0xc011_4806);
    }

    #[test]
    fn the_keyboard_controller_is_found_among_the_hid_devices() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let device = AuraDevice::discover(&fs).unwrap();
        assert_eq!(device.node, "hidraw0");
        assert_eq!((device.vendor, device.product), (0x0b05, 0x19b6));
        assert_eq!(device.dev_path(), "/dev/hidraw0");
        assert_eq!(device.describe(), "0b05:19b6 on hidraw0");
        assert_eq!(device.report_len(Transport::Feature), Some(128));
        assert_eq!(device.report_len(Transport::Output), Some(128));

        // The node number is not assumed: move the keyboard to hidraw12 and
        // put another ASUS device without lighting reports first.
        m.remove_aura();
        assert_eq!(AuraDevice::discover(&fs), None);
        m.add_hid_device(
            "hidraw2",
            0x0b05,
            0x1a30,
            "Other ASUS device",
            &[0x05, 0x01, 0xc0],
        );
        m.add_hid_device(
            "hidraw12",
            0x0b05,
            0x1866,
            "N-KEY Device",
            DESCRIPTOR_CLASSIC,
        );
        m.add_hid_device("hidraw3", 0x046d, 0xc52b, "Not ASUS", DESCRIPTOR_CLASSIC);
        let device = AuraDevice::discover(&fs).unwrap();
        assert_eq!(device.node, "hidraw12");
        assert_eq!(device.product, 0x1866);
        assert_eq!(device.report_len(Transport::Feature), Some(64));
    }

    #[test]
    fn reports_too_short_for_a_packet_are_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        m.remove_aura();
        // Feature report 0x5d of 8 bytes on the right page.
        let tiny = [
            0x06, 0x31, 0xff, 0x85, 0x5d, 0x75, 0x08, 0x95, 0x08, 0xb1, 0x00,
        ];
        m.add_hid_device("hidraw0", 0x0b05, 0x1234, "Tiny", &tiny);
        assert_eq!(AuraDevice::discover(&m.fs()), None);
    }

    #[test]
    fn an_effect_goes_out_as_padded_feature_reports() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let device = AuraDevice::discover(&fs).unwrap();
        let red = rgb(RgbMode::Static, (0xff, 0, 0), RgbSpeed::Normal);

        device
            .set_effect(&fs, Transport::Feature, &red, true)
            .unwrap();
        let log = m.aura_log();
        assert_eq!(log.len(), 6);
        let pad_hex = |head: &str| format!("feature {head}{}", "00".repeat(128 - head.len() / 2));
        assert_eq!(log[0], pad_hex("5db9"));
        assert_eq!(
            log[1],
            pad_hex("5d415355532054656368 2e496e632e".replace(' ', "").as_str())
        );
        assert_eq!(log[2], pad_hex("5d0520310008"));
        assert_eq!(log[3], pad_hex("5db30000ff0000eb"));
        assert_eq!(log[4], pad_hex("5db5"));
        assert_eq!(log[5], pad_hex("5db4"));
        assert!(m.aura_reports().iter().all(|r| r.len() == 128));

        // Without the handshake only the effect is sent; output reports are
        // the same bytes through the other transport.
        m.clear_aura_log();
        device
            .set_effect(&fs, Transport::Output, &red, false)
            .unwrap();
        let log = m.aura_log();
        assert_eq!(log.len(), 3);
        assert!(log.iter().all(|l| l.starts_with("output 5db")));
    }

    #[test]
    fn a_missing_transport_falls_back_to_the_other_one() {
        let device = AuraDevice {
            node: "hidraw0".into(),
            vendor: ASUS_VENDOR,
            product: 0x1234,
            name: None,
            sizes: ReportSizes {
                input: 0,
                output: 63,
                feature: 0,
            },
        };
        assert_eq!(device.transport(Transport::Feature), Transport::Output);
        assert_eq!(device.transport(Transport::Output), Transport::Output);
        assert!(device.reports(Transport::Feature, &[set_packet()]).is_err());
        let reports = device.reports(Transport::Output, &[set_packet()]).unwrap();
        assert_eq!(reports[0].len(), 64);
    }

    /// Read-only look at the machine the tests run on; nothing is sent.
    /// `cargo test -p asus-helper-core -- --ignored --nocapture real_machine`
    #[test]
    #[ignore = "reads the real /sys"]
    fn real_machine_lighting_controller() {
        match AuraDevice::discover(&SysFs::real()) {
            Some(device) => println!(
                "found {} ({:?}): feature report {:?} bytes, output report {:?} bytes",
                device.describe(),
                device.name,
                device.report_len(Transport::Feature),
                device.report_len(Transport::Output),
            ),
            None => println!("no Aura lighting controller on this machine"),
        }
    }

    #[test]
    fn a_vanished_device_node_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let device = AuraDevice::discover(&fs).unwrap();
        std::fs::remove_file(fs.resolve("/dev/hidraw0")).unwrap();
        let red = rgb(RgbMode::Static, (0xff, 0, 0), RgbSpeed::Normal);
        let err = device
            .set_effect(&fs, Transport::Feature, &red, true)
            .unwrap_err();
        assert!(err.to_string().contains("/dev/hidraw0"), "{err}");
    }
}
