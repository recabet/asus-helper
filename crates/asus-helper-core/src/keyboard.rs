// SPDX-License-Identifier: GPL-3.0-or-later

//! Keyboard backlight (`asus::kbd_backlight` LED class device).
//!
//! Brightness is a plain LED brightness. Colour and effect have two possible
//! routes:
//!
//! * the keyboard's own USB lighting controller ([`crate::aura`]), which is
//!   what recent ROG laptops need and is preferred whenever it exists;
//! * the asus-wmi `kbd_rgb_mode` attribute, which takes
//!   `cmd mode red green blue speed`: `cmd` 0 applies the setting and 1 also
//!   stores it in firmware; the kernel accepts modes below 12 except 9 and
//!   speeds 0..2.
//!
//! `kbd_rgb_state` takes `cmd boot awake sleep shutdown` flags. The WMI
//! attributes are write-only.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::aura::{AuraDevice, Transport};
use crate::error::{Error, Result};
use crate::sysfs::SysFs;

pub const KBD_LED: &str = "/sys/class/leds/asus::kbd_backlight";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RgbMode {
    Static,
    Breathe,
    Cycle,
    Strobe,
}

impl RgbMode {
    pub const ALL: [RgbMode; 4] = [
        RgbMode::Static,
        RgbMode::Breathe,
        RgbMode::Cycle,
        RgbMode::Strobe,
    ];

    /// Firmware mode number.
    pub fn code(self) -> u8 {
        match self {
            RgbMode::Static => 0,
            RgbMode::Breathe => 1,
            RgbMode::Cycle => 2,
            RgbMode::Strobe => 10,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RgbMode::Static => "Static",
            RgbMode::Breathe => "Breathe",
            RgbMode::Cycle => "Colour cycle",
            RgbMode::Strobe => "Strobe",
        }
    }
}

impl FromStr for RgbMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "static" => Ok(RgbMode::Static),
            "breathe" | "breathing" => Ok(RgbMode::Breathe),
            "cycle" | "color-cycle" | "colour-cycle" => Ok(RgbMode::Cycle),
            "strobe" => Ok(RgbMode::Strobe),
            other => Err(Error::invalid(format!(
                "unknown keyboard mode {other:?} (expected static, breathe, cycle or strobe)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RgbSpeed {
    Slow,
    #[default]
    Normal,
    Fast,
}

impl RgbSpeed {
    pub const ALL: [RgbSpeed; 3] = [RgbSpeed::Slow, RgbSpeed::Normal, RgbSpeed::Fast];

    pub fn code(self) -> u8 {
        match self {
            RgbSpeed::Slow => 0,
            RgbSpeed::Normal => 1,
            RgbSpeed::Fast => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RgbSpeed::Slow => "Slow",
            RgbSpeed::Normal => "Normal",
            RgbSpeed::Fast => "Fast",
        }
    }
}

impl FromStr for RgbSpeed {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "slow" | "0" => Ok(RgbSpeed::Slow),
            "normal" | "medium" | "1" => Ok(RgbSpeed::Normal),
            "fast" | "2" => Ok(RgbSpeed::Fast),
            other => Err(Error::invalid(format!(
                "unknown speed {other:?} (expected slow, normal or fast)"
            ))),
        }
    }
}

/// 24-bit colour, serialised as `#rrggbb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

impl FromStr for Color {
    type Err = Error;

    /// Accepts `#rrggbb`, `rrggbb` and `r,g,b`.
    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        let bad = || Error::invalid(format!("invalid colour {s:?} (expected #rrggbb or r,g,b)"));
        if s.contains(',') {
            let parts: Vec<&str> = s.split(',').map(str::trim).collect();
            if parts.len() != 3 {
                return Err(bad());
            }
            let p = |x: &str| x.parse::<u8>().map_err(|_| bad());
            return Ok(Color::new(p(parts[0])?, p(parts[1])?, p(parts[2])?));
        }
        let hex = s.trim_start_matches('#');
        if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(bad());
        }
        let p = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| bad());
        Ok(Color::new(p(0)?, p(2)?, p(4)?))
    }
}

impl Serialize for Color {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Keyboard lighting effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KbdRgb {
    pub mode: RgbMode,
    pub color: Color,
    #[serde(default)]
    pub speed: RgbSpeed,
}

impl KbdRgb {
    /// The line written to `kbd_rgb_mode`.
    pub fn command(&self, save: bool) -> String {
        format!(
            "{} {} {} {} {} {}",
            u8::from(save),
            self.mode.code(),
            self.color.r,
            self.color.g,
            self.color.b,
            self.speed.code()
        )
    }
}

/// In which power states a lighting zone stays on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PowerStates {
    pub boot: bool,
    pub awake: bool,
    pub sleep: bool,
    pub shutdown: bool,
}

impl Default for PowerStates {
    /// Lit while the machine is in use, dark while it sleeps or is off.
    fn default() -> Self {
        Self {
            boot: true,
            awake: true,
            sleep: false,
            shutdown: false,
        }
    }
}

impl PowerStates {
    pub const ALL_ON: PowerStates = PowerStates::all(true);
    pub const ALL_OFF: PowerStates = PowerStates::all(false);

    pub const fn all(on: bool) -> Self {
        Self {
            boot: on,
            awake: on,
            sleep: on,
            shutdown: on,
        }
    }

    /// The line written to `kbd_rgb_state` (always with the save flag, which
    /// is how the firmware expects power-state flags to be set).
    pub fn command(&self) -> String {
        format!(
            "1 {} {} {} {}",
            u8::from(self.boot),
            u8::from(self.awake),
            u8::from(self.sleep),
            u8::from(self.shutdown)
        )
    }
}

/// A group of LEDs that a USB lighting controller switches on and off per
/// power state. Which of them a machine has differs between models; the
/// controller ignores flags for zones that do not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LightZone {
    Keyboard,
    Logo,
    Lightbar,
    Lid,
    RearGlow,
}

impl LightZone {
    pub const ALL: [LightZone; 5] = [
        LightZone::Keyboard,
        LightZone::Logo,
        LightZone::Lightbar,
        LightZone::Lid,
        LightZone::RearGlow,
    ];

    /// Name used in the configuration and on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            LightZone::Keyboard => "keyboard",
            LightZone::Logo => "logo",
            LightZone::Lightbar => "lightbar",
            LightZone::Lid => "lid",
            LightZone::RearGlow => "rear-glow",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LightZone::Keyboard => "Keyboard",
            LightZone::Logo => "Logo",
            LightZone::Lightbar => "Lightbar",
            LightZone::Lid => "Lid",
            LightZone::RearGlow => "Rear glow",
        }
    }
}

impl fmt::Display for LightZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LightZone {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "keyboard" | "kbd" | "keys" => Ok(LightZone::Keyboard),
            "logo" => Ok(LightZone::Logo),
            "lightbar" | "bar" => Ok(LightZone::Lightbar),
            "lid" => Ok(LightZone::Lid),
            "rear-glow" | "rearglow" | "rear" => Ok(LightZone::RearGlow),
            other => Err(Error::invalid(format!(
                "unknown lighting zone {other:?} (expected keyboard, logo, lightbar, lid or rear-glow)"
            ))),
        }
    }
}

/// The power states of every lighting zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LightingZones {
    pub keyboard: PowerStates,
    pub logo: PowerStates,
    pub lightbar: PowerStates,
    pub lid: PowerStates,
    pub rear_glow: PowerStates,
}

impl LightingZones {
    pub fn get(&self, zone: LightZone) -> PowerStates {
        match zone {
            LightZone::Keyboard => self.keyboard,
            LightZone::Logo => self.logo,
            LightZone::Lightbar => self.lightbar,
            LightZone::Lid => self.lid,
            LightZone::RearGlow => self.rear_glow,
        }
    }

    pub fn get_mut(&mut self, zone: LightZone) -> &mut PowerStates {
        match zone {
            LightZone::Keyboard => &mut self.keyboard,
            LightZone::Logo => &mut self.logo,
            LightZone::Lightbar => &mut self.lightbar,
            LightZone::Lid => &mut self.lid,
            LightZone::RearGlow => &mut self.rear_glow,
        }
    }
}

/// The route colour and effect take to the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RgbBackend {
    /// The keyboard's USB lighting controller (Aura).
    Usb,
    /// The asus-wmi `kbd_rgb_mode` attribute.
    Wmi,
}

/// How an effect is to be written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RgbWrite {
    /// WMI: also store the effect in firmware. The USB controller always
    /// stores what it is given.
    pub save: bool,
    /// USB: preferred report type.
    pub transport: Transport,
    /// USB: announce the host first (once after the controller powered up).
    pub handshake: bool,
}

/// The keyboard backlight device, when present.
#[derive(Debug, Clone)]
pub struct Keyboard {
    pub max_brightness: u8,
    /// The asus-wmi `kbd_rgb_mode` attribute exists.
    pub has_rgb: bool,
    pub has_rgb_state: bool,
    /// The keyboard's own lighting controller, when it has one.
    pub aura: Option<AuraDevice>,
}

impl Keyboard {
    pub fn discover(fs: &SysFs) -> Option<Self> {
        let brightness = format!("{KBD_LED}/brightness");
        if !fs.exists(&brightness) {
            return None;
        }
        let max = fs
            .read_i64_opt(&format!("{KBD_LED}/max_brightness"))
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(3);
        Some(Self {
            max_brightness: max,
            has_rgb: fs.exists(&format!("{KBD_LED}/kbd_rgb_mode")),
            has_rgb_state: fs.exists(&format!("{KBD_LED}/kbd_rgb_state")),
            aura: AuraDevice::discover(fs),
        })
    }

    /// How colour and effect reach this keyboard: the USB controller when
    /// there is one, WMI otherwise.
    pub fn rgb_backend(&self) -> Option<RgbBackend> {
        if self.aura.is_some() {
            Some(RgbBackend::Usb)
        } else if self.has_rgb {
            Some(RgbBackend::Wmi)
        } else {
            None
        }
    }

    pub fn brightness(&self, fs: &SysFs) -> Option<u8> {
        fs.read_i64_opt(&format!("{KBD_LED}/brightness"))
            .and_then(|v| u8::try_from(v).ok())
    }

    /// Set the brightness level; skipped when unchanged. Returns whether it
    /// wrote.
    pub fn set_brightness(&self, fs: &SysFs, level: u8) -> Result<bool> {
        if level > self.max_brightness {
            return Err(Error::invalid(format!(
                "keyboard brightness {level} is outside 0..{}",
                self.max_brightness
            )));
        }
        fs.write_if_changed(&format!("{KBD_LED}/brightness"), &level.to_string())
    }

    /// Apply a lighting effect through the backend this keyboard uses.
    pub fn set_rgb(&self, fs: &SysFs, rgb: &KbdRgb, how: RgbWrite) -> Result<()> {
        match (&self.aura, self.has_rgb) {
            (Some(aura), _) => aura.set_effect(fs, how.transport, rgb, how.handshake),
            (None, true) => fs.write(&format!("{KBD_LED}/kbd_rgb_mode"), &rgb.command(how.save)),
            (None, false) => Err(Error::Unsupported("keyboard RGB control".into())),
        }
    }

    /// The lighting can be switched per power state, one way or the other.
    pub fn supports_power_states(&self) -> bool {
        self.aura.is_some() || self.has_rgb_state
    }

    /// Zones other than the keyboard can be switched as well (USB only).
    pub fn supports_zones(&self) -> bool {
        self.aura.is_some()
    }

    /// Tell the hardware in which power states the lighting is on. A USB
    /// controller takes all zones; over WMI only the keyboard's flags exist.
    pub fn set_power_states(&self, fs: &SysFs, zones: &LightingZones, how: RgbWrite) -> Result<()> {
        match (&self.aura, self.has_rgb_state) {
            (Some(aura), _) => aura.set_power(fs, how.transport, zones, how.handshake),
            (None, true) => fs.write(
                &format!("{KBD_LED}/kbd_rgb_state"),
                &zones.keyboard.command(),
            ),
            (None, false) => Err(Error::Unsupported("lighting power states".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeMachine;

    #[test]
    fn parses_colours() {
        assert_eq!("#ff8000".parse::<Color>().unwrap(), Color::new(255, 128, 0));
        assert_eq!("00FF7f".parse::<Color>().unwrap(), Color::new(0, 255, 127));
        assert_eq!("1, 2,3".parse::<Color>().unwrap(), Color::new(1, 2, 3));
        assert!("#12345".parse::<Color>().is_err());
        assert!("300,0,0".parse::<Color>().is_err());
        assert!("zzzzzz".parse::<Color>().is_err());
        assert_eq!(Color::new(255, 128, 0).to_string(), "#ff8000");
    }

    #[test]
    fn builds_kernel_command_lines() {
        let rgb = KbdRgb {
            mode: RgbMode::Strobe,
            color: Color::new(255, 0, 16),
            speed: RgbSpeed::Fast,
        };
        assert_eq!(rgb.command(false), "0 10 255 0 16 2");
        assert_eq!(rgb.command(true), "1 10 255 0 16 2");
        let state = PowerStates {
            boot: true,
            awake: true,
            sleep: false,
            shutdown: false,
        };
        assert_eq!(state.command(), "1 1 1 0 0");
    }

    #[test]
    fn brightness_is_range_checked_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let kbd = Keyboard::discover(&fs).unwrap();
        assert_eq!(kbd.max_brightness, 3);
        assert!(kbd.has_rgb);
        assert_eq!(kbd.brightness(&fs), Some(3));
        assert!(kbd.set_brightness(&fs, 4).is_err());
        assert!(!kbd.set_brightness(&fs, 3).unwrap());
        assert!(fs.writes().is_empty());
        assert!(kbd.set_brightness(&fs, 1).unwrap());
        assert_eq!(kbd.brightness(&fs), Some(1));
    }

    #[test]
    fn wmi_only_keyboards_get_the_kernel_format() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        m.remove_aura();
        let fs = m.fs();
        let kbd = Keyboard::discover(&fs).unwrap();
        assert_eq!(kbd.rgb_backend(), Some(RgbBackend::Wmi));
        let rgb = KbdRgb {
            mode: RgbMode::Static,
            color: "#00ff00".parse().unwrap(),
            speed: RgbSpeed::Normal,
        };
        kbd.set_rgb(&fs, &rgb, RgbWrite::default()).unwrap();
        assert_eq!(m.get(&format!("{KBD_LED}/kbd_rgb_mode")), "0 0 0 255 0 1");
        let save = RgbWrite {
            save: true,
            ..RgbWrite::default()
        };
        kbd.set_rgb(&fs, &rgb, save).unwrap();
        assert_eq!(m.get(&format!("{KBD_LED}/kbd_rgb_mode")), "1 0 0 255 0 1");
    }

    #[test]
    fn the_usb_controller_is_preferred_over_wmi() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let kbd = Keyboard::discover(&fs).unwrap();
        // Both routes exist on this machine.
        assert!(kbd.has_rgb);
        assert_eq!(kbd.rgb_backend(), Some(RgbBackend::Usb));
        let rgb = KbdRgb {
            mode: RgbMode::Static,
            color: "#00ff00".parse().unwrap(),
            speed: RgbSpeed::Normal,
        };
        let first = RgbWrite {
            handshake: true,
            ..RgbWrite::default()
        };
        kbd.set_rgb(&fs, &rgb, first).unwrap();
        let reports = m.aura_reports();
        assert_eq!(reports.len(), 6, "handshake (3) + effect, set, apply");
        assert_eq!(
            &reports[3][..8],
            &[0x5d, 0xb3, 0x00, 0x00, 0x00, 0xff, 0x00, 0xeb]
        );
        // Nothing went to the WMI attribute, which does nothing here.
        assert_eq!(m.get(&format!("{KBD_LED}/kbd_rgb_mode")), "");
        assert!(fs.writes().is_empty());

        // A keyboard without either has no RGB support.
        m.remove_aura();
        std::fs::remove_file(fs.resolve(&format!("{KBD_LED}/kbd_rgb_mode"))).unwrap();
        let plain = Keyboard::discover(&fs).unwrap();
        assert_eq!(plain.rgb_backend(), None);
        assert!(plain.set_rgb(&fs, &rgb, RgbWrite::default()).is_err());
    }

    #[test]
    fn absent_keyboard_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Keyboard::discover(&SysFs::with_root(dir.path())).is_none());
    }

    #[test]
    fn rgb_serde_is_human_readable() {
        let rgb = KbdRgb {
            mode: RgbMode::Breathe,
            color: Color::new(1, 2, 3),
            speed: RgbSpeed::Slow,
        };
        let json = serde_json::to_string(&rgb).unwrap();
        assert_eq!(
            json,
            r##"{"mode":"breathe","color":"#010203","speed":"slow"}"##
        );
        assert_eq!(serde_json::from_str::<KbdRgb>(&json).unwrap(), rgb);
    }
}
