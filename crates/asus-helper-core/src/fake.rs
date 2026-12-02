// SPDX-License-Identifier: GPL-3.0-or-later

//! A fake machine for tests and demos.
//!
//! [`FakeMachine::create`] lays out a directory tree that mirrors the kernel
//! interfaces of an ASUS ROG Zephyrus G16 (GU605CR), and [`FakeFirmware`]
//! emulates how the real drivers react to writes: which ones they refuse and
//! which other attributes change as a side effect. The emulation follows the
//! upstream `asus-wmi` / `asus-armoury` sources closely enough that ordering
//! mistakes in the daemon show up as test failures.
//!
//! Two properties of the real machine matter in particular:
//!
//! * A profile (thermal policy) write switches every custom fan curve off,
//!   but it does **not** touch the power limits: a `ppt_*`/`nv_*` value stays
//!   in force, and readable in `current_value`, until something writes a
//!   different one or the machine reboots.
//! * CPU power limits are only accepted while a custom fan curve is enabled.

use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::attrs::{ARMOURY_DIR, LEGACY_DIR};
use crate::aura::{Transport, HIDRAW_CLASS, REFUSE_SUFFIX};
use crate::error::Error;
use crate::error::{EBUSY, EINVAL, ENODEV};
use crate::fan::{CURVE_POINTS, HWMON_CURVES};
use crate::gpu::{PCI_DEVICES, PCI_RESCAN};
use crate::keyboard::KBD_LED;
use crate::profile::{Profile, LEGACY_THERMAL_POLICY, PLATFORM_PROFILE, PLATFORM_PROFILE_CHOICES};
use crate::sysfs::{SysFs, WriteHook};

const HWMON_FANS_DIR: &str = "/sys/class/hwmon/hwmon5";
const HWMON_CURVES_DIR: &str = "/sys/class/hwmon/hwmon6";
const AC_DIR: &str = "/sys/class/power_supply/ACAD";
const BAT_DIR: &str = "/sys/class/power_supply/BAT1";
const DGPU_ADDR: &str = "0000:01:00.0";
const DGPU_AUDIO_ADDR: &str = "0000:01:00.1";
const POWER_SUPPLY_DIR: &str = "/sys/class/power_supply";
const DMI_DIR: &str = "/sys/class/dmi/id";
/// Which model a tree was built as (see [`FakeModel`]).
const MODEL_FILE: &str = "/fake/model";
/// Where detached PCI devices wait for a rescan.
const PCI_STASH: &str = "/fake/pci-stash";
/// Where the limits the kernel remembers for the other power source wait.
const TUNABLES_STASH: &str = "/fake/tunables";
/// Power limits the kernel keeps separately for AC and battery.
const TUNABLES: [&str; 5] = [
    "ppt_pl1_spl",
    "ppt_pl2_sppt",
    "nv_tgp",
    "nv_dynamic_boost",
    "nv_temp_target",
];
/// GPU tunables without a range on battery, with their range on AC.
const AC_ONLY_TUNABLES: [(&str, &str, &str); 2] =
    [("nv_tgp", "80", "105"), ("nv_dynamic_boost", "5", "20")];
/// hidraw node of the keyboard's lighting controller.
const AURA_NODE: &str = "hidraw0";
/// Report descriptor of the GU605CR keyboard (USB 0b05:19b6).
const AURA_DESCRIPTOR: &[u8] = include_bytes!("../fixtures/aura_0b05_19b6.hid");
/// Start of the touchpad's descriptor: a HID device without lighting.
const TOUCHPAD_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x85, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x05, 0x09, 0x19, 0x01,
    0x29, 0x02, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x02, 0x81, 0x02, 0x95, 0x06, 0x81, 0x03,
    0xc0, 0xc0,
];

/// A HID device with the vendor reports of ASUS hotkey keyboards (report
/// 0x5a on page 0xff31) but no lighting report.
const HOTKEY_DESCRIPTOR: &[u8] = &[
    0x06, 0x31, 0xff, 0x09, 0x76, 0xa1, 0x01, 0x85, 0x5a, 0x19, 0x00, 0x2a, 0xff, 0x00, 0x15, 0x00,
    0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x05, 0x81, 0x00, 0x19, 0x00, 0x2a, 0xff, 0x00, 0x15, 0x00,
    0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x3f, 0xb1, 0x00, 0xc0,
];
/// The AniMe Matrix display: report 0x5e on page 0xff31, 639 bytes.
const ANIME_DESCRIPTOR: &[u8] = &[
    0x06, 0x31, 0xff, 0x09, 0x80, 0xa1, 0x01, 0x85, 0x5e, 0x19, 0x00, 0x2a, 0xff, 0x00, 0x15, 0x00,
    0x26, 0xff, 0x00, 0x75, 0x08, 0x96, 0x7f, 0x02, 0x91, 0x00, 0x19, 0x00, 0x2a, 0xff, 0x00, 0x15,
    0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x96, 0x7f, 0x02, 0xb1, 0x00, 0xc0,
];

/// The machines the simulation can stand in for. Each is the default tree
/// (a Zephyrus G16) with the differences that matter for that family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FakeModel {
    /// ROG Zephyrus G16 GU605CR: asus-armoury, an Aura USB keyboard, an
    /// NVIDIA dGPU with a display MUX; CPU limits need an active fan curve.
    #[default]
    ZephyrusG16,
    /// ROG Strix SCAR 18 G834JY: the same interfaces plus a third fan with
    /// its own curve and a PL3 limit.
    StrixScar,
    /// ROG Zephyrus G14 GA402XV: an AMD machine with the fPPT, APU and
    /// platform power limits, `k10temp`, and an AniMe Matrix display.
    ZephyrusG14,
    /// TUF Gaming A15 FA507NV on a kernel without asus-armoury and without
    /// a platform profile: the old asus-nb-wmi files only, RGB over WMI.
    TufA15,
    /// Zenbook 14 UX3405MA: a profile and a charge limit; no fan curves, no
    /// dGPU, no power limits, a plain white keyboard backlight.
    Zenbook14,
}

impl FakeModel {
    pub const ALL: [FakeModel; 5] = [
        FakeModel::ZephyrusG16,
        FakeModel::StrixScar,
        FakeModel::ZephyrusG14,
        FakeModel::TufA15,
        FakeModel::Zenbook14,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FakeModel::ZephyrusG16 => "zephyrus-g16",
            FakeModel::StrixScar => "strix-scar",
            FakeModel::ZephyrusG14 => "zephyrus-g14",
            FakeModel::TufA15 => "tuf-a15",
            FakeModel::Zenbook14 => "zenbook-14",
        }
    }

    /// DMI product and board name.
    fn dmi(self) -> (&'static str, &'static str) {
        match self {
            FakeModel::ZephyrusG16 => ("ROG Zephyrus G16 GU605CR_GU605CR", "GU605CR"),
            FakeModel::StrixScar => ("ROG Strix SCAR 18 G834JY_G834JY", "G834JY"),
            FakeModel::ZephyrusG14 => ("ROG Zephyrus G14 GA402XV_GA402XV", "GA402XV"),
            FakeModel::TufA15 => ("ASUS TUF Gaming A15 FA507NV_FA507NV", "FA507NV"),
            FakeModel::Zenbook14 => ("ASUS Zenbook 14 UX3405MA_UX3405MA", "UX3405MA"),
        }
    }

    fn cpu(self) -> &'static str {
        match self {
            FakeModel::ZephyrusG16 => "Intel(R) Core(TM) Ultra 9 285H",
            FakeModel::StrixScar => "Intel(R) Core(TM) i9-13980HX",
            FakeModel::ZephyrusG14 => "AMD Ryzen 9 7940HS w/ Radeon 780M Graphics",
            FakeModel::TufA15 => "AMD Ryzen 7 7735HS with Radeon Graphics",
            FakeModel::Zenbook14 => "Intel(R) Core(TM) Ultra 7 155H",
        }
    }

    /// Whether the kernel refuses CPU limits without an active fan curve.
    fn requires_fan_curve(self) -> bool {
        self == FakeModel::ZephyrusG16
    }
}

impl fmt::Display for FakeModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FakeModel {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        let wanted = s.trim().to_ascii_lowercase();
        FakeModel::ALL
            .into_iter()
            .find(|m| m.as_str() == wanted)
            .ok_or_else(|| {
                let known: Vec<&str> = FakeModel::ALL.iter().map(|m| m.as_str()).collect();
                Error::invalid(format!(
                    "unknown model {s:?} (expected one of: {})",
                    known.join(", ")
                ))
            })
    }
}

/// Factory fan curves per profile: `(temperatures, duty percent)` for the
/// CPU fan, the GPU fan and (same as the GPU fan) the third fan.
type DefaultCurve = ([u8; CURVE_POINTS], [u8; CURVE_POINTS]);

fn factory_curve(profile: Profile, fan_index: u8) -> DefaultCurve {
    match (profile, fan_index) {
        (Profile::Quiet, 1) => (
            [0, 58, 62, 66, 70, 74, 78, 82],
            [1, 6, 10, 17, 24, 33, 42, 51],
        ),
        (Profile::Quiet, _) => (
            [0, 52, 56, 60, 64, 68, 71, 74],
            [1, 3, 8, 12, 19, 26, 33, 42],
        ),
        (Profile::Balanced, 1) => (
            [0, 50, 55, 60, 65, 70, 75, 80],
            [2, 10, 16, 24, 34, 45, 56, 68],
        ),
        (Profile::Balanced, _) => (
            [0, 48, 52, 56, 60, 65, 70, 75],
            [2, 8, 14, 22, 32, 44, 56, 66],
        ),
        (Profile::Performance, 1) => (
            [0, 45, 50, 55, 60, 65, 70, 75],
            [5, 15, 24, 34, 46, 58, 72, 88],
        ),
        (Profile::Performance, _) => (
            [0, 44, 48, 52, 56, 60, 65, 70],
            [5, 14, 22, 32, 44, 56, 70, 85],
        ),
    }
}

fn errno(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

/// Emulation of the ASUS firmware and kernel driver behaviour.
#[derive(Debug)]
pub struct FakeFirmware {
    requires_fan_curve: AtomicBool,
}

impl Default for FakeFirmware {
    fn default() -> Self {
        Self::for_model(FakeModel::default())
    }
}

impl FakeFirmware {
    pub fn for_model(model: FakeModel) -> Self {
        Self {
            requires_fan_curve: AtomicBool::new(model.requires_fan_curve()),
        }
    }

    /// The firmware of the model a tree was built as.
    pub fn for_tree(root: &Path) -> Self {
        let model = fs::read_to_string(root.join(MODEL_FILE.trim_start_matches('/')))
            .ok()
            .and_then(|name| name.parse().ok())
            .unwrap_or_default();
        Self::for_model(model)
    }

    /// Whether CPU power limits are refused without an active fan curve.
    pub fn set_requires_fan_curve(&self, required: bool) {
        self.requires_fan_curve.store(required, Ordering::SeqCst);
    }

    fn any_curve_enabled(fs: &SysFs) -> bool {
        (1..=3).any(|n| {
            fs.read_opt(&format!("{HWMON_CURVES_DIR}/pwm{n}_enable"))
                .as_deref()
                == Some("1")
        })
    }

    fn disable_all_curves(fs: &SysFs) {
        for n in 1..=3 {
            let enable = format!("{HWMON_CURVES_DIR}/pwm{n}_enable");
            if fs.exists(&enable) {
                let _ = fs.raw_write(&enable, "2");
            }
        }
    }

    fn current_profile(fs: &SysFs) -> Profile {
        fs.read_opt(PLATFORM_PROFILE)
            .and_then(|p| p.parse().ok())
            .or_else(|| match fs.read_opt(LEGACY_THERMAL_POLICY).as_deref() {
                Some("1") => Some(Profile::Performance),
                Some("2") => Some(Profile::Quiet),
                _ => None,
            })
            .unwrap_or(Profile::Balanced)
    }

    /// Either flavour of a GPU switch: asus-armoury or asus-nb-wmi.
    fn gpu_switch(fs: &SysFs, name: &str) -> Option<i64> {
        fs.read_i64_opt(&format!("{ARMOURY_DIR}/{name}/current_value"))
            .or_else(|| fs.read_i64_opt(&format!("{LEGACY_DIR}/{name}")))
    }

    /// The bounds `asus-wmi.c` enforces for the old attribute files.
    fn check_legacy(&self, fs: &SysFs, file: &str, value: &str) -> io::Result<()> {
        let value: i64 = value.trim().parse().map_err(|_| errno(EINVAL))?;
        let range = match file {
            "throttle_thermal_policy" => 0..=2,
            "ppt_pl1_spl" | "ppt_pl2_sppt" | "ppt_fppt" => 5..=250,
            "ppt_apu_sppt" | "ppt_platform_sppt" => 5..=130,
            "nv_dynamic_boost" => 5..=25,
            "nv_temp_target" => 75..=87,
            "dgpu_disable" | "egpu_enable" | "gpu_mux_mode" | "panel_od" | "boot_sound"
            | "mcu_powersave" => 0..=1,
            _ => return Ok(()),
        };
        if !range.contains(&value) {
            return Err(errno(EINVAL));
        }
        if file.starts_with("ppt_")
            && self.requires_fan_curve.load(Ordering::SeqCst)
            && !Self::any_curve_enabled(fs)
        {
            return Err(errno(EBUSY));
        }
        if file == "dgpu_disable" && value == 1 && Self::gpu_switch(fs, "gpu_mux_mode") == Some(0) {
            return Err(errno(EBUSY));
        }
        if file == "gpu_mux_mode" && value == 0 && Self::gpu_switch(fs, "dgpu_disable") == Some(1) {
            return Err(errno(ENODEV));
        }
        Ok(())
    }

    fn load_factory_curve(fs: &SysFs, fan_index: u8) {
        let (temps, percents) = factory_curve(Self::current_profile(fs), fan_index);
        for i in 0..CURVE_POINTS {
            let base = format!("{HWMON_CURVES_DIR}/pwm{fan_index}_auto_point{}", i + 1);
            let _ = fs.raw_write(&format!("{base}_temp"), &temps[i].to_string());
            // Same conversion as the kernel: 255 * percent / 100.
            let pwm = 255 * u32::from(percents[i]) / 100;
            let _ = fs.raw_write(&format!("{base}_pwm"), &pwm.to_string());
        }
    }

    /// The kernel's `fan_curve_validate`: neither axis may decrease.
    fn curve_is_monotonic(fs: &SysFs, fan_index: u8) -> bool {
        let read = |what: &str| -> Vec<i64> {
            (1..=CURVE_POINTS)
                .map(|i| {
                    fs.read_i64_opt(&format!(
                        "{HWMON_CURVES_DIR}/pwm{fan_index}_auto_point{i}_{what}"
                    ))
                    .unwrap_or(0)
                })
                .collect()
        };
        let ok = |v: Vec<i64>| v.windows(2).all(|w| w[1] >= w[0]);
        ok(read("temp")) && ok(read("pwm"))
    }

    fn check_armoury(&self, fs: &SysFs, name: &str, path: &str, value: &str) -> io::Result<()> {
        let dir = format!("{ARMOURY_DIR}/{name}");
        if !fs.is_writable(path) {
            return Err(errno(13));
        }
        let value: i64 = value.trim().parse().map_err(|_| errno(EINVAL))?;
        let min = fs.read_i64_opt(&format!("{dir}/min_value"));
        let max = fs.read_i64_opt(&format!("{dir}/max_value"));
        if let (Some(min), Some(max)) = (min, max) {
            if min == max || value < min || value > max {
                return Err(errno(EINVAL));
            }
        } else {
            let allowed = fs
                .read_opt(&format!("{dir}/possible_values"))
                .unwrap_or_default();
            if !allowed.split(';').any(|v| v.trim() == value.to_string()) {
                return Err(errno(EINVAL));
            }
        }
        let read = |attr: &str| fs.read_i64_opt(&format!("{ARMOURY_DIR}/{attr}/current_value"));
        if name.starts_with("ppt_")
            && self.requires_fan_curve.load(Ordering::SeqCst)
            && !Self::any_curve_enabled(fs)
        {
            return Err(errno(EBUSY));
        }
        if name == "dgpu_disable" && value == 1 && read("gpu_mux_mode") == Some(0) {
            return Err(errno(EBUSY));
        }
        if name == "gpu_mux_mode" && value == 0 && read("dgpu_disable") == Some(1) {
            return Err(errno(ENODEV));
        }
        Ok(())
    }

    fn check_curve_file(fs: &SysFs, file: &str, value: &str) -> io::Result<()> {
        if let Some(fan) = file
            .strip_prefix("pwm")
            .and_then(|r| r.strip_suffix("_enable"))
        {
            let fan: u8 = fan.parse().map_err(|_| errno(EINVAL))?;
            return match value.trim() {
                "1" if Self::curve_is_monotonic(fs, fan) => Ok(()),
                "2" | "3" => Ok(()),
                _ => Err(errno(EINVAL)),
            };
        }
        // Curve points are stored as u8.
        value
            .trim()
            .parse::<u8>()
            .map(|_| ())
            .map_err(|_| errno(EINVAL))
    }

    fn ints(value: &str) -> Option<Vec<i64>> {
        value.split_whitespace().map(|v| v.parse().ok()).collect()
    }
}

impl WriteHook for FakeFirmware {
    fn before_write(&self, fs: &SysFs, path: &str, value: &str) -> io::Result<()> {
        if path == PLATFORM_PROFILE {
            let choices = fs.read_opt(PLATFORM_PROFILE_CHOICES).unwrap_or_default();
            return if choices.split_whitespace().any(|c| c == value.trim()) {
                Ok(())
            } else {
                Err(errno(EINVAL))
            };
        }
        if let Some(name) = path
            .strip_prefix(ARMOURY_DIR)
            .and_then(|r| r.strip_prefix('/'))
            .and_then(|r| r.strip_suffix("/current_value"))
        {
            return self.check_armoury(fs, name, path, value);
        }
        if let Some(file) = path
            .strip_prefix(HWMON_CURVES_DIR)
            .and_then(|r| r.strip_prefix('/'))
        {
            return Self::check_curve_file(fs, file, value);
        }
        if let Some(file) = path
            .strip_prefix(LEGACY_DIR)
            .and_then(|r| r.strip_prefix('/'))
        {
            return self.check_legacy(fs, file, value);
        }
        if path.starts_with(POWER_SUPPLY_DIR) && path.ends_with("/charge_control_end_threshold") {
            return match value.trim().parse::<u32>() {
                Ok(v) if v <= 100 => Ok(()),
                _ => Err(errno(EINVAL)),
            };
        }
        if path == format!("{KBD_LED}/brightness") {
            let max = fs
                .read_i64_opt(&format!("{KBD_LED}/max_brightness"))
                .unwrap_or(3);
            return match value.trim().parse::<i64>() {
                Ok(v) if (0..=max).contains(&v) => Ok(()),
                _ => Err(errno(EINVAL)),
            };
        }
        if path == format!("{KBD_LED}/kbd_rgb_mode") {
            return match Self::ints(value) {
                Some(v) if v.len() == 6 && (0..=1).contains(&v[0]) => Ok(()),
                _ => Err(errno(EINVAL)),
            };
        }
        if path == format!("{KBD_LED}/kbd_rgb_state") {
            return match Self::ints(value) {
                Some(v) if v.len() == 5 => Ok(()),
                _ => Err(errno(EINVAL)),
            };
        }
        Ok(())
    }

    fn after_write(&self, fs: &SysFs, path: &str, value: &str) {
        let value = value.trim();
        if path == PLATFORM_PROFILE || path == LEGACY_THERMAL_POLICY {
            // A thermal policy write disables every custom fan curve.
            Self::disable_all_curves(fs);
            return;
        }
        if let Some(file) = path
            .strip_prefix(HWMON_CURVES_DIR)
            .and_then(|r| r.strip_prefix('/'))
        {
            let Some(fan) = file
                .strip_prefix("pwm")
                .and_then(|r| r.chars().next())
                .and_then(|c| c.to_digit(10))
                .map(|d| d as u8)
            else {
                return;
            };
            if file.ends_with("_enable") {
                match value {
                    "1" => {}
                    "3" => {
                        Self::load_factory_curve(fs, fan);
                        Self::disable_all_curves(fs);
                    }
                    // Returning a fan to automatic re-sends the thermal policy.
                    _ => Self::disable_all_curves(fs),
                }
            } else {
                // Editing a point marks that fan's curve as not applied.
                let _ = fs.raw_write(&format!("{HWMON_CURVES_DIR}/pwm{fan}_enable"), "2");
            }
            return;
        }
        if path == format!("{ARMOURY_DIR}/gpu_mux_mode/current_value") {
            let _ = fs.raw_write(&format!("{ARMOURY_DIR}/pending_reboot"), "1");
            return;
        }
        if let Some(addr) = path
            .strip_prefix(PCI_DEVICES)
            .and_then(|r| r.strip_prefix('/'))
            .and_then(|r| r.strip_suffix("/remove"))
        {
            let stash = fs.resolve(PCI_STASH);
            let _ = fs::create_dir_all(&stash);
            let _ = fs::rename(
                fs.resolve(&format!("{PCI_DEVICES}/{addr}")),
                stash.join(addr),
            );
            return;
        }
        if path == PCI_RESCAN {
            // Devices only come back when the firmware has the dGPU enabled.
            let disabled = Self::gpu_switch(fs, "dgpu_disable").unwrap_or(0) != 0;
            if disabled {
                return;
            }
            if let Ok(entries) = fs::read_dir(fs.resolve(PCI_STASH)) {
                for entry in entries.flatten() {
                    let _ = fs::rename(
                        entry.path(),
                        fs.resolve(PCI_DEVICES).join(entry.file_name()),
                    );
                }
            }
        }
    }
}

/// A fake machine rooted in a directory.
#[derive(Debug, Clone)]
pub struct FakeMachine {
    root: PathBuf,
    firmware: Arc<FakeFirmware>,
}

impl FakeMachine {
    /// Build the default machine (a Zephyrus G16) below `root`, which must
    /// exist.
    pub fn create(root: &Path) -> io::Result<Self> {
        Self::create_model(root, FakeModel::default())
    }

    /// Build the tree of `model` below `root` (which must exist).
    pub fn create_model(root: &Path, model: FakeModel) -> io::Result<Self> {
        let machine = Self {
            root: root.to_path_buf(),
            firmware: Arc::new(FakeFirmware::for_model(model)),
        };
        machine.populate()?;
        machine.specialise(model)?;
        machine.set(MODEL_FILE, model.as_str());
        Ok(machine)
    }

    /// Attach to a tree created earlier.
    pub fn open(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            firmware: Arc::new(FakeFirmware::for_tree(root)),
        }
    }

    /// The model this tree was built as.
    pub fn model(&self) -> FakeModel {
        self.get(MODEL_FILE).parse().unwrap_or_default()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn firmware(&self) -> &FakeFirmware {
        &self.firmware
    }

    /// Filesystem handle with firmware emulation and a write log.
    pub fn fs(&self) -> SysFs {
        SysFs::with_root(&self.root)
            .with_hook(self.firmware.clone())
            .with_log()
    }

    /// Filesystem handle on the bare files: no emulation, with a write log.
    pub fn plain_fs(&self) -> SysFs {
        SysFs::with_root(&self.root).with_log()
    }

    fn real(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    /// Set a file's content directly, creating it when needed. Works on
    /// read-only fixture files too and keeps their permissions.
    pub fn set(&self, path: &str, value: &str) {
        let real = self.real(path);
        if let Some(parent) = real.parent() {
            fs::create_dir_all(parent).expect("create fake directory");
        }
        let read_only = fs::metadata(&real)
            .map(|m| m.permissions().mode() & 0o200 == 0)
            .unwrap_or(false);
        if read_only {
            let _ = fs::set_permissions(&real, fs::Permissions::from_mode(0o644));
        }
        fs::write(&real, value).expect("write fake file");
        if read_only {
            let _ = fs::set_permissions(&real, fs::Permissions::from_mode(0o444));
        }
    }

    pub fn get(&self, path: &str) -> String {
        fs::read_to_string(self.real(path))
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    fn set_read_only(&self, path: &str) {
        let _ = fs::set_permissions(self.real(path), fs::Permissions::from_mode(0o444));
    }

    fn mkdir(&self, path: &str) -> io::Result<()> {
        fs::create_dir_all(self.real(path))
    }

    /// Plug or unplug the charger.
    ///
    /// Like the real kernel, the GPU tunables have no range on battery for
    /// this model, and `current_value` of every power limit switches to what
    /// was last written on the new power source (the driver keeps one set of
    /// remembered values for AC and one for battery). The firmware itself
    /// holds a single value per limit, which the kernel cannot read back.
    pub fn set_ac(&self, online: bool) {
        let (ac_dir, bat_dir) = self.power_supplies();
        let was_online = self.get(&format!("{ac_dir}/online")) != "0";
        self.set(&format!("{ac_dir}/online"), if online { "1" } else { "0" });
        self.set(
            &format!("{bat_dir}/status"),
            if online { "Full" } else { "Discharging" },
        );
        for (attr, min, max) in AC_ONLY_TUNABLES {
            let dir = format!("{ARMOURY_DIR}/{attr}");
            if !self.real(&dir).exists() {
                continue;
            }
            for (file, on_ac) in [("min_value", min), ("max_value", max)] {
                self.set(&format!("{dir}/{file}"), if online { on_ac } else { "0" });
            }
        }
        if was_online == online {
            return;
        }
        let stash = |ac: bool, attr: &str| {
            format!("{TUNABLES_STASH}/{}/{attr}", if ac { "ac" } else { "dc" })
        };
        for attr in TUNABLES {
            let dir = format!("{ARMOURY_DIR}/{attr}");
            let current = format!("{dir}/current_value");
            if !self.real(&current).exists() {
                continue;
            }
            self.set(&stash(was_online, attr), &self.get(&current));
            let remembered = stash(online, attr);
            let value = if self.real(&remembered).exists() {
                self.get(&remembered)
            } else if !online && AC_ONLY_TUNABLES.iter().any(|(name, ..)| *name == attr) {
                // Never written on battery, and nothing to initialise it to.
                "0".to_string()
            } else {
                self.get(&format!("{dir}/default_value"))
            };
            self.set(&current, &value);
        }
    }

    /// Directories of the mains adapter and the battery, whatever this model
    /// calls them.
    fn power_supplies(&self) -> (String, String) {
        let find = |kind: &str, fallback: &str| {
            fs::read_dir(self.real(POWER_SUPPLY_DIR))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| format!("{POWER_SUPPLY_DIR}/{}", e.file_name().to_string_lossy()))
                .find(|dir| self.get(&format!("{dir}/type")) == kind)
                .unwrap_or_else(|| fallback.to_string())
        };
        (find("Mains", AC_DIR), find("Battery", BAT_DIR))
    }

    /// Delete a file or a whole directory of the tree.
    fn remove(&self, path: &str) {
        let real = self.real(path);
        if real.is_dir() {
            let _ = fs::remove_dir_all(real);
        } else {
            let _ = fs::remove_file(real);
        }
    }

    /// Wake or suspend the dGPU (PCI runtime power state).
    pub fn set_dgpu_active(&self, active: bool) {
        self.set(
            &format!("{PCI_DEVICES}/{DGPU_ADDR}/power/runtime_status"),
            if active { "active" } else { "suspended" },
        );
    }

    /// Provide the output the fake `nvidia-smi` returns.
    pub fn set_nvidia_smi(&self, temp: u32, power: f32, util: u32) {
        self.set(
            crate::gpu::FAKE_NVIDIA_SMI,
            &format!("{temp}, {power:.2}, {util}\n"),
        );
    }

    /// Add a process with open file descriptors pointing at `targets`.
    pub fn add_process(&self, pid: u32, name: &str, targets: &[&str]) {
        let dir = format!("/proc/{pid}");
        self.mkdir(&format!("{dir}/fd")).expect("create fake proc");
        self.set(&format!("{dir}/comm"), &format!("{name}\n"));
        for (fd, target) in targets.iter().enumerate() {
            let link = self.real(&format!("{dir}/fd/{fd}"));
            let _ = fs::remove_file(&link);
            std::os::unix::fs::symlink(target, link).expect("create fake fd link");
        }
    }

    pub fn remove_process(&self, pid: u32) {
        let _ = fs::remove_dir_all(self.real(&format!("/proc/{pid}")));
    }

    /// Add a HID device with its hidraw node. The node is a plain file that
    /// collects the reports sent to it, one line each.
    pub fn add_hid_device(
        &self,
        node: &str,
        vendor: u16,
        product: u16,
        name: &str,
        descriptor: &[u8],
    ) {
        let dir = format!("{HIDRAW_CLASS}/{node}/device");
        self.set(
            &format!("{dir}/uevent"),
            &format!(
                "DRIVER=hid-generic\nHID_ID=0003:{vendor:08X}:{product:08X}\nHID_NAME={name}\n\
                 HID_PHYS=usb-0000:00:14.0-6/input0\nHID_UNIQ=\n\
                 MODALIAS=hid:b0003g0001v{vendor:08X}p{product:08X}\n"
            ),
        );
        fs::write(self.real(&format!("{dir}/report_descriptor")), descriptor)
            .expect("write fake report descriptor");
        self.set(&format!("/dev/{node}"), "");
    }

    /// Turn the machine into a model whose keyboard lighting is only
    /// reachable through WMI: no HID lighting controller at all.
    pub fn remove_aura(&self) {
        if let Ok(entries) = fs::read_dir(self.real(HIDRAW_CLASS)) {
            for entry in entries.flatten() {
                let _ = fs::remove_dir_all(entry.path());
                let _ = fs::remove_file(self.real("/dev").join(entry.file_name()));
            }
        }
    }

    /// What was sent to a hidraw node, one `<transport> <hex>` line per
    /// report.
    pub fn hid_log(&self, node: &str) -> Vec<String> {
        self.get(&format!("/dev/{node}"))
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Reports sent to the keyboard's lighting controller.
    pub fn aura_log(&self) -> Vec<String> {
        self.hid_log(AURA_NODE)
    }

    /// The same as raw bytes.
    pub fn aura_reports(&self) -> Vec<Vec<u8>> {
        self.aura_log()
            .iter()
            .filter_map(|line| line.split_whitespace().nth(1).map(str::to_string))
            .map(|hex| {
                (0..hex.len() / 2)
                    .filter_map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok())
                    .collect()
            })
            .collect()
    }

    pub fn clear_aura_log(&self) {
        self.set(&format!("/dev/{AURA_NODE}"), "");
    }

    /// Make the lighting controller refuse one report type (`EPIPE`, like a
    /// stalled USB request), or accept both again.
    pub fn refuse_aura_reports(&self, transport: Option<Transport>) {
        self.set(
            &format!("/dev/{AURA_NODE}{REFUSE_SUFFIX}"),
            transport.map_or("", Transport::label),
        );
    }

    fn armoury_enum(&self, name: &str, value: &str, possible: &str, display: &str, rw: bool) {
        let dir = format!("{ARMOURY_DIR}/{name}");
        self.set(&format!("{dir}/current_value"), value);
        self.set(&format!("{dir}/possible_values"), possible);
        self.set(&format!("{dir}/type"), "enumeration");
        self.set(&format!("{dir}/display_name"), display);
        for file in ["possible_values", "type", "display_name"] {
            self.set_read_only(&format!("{dir}/{file}"));
        }
        if !rw {
            self.set_read_only(&format!("{dir}/current_value"));
        }
    }

    fn armoury_int(&self, name: &str, value: i64, default: i64, min: i64, max: i64, display: &str) {
        let dir = format!("{ARMOURY_DIR}/{name}");
        self.set(&format!("{dir}/current_value"), &value.to_string());
        for (file, content) in [
            ("default_value", default.to_string()),
            ("min_value", min.to_string()),
            ("max_value", max.to_string()),
            ("scalar_increment", "1".to_string()),
            ("type", "integer".to_string()),
            ("display_name", display.to_string()),
        ] {
            self.set(&format!("{dir}/{file}"), &content);
            self.set_read_only(&format!("{dir}/{file}"));
        }
    }

    fn set_dmi(&self, model: FakeModel) {
        let (product, board) = model.dmi();
        self.set(&format!("{DMI_DIR}/product_name"), &format!("{product}\n"));
        self.set(&format!("{DMI_DIR}/board_name"), &format!("{board}\n"));
        let family = product
            .split(' ')
            .take_while(|w| !w.starts_with(board))
            .collect::<Vec<_>>();
        self.set(
            &format!("{DMI_DIR}/product_family"),
            &format!("{}\n", family.join(" ")),
        );
        self.set(
            &format!("{DMI_DIR}/bios_version"),
            &format!("{board}.308\n"),
        );
        self.set(
            "/proc/cpuinfo",
            &format!(
                "processor\t: 0\nmodel name\t: {}\nflags\t\t: fpu vme\n",
                model.cpu()
            ),
        );
    }

    /// Turn the default tree into another model.
    fn specialise(&self, model: FakeModel) -> io::Result<()> {
        self.set_dmi(model);
        let plain = SysFs::with_root(&self.root);
        match model {
            FakeModel::ZephyrusG16 => {}
            FakeModel::StrixScar => {
                // A third fan with its own curve, and a PL3 limit.
                self.set(&format!("{HWMON_FANS_DIR}/fan3_input"), "0");
                self.set(&format!("{HWMON_FANS_DIR}/fan3_label"), "mid_fan");
                self.set(&format!("{HWMON_CURVES_DIR}/pwm3_enable"), "2");
                for point in 1..=CURVE_POINTS {
                    for what in ["temp", "pwm"] {
                        self.set(
                            &format!("{HWMON_CURVES_DIR}/pwm3_auto_point{point}_{what}"),
                            "0",
                        );
                    }
                }
                FakeFirmware::load_factory_curve(&plain, 3);
                self.armoury_int(
                    "ppt_pl1_spl",
                    80,
                    80,
                    28,
                    140,
                    "Set the CPU slow package limit",
                );
                self.armoury_int(
                    "ppt_pl2_sppt",
                    175,
                    175,
                    28,
                    175,
                    "Set the CPU fast package limit",
                );
                self.armoury_int(
                    "ppt_pl3_fppt",
                    175,
                    175,
                    28,
                    175,
                    "Set the CPU fastest package limit",
                );
                self.armoury_int(
                    "nv_tgp",
                    150,
                    150,
                    80,
                    150,
                    "Set the additional TGP on top of the base TGP",
                );
            }
            FakeModel::ZephyrusG14 => {
                self.amd_platform();
                self.remove(&format!("{ARMOURY_DIR}/nv_tgp"));
                self.remove(&format!("{ARMOURY_DIR}/nv_base_tgp"));
                self.armoury_int(
                    "ppt_pl1_spl",
                    80,
                    80,
                    15,
                    80,
                    "Set the CPU slow package limit",
                );
                self.armoury_int(
                    "ppt_pl2_sppt",
                    80,
                    80,
                    25,
                    80,
                    "Set the CPU fast package limit",
                );
                self.armoury_int(
                    "ppt_pl3_fppt",
                    80,
                    80,
                    35,
                    80,
                    "Set the CPU fastest package limit",
                );
                self.armoury_int("ppt_apu_sppt", 70, 70, 15, 80, "Set the APU package limit");
                self.armoury_int(
                    "ppt_platform_sppt",
                    100,
                    100,
                    30,
                    115,
                    "Set the platform package limit",
                );
                self.add_hid_device(
                    "hidraw2",
                    0x0b05,
                    0x193b,
                    "ASUSTeK Computer Inc. GA402 AniMe Matrix",
                    ANIME_DESCRIPTOR,
                );
            }
            FakeModel::TufA15 => {
                self.amd_platform();
                // An older kernel: no firmware-attributes class and no ACPI
                // platform profile, only the asus-nb-wmi files.
                self.remove("/sys/class/firmware-attributes");
                self.remove(PLATFORM_PROFILE);
                self.remove(PLATFORM_PROFILE_CHOICES);
                self.remove("/sys/module/asus_armoury");
                self.set(LEGACY_THERMAL_POLICY, "0");
                for (file, value) in [
                    ("ppt_pl1_spl", "65"),
                    ("ppt_pl2_sppt", "80"),
                    ("ppt_fppt", "90"),
                    ("ppt_apu_sppt", "45"),
                    ("ppt_platform_sppt", "90"),
                    ("nv_dynamic_boost", "20"),
                    ("nv_temp_target", "87"),
                ] {
                    self.set(&format!("{LEGACY_DIR}/{file}"), value);
                }
                self.set("/proc/sys/kernel/osrelease", "6.6.87-1-lts\n");
                // RGB through WMI; the keyboard is not a HID lighting device.
                self.remove_aura();
                self.add_hid_device(
                    "hidraw0",
                    0x2808,
                    0x0219,
                    "ASUF1209:00 2808:0219",
                    TOUCHPAD_DESCRIPTOR,
                );
            }
            FakeModel::Zenbook14 => {
                self.remove("/sys/class/firmware-attributes");
                self.remove("/sys/module/asus_armoury");
                self.remove(LEGACY_DIR);
                self.set(LEGACY_THERMAL_POLICY, "0");
                self.set(PLATFORM_PROFILE, "balanced\n");
                // One fan with a tachometer and nothing to tune.
                self.remove(HWMON_CURVES_DIR);
                for file in ["fan2_input", "fan2_label", "pwm2_enable"] {
                    self.remove(&format!("{HWMON_FANS_DIR}/{file}"));
                }
                // A white backlight and a hotkey HID device without lighting.
                for file in [
                    "kbd_rgb_mode",
                    "kbd_rgb_mode_index",
                    "kbd_rgb_state",
                    "kbd_rgb_state_index",
                ] {
                    self.remove(&format!("{KBD_LED}/{file}"));
                }
                self.remove_aura();
                self.add_hid_device(
                    "hidraw0",
                    0x0b05,
                    0x1b2c,
                    "ASUS Zenbook hotkeys",
                    HOTKEY_DESCRIPTOR,
                );
                // Integrated graphics only.
                self.remove(&format!("{PCI_DEVICES}/{DGPU_ADDR}"));
                self.remove(&format!("{PCI_DEVICES}/{DGPU_AUDIO_ADDR}"));
                // Differently named power supplies.
                let class = self.real(POWER_SUPPLY_DIR);
                fs::rename(class.join("ACAD"), class.join("AC0"))?;
                fs::rename(class.join("BAT1"), class.join("BAT0"))?;
                self.remove("/sys/class/hwmon/hwmon0");
                self.hwmon(0, "AC0");
                self.remove("/sys/class/hwmon/hwmon3");
                self.hwmon(3, "BAT0");
            }
        }
        Ok(())
    }

    /// An AMD processor: `k10temp` instead of `coretemp`, a Radeon iGPU.
    fn amd_platform(&self) {
        self.remove("/sys/class/hwmon/hwmon8");
        let k10temp = self.hwmon(8, "k10temp");
        self.set(&format!("{k10temp}/temp1_input"), "49000");
        self.set(&format!("{k10temp}/temp1_label"), "Tctl");
        self.remove(&format!("{PCI_DEVICES}/0000:00:02.0"));
        let _ = self.pci_device(
            "0000:65:00.0",
            ("0x1002", "0x15bf"),
            "0x030000",
            &["card1", "renderD128"],
        );
    }

    fn hwmon(&self, index: u32, name: &str) -> String {
        let dir = format!("/sys/class/hwmon/hwmon{index}");
        self.set(&format!("{dir}/name"), name);
        dir
    }

    fn pci_device(
        &self,
        addr: &str,
        id: (&str, &str),
        class: &str,
        drm: &[&str],
    ) -> io::Result<()> {
        let dir = format!("{PCI_DEVICES}/{addr}");
        let (vendor, device) = id;
        self.set(&format!("{dir}/vendor"), vendor);
        self.set(&format!("{dir}/device"), device);
        self.set(&format!("{dir}/class"), class);
        self.set(&format!("{dir}/remove"), "");
        self.set(&format!("{dir}/power/runtime_status"), "suspended");
        self.set(&format!("{dir}/power/control"), "auto");
        for node in drm {
            self.mkdir(&format!("{dir}/drm/{node}"))?;
        }
        Ok(())
    }

    fn populate(&self) -> io::Result<()> {
        // DMI. The serial numbers are here so that tests can prove that
        // nothing ever reads them.
        for (file, value) in [
            ("sys_vendor", "ASUSTeK COMPUTER INC."),
            ("board_vendor", "ASUSTeK COMPUTER INC."),
            ("product_family", "ROG Zephyrus G16"),
            ("bios_vendor", "American Megatrends International, LLC."),
            ("bios_version", "GU605CR.308"),
            ("bios_date", "03/14/2025"),
            ("product_serial", "S3CRETSERIAL0001"),
            ("board_serial", "S3CRETBOARD00002"),
            ("product_uuid", "5ec2e7aa-0000-4000-8000-5ec2e7000003"),
        ] {
            self.set(&format!("{DMI_DIR}/{file}"), &format!("{value}\n"));
        }
        self.set_dmi(FakeModel::ZephyrusG16);
        self.set("/proc/sys/kernel/osrelease", "7.3.6-3-cachyos\n");
        for module in ["asus_wmi", "asus_nb_wmi", "asus_armoury", "hid_asus"] {
            self.mkdir(&format!("/sys/module/{module}"))?;
        }

        // Performance profile
        self.set(PLATFORM_PROFILE, "quiet\n");
        self.set(PLATFORM_PROFILE_CHOICES, "quiet balanced performance\n");
        self.set_read_only(PLATFORM_PROFILE_CHOICES);

        // asus-armoury firmware attributes, as found on the GU605CR
        self.armoury_enum("boot_sound", "1", "0;1", "Set the boot POST sound", true);
        self.armoury_enum(
            "charge_mode",
            "18",
            "0;1;2",
            "Show the current mode of charging",
            false,
        );
        self.armoury_enum("dgpu_disable", "0", "0;1", "Disable the dGPU", true);
        self.armoury_enum(
            "gpu_mux_mode",
            "1",
            "0;1",
            "Set the GPU display MUX mode",
            true,
        );
        self.armoury_enum(
            "panel_overdrive",
            "1",
            "0;1",
            "Set the panel refresh overdrive",
            true,
        );
        let base = format!("{ARMOURY_DIR}/nv_base_tgp");
        self.set(&format!("{base}/current_value"), "80");
        self.set(&format!("{base}/type"), "integer");
        self.set(&format!("{base}/display_name"), "Read the base TGP value");
        self.set_read_only(&format!("{base}/current_value"));
        self.armoury_int(
            "nv_dynamic_boost",
            20,
            20,
            5,
            20,
            "Set the Nvidia dynamic boost limit",
        );
        self.armoury_int(
            "nv_temp_target",
            87,
            87,
            75,
            87,
            "Set the Nvidia max thermal limit",
        );
        self.armoury_int(
            "nv_tgp",
            105,
            90,
            80,
            105,
            "Set the additional TGP on top of the base TGP",
        );
        self.armoury_int(
            "ppt_pl1_spl",
            85,
            85,
            30,
            85,
            "Set the CPU slow package limit",
        );
        self.armoury_int(
            "ppt_pl2_sppt",
            110,
            110,
            38,
            110,
            "Set the CPU fast package limit",
        );
        self.set(&format!("{ARMOURY_DIR}/pending_reboot"), "0");

        // Deprecated asus-nb-wmi attributes (present alongside armoury)
        for (file, value) in [
            ("throttle_thermal_policy", "2"),
            ("ppt_pl1_spl", "85"),
            ("ppt_pl2_sppt", "110"),
            ("ppt_fppt", "0"),
            ("nv_dynamic_boost", "20"),
            ("nv_temp_target", "87"),
            ("dgpu_disable", "0"),
            ("gpu_mux_mode", "1"),
            ("panel_od", "1"),
            ("boot_sound", "1"),
        ] {
            self.set(&format!("{LEGACY_DIR}/{file}"), value);
        }

        // hwmon devices (numbering as observed; code must not rely on it)
        self.hwmon(0, "ACAD");
        let acpi_fan = self.hwmon(1, "acpi_fan");
        self.set(&format!("{acpi_fan}/fan1_input"), "0");
        let acpitz = self.hwmon(2, "acpitz");
        self.set(&format!("{acpitz}/temp1_input"), "48000");
        self.hwmon(3, "BAT1");
        let nvme = self.hwmon(4, "nvme");
        self.set(&format!("{nvme}/temp1_input"), "38850");
        let asus = self.hwmon(5, "asus");
        debug_assert_eq!(asus, HWMON_FANS_DIR);
        for (file, value) in [
            ("fan1_input", "0"),
            ("fan1_label", "cpu_fan"),
            ("fan2_input", "0"),
            ("fan2_label", "gpu_fan"),
            ("pwm1_enable", "2"),
            ("pwm2_enable", "0"),
        ] {
            self.set(&format!("{asus}/{file}"), value);
        }
        let curves = self.hwmon(6, HWMON_CURVES);
        debug_assert_eq!(curves, HWMON_CURVES_DIR);
        for fan in 1..=2u8 {
            self.set(&format!("{curves}/pwm{fan}_enable"), "2");
            for point in 1..=CURVE_POINTS {
                self.set(&format!("{curves}/pwm{fan}_auto_point{point}_temp"), "0");
                self.set(&format!("{curves}/pwm{fan}_auto_point{point}_pwm"), "0");
            }
        }
        let coretemp = self.hwmon(8, "coretemp");
        self.set(&format!("{coretemp}/temp1_input"), "51000");
        self.set(&format!("{coretemp}/temp1_label"), "Package id 0");
        let wifi = self.hwmon(10, "iwlwifi_1");
        self.set(&format!("{wifi}/temp1_input"), "44000");

        // Power supplies
        self.set(&format!("{AC_DIR}/type"), "Mains");
        self.set(&format!("{AC_DIR}/online"), "1");
        for (file, value) in [
            ("type", "Battery"),
            ("capacity", "100"),
            ("status", "Full"),
            ("current_now", "105000"),
            ("voltage_now", "17230000"),
            ("charge_control_end_threshold", "100"),
        ] {
            self.set(&format!("{BAT_DIR}/{file}"), value);
        }
        let usbc = "/sys/class/power_supply/ucsi-source-psy-USBC000:001";
        self.set(&format!("{usbc}/type"), "USB");
        self.set(&format!("{usbc}/online"), "0");

        // Keyboard backlight
        for (file, value) in [
            ("brightness", "3"),
            ("max_brightness", "3"),
            ("kbd_rgb_mode", ""),
            ("kbd_rgb_mode_index", "cmd mode red green blue speed"),
            ("kbd_rgb_state", ""),
            ("kbd_rgb_state_index", "cmd boot awake sleep shutdown"),
        ] {
            self.set(&format!("{KBD_LED}/{file}"), value);
        }

        // HID: the keyboard (with its lighting controller) and the touchpad
        self.mkdir(HIDRAW_CLASS)?;
        self.add_hid_device(
            AURA_NODE,
            0x0b05,
            0x19b6,
            "ITE Tech. Inc. ITE Device(8910)",
            AURA_DESCRIPTOR,
        );
        self.add_hid_device(
            "hidraw1",
            0x2808,
            0x0219,
            "ASUF1209:00 2808:0219",
            TOUCHPAD_DESCRIPTOR,
        );

        // PCI: Intel iGPU, NVIDIA dGPU with its HDMI audio function
        self.set(PCI_RESCAN, "");
        self.pci_device(
            "0000:00:02.0",
            ("0x8086", "0x7d51"),
            "0x030000",
            &["card1", "renderD128"],
        )?;
        self.pci_device(
            DGPU_ADDR,
            ("0x10de", "0x2f58"),
            "0x030000",
            &["card0", "renderD129"],
        )?;
        self.pci_device(DGPU_AUDIO_ADDR, ("0x10de", "0x22e9"), "0x040300", &[])?;

        // An idle process table
        self.add_process(1, "systemd", &["/dev/null"]);

        // The kernel fetched the factory curves for the boot profile.
        let fs = SysFs::with_root(&self.root);
        FakeFirmware::load_factory_curve(&fs, 1);
        FakeFirmware::load_factory_curve(&fs, 2);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    fn machine() -> (tempfile::TempDir, FakeMachine, SysFs) {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        (dir, m, fs)
    }

    #[test]
    fn profile_write_disables_custom_curves() {
        let (_d, _m, fs) = machine();
        fs.write(&format!("{HWMON_CURVES_DIR}/pwm1_enable"), "1")
            .unwrap();
        fs.write(&format!("{HWMON_CURVES_DIR}/pwm2_enable"), "1")
            .unwrap();
        fs.write(PLATFORM_PROFILE, "performance").unwrap();
        assert_eq!(
            fs.read(&format!("{HWMON_CURVES_DIR}/pwm1_enable")).unwrap(),
            "2"
        );
        assert_eq!(
            fs.read(&format!("{HWMON_CURVES_DIR}/pwm2_enable")).unwrap(),
            "2"
        );
        assert_eq!(
            fs.write(PLATFORM_PROFILE, "ludicrous").unwrap_err().errno(),
            Some(EINVAL)
        );
    }

    #[test]
    fn power_limits_need_an_active_fan_curve() {
        let (_d, m, fs) = machine();
        let pl1 = format!("{ARMOURY_DIR}/ppt_pl1_spl/current_value");
        assert_eq!(fs.write(&pl1, "50").unwrap_err().errno(), Some(EBUSY));
        // GPU tunables are not affected.
        fs.write(&format!("{ARMOURY_DIR}/nv_temp_target/current_value"), "80")
            .unwrap();

        fs.write(&format!("{HWMON_CURVES_DIR}/pwm1_enable"), "1")
            .unwrap();
        fs.write(&pl1, "50").unwrap();
        assert_eq!(fs.write(&pl1, "20").unwrap_err().errno(), Some(EINVAL));

        fs.write(&format!("{HWMON_CURVES_DIR}/pwm1_enable"), "2")
            .unwrap();
        assert!(fs.write(&pl1, "55").is_err());
        m.firmware().set_requires_fan_curve(false);
        fs.write(&pl1, "55").unwrap();
    }

    #[test]
    fn enable_three_loads_profile_defaults_and_resets_everything() {
        let (_d, m, fs) = machine();
        let point = format!("{HWMON_CURVES_DIR}/pwm1_auto_point2_temp");
        fs.write(&format!("{HWMON_CURVES_DIR}/pwm2_enable"), "1")
            .unwrap();
        fs.write(&point, "40").unwrap();
        fs.write(PLATFORM_PROFILE, "balanced").unwrap();
        fs.write(&format!("{HWMON_CURVES_DIR}/pwm2_enable"), "1")
            .unwrap();

        fs.write(&format!("{HWMON_CURVES_DIR}/pwm1_enable"), "3")
            .unwrap();
        assert_eq!(m.get(&point), "50", "balanced default");
        assert_eq!(m.get(&format!("{HWMON_CURVES_DIR}/pwm1_enable")), "2");
        assert_eq!(
            m.get(&format!("{HWMON_CURVES_DIR}/pwm2_enable")),
            "2",
            "the other fan loses its custom curve too"
        );
    }

    #[test]
    fn curve_enable_validates_like_the_kernel() {
        let (_d, _m, fs) = machine();
        fs.write(&format!("{HWMON_CURVES_DIR}/pwm1_auto_point3_pwm"), "1")
            .unwrap();
        let err = fs
            .write(&format!("{HWMON_CURVES_DIR}/pwm1_enable"), "1")
            .unwrap_err();
        assert_eq!(err.errno(), Some(EINVAL));
        assert!(fs
            .write(&format!("{HWMON_CURVES_DIR}/pwm1_enable"), "7")
            .is_err());
        assert!(fs
            .write(&format!("{HWMON_CURVES_DIR}/pwm1_auto_point3_pwm"), "300")
            .is_err());
    }

    #[test]
    fn gpu_switches_follow_firmware_rules() {
        let (_d, m, fs) = machine();
        let mux = format!("{ARMOURY_DIR}/gpu_mux_mode/current_value");
        let dgpu = format!("{ARMOURY_DIR}/dgpu_disable/current_value");

        fs.write(&dgpu, "1").unwrap();
        assert_eq!(fs.write(&mux, "0").unwrap_err().errno(), Some(ENODEV));
        fs.write(&dgpu, "0").unwrap();
        fs.write(&mux, "0").unwrap();
        assert_eq!(m.get(&format!("{ARMOURY_DIR}/pending_reboot")), "1");
        assert_eq!(fs.write(&dgpu, "1").unwrap_err().errno(), Some(EBUSY));
        assert!(matches!(
            fs.write(&format!("{ARMOURY_DIR}/charge_mode/current_value"), "1"),
            Err(Error::Io { .. })
        ));
    }

    #[test]
    fn pci_remove_and_rescan_move_the_device() {
        let (d, _m, fs) = machine();
        let dev = d.path().join("sys/bus/pci/devices").join(DGPU_ADDR);
        fs.write(&format!("{PCI_DEVICES}/{DGPU_ADDR}/remove"), "1")
            .unwrap();
        assert!(!dev.exists());

        // While the firmware keeps the dGPU off, a rescan finds nothing.
        let dgpu = format!("{ARMOURY_DIR}/dgpu_disable/current_value");
        fs.write(&dgpu, "1").unwrap();
        fs.write(PCI_RESCAN, "1").unwrap();
        assert!(!dev.exists());

        fs.write(&dgpu, "0").unwrap();
        fs.write(PCI_RESCAN, "1").unwrap();
        assert!(dev.join("vendor").exists());
    }

    #[test]
    fn miscellaneous_range_checks() {
        let (_d, _m, fs) = machine();
        assert!(fs
            .write(&format!("{BAT_DIR}/charge_control_end_threshold"), "101")
            .is_err());
        assert!(fs.write(&format!("{KBD_LED}/brightness"), "4").is_err());
        assert!(fs
            .write(&format!("{KBD_LED}/kbd_rgb_mode"), "2 0 0 0 0 0")
            .is_err());
        assert!(fs
            .write(&format!("{KBD_LED}/kbd_rgb_mode"), "1 0 255 0 0")
            .is_err());
        fs.write(&format!("{KBD_LED}/kbd_rgb_mode"), "1 0 255 0 0 1")
            .unwrap();
    }
}
