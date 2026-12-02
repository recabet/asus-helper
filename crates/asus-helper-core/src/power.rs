// SPDX-License-Identifier: GPL-3.0-or-later

//! Battery and AC adapter (`/sys/class/power_supply`).

use crate::error::{Error, Result};
use crate::sysfs::SysFs;

pub const POWER_SUPPLY_CLASS: &str = "/sys/class/power_supply";

/// Lowest charge limit asus-helper accepts. The kernel takes anything from 0,
/// but very low limits only strand the machine without charge.
pub const MIN_CHARGE_LIMIT: u8 = 20;
pub const MAX_CHARGE_LIMIT: u8 = 100;

/// Power supplies found on this machine, by type rather than by name.
#[derive(Debug, Clone, Default)]
pub struct PowerSupplies {
    battery: Option<String>,
    mains: Vec<String>,
}

/// Snapshot of the system battery.
#[derive(Debug, Clone, PartialEq)]
pub struct BatteryReading {
    pub capacity: Option<u8>,
    /// Kernel status string: `Charging`, `Discharging`, `Full`, `Not charging`.
    pub state: String,
    /// Positive while charging, negative while discharging.
    pub power_w: Option<f32>,
}

impl PowerSupplies {
    pub fn discover(fs: &SysFs) -> Self {
        let mut found = Self::default();
        for name in fs.list_dir(POWER_SUPPLY_CLASS).unwrap_or_default() {
            let dir = format!("{POWER_SUPPLY_CLASS}/{name}");
            match fs.read_opt(&format!("{dir}/type")).as_deref() {
                Some("Battery") => {
                    // Skip batteries of peripherals (mice, headsets).
                    let scope = fs.read_opt(&format!("{dir}/scope"));
                    if scope.as_deref() != Some("Device") && found.battery.is_none() {
                        found.battery = Some(dir);
                    }
                }
                Some("Mains") => found.mains.push(dir),
                _ => {}
            }
        }
        found
    }

    pub fn has_battery(&self) -> bool {
        self.battery.is_some()
    }

    /// Short name of the battery device (for example `BAT1`).
    pub fn battery_name(&self) -> Option<&str> {
        self.battery.as_deref().and_then(|d| d.rsplit('/').next())
    }

    /// Whether the machine runs on external power. `None` when it cannot be
    /// determined.
    pub fn ac_online(&self, fs: &SysFs) -> Option<bool> {
        let mut seen = false;
        for dir in &self.mains {
            if let Some(v) = fs.read_i64_opt(&format!("{dir}/online")) {
                seen = true;
                if v != 0 {
                    return Some(true);
                }
            }
        }
        if seen {
            return Some(false);
        }
        // No adapter device: infer from the battery.
        let state = fs.read_opt(&format!("{}/status", self.battery.as_ref()?))?;
        Some(state != "Discharging")
    }

    pub fn battery(&self, fs: &SysFs) -> Option<BatteryReading> {
        let dir = self.battery.as_ref()?;
        let state = fs
            .read_opt(&format!("{dir}/status"))
            .unwrap_or_else(|| "Unknown".to_string());
        let capacity = fs
            .read_i64_opt(&format!("{dir}/capacity"))
            .and_then(|v| u8::try_from(v.clamp(0, 100)).ok());

        // Prefer the direct reading (µW); otherwise current (µA) x voltage (µV).
        let watts = fs
            .read_i64_opt(&format!("{dir}/power_now"))
            .map(|uw| uw as f64 / 1e6)
            .or_else(|| {
                let ua = fs.read_i64_opt(&format!("{dir}/current_now"))?;
                let uv = fs.read_i64_opt(&format!("{dir}/voltage_now"))?;
                Some(ua as f64 * uv as f64 / 1e12)
            })
            .map(|w| w.abs());
        let power_w = watts.map(|w| {
            let signed = if state == "Discharging" { -w } else { w };
            signed as f32
        });

        Some(BatteryReading {
            capacity,
            state,
            power_w,
        })
    }

    fn threshold_path(&self) -> Option<String> {
        self.battery
            .as_ref()
            .map(|d| format!("{d}/charge_control_end_threshold"))
    }

    pub fn supports_charge_limit(&self, fs: &SysFs) -> bool {
        self.threshold_path().is_some_and(|p| fs.exists(&p))
    }

    /// The charge limit the kernel currently reports. ASUS firmware cannot
    /// be queried, so this is 100 after boot until something sets it.
    pub fn charge_limit(&self, fs: &SysFs) -> Option<u8> {
        let v = fs.read_i64_opt(&self.threshold_path()?)?;
        u8::try_from(v).ok()
    }

    /// Set the charge limit. With `force` false the write is skipped when
    /// the kernel already reports the value. Returns whether it wrote.
    pub fn set_charge_limit(&self, fs: &SysFs, percent: u8, force: bool) -> Result<bool> {
        validate_charge_limit(percent)?;
        let path = self
            .threshold_path()
            .filter(|p| fs.exists(p))
            .ok_or_else(|| Error::Unsupported("a battery charge limit".into()))?;
        let value = percent.to_string();
        let wrote = if force {
            fs.write(&path, &value)?;
            true
        } else {
            fs.write_if_changed(&path, &value)?
        };
        if wrote && self.charge_limit(fs) != Some(percent) {
            return Err(Error::Other(format!(
                "charge limit reads back as {:?} after writing {percent}",
                self.charge_limit(fs)
            )));
        }
        Ok(wrote)
    }
}

pub fn validate_charge_limit(percent: u8) -> Result<()> {
    if (MIN_CHARGE_LIMIT..=MAX_CHARGE_LIMIT).contains(&percent) {
        Ok(())
    } else {
        Err(Error::invalid(format!(
            "charge limit {percent}% is outside {MIN_CHARGE_LIMIT}..{MAX_CHARGE_LIMIT}%"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeMachine;

    #[test]
    fn discovers_by_type() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let ps = PowerSupplies::discover(&fs);
        assert_eq!(ps.battery_name(), Some("BAT1"));
        assert_eq!(ps.ac_online(&fs), Some(true));
        m.set_ac(false);
        assert_eq!(ps.ac_online(&fs), Some(false));
    }

    #[test]
    fn reads_battery_power_with_sign() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let ps = PowerSupplies::discover(&fs);
        let bat = "/sys/class/power_supply/BAT1";
        m.set(&format!("{bat}/status"), "Discharging");
        m.set(&format!("{bat}/current_now"), "1500000");
        m.set(&format!("{bat}/voltage_now"), "16000000");
        m.set(&format!("{bat}/capacity"), "73");
        let r = ps.battery(&fs).unwrap();
        assert_eq!(r.capacity, Some(73));
        assert_eq!(r.power_w, Some(-24.0));

        m.set(&format!("{bat}/status"), "Charging");
        assert_eq!(ps.battery(&fs).unwrap().power_w, Some(24.0));

        // power_now wins when present.
        std::fs::write(
            dir.path().join("sys/class/power_supply/BAT1/power_now"),
            "30000000",
        )
        .unwrap();
        assert_eq!(ps.battery(&fs).unwrap().power_w, Some(30.0));
    }

    #[test]
    fn charge_limit_is_validated_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let ps = PowerSupplies::discover(&fs);
        assert!(ps.supports_charge_limit(&fs));
        assert_eq!(ps.charge_limit(&fs), Some(100));

        assert!(ps.set_charge_limit(&fs, 19, false).is_err());
        assert!(ps.set_charge_limit(&fs, 101, false).is_err());
        assert!(fs.writes().is_empty());

        assert!(!ps.set_charge_limit(&fs, 100, false).unwrap());
        assert!(fs.writes().is_empty());
        assert!(ps.set_charge_limit(&fs, 80, false).unwrap());
        assert_eq!(ps.charge_limit(&fs), Some(80));
        assert!(ps.set_charge_limit(&fs, 80, true).unwrap());
        assert_eq!(fs.writes().len(), 2);
    }

    #[test]
    fn machines_without_battery_are_handled() {
        let dir = tempfile::tempdir().unwrap();
        let fs = SysFs::with_root(dir.path());
        let ps = PowerSupplies::discover(&fs);
        assert!(!ps.has_battery());
        assert_eq!(ps.ac_online(&fs), None);
        assert!(ps.battery(&fs).is_none());
        assert!(matches!(
            ps.set_charge_limit(&fs, 80, false),
            Err(Error::Unsupported(_))
        ));
    }
}
