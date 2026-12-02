// SPDX-License-Identifier: GPL-3.0-or-later

//! Intel RAPL package power limits (`/sys/class/powercap`).
//!
//! The asus-armoury driver refuses CPU limits below a per-model floor (30 W
//! sustained on a Zephyrus G16, for example), while G-Helper on Windows goes
//! down to 5 W. The CPU's own RAPL limits have no such floor and are enforced
//! by the processor on top of whatever the firmware allows, so a limit below
//! the firmware's minimum is applied as: firmware at its minimum, RAPL at the
//! wanted value. Both the MSR (`intel-rapl`) and the MMIO (`intel-rapl-mmio`)
//! interfaces are written, since the CPU enforces the lower of the two.

use crate::{Result, SysFs};

/// Lowest CPU limit asus-helper offers when RAPL is available, in watts.
pub const CPU_FLOOR_W: i64 = 5;

/// The firmware attributes RAPL can take below their kernel minimum, with
/// the RAPL constraint each one maps to (0 = long term / PL1, 1 = short
/// term / PL2).
pub const RAPL_LIMITS: [(&str, u8); 2] = [("ppt_pl1_spl", 0), ("ppt_pl2_sppt", 1)];

const ZONES: [&str; 2] = [
    "/sys/class/powercap/intel-rapl:0",
    "/sys/class/powercap/intel-rapl-mmio:0",
];

/// The RAPL package zones of this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rapl {
    zones: Vec<String>,
}

impl Rapl {
    /// Package zones with writable PL1 and PL2; `None` on machines without
    /// Intel RAPL (AMD, or the driver not loaded).
    pub fn discover(fs: &SysFs) -> Option<Rapl> {
        let zones: Vec<String> = ZONES
            .iter()
            .filter(|z| {
                fs.read_opt(&format!("{z}/name"))
                    .is_some_and(|n| n.trim().starts_with("package"))
                    && (0..2).all(|c| fs.exists(&format!("{z}/constraint_{c}_power_limit_uw")))
            })
            .map(|z| z.to_string())
            .collect();
        (!zones.is_empty()).then_some(Rapl { zones })
    }

    /// The (PL1, PL2) limits in microwatts as the first zone reports them.
    pub fn read_uw(&self, fs: &SysFs) -> Option<(i64, i64)> {
        let zone = self.zones.first()?;
        let get = |c: u8| fs.read_i64_opt(&format!("{zone}/constraint_{c}_power_limit_uw"));
        Some((get(0)?, get(1)?))
    }

    /// Write PL1 and PL2 (microwatts) to every zone.
    pub fn write_uw(&self, fs: &SysFs, pl1: i64, pl2: i64) -> Result<()> {
        for zone in &self.zones {
            fs.write(
                &format!("{zone}/constraint_0_power_limit_uw"),
                &pl1.to_string(),
            )?;
            fs.write(
                &format!("{zone}/constraint_1_power_limit_uw"),
                &pl2.to_string(),
            )?;
        }
        Ok(())
    }
}

/// The RAPL constraint for a firmware attribute, if RAPL can extend it.
pub fn constraint_for(name: &str) -> Option<u8> {
    RAPL_LIMITS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, c)| *c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(zones: &[&str]) -> (tempfile::TempDir, SysFs) {
        let dir = tempfile::tempdir().unwrap();
        let fs = SysFs::with_root(dir.path());
        for z in zones {
            let base = dir.path().join(z.trim_start_matches('/'));
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(base.join("name"), "package-0\n").unwrap();
            std::fs::write(base.join("constraint_0_power_limit_uw"), "110000000\n").unwrap();
            std::fs::write(base.join("constraint_1_power_limit_uw"), "110000000\n").unwrap();
        }
        (dir, fs)
    }

    #[test]
    fn absent_without_zones() {
        let (_d, fs) = fake(&[]);
        assert_eq!(Rapl::discover(&fs), None);
    }

    #[test]
    fn writes_every_zone() {
        let (_d, fs) = fake(&ZONES);
        let rapl = Rapl::discover(&fs).unwrap();
        assert_eq!(rapl.read_uw(&fs), Some((110_000_000, 110_000_000)));
        rapl.write_uw(&fs, 15_000_000, 20_000_000).unwrap();
        for z in ZONES {
            assert_eq!(
                fs.read_i64_opt(&format!("{z}/constraint_0_power_limit_uw")),
                Some(15_000_000)
            );
            assert_eq!(
                fs.read_i64_opt(&format!("{z}/constraint_1_power_limit_uw")),
                Some(20_000_000)
            );
        }
    }

    #[test]
    fn maps_cpu_limits_only() {
        assert_eq!(constraint_for("ppt_pl1_spl"), Some(0));
        assert_eq!(constraint_for("ppt_pl2_sppt"), Some(1));
        assert_eq!(constraint_for("nv_tgp"), None);
    }
}
