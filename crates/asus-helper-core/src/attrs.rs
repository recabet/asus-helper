// SPDX-License-Identifier: GPL-3.0-or-later

//! ASUS firmware attributes (power limits, GPU switches, panel options).
//!
//! The modern interface is the `asus-armoury` firmware-attributes class; each
//! attribute is a directory describing its own type and range. Nothing is
//! hardcoded: the set of attributes and their ranges differ between models
//! and, for the power tunables, even between AC and battery operation, so
//! ranges are re-read right before every write.
//!
//! Kernels without `asus-armoury` expose a flat set of files below
//! `asus-nb-wmi`; those carry no range information, so the bounds the kernel
//! itself enforces are used instead.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::sysfs::SysFs;

pub const ARMOURY_DIR: &str = "/sys/class/firmware-attributes/asus-armoury/attributes";
pub const LEGACY_DIR: &str = "/sys/devices/platform/asus-nb-wmi";

pub const DGPU_DISABLE: &str = "dgpu_disable";
pub const GPU_MUX_MODE: &str = "gpu_mux_mode";
pub const DGPU_POWER_STATE: &str = "dgpu_power_state";
pub const PANEL_OVERDRIVE: &str = "panel_overdrive";
pub const BOOT_SOUND: &str = "boot_sound";

/// Simple switches a client may set directly. Everything else is either a
/// per-mode power limit, owned by the GPU mode logic, or deliberately not
/// writable through asus-helper (for example `apu_mem`).
pub const USER_TOGGLES: &[&str] = &[
    PANEL_OVERDRIVE,
    BOOT_SOUND,
    "mini_led_mode",
    "mcu_powersave",
    "panel_hd_mode",
    "screen_auto_brightness",
];

/// Shape and range of an attribute as the kernel describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AttrKind {
    Integer {
        min: i64,
        max: i64,
        step: i64,
        default: Option<i64>,
    },
    Enumeration {
        values: Vec<i64>,
    },
    /// Value without any range description; informational only.
    Info,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttrSource {
    Armoury,
    Legacy,
}

/// One discovered attribute.
#[derive(Debug, Clone)]
pub struct FwAttr {
    /// Canonical (asus-armoury) name.
    pub name: String,
    pub display_name: Option<String>,
    /// Kind as seen at discovery time. Use [`FwAttrs::kind_now`] before
    /// validating a write.
    pub kind: AttrKind,
    pub read_only: bool,
    pub source: AttrSource,
    value_path: String,
    /// Directory holding the range files (armoury only).
    dir: Option<String>,
}

impl FwAttr {
    pub fn value_path(&self) -> &str {
        &self.value_path
    }

    /// Per-mode power tunables: writable integers in the `ppt_`/`nv_` families.
    pub fn is_power_limit(&self) -> bool {
        !self.read_only
            && matches!(self.kind, AttrKind::Integer { .. })
            && (is_ppt(&self.name) || self.name.starts_with("nv_"))
    }

    /// Human readable label and unit.
    pub fn label(&self) -> (String, &'static str) {
        let (label, unit) = match self.name.as_str() {
            // Intel calls the three CPU limits PL1 to PL3, AMD SPL, sPPT
            // and fPPT. The last two only exist on all-AMD machines.
            "ppt_pl1_spl" => ("CPU sustained (PL1 / SPL)", "W"),
            "ppt_pl2_sppt" => ("CPU boost (PL2 / sPPT)", "W"),
            "ppt_pl3_fppt" | "ppt_fppt" => ("CPU fast boost (PL3 / fPPT)", "W"),
            "ppt_apu_sppt" => ("APU boost (sPPT)", "W"),
            "ppt_platform_sppt" => ("Platform boost (sPPT)", "W"),
            "nv_tgp" => ("GPU power (TGP)", "W"),
            "nv_dynamic_boost" => ("GPU dynamic boost", "W"),
            "nv_temp_target" => ("GPU temperature target", "°C"),
            "nv_base_tgp" => ("GPU base power", "W"),
            PANEL_OVERDRIVE => ("Panel overdrive", ""),
            BOOT_SOUND => ("Boot sound", ""),
            "mini_led_mode" => ("Mini-LED mode", ""),
            "mcu_powersave" => ("MCU power saving", ""),
            "panel_hd_mode" => ("Panel FHD mode", ""),
            "screen_auto_brightness" => ("Automatic screen brightness", ""),
            _ => {
                return (
                    self.display_name
                        .clone()
                        .unwrap_or_else(|| self.name.clone()),
                    "",
                )
            }
        };
        (label.to_string(), unit)
    }
}

/// CPU package power tunables. On some models the kernel only accepts them
/// while a custom fan curve is active.
pub fn is_ppt(name: &str) -> bool {
    name.starts_with("ppt_")
}

/// Where a power limit goes in a list: the CPU limits from sustained to
/// peak, then the platform ones, then the GPU's.
pub fn limit_rank(name: &str) -> u8 {
    const ORDER: [&str; 8] = [
        "ppt_pl1_spl",
        "ppt_pl2_sppt",
        "ppt_pl3_fppt",
        "ppt_apu_sppt",
        "ppt_platform_sppt",
        "nv_tgp",
        "nv_dynamic_boost",
        "nv_temp_target",
    ];
    match ORDER.iter().position(|n| *n == name) {
        Some(index) if index < 5 => index as u8,
        // Limits this list does not know: CPU ones after the known CPU
        // ones, the rest at the end.
        None if is_ppt(name) => 5,
        Some(index) => index as u8 + 1,
        None => u8::MAX,
    }
}

/// Result of a validated attribute write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Written {
    /// The attribute already held the value; nothing was written.
    Unchanged,
    /// Written and confirmed by reading back.
    Verified,
    /// Written, but the kernel reports a different value afterwards.
    Mismatch { read_back: i64 },
    /// Written; the attribute cannot be read back.
    Unverified,
}

impl Written {
    pub fn wrote(self) -> bool {
        !matches!(self, Written::Unchanged)
    }
}

#[derive(Debug, Clone, Copy)]
enum LegacyKind {
    Int(i64, i64),
    Bool,
}

/// `(file, canonical name, kind)` for the deprecated asus-nb-wmi attributes.
/// Integer bounds are the ones hardcoded in `asus-wmi.c`.
const LEGACY_ATTRS: &[(&str, &str, LegacyKind)] = &[
    ("ppt_pl1_spl", "ppt_pl1_spl", LegacyKind::Int(5, 250)),
    ("ppt_pl2_sppt", "ppt_pl2_sppt", LegacyKind::Int(5, 250)),
    ("ppt_fppt", "ppt_pl3_fppt", LegacyKind::Int(5, 250)),
    ("ppt_apu_sppt", "ppt_apu_sppt", LegacyKind::Int(5, 130)),
    (
        "ppt_platform_sppt",
        "ppt_platform_sppt",
        LegacyKind::Int(5, 130),
    ),
    (
        "nv_dynamic_boost",
        "nv_dynamic_boost",
        LegacyKind::Int(5, 25),
    ),
    ("nv_temp_target", "nv_temp_target", LegacyKind::Int(75, 87)),
    ("dgpu_disable", DGPU_DISABLE, LegacyKind::Bool),
    ("gpu_mux_mode", GPU_MUX_MODE, LegacyKind::Bool),
    ("panel_od", PANEL_OVERDRIVE, LegacyKind::Bool),
    ("boot_sound", BOOT_SOUND, LegacyKind::Bool),
    ("mcu_powersave", "mcu_powersave", LegacyKind::Bool),
];

/// The set of firmware attributes found on this machine.
#[derive(Debug, Clone, Default)]
pub struct FwAttrs {
    attrs: BTreeMap<String, FwAttr>,
    pending_reboot: Option<String>,
    source: Option<AttrSource>,
}

impl FwAttrs {
    /// Discover attributes, preferring asus-armoury over the legacy files.
    pub fn discover(fs: &SysFs) -> Self {
        if fs.is_dir(ARMOURY_DIR) {
            Self::discover_armoury(fs)
        } else if fs.is_dir(LEGACY_DIR) {
            Self::discover_legacy(fs)
        } else {
            Self::default()
        }
    }

    fn discover_armoury(fs: &SysFs) -> Self {
        let mut attrs = BTreeMap::new();
        let mut pending_reboot = None;
        for name in fs.list_dir(ARMOURY_DIR).unwrap_or_default() {
            let dir = format!("{ARMOURY_DIR}/{name}");
            if !fs.is_dir(&dir) {
                if name == "pending_reboot" {
                    pending_reboot = Some(dir);
                }
                continue;
            }
            let value_path = format!("{dir}/current_value");
            if !fs.exists(&value_path) {
                continue;
            }
            let Some(kind) = read_armoury_kind(fs, &dir) else {
                tracing::debug!(attr = %name, "skipping attribute with unparsable description");
                continue;
            };
            let read_only = matches!(kind, AttrKind::Info) || !fs.is_writable(&value_path);
            attrs.insert(
                name.clone(),
                FwAttr {
                    display_name: fs.read_opt(&format!("{dir}/display_name")),
                    name,
                    kind,
                    read_only,
                    source: AttrSource::Armoury,
                    value_path,
                    dir: Some(dir),
                },
            );
        }
        Self {
            attrs,
            pending_reboot,
            source: Some(AttrSource::Armoury),
        }
    }

    fn discover_legacy(fs: &SysFs) -> Self {
        let mut attrs = BTreeMap::new();
        for (file, name, kind) in LEGACY_ATTRS {
            let value_path = format!("{LEGACY_DIR}/{file}");
            if !fs.exists(&value_path) {
                continue;
            }
            let kind = match *kind {
                LegacyKind::Int(min, max) => AttrKind::Integer {
                    min,
                    max,
                    step: 1,
                    default: None,
                },
                LegacyKind::Bool => AttrKind::Enumeration { values: vec![0, 1] },
            };
            attrs.insert(
                name.to_string(),
                FwAttr {
                    name: name.to_string(),
                    display_name: None,
                    kind,
                    read_only: !fs.is_writable(&value_path),
                    source: AttrSource::Legacy,
                    value_path,
                    dir: None,
                },
            );
        }
        let source = (!attrs.is_empty()).then_some(AttrSource::Legacy);
        Self {
            attrs,
            pending_reboot: None,
            source,
        }
    }

    pub fn source(&self) -> Option<AttrSource> {
        self.source
    }

    pub fn is_empty(&self) -> bool {
        self.attrs.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&FwAttr> {
        self.attrs.get(name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.attrs.contains_key(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &FwAttr> {
        self.attrs.values()
    }

    fn require(&self, name: &str) -> Result<&FwAttr> {
        self.get(name)
            .ok_or_else(|| Error::Unsupported(format!("firmware attribute {name}")))
    }

    /// Current value as reported by the kernel. For the power tunables this
    /// is the last value the kernel accepted; the firmware keeps it in force
    /// until another one is written (a profile change does not reset it).
    pub fn read(&self, fs: &SysFs, name: &str) -> Result<i64> {
        fs.read_i64(&self.require(name)?.value_path)
    }

    pub fn read_opt(&self, fs: &SysFs, name: &str) -> Option<i64> {
        self.read(fs, name).ok()
    }

    /// The attribute's kind with its range read live from the kernel.
    pub fn kind_now(&self, fs: &SysFs, name: &str) -> Result<AttrKind> {
        let attr = self.require(name)?;
        match &attr.dir {
            Some(dir) => Ok(read_armoury_kind(fs, dir).unwrap_or_else(|| attr.kind.clone())),
            None => Ok(attr.kind.clone()),
        }
    }

    /// Validate a value against the live range. Never writes.
    pub fn check(&self, fs: &SysFs, name: &str, value: i64) -> Result<()> {
        let attr = self.require(name)?;
        if attr.read_only {
            return Err(Error::invalid(format!("{name} is read-only")));
        }
        match self.kind_now(fs, name)? {
            AttrKind::Integer { min, max, step, .. } => {
                if min >= max {
                    return Err(Error::invalid(format!(
                        "{name} cannot be adjusted in the current power state"
                    )));
                }
                if value < min || value > max {
                    return Err(Error::invalid(format!(
                        "{name} = {value} is outside the allowed range {min}..{max}"
                    )));
                }
                if step > 1 && (value - min) % step != 0 {
                    return Err(Error::invalid(format!(
                        "{name} = {value} is not a multiple of the step {step} from {min}"
                    )));
                }
                Ok(())
            }
            AttrKind::Enumeration { values } => {
                if values.contains(&value) {
                    Ok(())
                } else {
                    Err(Error::invalid(format!(
                        "{name} = {value} is not one of the allowed values {values:?}"
                    )))
                }
            }
            AttrKind::Info => Err(Error::invalid(format!("{name} is read-only"))),
        }
    }

    /// Fit a stored integer value into the live range. Returns `None` when
    /// the attribute cannot be adjusted right now (degenerate range, as the
    /// kernel reports for GPU tunables on battery).
    pub fn clamp(&self, fs: &SysFs, name: &str, value: i64) -> Result<Option<i64>> {
        match self.kind_now(fs, name)? {
            AttrKind::Integer { min, max, step, .. } => {
                if min >= max {
                    return Ok(None);
                }
                let mut v = value.clamp(min, max);
                if step > 1 {
                    v -= (v - min) % step;
                }
                Ok(Some(v))
            }
            _ => Ok(Some(value)),
        }
    }

    /// The default the kernel reports for an integer attribute, when it can
    /// be written right now: the attribute is writable, its range is not
    /// collapsed and the default lies inside it. `None` otherwise.
    pub fn restorable_default(&self, fs: &SysFs, name: &str) -> Option<i64> {
        let attr = self.get(name)?;
        if attr.read_only {
            return None;
        }
        match self.kind_now(fs, name).ok()? {
            AttrKind::Integer {
                min,
                max,
                step,
                default: Some(default),
            } if min < max
                && (min..=max).contains(&default)
                && (step <= 1 || (default - min) % step == 0) =>
            {
                Some(default)
            }
            _ => None,
        }
    }

    /// Validate and write. With `force` false the write is skipped when the
    /// kernel already reports the value.
    pub fn write(&self, fs: &SysFs, name: &str, value: i64, force: bool) -> Result<Written> {
        self.check(fs, name, value)?;
        let path = &self.require(name)?.value_path;
        if !force && fs.read_i64_opt(path) == Some(value) {
            return Ok(Written::Unchanged);
        }
        fs.write(path, &value.to_string())?;
        Ok(match fs.read_i64_opt(path) {
            Some(v) if v == value => Written::Verified,
            Some(read_back) => Written::Mismatch { read_back },
            None => Written::Unverified,
        })
    }

    /// Whether the firmware has a change queued that needs a reboot.
    pub fn pending_reboot(&self, fs: &SysFs) -> bool {
        self.pending_reboot
            .as_ref()
            .and_then(|p| fs.read_i64_opt(p))
            .is_some_and(|v| v != 0)
    }
}

fn read_armoury_kind(fs: &SysFs, dir: &str) -> Option<AttrKind> {
    let kind = fs.read_opt(&format!("{dir}/type"));
    let min = fs.read_i64_opt(&format!("{dir}/min_value"));
    let max = fs.read_i64_opt(&format!("{dir}/max_value"));
    let possible = fs.read_opt(&format!("{dir}/possible_values"));

    let integer = |min: i64, max: i64| AttrKind::Integer {
        min,
        max,
        step: fs
            .read_i64_opt(&format!("{dir}/scalar_increment"))
            .filter(|s| *s > 0)
            .unwrap_or(1),
        default: fs.read_i64_opt(&format!("{dir}/default_value")),
    };

    match (kind.as_deref(), min, max, possible) {
        (Some("enumeration"), _, _, Some(values)) | (None, None, None, Some(values)) => {
            parse_possible_values(&values).map(|values| AttrKind::Enumeration { values })
        }
        (Some("integer") | None, Some(min), Some(max), _) => Some(integer(min, max)),
        (Some("integer"), _, _, _) => Some(AttrKind::Info),
        _ => None,
    }
}

/// Parse `0;1;2`. Attributes with non-numeric choices are not modelled.
fn parse_possible_values(raw: &str) -> Option<Vec<i64>> {
    let values: Option<Vec<i64>> = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<i64>().ok())
        .collect();
    values.filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeMachine;

    #[test]
    fn limits_are_listed_cpu_first() {
        let mut names = vec![
            "nv_temp_target",
            "nv_dynamic_boost",
            "nv_tgp",
            "ppt_new_thing",
            "ppt_platform_sppt",
            "ppt_apu_sppt",
            "ppt_pl3_fppt",
            "ppt_pl2_sppt",
            "ppt_pl1_spl",
            "zz_unknown",
        ];
        names.sort_by_key(|n| limit_rank(n));
        assert_eq!(
            names,
            [
                "ppt_pl1_spl",
                "ppt_pl2_sppt",
                "ppt_pl3_fppt",
                "ppt_apu_sppt",
                "ppt_platform_sppt",
                "ppt_new_thing",
                "nv_tgp",
                "nv_dynamic_boost",
                "nv_temp_target",
                "zz_unknown",
            ]
        );
    }

    fn machine() -> (tempfile::TempDir, FakeMachine) {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        (dir, m)
    }

    #[test]
    fn defaults_are_only_offered_when_they_can_be_written() {
        let (_d, m) = machine();
        let fs = m.fs();
        let attrs = FwAttrs::discover(&fs);
        assert_eq!(attrs.restorable_default(&fs, "ppt_pl1_spl"), Some(85));
        assert_eq!(attrs.restorable_default(&fs, "nv_tgp"), Some(90));
        // Read-only, enumerations and unknown names have none.
        assert_eq!(attrs.restorable_default(&fs, "nv_base_tgp"), None);
        assert_eq!(attrs.restorable_default(&fs, PANEL_OVERDRIVE), None);
        assert_eq!(attrs.restorable_default(&fs, "ppt_nonexistent"), None);

        // On battery the GPU tunables have no range: nothing to restore to.
        m.set_ac(false);
        assert_eq!(attrs.restorable_default(&fs, "nv_tgp"), None);
        assert_eq!(attrs.restorable_default(&fs, "ppt_pl1_spl"), Some(85));
        m.set_ac(true);

        // A default outside the range the kernel accepts is not trusted.
        m.set(&format!("{ARMOURY_DIR}/ppt_pl1_spl/default_value"), "120");
        assert_eq!(attrs.restorable_default(&fs, "ppt_pl1_spl"), None);
        // No default_value file at all (as on kernels without it).
        std::fs::remove_file(fs.resolve(&format!("{ARMOURY_DIR}/ppt_pl2_sppt/default_value")))
            .unwrap();
        assert_eq!(attrs.restorable_default(&fs, "ppt_pl2_sppt"), None);
    }

    #[test]
    fn discovers_armoury_attributes_with_ranges() {
        let (_d, m) = machine();
        let fs = m.fs();
        let attrs = FwAttrs::discover(&fs);
        assert_eq!(attrs.source(), Some(AttrSource::Armoury));

        let pl1 = attrs.get("ppt_pl1_spl").unwrap();
        assert_eq!(
            pl1.kind,
            AttrKind::Integer {
                min: 30,
                max: 85,
                step: 1,
                default: Some(85)
            }
        );
        assert!(pl1.is_power_limit());
        assert!(!pl1.read_only);

        let mux = attrs.get(GPU_MUX_MODE).unwrap();
        assert_eq!(mux.kind, AttrKind::Enumeration { values: vec![0, 1] });
        assert!(!mux.is_power_limit());

        // Value-only and permission-restricted attributes are read-only.
        let base = attrs.get("nv_base_tgp").unwrap();
        assert_eq!(base.kind, AttrKind::Info);
        assert!(base.read_only);
        assert!(attrs.get("charge_mode").unwrap().read_only);

        // The plain `pending_reboot` file is not an attribute.
        assert!(!attrs.contains("pending_reboot"));
        assert!(!attrs.pending_reboot(&fs));

        let limits: Vec<&str> = attrs
            .iter()
            .filter(|a| a.is_power_limit())
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(
            limits,
            vec![
                "nv_dynamic_boost",
                "nv_temp_target",
                "nv_tgp",
                "ppt_pl1_spl",
                "ppt_pl2_sppt"
            ]
        );
    }

    #[test]
    fn missing_interfaces_yield_an_empty_set() {
        let dir = tempfile::tempdir().unwrap();
        let fs = SysFs::with_root(dir.path());
        let attrs = FwAttrs::discover(&fs);
        assert!(attrs.is_empty());
        assert_eq!(attrs.source(), None);
        assert!(matches!(
            attrs.read(&fs, "ppt_pl1_spl"),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn validates_against_discovered_range() {
        let (_d, m) = machine();
        let fs = m.fs();
        let attrs = FwAttrs::discover(&fs);
        assert!(attrs.check(&fs, "ppt_pl1_spl", 30).is_ok());
        assert!(attrs.check(&fs, "ppt_pl1_spl", 85).is_ok());
        assert!(matches!(
            attrs.check(&fs, "ppt_pl1_spl", 29),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            attrs.check(&fs, "ppt_pl1_spl", 86),
            Err(Error::Invalid(_))
        ));
        assert!(attrs.check(&fs, PANEL_OVERDRIVE, 1).is_ok());
        assert!(attrs.check(&fs, PANEL_OVERDRIVE, 2).is_err());
        assert!(attrs.check(&fs, "nv_base_tgp", 80).is_err());
        assert!(attrs.check(&fs, "charge_mode", 1).is_err());
        assert!(matches!(
            attrs.check(&fs, "ppt_pl3_fppt", 60),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn ranges_are_read_live_and_degenerate_ranges_block_writes() {
        let (_d, m) = machine();
        let fs = m.fs();
        let attrs = FwAttrs::discover(&fs);
        assert_eq!(attrs.clamp(&fs, "nv_tgp", 200).unwrap(), Some(105));
        assert_eq!(attrs.clamp(&fs, "nv_tgp", 10).unwrap(), Some(80));

        // On battery the kernel swaps in a different table for this model.
        m.set_ac(false);
        assert_eq!(attrs.clamp(&fs, "nv_tgp", 100).unwrap(), None);
        assert!(attrs.check(&fs, "nv_tgp", 100).is_err());
        assert!(attrs.check(&fs, "ppt_pl1_spl", 50).is_ok());
        m.set_ac(true);
        assert!(attrs.check(&fs, "nv_tgp", 100).is_ok());
    }

    #[test]
    fn write_skips_unchanged_and_verifies() {
        let (_d, m) = machine();
        let fs = m.fs();
        let attrs = FwAttrs::discover(&fs);
        assert_eq!(
            attrs.write(&fs, BOOT_SOUND, 1, false).unwrap(),
            Written::Unchanged
        );
        assert!(fs.writes().is_empty());
        assert_eq!(
            attrs.write(&fs, BOOT_SOUND, 0, false).unwrap(),
            Written::Verified
        );
        assert_eq!(attrs.read(&fs, BOOT_SOUND).unwrap(), 0);
        // Forced writes go out even when the value matches.
        assert_eq!(
            attrs.write(&fs, BOOT_SOUND, 0, true).unwrap(),
            Written::Verified
        );
        assert_eq!(fs.writes().len(), 2);
        // Out-of-range values never reach the file.
        assert!(attrs.write(&fs, "nv_temp_target", 95, true).is_err());
        assert_eq!(fs.writes().len(), 2);
    }

    #[test]
    fn falls_back_to_legacy_files() {
        let (d, m) = machine();
        std::fs::remove_dir_all(d.path().join("sys/class/firmware-attributes")).unwrap();
        let fs = m.plain_fs();
        let attrs = FwAttrs::discover(&fs);
        assert_eq!(attrs.source(), Some(AttrSource::Legacy));
        // Legacy file names are mapped to the canonical ones.
        assert!(attrs.contains(PANEL_OVERDRIVE));
        assert!(attrs.contains("ppt_pl3_fppt"));
        assert_eq!(
            attrs.get("nv_temp_target").unwrap().kind,
            AttrKind::Integer {
                min: 75,
                max: 87,
                step: 1,
                default: None
            }
        );
        assert!(attrs.check(&fs, "nv_temp_target", 90).is_err());
        attrs.write(&fs, PANEL_OVERDRIVE, 0, false).unwrap();
        assert_eq!(m.get("/sys/devices/platform/asus-nb-wmi/panel_od"), "0");
    }

    #[test]
    fn parses_possible_values() {
        assert_eq!(parse_possible_values("0;1;2\n"), Some(vec![0, 1, 2]));
        assert_eq!(parse_possible_values("0;1;"), Some(vec![0, 1]));
        assert_eq!(parse_possible_values("on;off"), None);
        assert_eq!(parse_possible_values(""), None);
    }
}
