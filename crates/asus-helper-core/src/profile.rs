// SPDX-License-Identifier: GPL-3.0-or-later

//! Firmware performance profile (ACPI `platform_profile`).
//!
//! Changing the profile makes the ASUS firmware forget custom power limits
//! and the kernel disables custom fan curves, so callers must re-apply those
//! after every profile write.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::sysfs::SysFs;

pub const PLATFORM_PROFILE: &str = "/sys/firmware/acpi/platform_profile";
pub const PLATFORM_PROFILE_CHOICES: &str = "/sys/firmware/acpi/platform_profile_choices";
/// Deprecated asus-wmi attribute: 0 = default, 1 = overboost, 2 = silent.
pub const LEGACY_THERMAL_POLICY: &str = "/sys/devices/platform/asus-nb-wmi/throttle_thermal_policy";

/// The three firmware profiles asus-helper builds its modes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    Quiet,
    Balanced,
    Performance,
}

impl Profile {
    pub const ALL: [Profile; 3] = [Profile::Quiet, Profile::Balanced, Profile::Performance];

    /// Name used by the kernel.
    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Quiet => "quiet",
            Profile::Balanced => "balanced",
            Profile::Performance => "performance",
        }
    }

    /// Name shown to the user.
    pub fn label(self) -> &'static str {
        match self {
            Profile::Quiet => "Silent",
            Profile::Balanced => "Balanced",
            Profile::Performance => "Turbo",
        }
    }

    /// Kernel spellings accepted for this profile, most specific first.
    fn kernel_names(self) -> &'static [&'static str] {
        match self {
            Profile::Quiet => &["quiet", "low-power"],
            Profile::Balanced => &["balanced"],
            Profile::Performance => &["performance", "balanced-performance"],
        }
    }

    fn from_kernel(name: &str) -> Option<Profile> {
        Profile::ALL
            .into_iter()
            .find(|p| p.kernel_names().contains(&name))
    }

    fn legacy_value(self) -> &'static str {
        match self {
            Profile::Balanced => "0",
            Profile::Performance => "1",
            Profile::Quiet => "2",
        }
    }

    fn from_legacy(value: &str) -> Option<Profile> {
        match value {
            "0" => Some(Profile::Balanced),
            "1" => Some(Profile::Performance),
            "2" => Some(Profile::Quiet),
            _ => None,
        }
    }
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Profile {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "quiet" | "silent" | "low-power" => Ok(Profile::Quiet),
            "balanced" => Ok(Profile::Balanced),
            "performance" | "turbo" => Ok(Profile::Performance),
            other => Err(Error::invalid(format!(
                "unknown profile {other:?} (expected quiet, balanced or performance)"
            ))),
        }
    }
}

#[derive(Debug, Clone)]
enum Backend {
    /// Generic ACPI platform profile with the choices the firmware offers.
    Acpi { choices: Vec<String> },
    /// Old asus-wmi numeric attribute.
    LegacyPolicy,
}

/// Handle on whichever profile interface the kernel provides.
#[derive(Debug, Clone)]
pub struct PlatformProfile {
    backend: Backend,
}

impl PlatformProfile {
    pub fn discover(fs: &SysFs) -> Option<Self> {
        if fs.exists(PLATFORM_PROFILE) {
            let choices = fs
                .read_opt(PLATFORM_PROFILE_CHOICES)
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_string)
                .collect();
            return Some(Self {
                backend: Backend::Acpi { choices },
            });
        }
        if fs.exists(LEGACY_THERMAL_POLICY) {
            return Some(Self {
                backend: Backend::LegacyPolicy,
            });
        }
        None
    }

    /// Profiles the firmware offers.
    pub fn available(&self) -> Vec<Profile> {
        match &self.backend {
            Backend::Acpi { choices } => Profile::ALL
                .into_iter()
                .filter(|p| self.kernel_name(*p, choices).is_some())
                .collect(),
            Backend::LegacyPolicy => Profile::ALL.to_vec(),
        }
    }

    fn kernel_name(&self, profile: Profile, choices: &[String]) -> Option<&'static str> {
        profile
            .kernel_names()
            .iter()
            .copied()
            .find(|n| choices.iter().any(|c| c == n))
    }

    /// Current profile; `None` when the kernel reports something asus-helper does
    /// not model (for example `custom`).
    pub fn get(&self, fs: &SysFs) -> Result<Option<Profile>> {
        match &self.backend {
            Backend::Acpi { .. } => Ok(Profile::from_kernel(&fs.read(PLATFORM_PROFILE)?)),
            Backend::LegacyPolicy => Ok(Profile::from_legacy(&fs.read(LEGACY_THERMAL_POLICY)?)),
        }
    }

    /// Write the profile unconditionally. Even re-writing the current value
    /// reaches the firmware and resets its limits and fan curves, which the
    /// daemon relies on to return to firmware defaults.
    pub fn set(&self, fs: &SysFs, profile: Profile) -> Result<()> {
        match &self.backend {
            Backend::Acpi { choices } => {
                let name = self.kernel_name(profile, choices).ok_or_else(|| {
                    Error::Unsupported(format!("the {} profile", profile.label()))
                })?;
                fs.write(PLATFORM_PROFILE, name)
            }
            Backend::LegacyPolicy => fs.write(LEGACY_THERMAL_POLICY, profile.legacy_value()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeMachine;

    #[test]
    fn discovers_choices_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let pp = PlatformProfile::discover(&fs).unwrap();
        assert_eq!(pp.available(), Profile::ALL.to_vec());
        assert_eq!(pp.get(&fs).unwrap(), Some(Profile::Quiet));
        pp.set(&fs, Profile::Performance).unwrap();
        assert_eq!(m.get(PLATFORM_PROFILE), "performance");
        assert_eq!(pp.get(&fs).unwrap(), Some(Profile::Performance));
    }

    #[test]
    fn maps_alternative_kernel_names() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        m.set(PLATFORM_PROFILE_CHOICES, "low-power balanced");
        m.set(PLATFORM_PROFILE, "low-power");
        let fs = m.plain_fs();
        let pp = PlatformProfile::discover(&fs).unwrap();
        assert_eq!(pp.available(), vec![Profile::Quiet, Profile::Balanced]);
        assert_eq!(pp.get(&fs).unwrap(), Some(Profile::Quiet));
        assert!(matches!(
            pp.set(&fs, Profile::Performance),
            Err(Error::Unsupported(_))
        ));
        m.set(PLATFORM_PROFILE, "custom");
        assert_eq!(pp.get(&fs).unwrap(), None);
    }

    #[test]
    fn falls_back_to_legacy_thermal_policy() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        std::fs::remove_file(dir.path().join("sys/firmware/acpi/platform_profile")).unwrap();
        let fs = m.plain_fs();
        let pp = PlatformProfile::discover(&fs).unwrap();
        assert_eq!(pp.get(&fs).unwrap(), Some(Profile::Quiet));
        pp.set(&fs, Profile::Performance).unwrap();
        assert_eq!(m.get(LEGACY_THERMAL_POLICY), "1");
    }

    #[test]
    fn parses_user_spellings() {
        assert_eq!("Turbo".parse::<Profile>().unwrap(), Profile::Performance);
        assert_eq!("silent".parse::<Profile>().unwrap(), Profile::Quiet);
        assert!("warp".parse::<Profile>().is_err());
    }
}
