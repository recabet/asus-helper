// SPDX-License-Identifier: GPL-3.0-or-later

//! Persistent configuration (`/etc/asus-helper/config.toml`).
//!
//! The file is owned by the daemon. It is hand-editable, so everything read
//! from it is normalised and re-validated; hardware-specific checks (limit
//! ranges) happen in the daemon when values are applied.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::aura::Transport;
use crate::error::{Error, Result};
use crate::fan::{Fan, FanCurve};
use crate::gpu::GpuMode;
use crate::gpu_clocks::{ClockRanges, GpuClocks};
use crate::keyboard::{KbdRgb, LightingZones, PowerStates};
use crate::power::validate_charge_limit;
use crate::profile::Profile;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/asus-helper/config.toml";

/// The built-in modes, in cycling order, with their firmware profile.
pub const BUILTIN_MODES: [(&str, Profile); 3] = [
    ("Silent", Profile::Quiet),
    ("Balanced", Profile::Balanced),
    ("Turbo", Profile::Performance),
];
pub const DEFAULT_MODE: &str = "Balanced";
pub const MAX_MODES: usize = 16;
pub const MAX_MODE_NAME: usize = 24;

fn is_false(v: &bool) -> bool {
    !*v
}

/// A performance mode: a firmware profile plus optional overrides.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModeConfig {
    pub name: String,
    /// Firmware profile the mode is built on.
    pub base: Profile,
    /// Custom power limits by firmware attribute name. Attributes not
    /// listed stay at the firmware default for the profile.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub limits: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_curve: Option<FanCurve>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_curve: Option<FanCurve>,
    /// Curve of the third fan, on models that have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid_curve: Option<FanCurve>,
    /// Set when a curve was stored with `--force` past the safety guard.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_unsafe_curves: bool,
    /// NVIDIA dGPU clock offsets and core clock cap. Unset values leave the
    /// driver default.
    #[serde(default, skip_serializing_if = "GpuClocks::is_default")]
    pub gpu_clocks: GpuClocks,
}

impl ModeConfig {
    pub fn new(name: impl Into<String>, base: Profile) -> Self {
        Self {
            name: name.into(),
            base,
            limits: BTreeMap::new(),
            cpu_curve: None,
            gpu_curve: None,
            mid_curve: None,
            allow_unsafe_curves: false,
            gpu_clocks: GpuClocks::default(),
        }
    }

    pub fn curve(&self, fan: Fan) -> Option<&FanCurve> {
        match fan {
            Fan::Cpu => self.cpu_curve.as_ref(),
            Fan::Gpu => self.gpu_curve.as_ref(),
            Fan::Mid => self.mid_curve.as_ref(),
        }
    }

    pub fn set_curve(&mut self, fan: Fan, curve: Option<FanCurve>) {
        match fan {
            Fan::Cpu => self.cpu_curve = curve,
            Fan::Gpu => self.gpu_curve = curve,
            Fan::Mid => self.mid_curve = curve,
        }
    }

    pub fn has_overrides(&self) -> bool {
        !self.limits.is_empty() || Fan::ALL.into_iter().any(|fan| self.curve(fan).is_some())
    }

    pub fn is_builtin(&self) -> bool {
        is_builtin(&self.name)
    }
}

/// Automatic mode selection by power source.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoMode {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_ac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_battery: Option<String>,
}

impl AutoMode {
    /// The mode to use for a power source, when auto switching is on.
    pub fn target(&self, ac_online: bool) -> Option<&str> {
        if !self.enabled {
            return None;
        }
        if ac_online {
            self.on_ac.as_deref()
        } else {
            self.on_battery.as_deref()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardConfig {
    /// Lighting effect, re-applied on start and resume (it cannot be read
    /// back from the hardware).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rgb: Option<KbdRgb>,
    /// In which power states each lighting zone is on; re-applied like the
    /// effect. WMI keyboards only use the `keyboard` entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zones: Option<LightingZones>,
    /// The keyboard's power states as stored before lighting zones existed.
    /// Only read; `normalize` folds it into `zones`.
    #[serde(rename = "rgb_state", skip_serializing)]
    pub legacy_rgb_state: Option<PowerStates>,
    /// Report type used to talk to a USB lighting controller: `"feature"`
    /// (the default) or `"output"`.
    #[serde(skip_serializing_if = "is_default_transport")]
    pub aura_transport: Transport,
}

fn is_default_transport(transport: &Transport) -> bool {
    *transport == Transport::default()
}

/// Daemon behaviour knobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Pause after a profile write before limits and curves are re-applied.
    pub settle_ms: u64,
    /// Whether CPU power limits need an active custom fan curve on this
    /// model. Unset: detected from the kernel's refusal at first use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ppt_needs_fan_curve: Option<bool>,
    /// Follow profile changes made outside asus-helper (kernel hotkey handling,
    /// other tools) instead of ignoring them.
    pub follow_external_profile: bool,
}

pub const MIN_SETTLE_MS: u64 = 100;
pub const MAX_SETTLE_MS: u64 = 2000;

impl Default for Settings {
    fn default() -> Self {
        Self {
            settle_ms: 300,
            ppt_needs_fan_curve: None,
            follow_external_profile: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub active_mode: String,
    /// GPU mode to maintain. Unset: the daemon leaves the GPU switches alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_mode: Option<GpuMode>,
    /// Battery charge limit in percent, re-applied on every start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub battery_limit: Option<u8>,
    pub auto_mode: AutoMode,
    pub keyboard: KeyboardConfig,
    pub settings: Settings,
    #[serde(rename = "mode")]
    pub modes: Vec<ModeConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            active_mode: DEFAULT_MODE.to_string(),
            gpu_mode: None,
            battery_limit: None,
            auto_mode: AutoMode::default(),
            keyboard: KeyboardConfig::default(),
            settings: Settings::default(),
            modes: BUILTIN_MODES
                .iter()
                .map(|(name, base)| ModeConfig::new(*name, *base))
                .collect(),
        }
    }
}

pub fn is_builtin(name: &str) -> bool {
    BUILTIN_MODES
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case(name))
}

/// Mode names are short and plain so they are safe in a shell, a TOML key
/// and a tray menu.
pub fn validate_mode_name(name: &str) -> Result<()> {
    let ok_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '+' | '.'));
    if name.is_empty()
        || name.len() > MAX_MODE_NAME
        || !ok_chars
        || name != name.trim()
        || !name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return Err(Error::invalid(format!(
            "invalid mode name {name:?}: use 1-{MAX_MODE_NAME} letters, digits, spaces or -_+. \
             starting with a letter or digit"
        )));
    }
    Ok(())
}

impl Config {
    pub fn mode(&self, name: &str) -> Option<&ModeConfig> {
        self.modes
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
    }

    pub fn mode_mut(&mut self, name: &str) -> Option<&mut ModeConfig> {
        self.modes
            .iter_mut()
            .find(|m| m.name.eq_ignore_ascii_case(name))
    }

    /// Look a mode up by (case-insensitive) name, as an error for clients.
    pub fn require_mode(&self, name: &str) -> Result<&ModeConfig> {
        self.mode(name).ok_or_else(|| {
            let known: Vec<&str> = self.modes.iter().map(|m| m.name.as_str()).collect();
            Error::invalid(format!(
                "unknown mode {name:?} (available: {})",
                known.join(", ")
            ))
        })
    }

    pub fn active(&self) -> &ModeConfig {
        self.mode(&self.active_mode)
            .or_else(|| self.mode(DEFAULT_MODE))
            .unwrap_or(&self.modes[0])
    }

    /// The mode after the active one, wrapping around.
    pub fn next_mode_name(&self) -> String {
        let idx = self
            .modes
            .iter()
            .position(|m| m.name.eq_ignore_ascii_case(&self.active_mode))
            .unwrap_or(0);
        self.modes[(idx + 1) % self.modes.len()].name.clone()
    }

    /// The built-in mode that sits on a firmware profile.
    pub fn builtin_for(profile: Profile) -> &'static str {
        BUILTIN_MODES
            .iter()
            .find(|(_, p)| *p == profile)
            .map(|(n, _)| *n)
            .unwrap_or(DEFAULT_MODE)
    }

    /// Bring a freshly parsed configuration into a consistent state.
    /// Returns a description of everything that had to be corrected.
    pub fn normalize(&mut self) -> Vec<String> {
        let mut notes = Vec::new();

        if let Some(keyboard) = self.keyboard.legacy_rgb_state.take() {
            self.keyboard.zones.get_or_insert(LightingZones {
                keyboard,
                ..LightingZones::default()
            });
        }

        // Built-in modes always exist, first, with their fixed profile.
        let mut modes: Vec<ModeConfig> = Vec::with_capacity(self.modes.len() + 3);
        for (name, base) in BUILTIN_MODES {
            let mut mode = self
                .modes
                .iter()
                .find(|m| m.name.eq_ignore_ascii_case(name))
                .cloned()
                .unwrap_or_else(|| ModeConfig::new(name, base));
            if mode.base != base {
                notes.push(format!("built-in mode {name} must use the {base} profile"));
            }
            mode.name = name.to_string();
            mode.base = base;
            modes.push(mode);
        }
        for mode in &self.modes {
            if is_builtin(&mode.name) {
                continue;
            }
            if let Err(e) = validate_mode_name(&mode.name) {
                notes.push(format!("dropped mode: {e}"));
            } else if modes
                .iter()
                .any(|m| m.name.eq_ignore_ascii_case(&mode.name))
            {
                notes.push(format!("dropped duplicate mode {:?}", mode.name));
            } else if modes.len() >= MAX_MODES {
                notes.push(format!("dropped mode {:?}: too many modes", mode.name));
            } else {
                modes.push(mode.clone());
            }
        }
        self.modes = modes;

        // Curves must be structurally valid, and safe unless explicitly forced.
        for mode in &mut self.modes {
            for fan in Fan::ALL {
                let Some(curve) = mode.curve(fan).copied() else {
                    continue;
                };
                let problem = curve.validate().err().or_else(|| {
                    if mode.allow_unsafe_curves {
                        None
                    } else {
                        curve.check_safety().err()
                    }
                });
                if let Some(e) = problem {
                    notes.push(format!(
                        "mode {}: dropped {} fan curve: {e}",
                        mode.name,
                        fan.label()
                    ));
                    mode.set_curve(fan, None);
                }
            }
        }

        // GPU clocks must stay within the safety ranges; the GPU's own
        // limits are checked when they are applied.
        for mode in &mut self.modes {
            let clocks = mode.gpu_clocks.normalized();
            if let Err(e) = ClockRanges::safe().validate(&clocks) {
                notes.push(format!(
                    "mode {}: dropped GPU clock settings: {e}",
                    mode.name
                ));
                mode.gpu_clocks = GpuClocks::default();
            } else {
                mode.gpu_clocks = clocks;
            }
        }

        match self.mode(&self.active_mode).map(|m| m.name.clone()) {
            Some(name) => self.active_mode = name,
            None => {
                notes.push(format!(
                    "unknown active mode {:?}, using {DEFAULT_MODE}",
                    self.active_mode
                ));
                self.active_mode = DEFAULT_MODE.to_string();
            }
        }

        let known: Vec<String> = self.modes.iter().map(|m| m.name.clone()).collect();
        let canonical = |name: &str| known.iter().find(|k| k.eq_ignore_ascii_case(name)).cloned();
        for (label, slot) in [
            ("AC", &mut self.auto_mode.on_ac),
            ("battery", &mut self.auto_mode.on_battery),
        ] {
            if let Some(name) = slot.clone() {
                *slot = canonical(&name);
                if slot.is_none() {
                    notes.push(format!("auto mode: unknown {label} mode {name:?}"));
                }
            }
        }

        if let Some(limit) = self.battery_limit {
            if let Err(e) = validate_charge_limit(limit) {
                notes.push(format!("ignored battery limit: {e}"));
                self.battery_limit = None;
            }
        }

        let settle = self.settings.settle_ms.clamp(MIN_SETTLE_MS, MAX_SETTLE_MS);
        if settle != self.settings.settle_ms {
            notes.push(format!("settle_ms clamped to {settle}"));
            self.settings.settle_ms = settle;
        }

        notes
    }

    pub fn from_toml(text: &str) -> Result<(Self, Vec<String>)> {
        let (mut config, mut notes) = match toml::from_str::<Config>(text) {
            Ok(config) => (config, Vec::new()),
            Err(e) => Self::without_bad_curves(text).ok_or_else(|| Error::Config(e.to_string()))?,
        };
        notes.extend(config.normalize());
        Ok((config, notes))
    }

    /// One malformed fan curve (a hand edit with seven points, say) would
    /// make the whole file unreadable and lose every setting in it, the GPU
    /// mode included. Drop such curves and keep the rest; `None` if that
    /// does not help.
    fn without_bad_curves(text: &str) -> Option<(Self, Vec<String>)> {
        let mut value: toml::Value = toml::from_str(text).ok()?;
        let mut notes = Vec::new();
        for mode in value.get_mut("mode")?.as_array_mut()? {
            let Some(table) = mode.as_table_mut() else {
                continue;
            };
            let name = table
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("?")
                .to_string();
            for key in ["cpu_curve", "gpu_curve", "mid_curve"] {
                let bad = table
                    .get(key)
                    .is_some_and(|v| v.clone().try_into::<FanCurve>().is_err());
                if bad {
                    table.remove(key);
                    notes.push(format!("ignored the invalid {key} of mode {name}"));
                }
            }
        }
        if notes.is_empty() {
            return None;
        }
        let config: Config = value.try_into().ok()?;
        Some((config, notes))
    }

    pub fn to_toml(&self) -> Result<String> {
        // Not the "pretty" variant: it spreads every curve point over
        // four lines.
        toml::to_string(self).map_err(|e| Error::Config(e.to_string()))
    }

    /// Load the configuration; a missing file yields the defaults.
    pub fn load(path: &Path) -> Result<(Self, Vec<String>)> {
        match fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Self::default(), Vec::new())),
            Err(e) => Err(Error::Config(format!("{}: {e}", path.display()))),
        }
    }

    /// Write atomically (temporary file + rename) so a crash never leaves a
    /// truncated configuration behind.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = self.to_toml()?;
        let err = |e: std::io::Error| Error::Config(format!("{}: {e}", path.display()));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(err)?;
        }
        let tmp = path.with_extension("toml.tmp");
        {
            let mut file = fs::File::create(&tmp).map_err(err)?;
            file.write_all(HEADER.as_bytes()).map_err(err)?;
            file.write_all(text.as_bytes()).map_err(err)?;
            file.sync_all().map_err(err)?;
        }
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).map_err(err)?;
        fs::rename(&tmp, path).map_err(err)
    }
}

const HEADER: &str =
    "# asus-helper configuration. Managed by asus-helperd; edit while the daemon is stopped\n\
# or use the `asus-helper` command. Fan curves are [temperature °C, duty %] pairs.\n\n";

#[cfg(test)]
mod tests {

    #[test]
    fn one_bad_curve_does_not_lose_the_rest_of_the_config() {
        let text = r#"
active_mode = "Turbo"
gpu_mode = "eco"

[[mode]]
name = "Turbo"
base = "performance"
cpu_curve = [[30, 0], [40, 10], [50, 20], [60, 30], [70, 40], [80, 60], [90, 80]]
gpu_curve = "30:0,40:10,50:20,60:35,70:50,80:70,90:85,100:100"
"#;
        let (config, notes) = Config::from_toml(text).unwrap();
        assert_eq!(config.gpu_mode, Some(crate::gpu::GpuMode::Eco));
        let turbo = config.mode("Turbo").unwrap();
        assert!(turbo.cpu_curve.is_none());
        assert!(turbo.gpu_curve.is_some());
        assert!(
            notes
                .iter()
                .any(|n| n.contains("cpu_curve") && n.contains("Turbo")),
            "{notes:?}"
        );
        // Anything else that is wrong still fails.
        assert!(Config::from_toml("active_mode = [").is_err());
    }
    use super::*;
    use crate::keyboard::{Color, RgbMode, RgbSpeed};

    fn sample() -> Config {
        let mut c = Config {
            active_mode: "Turbo".into(),
            gpu_mode: Some(GpuMode::Optimized),
            battery_limit: Some(80),
            auto_mode: AutoMode {
                enabled: true,
                on_ac: Some("Turbo".into()),
                on_battery: Some("Silent".into()),
            },
            ..Config::default()
        };
        c.keyboard.rgb = Some(KbdRgb {
            mode: RgbMode::Breathe,
            color: Color::new(255, 64, 0),
            speed: RgbSpeed::Fast,
        });
        c.keyboard.zones = Some(LightingZones {
            lightbar: PowerStates::ALL_OFF,
            lid: PowerStates {
                sleep: true,
                ..PowerStates::default()
            },
            ..LightingZones::default()
        });
        c.settings.ppt_needs_fan_curve = Some(true);
        let turbo = c.mode_mut("turbo").unwrap();
        turbo.limits.insert("ppt_pl1_spl".into(), 80);
        turbo.limits.insert("nv_tgp".into(), 105);
        turbo.gpu_clocks = GpuClocks {
            core_offset: Some(150),
            mem_offset: Some(1000),
            max_clock: None,
        };
        turbo.cpu_curve = Some(
            "30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:100"
                .parse()
                .unwrap(),
        );
        let mut custom = ModeConfig::new("Night coding", Profile::Quiet);
        custom.limits.insert("ppt_pl2_sppt".into(), 45);
        custom.gpu_clocks.max_clock = Some(1800);
        custom.gpu_curve = Some(
            "30:0,40:0,50:5,60:10,70:20,80:40,90:60,100:80"
                .parse()
                .unwrap(),
        );
        c.modes.push(custom);
        c
    }

    #[test]
    fn default_has_builtin_modes() {
        let c = Config::default();
        assert_eq!(c.active_mode, "Balanced");
        let names: Vec<_> = c.modes.iter().map(|m| (m.name.as_str(), m.base)).collect();
        assert_eq!(names, BUILTIN_MODES.to_vec());
        assert!(c.gpu_mode.is_none());
        assert!(!c.active().has_overrides());
    }

    #[test]
    fn toml_roundtrip_preserves_everything() {
        let original = sample();
        let text = original.to_toml().unwrap();
        let (parsed, notes) = Config::from_toml(&text).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(parsed, original, "\n{text}");
        // Stable: serialising again gives the same text.
        assert_eq!(parsed.to_toml().unwrap(), text);
        assert!(text.contains("[[mode]]"));
        assert!(text.contains("color = \"#ff4000\""));
        // Curves stay on one line each, so the file is pleasant to read.
        assert!(
            text.contains(
                "cpu_curve = [[30, 0], [40, 5], [50, 10], [60, 20], [70, 35], [80, 55], [90, 65], [100, 100]]"
            ),
            "\n{text}"
        );
    }

    #[test]
    fn gpu_clocks_are_stored_per_mode_and_checked() {
        let text = sample().to_toml().unwrap();
        assert!(
            text.contains("[mode.gpu_clocks]\ncore_offset = 150\nmem_offset = 1000\n"),
            "\n{text}"
        );
        // Modes without settings write nothing.
        assert_eq!(text.matches("[mode.gpu_clocks]").count(), 2, "\n{text}");

        let hand = r#"
            [[mode]]
            name = "Turbo"
            base = "performance"
            gpu_clocks = { core_offset = 0, mem_offset = 500, max_clock = 2400 }

            [[mode]]
            name = "Silent"
            base = "quiet"
            gpu_clocks = { core_offset = 900 }
        "#;
        let (config, notes) = Config::from_toml(hand).unwrap();
        // A zero offset is the default and is not kept.
        assert_eq!(
            config.mode("Turbo").unwrap().gpu_clocks,
            GpuClocks {
                core_offset: None,
                mem_offset: Some(500),
                max_clock: Some(2400)
            }
        );
        // Past the safety range: dropped with a note.
        assert!(config.mode("Silent").unwrap().gpu_clocks.is_default());
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("GPU clock"), "{notes:?}");
    }

    #[test]
    fn hand_written_curves_may_use_the_text_form() {
        let text = r#"
            active_mode = "Balanced"

            [[mode]]
            name = "Balanced"
            base = "balanced"
            cpu_curve = "30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:100"
            gpu_curve = [[30, 0], [40, 5], [50, 10], [60, 20], [70, 35], [80, 55], [90, 65], [100, 100]]
        "#;
        let (config, _) = Config::from_toml(text).unwrap();
        let mode = config.mode("Balanced").unwrap();
        assert!(mode.cpu_curve.is_some());
        assert_eq!(mode.cpu_curve, mode.gpu_curve);

        // A bad curve is dropped with a note; the rest of the file stays.
        for bad in [
            text.replace("100:100\"", "100:300\""),
            text.replace(
                "cpu_curve = \"30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:100\"",
                "cpu_curve = 7",
            ),
        ] {
            let (config, notes) = Config::from_toml(&bad).unwrap();
            let mode = config.mode("Balanced").unwrap();
            assert!(mode.cpu_curve.is_none());
            assert!(mode.gpu_curve.is_some());
            assert!(notes.iter().any(|n| n.contains("cpu_curve")), "{notes:?}");
        }
    }

    /// The example in the README must stay a configuration the daemon
    /// accepts without corrections.
    #[test]
    fn readme_example_is_a_valid_configuration() {
        let readme = include_str!("../../../README.md");
        let start = readme.find("```toml\n").expect("README has a toml example") + 8;
        let end = start + readme[start..].find("```").unwrap();
        let (config, notes) = Config::from_toml(&readme[start..end]).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(config.active_mode, "Turbo");
        assert_eq!(config.gpu_mode, Some(GpuMode::Optimized));
        assert_eq!(config.battery_limit, Some(80));
        assert_eq!(config.auto_mode.target(false), Some("Silent"));
        assert_eq!(
            config.keyboard.rgb.unwrap().color,
            Color::new(0xff, 0x40, 0x00)
        );
        assert_eq!(config.settings.settle_ms, 300);
        let turbo = config.mode("Turbo").unwrap();
        assert_eq!(turbo.limits.get("ppt_pl2_sppt"), Some(&95));
        assert!(turbo.cpu_curve.is_some() && turbo.gpu_curve.is_none());
        assert_eq!(config.modes.len(), 3);
    }

    #[test]
    fn file_roundtrip_is_atomic_and_tolerates_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("etc/asus-helper/config.toml");
        let (loaded, _) = Config::load(&path).unwrap();
        assert_eq!(loaded, Config::default());

        let original = sample();
        original.save(&path).unwrap();
        assert!(!path.with_extension("toml.tmp").exists());
        let (loaded, notes) = Config::load(&path).unwrap();
        assert!(notes.is_empty());
        assert_eq!(loaded, original);
        assert!(fs::read_to_string(&path)
            .unwrap()
            .starts_with("# asus-helper"));
    }

    #[test]
    fn empty_and_partial_files_get_defaults() {
        let (c, notes) = Config::from_toml("").unwrap();
        assert_eq!(c, Config::default());
        assert!(notes.is_empty());

        let (c, _) = Config::from_toml("battery_limit = 60\n").unwrap();
        assert_eq!(c.battery_limit, Some(60));
        assert_eq!(c.modes.len(), 3);
        assert!(Config::from_toml("active_mode = [").is_err());
    }

    #[test]
    fn normalize_repairs_hand_edited_files() {
        let text = r#"
active_mode = "ghost"
battery_limit = 5

[auto_mode]
enabled = true
on_ac = "turbo"
on_battery = "nowhere"

[settings]
settle_ms = 5

[[mode]]
name = "Gaming"
base = "performance"
gpu_curve = [[30, 0], [40, 0], [50, 0], [60, 0], [70, 0], [80, 0], [90, 10], [100, 20]]

[[mode]]
name = "turbo"
base = "quiet"
limits = { ppt_pl1_spl = 70 }

[[mode]]
name = "gaming"
base = "balanced"

[[mode]]
name = "bad/name"
base = "balanced"
"#;
        let (c, notes) = Config::from_toml(text).unwrap();
        let names: Vec<_> = c.modes.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["Silent", "Balanced", "Turbo", "Gaming"]);
        // Built-in keeps its settings but gets its profile and spelling back.
        let turbo = c.mode("Turbo").unwrap();
        assert_eq!(turbo.base, Profile::Performance);
        assert_eq!(turbo.limits["ppt_pl1_spl"], 70);
        // The unsafe curve was not explicitly allowed, so it is dropped.
        assert!(c.mode("Gaming").unwrap().gpu_curve.is_none());
        assert_eq!(c.active_mode, "Balanced");
        assert_eq!(c.auto_mode.on_ac.as_deref(), Some("Turbo"));
        assert_eq!(c.auto_mode.on_battery, None);
        assert_eq!(c.battery_limit, None);
        assert_eq!(c.settings.settle_ms, MIN_SETTLE_MS);
        assert_eq!(notes.len(), 8, "{notes:#?}");
    }

    #[test]
    fn keyboard_power_states_from_older_files_become_a_zone() {
        let text =
            "[keyboard.rgb_state]\nboot = false\nawake = true\nsleep = true\nshutdown = false\n";
        let (config, notes) = Config::from_toml(text).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        let zones = config.keyboard.zones.unwrap();
        assert_eq!(
            zones.keyboard,
            PowerStates {
                boot: false,
                awake: true,
                sleep: true,
                shutdown: false
            }
        );
        assert_eq!(zones.lightbar, PowerStates::default());
        // Written back in the new form only.
        let saved = config.to_toml().unwrap();
        assert!(saved.contains("[keyboard.zones.keyboard]"), "{saved}");
        assert!(!saved.contains("rgb_state"), "{saved}");
        assert_eq!(Config::from_toml(&saved).unwrap().0, config);

        // Zones may be given partially; the rest keeps its default.
        let (config, _) = Config::from_toml("[keyboard.zones.lightbar]\nawake = false\n").unwrap();
        let zones = config.keyboard.zones.unwrap();
        assert!(!zones.lightbar.awake && zones.lightbar.boot);
        assert_eq!(zones.keyboard, PowerStates::default());
    }

    #[test]
    fn forced_unsafe_curves_survive_reload() {
        let mut c = Config::default();
        let m = c.mode_mut("Silent").unwrap();
        m.cpu_curve = Some(
            "30:0,40:0,50:0,60:0,70:0,80:0,90:10,100:20"
                .parse()
                .unwrap(),
        );
        m.allow_unsafe_curves = true;
        let (parsed, notes) = Config::from_toml(&c.to_toml().unwrap()).unwrap();
        assert!(notes.is_empty());
        assert_eq!(parsed, c);
    }

    #[test]
    fn mode_lookup_and_cycling() {
        let mut c = sample();
        assert_eq!(c.mode("night CODING").unwrap().name, "Night coding");
        assert!(c.require_mode("nope").is_err());
        c.active_mode = "Silent".into();
        let mut seen = vec![];
        for _ in 0..5 {
            c.active_mode = c.next_mode_name();
            seen.push(c.active_mode.clone());
        }
        assert_eq!(
            seen,
            vec!["Balanced", "Turbo", "Night coding", "Silent", "Balanced"]
        );
        assert_eq!(Config::builtin_for(Profile::Performance), "Turbo");
        assert_eq!(Config::builtin_for(Profile::Quiet), "Silent");
    }

    #[test]
    fn mode_names_are_validated() {
        for ok in ["Gaming", "Night coding", "low-power_2", "A", "x264 encode"] {
            assert!(validate_mode_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            " lead",
            "trail ",
            "semi;colon",
            "a/b",
            "-dash",
            "ünï",
            "this name is far too long to be useful",
        ] {
            assert!(validate_mode_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn auto_mode_targets() {
        let auto = AutoMode {
            enabled: true,
            on_ac: Some("Turbo".into()),
            on_battery: None,
        };
        assert_eq!(auto.target(true), Some("Turbo"));
        assert_eq!(auto.target(false), None);
        assert_eq!(AutoMode::default().target(true), None);
    }
}
