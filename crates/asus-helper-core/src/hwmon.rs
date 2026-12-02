// SPDX-License-Identifier: GPL-3.0-or-later

//! hwmon lookup and temperature sensors.

use crate::sysfs::SysFs;

pub const HWMON_CLASS: &str = "/sys/class/hwmon";

/// Find a hwmon device directory by its `name`. hwmon numbering is not
/// stable across boots, so devices are always located this way.
pub fn find(fs: &SysFs, name: &str) -> Option<String> {
    let mut entries = fs.list_dir(HWMON_CLASS).ok()?;
    // Numeric order (hwmon10 after hwmon9) keeps the choice deterministic
    // when two devices share a name.
    entries.sort_by_key(|e| {
        e.trim_start_matches("hwmon")
            .parse::<u32>()
            .unwrap_or(u32::MAX)
    });
    entries.into_iter().find_map(|entry| {
        let dir = format!("{HWMON_CLASS}/{entry}");
        (fs.read_opt(&format!("{dir}/name")).as_deref() == Some(name)).then_some(dir)
    })
}

fn read_millidegrees(fs: &SysFs, path: &str) -> Option<f32> {
    let raw = fs.read_i64_opt(path)?;
    // Reject obviously bogus readings (disconnected sensors report extremes).
    (-40_000..=150_000)
        .contains(&raw)
        .then_some(raw as f32 / 1000.0)
}

/// CPU package temperature in °C.
///
/// Intel exposes it as `coretemp` temp1 ("Package id 0"); AMD as `k10temp`
/// temp1 (Tctl). The ACPI thermal zone is the last resort.
pub fn cpu_temp(fs: &SysFs) -> Option<f32> {
    for name in ["coretemp", "k10temp", "zenpower", "acpitz"] {
        if let Some(dir) = find(fs, name) {
            if let Some(t) = read_millidegrees(fs, &format!("{dir}/temp1_input")) {
                return Some(t);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeMachine;

    #[test]
    fn finds_devices_by_name_not_number() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        assert_eq!(
            find(&fs, "asus").as_deref(),
            Some("/sys/class/hwmon/hwmon5")
        );
        assert_eq!(
            find(&fs, "asus_custom_fan_curve").as_deref(),
            Some("/sys/class/hwmon/hwmon6")
        );
        assert_eq!(find(&fs, "nope"), None);

        // Renumbering between boots must not matter.
        std::fs::rename(
            dir.path().join("sys/class/hwmon/hwmon6"),
            dir.path().join("sys/class/hwmon/hwmon12"),
        )
        .unwrap();
        assert_eq!(
            find(&fs, "asus_custom_fan_curve").as_deref(),
            Some("/sys/class/hwmon/hwmon12")
        );
    }

    #[test]
    fn reads_cpu_package_temperature_with_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        m.set("/sys/class/hwmon/hwmon8/temp1_input", "51000");
        assert_eq!(cpu_temp(&fs), Some(51.0));

        std::fs::remove_dir_all(dir.path().join("sys/class/hwmon/hwmon8")).unwrap();
        m.set("/sys/class/hwmon/hwmon2/temp1_input", "47500");
        assert_eq!(cpu_temp(&fs), Some(47.5));

        m.set("/sys/class/hwmon/hwmon2/temp1_input", "-274000");
        assert_eq!(cpu_temp(&fs), None);
    }
}
