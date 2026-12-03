// SPDX-License-Identifier: GPL-3.0-or-later

//! Fan speeds and custom fan curves (hwmon `asus` / `asus_custom_fan_curve`).
//!
//! A curve is eight (temperature, duty) points per fan. asus-helper stores duty
//! as a percentage, which is the unit the firmware uses; the kernel exposes
//! it as PWM 0-255 and converts on the way through, so the conversion here is
//! chosen to survive that round trip exactly.

use std::fmt;
use std::str::FromStr;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{Error, Result};
use crate::hwmon;
use crate::sysfs::SysFs;

/// Number of points the firmware expects per fan.
pub const CURVE_POINTS: usize = 8;
/// From this temperature upwards a curve must keep the fan running.
pub const SAFETY_TEMP_C: u8 = 85;
/// Minimum duty (percent) required at and above [`SAFETY_TEMP_C`]
/// (PWM 102 in kernel units).
pub const SAFETY_MIN_PERCENT: u8 = 40;
/// Highest temperature accepted for a curve point.
pub const MAX_TEMP_C: u8 = 110;

pub const HWMON_FANS: &str = "asus";
pub const HWMON_CURVES: &str = "asus_custom_fan_curve";

/// `pwmN_enable` values understood by the kernel.
pub const ENABLE_CUSTOM: u8 = 1;
pub const ENABLE_AUTO: u8 = 2;
pub const ENABLE_RESET_DEFAULT: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fan {
    Cpu,
    Gpu,
    /// The third ("mid") fan some larger models have.
    Mid,
}

impl Fan {
    pub const ALL: [Fan; 3] = [Fan::Cpu, Fan::Gpu, Fan::Mid];

    /// hwmon channel number (`pwm1`, `fan1_input`, ...).
    pub fn index(self) -> u8 {
        match self {
            Fan::Cpu => 1,
            Fan::Gpu => 2,
            Fan::Mid => 3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Fan::Cpu => "CPU",
            Fan::Gpu => "GPU",
            Fan::Mid => "Mid",
        }
    }

    fn hwmon_label(self) -> &'static str {
        match self {
            Fan::Cpu => "cpu_fan",
            Fan::Gpu => "gpu_fan",
            Fan::Mid => "mid_fan",
        }
    }
}

impl fmt::Display for Fan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Fan::Cpu => "cpu",
            Fan::Gpu => "gpu",
            Fan::Mid => "mid",
        })
    }
}

impl FromStr for Fan {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cpu" => Ok(Fan::Cpu),
            "gpu" => Ok(Fan::Gpu),
            "mid" | "middle" | "system" => Ok(Fan::Mid),
            other => Err(Error::invalid(format!(
                "unknown fan {other:?} (expected cpu, gpu or mid)"
            ))),
        }
    }
}

/// Percent to kernel PWM, rounding up so that the kernel's truncating
/// `100 * pwm / 255` yields the same percentage again.
pub fn percent_to_pwm(percent: u8) -> u8 {
    let p = u32::from(percent.min(100));
    ((p * 255).div_ceil(100)) as u8
}

/// Kernel PWM to percent, rounding to nearest. Inverse of the kernel's
/// `255 * percent / 100` used for firmware defaults.
pub fn pwm_to_percent(pwm: u8) -> u8 {
    ((u32::from(pwm) * 100 + 127) / 255) as u8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CurvePoint {
    /// Temperature in °C.
    pub temp: u8,
    /// Fan duty in percent.
    pub percent: u8,
}

/// Eight-point fan curve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FanCurve(pub [CurvePoint; CURVE_POINTS]);

impl FanCurve {
    pub fn from_pairs(pairs: &[(u8, u8)]) -> Result<Self> {
        if pairs.len() != CURVE_POINTS {
            return Err(Error::invalid(format!(
                "a fan curve needs exactly {CURVE_POINTS} points, got {}",
                pairs.len()
            )));
        }
        let mut points = [CurvePoint {
            temp: 0,
            percent: 0,
        }; CURVE_POINTS];
        for (slot, (temp, percent)) in points.iter_mut().zip(pairs) {
            *slot = CurvePoint {
                temp: *temp,
                percent: *percent,
            };
        }
        Ok(FanCurve(points))
    }

    pub fn points(&self) -> &[CurvePoint; CURVE_POINTS] {
        &self.0
    }

    /// Structural validity: what the kernel and firmware require.
    pub fn validate(&self) -> Result<()> {
        for (i, p) in self.0.iter().enumerate() {
            if p.temp > MAX_TEMP_C {
                return Err(Error::invalid(format!(
                    "point {}: temperature {} °C is above the maximum of {MAX_TEMP_C} °C",
                    i + 1,
                    p.temp
                )));
            }
            if p.percent > 100 {
                return Err(Error::invalid(format!(
                    "point {}: fan duty {}% is above 100%",
                    i + 1,
                    p.percent
                )));
            }
            if i > 0 {
                let prev = self.0[i - 1];
                if p.temp <= prev.temp {
                    return Err(Error::invalid(format!(
                        "point {}: temperature {} °C must be higher than the previous point ({} °C)",
                        i + 1,
                        p.temp,
                        prev.temp
                    )));
                }
                if p.percent < prev.percent {
                    return Err(Error::invalid(format!(
                        "point {}: fan duty {}% must not be lower than the previous point ({}%)",
                        i + 1,
                        p.percent,
                        prev.percent
                    )));
                }
            }
        }
        Ok(())
    }

    /// Plausibility check for a curve read back from the firmware. Factory
    /// curves may repeat a temperature, so this is laxer than
    /// [`FanCurve::validate`]; it mirrors the kernel's own check and rejects
    /// obviously empty data.
    /// The firmware fills the points it does not use with a temperature of
    /// 255 °C. As a curve to show or edit, those points are spread evenly
    /// between the last real point and [`MAX_TEMP_C`], keeping their duty,
    /// so that the curve passes [`FanCurve::validate`]. The fan behaves the
    /// same: above the last real point the duty no longer changes.
    pub fn editable(&self) -> FanCurve {
        let mut pts = self.0;
        let Some(first) = pts.iter().position(|p| p.temp > MAX_TEMP_C) else {
            return *self;
        };
        let start = if first == 0 { 30 } else { pts[first - 1].temp };
        let count = (CURVE_POINTS - first) as u16;
        let span = u16::from(MAX_TEMP_C.saturating_sub(start));
        for (k, p) in pts[first..].iter_mut().enumerate() {
            let step = (k as u16 + 1) * span / count;
            p.temp = start + step as u8;
        }
        FanCurve(pts)
    }

    pub fn validate_firmware(&self) -> Result<()> {
        let pts = &self.0;
        let monotonic = pts
            .windows(2)
            .all(|w| w[1].temp >= w[0].temp && w[1].percent >= w[0].percent);
        let last = pts[CURVE_POINTS - 1];
        if !monotonic || last.percent == 0 || last.percent > 100 || last.temp == 0 {
            return Err(Error::Other(format!(
                "the firmware reported an implausible fan curve ({self})"
            )));
        }
        Ok(())
    }

    /// Fan duty at a temperature, in percent. Linear between points; the fan
    /// is assumed stopped below the first point and holds the last point's
    /// duty above it.
    pub fn duty_at(&self, temp: f32) -> f32 {
        let pts = &self.0;
        if temp < f32::from(pts[0].temp) {
            return 0.0;
        }
        for w in pts.windows(2) {
            let (a, b) = (w[0], w[1]);
            let (ta, tb) = (f32::from(a.temp), f32::from(b.temp));
            if temp <= tb {
                if tb <= ta {
                    return f32::from(b.percent);
                }
                let t = (temp - ta) / (tb - ta);
                return f32::from(a.percent) + t * (f32::from(b.percent) - f32::from(a.percent));
            }
        }
        f32::from(pts[CURVE_POINTS - 1].percent)
    }

    /// Thermal safety guard: the fan must run at [`SAFETY_MIN_PERCENT`] or
    /// more from [`SAFETY_TEMP_C`] upwards. Because duty never decreases
    /// along a valid curve, checking the duty at the threshold covers every
    /// higher temperature (and therefore every point at or above it).
    pub fn check_safety(&self) -> Result<()> {
        let duty = self.duty_at(f32::from(SAFETY_TEMP_C));
        if duty + 0.001 < f32::from(SAFETY_MIN_PERCENT) {
            return Err(Error::Unsafe(format!(
                "this curve runs the fan at only {duty:.0}% at {SAFETY_TEMP_C} °C; \
                 at least {SAFETY_MIN_PERCENT}% is required from {SAFETY_TEMP_C} °C upwards \
                 (override with --force)"
            )));
        }
        Ok(())
    }

    pub fn is_safe(&self) -> bool {
        self.check_safety().is_ok()
    }

    /// Parse `T:D,...` where the duty values are raw PWM 0-255 instead of
    /// percentages.
    pub fn parse_pwm(s: &str) -> Result<Self> {
        Self::parse_with(s, true)
    }

    fn parse_with(s: &str, raw_pwm: bool) -> Result<Self> {
        let mut pairs = Vec::with_capacity(CURVE_POINTS);
        for (i, item) in s
            .split(',')
            .map(str::trim)
            .filter(|i| !i.is_empty())
            .enumerate()
        {
            let bad = || {
                Error::invalid(format!(
                    "point {}: expected TEMP:DUTY, found {item:?}",
                    i + 1
                ))
            };
            let (temp, duty) = item.split_once(':').ok_or_else(bad)?;
            let temp = temp
                .trim()
                .trim_end_matches(['c', 'C'])
                .trim_end_matches('°')
                .trim();
            let duty = duty.trim().trim_end_matches('%').trim();
            let temp: u8 = temp.parse().map_err(|_| bad())?;
            let duty: u16 = duty.parse().map_err(|_| bad())?;
            let percent = if raw_pwm {
                if duty > 255 {
                    return Err(Error::invalid(format!(
                        "point {}: PWM value {duty} is above 255",
                        i + 1
                    )));
                }
                pwm_to_percent(duty as u8)
            } else {
                if duty > 100 {
                    return Err(Error::invalid(format!(
                        "point {}: fan duty {duty}% is above 100% \
                         (values are percentages; use --pwm for raw 0-255 values)",
                        i + 1
                    )));
                }
                duty as u8
            };
            pairs.push((temp, percent));
        }
        Self::from_pairs(&pairs)
    }
}

impl fmt::Display for FanCurve {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, p) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            write!(f, "{}:{}", p.temp, p.percent)?;
        }
        Ok(())
    }
}

impl FromStr for FanCurve {
    type Err = Error;

    /// Parse `30:0,40:10,...` with duty in percent.
    fn from_str(s: &str) -> Result<Self> {
        Self::parse_with(s, false)
    }
}

impl Serialize for FanCurve {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let pairs: Vec<[u8; 2]> = self.0.iter().map(|p| [p.temp, p.percent]).collect();
        pairs.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FanCurve {
    /// Accepts the pair list that [`Serialize`] produces, and also the
    /// `"30:0,40:10,..."` text form for hand-edited configuration files.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Pairs(Vec<[u8; 2]>),
            Text(String),
        }
        match Repr::deserialize(deserializer) {
            Ok(Repr::Pairs(pairs)) => {
                let pairs: Vec<(u8, u8)> = pairs.iter().map(|p| (p[0], p[1])).collect();
                FanCurve::from_pairs(&pairs).map_err(D::Error::custom)
            }
            Ok(Repr::Text(text)) => text.parse().map_err(D::Error::custom),
            Err(_) => Err(D::Error::custom(
                "a fan curve is a list of [temperature, percent] pairs or a string like \"30:0,40:10,...\"",
            )),
        }
    }
}

/// Access to the fan tachometers and the custom curve interface.
#[derive(Debug, Clone, Default)]
pub struct FanControl {
    fans_dir: Option<String>,
    curves_dir: Option<String>,
}

impl FanControl {
    /// Locate the hwmon devices by name; their numbers change between boots.
    pub fn discover(fs: &SysFs) -> Self {
        Self {
            fans_dir: hwmon::find(fs, HWMON_FANS),
            curves_dir: hwmon::find(fs, HWMON_CURVES),
        }
    }

    fn fan_input(&self, fs: &SysFs, fan: Fan) -> Option<String> {
        let dir = self.fans_dir.as_ref()?;
        // Prefer matching by label; fall back to the conventional index.
        for n in 1..=4 {
            if fs.read_opt(&format!("{dir}/fan{n}_label")).as_deref() == Some(fan.hwmon_label()) {
                return Some(format!("{dir}/fan{n}_input"));
            }
        }
        let path = format!("{dir}/fan{}_input", fan.index());
        fs.exists(&path).then_some(path)
    }

    pub fn has_tachometer(&self, fs: &SysFs, fan: Fan) -> bool {
        self.fan_input(fs, fan).is_some()
    }

    pub fn rpm(&self, fs: &SysFs, fan: Fan) -> Option<u32> {
        let path = self.fan_input(fs, fan)?;
        fs.read_i64_opt(&path).and_then(|v| u32::try_from(v).ok())
    }

    fn enable_path(&self, fan: Fan) -> Option<String> {
        self.curves_dir
            .as_ref()
            .map(|d| format!("{d}/pwm{}_enable", fan.index()))
    }

    fn point_path(&self, fan: Fan, point: usize, what: &str) -> Option<String> {
        self.curves_dir
            .as_ref()
            .map(|d| format!("{d}/pwm{}_auto_point{}_{what}", fan.index(), point + 1))
    }

    /// Whether this fan accepts a custom curve.
    pub fn supports_curve(&self, fs: &SysFs, fan: Fan) -> bool {
        self.enable_path(fan).is_some_and(|p| fs.exists(&p))
            && self
                .point_path(fan, CURVE_POINTS - 1, "pwm")
                .is_some_and(|p| fs.exists(&p))
    }

    fn require_curve(&self, fs: &SysFs, fan: Fan) -> Result<()> {
        if self.supports_curve(fs, fan) {
            Ok(())
        } else {
            Err(Error::Unsupported(format!(
                "a custom {} fan curve",
                fan.label()
            )))
        }
    }

    /// Whether the custom curve is currently active (`pwmN_enable` == 1).
    pub fn curve_enabled(&self, fs: &SysFs, fan: Fan) -> bool {
        self.enable_path(fan)
            .and_then(|p| fs.read_i64_opt(&p))
            .is_some_and(|v| v == i64::from(ENABLE_CUSTOM))
    }

    /// The curve data the kernel currently holds for this fan. This is the
    /// last custom curve written, or the firmware default after a reset; it
    /// is not necessarily in effect.
    pub fn read_curve(&self, fs: &SysFs, fan: Fan) -> Result<FanCurve> {
        self.require_curve(fs, fan)?;
        let mut pairs = Vec::with_capacity(CURVE_POINTS);
        for i in 0..CURVE_POINTS {
            let temp = fs.read_i64(&self.point_path(fan, i, "temp").unwrap_or_default())?;
            let pwm = fs.read_i64(&self.point_path(fan, i, "pwm").unwrap_or_default())?;
            let temp = u8::try_from(temp)
                .map_err(|_| Error::Other(format!("fan curve temperature {temp} out of range")))?;
            let pwm = u8::try_from(pwm)
                .map_err(|_| Error::Other(format!("fan curve PWM {pwm} out of range")))?;
            pairs.push((temp, pwm_to_percent(pwm)));
        }
        FanCurve::from_pairs(&pairs)
    }

    /// Write all eight points and then activate the curve. The curve is
    /// validated structurally; the safety guard is the caller's decision.
    pub fn write_curve(&self, fs: &SysFs, fan: Fan, curve: &FanCurve) -> Result<()> {
        self.require_curve(fs, fan)?;
        curve.validate()?;
        self.write_points_and_enable(fs, fan, curve)
    }

    /// Activate a curve that was read from the firmware (its factory
    /// default) as the custom curve. The points are written back so the
    /// duty values survive the kernel's unit conversion unchanged.
    pub fn write_firmware_curve(&self, fs: &SysFs, fan: Fan, curve: &FanCurve) -> Result<()> {
        self.require_curve(fs, fan)?;
        curve.validate_firmware()?;
        self.write_points_and_enable(fs, fan, curve)
    }

    fn write_points_and_enable(&self, fs: &SysFs, fan: Fan, curve: &FanCurve) -> Result<()> {
        for (i, p) in curve.0.iter().enumerate() {
            fs.write(
                &self.point_path(fan, i, "temp").unwrap_or_default(),
                &p.temp.to_string(),
            )?;
            fs.write(
                &self.point_path(fan, i, "pwm").unwrap_or_default(),
                &percent_to_pwm(p.percent).to_string(),
            )?;
        }
        self.write_enable(fs, fan, ENABLE_CUSTOM)?;
        if !self.curve_enabled(fs, fan) {
            return Err(Error::Other(format!(
                "the kernel did not activate the {} fan curve",
                fan.label()
            )));
        }
        let stored = self.read_curve(fs, fan)?;
        if stored != *curve {
            return Err(Error::Other(format!(
                "{} fan curve reads back as {stored} instead of {curve}",
                fan.label()
            )));
        }
        Ok(())
    }

    /// Hand the fan back to the firmware (keeps the kernel's curve data).
    ///
    /// On ASUS laptops this re-sends the thermal policy, which also disables
    /// the other fan's custom curve and resets the firmware power limits.
    pub fn set_auto(&self, fs: &SysFs, fan: Fan) -> Result<()> {
        self.require_curve(fs, fan)?;
        self.write_enable(fs, fan, ENABLE_AUTO)
    }

    /// Reload the firmware default curve for the current profile into the
    /// kernel and leave the fan in automatic mode. Has the same side effects
    /// as [`FanControl::set_auto`].
    pub fn reset_to_default(&self, fs: &SysFs, fan: Fan) -> Result<()> {
        self.require_curve(fs, fan)?;
        self.write_enable(fs, fan, ENABLE_RESET_DEFAULT)
    }

    fn write_enable(&self, fs: &SysFs, fan: Fan, value: u8) -> Result<()> {
        fs.write(
            &self.enable_path(fan).unwrap_or_default(),
            &value.to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeMachine;

    const GOOD: &str = "30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:100";

    #[test]
    fn pwm_conversion_roundtrips_through_the_kernel() {
        for p in 0..=100u8 {
            let pwm = percent_to_pwm(p);
            // Our own inverse.
            assert_eq!(pwm_to_percent(pwm), p, "percent {p} -> pwm {pwm}");
            // The kernel's truncating conversion when it talks to firmware.
            assert_eq!(u32::from(pwm) * 100 / 255, u32::from(p));
        }
        assert_eq!(percent_to_pwm(40), 102);
        assert_eq!(percent_to_pwm(100), 255);
        // Firmware defaults arrive as 255 * percent / 100.
        for p in 0..=100u32 {
            assert_eq!(u32::from(pwm_to_percent((255 * p / 100) as u8)), p);
        }
    }

    #[test]
    fn firmware_placeholders_become_an_editable_curve() {
        let fw = FanCurve::from_pairs(&[
            (58, 3),
            (62, 16),
            (66, 26),
            (70, 44),
            (75, 62),
            (80, 90),
            (255, 90),
            (255, 90),
        ])
        .unwrap();
        assert!(fw.validate().is_err());
        let ed = fw.editable();
        assert_eq!(
            ed.to_string(),
            "58:3,62:16,66:26,70:44,75:62,80:90,95:90,110:90"
        );
        assert!(ed.validate().is_ok());
        assert_eq!(ed.editable(), ed);
    }

    #[test]
    fn parses_and_formats_curves() {
        let curve: FanCurve = GOOD.parse().unwrap();
        assert_eq!(curve.to_string(), GOOD);
        assert_eq!(
            curve.0[7],
            CurvePoint {
                temp: 100,
                percent: 100
            }
        );
        let fancy: FanCurve = " 30:0%, 40c:5 ,50:10,60:20,70:35,80:55,90:65,100:100% "
            .parse()
            .unwrap();
        assert_eq!(fancy, curve);
        let raw =
            FanCurve::parse_pwm("30:0,40:13,50:26,60:51,70:90,80:141,90:166,100:255").unwrap();
        assert_eq!(raw, curve);
    }

    #[test]
    fn rejects_malformed_curves() {
        assert!("30:0,40:5".parse::<FanCurve>().is_err(), "too few points");
        assert!(format!("{GOOD},105:100").parse::<FanCurve>().is_err());
        assert!("30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:101"
            .parse::<FanCurve>()
            .is_err());
        assert!("30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:255"
            .parse::<FanCurve>()
            .is_err());
        assert!("30-0,40:5,50:10,60:20,70:35,80:55,90:65,100:100"
            .parse::<FanCurve>()
            .is_err());
        assert!(FanCurve::parse_pwm("30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:256").is_err());
    }

    #[test]
    fn validates_structure() {
        let ok: FanCurve = GOOD.parse().unwrap();
        assert!(ok.validate().is_ok());

        // Temperatures must strictly increase.
        let dup: FanCurve = "30:0,40:5,40:10,60:20,70:35,80:55,90:65,100:100"
            .parse()
            .unwrap();
        assert!(matches!(dup.validate(), Err(Error::Invalid(_))));
        let down: FanCurve = "30:0,40:5,35:10,60:20,70:35,80:55,90:65,100:100"
            .parse()
            .unwrap();
        assert!(down.validate().is_err());

        // Duty must not decrease.
        let dip: FanCurve = "30:0,40:20,50:10,60:20,70:35,80:55,90:65,100:100"
            .parse()
            .unwrap();
        assert!(dip.validate().is_err());

        // Temperature ceiling.
        let hot: FanCurve = "30:0,40:5,50:10,60:20,70:35,80:55,90:65,120:100"
            .parse()
            .unwrap();
        assert!(hot.validate().is_err());
    }

    #[test]
    fn safety_guard_requires_cooling_at_high_temperature() {
        let ok: FanCurve = GOOD.parse().unwrap();
        assert!(ok.is_safe());

        // A point at/above 85 °C below 40%.
        let weak: FanCurve = "30:0,40:5,50:10,60:15,70:20,80:25,90:30,100:35"
            .parse()
            .unwrap();
        assert!(weak.validate().is_ok());
        assert!(matches!(weak.check_safety(), Err(Error::Unsafe(_))));

        // Exactly 40% at 85 °C passes.
        let edge: FanCurve = "30:0,40:5,50:10,60:15,70:20,80:30,85:40,100:40"
            .parse()
            .unwrap();
        assert!(edge.is_safe());
        let below: FanCurve = "30:0,40:5,50:10,60:15,70:20,80:30,85:39,100:100"
            .parse()
            .unwrap();
        assert!(!below.is_safe());

        // A curve that ends below 85 °C holds its last duty.
        let short_ok: FanCurve = "20:0,30:5,40:10,50:15,60:20,70:30,75:40,80:45"
            .parse()
            .unwrap();
        assert!(short_ok.is_safe());
        let short_bad: FanCurve = "20:0,30:5,40:10,50:15,60:20,70:25,75:30,80:35"
            .parse()
            .unwrap();
        assert!(!short_bad.is_safe());

        // A curve that only starts above 85 °C leaves the fan off there.
        let late: FanCurve = "90:50,92:55,94:60,96:65,98:70,100:80,105:90,110:100"
            .parse()
            .unwrap();
        assert!(late.validate().is_ok());
        assert!(!late.is_safe());

        // The firmware's own silent curve passes.
        let firmware: FanCurve = "0:1,58:6,62:10,66:17,70:24,74:33,78:42,82:51"
            .parse()
            .unwrap();
        assert!(firmware.is_safe());
    }

    #[test]
    fn firmware_curves_get_a_laxer_check() {
        // Repeated temperatures are fine for factory data...
        let dup: FanCurve = "0:1,58:6,58:10,66:17,70:24,74:33,78:42,82:51"
            .parse()
            .unwrap();
        assert!(dup.validate().is_err());
        assert!(dup.validate_firmware().is_ok());
        // ...but empty or decreasing data is not.
        let zero = FanCurve::from_pairs(&[(0, 0); 8]).unwrap();
        assert!(zero.validate_firmware().is_err());
        let dip: FanCurve = "0:1,58:6,62:10,66:5,70:24,74:33,78:42,82:51"
            .parse()
            .unwrap();
        assert!(dip.validate_firmware().is_err());
    }

    #[test]
    fn duty_interpolates() {
        let c: FanCurve = GOOD.parse().unwrap();
        assert_eq!(c.duty_at(20.0), 0.0);
        assert_eq!(c.duty_at(30.0), 0.0);
        assert_eq!(c.duty_at(45.0), 7.5);
        assert_eq!(c.duty_at(100.0), 100.0);
        assert_eq!(c.duty_at(109.0), 100.0);
    }

    #[test]
    fn serde_uses_pairs_and_checks_length() {
        let c: FanCurve = GOOD.parse().unwrap();
        let json = serde_json::to_string(&c).unwrap();
        assert_eq!(
            json,
            "[[30,0],[40,5],[50,10],[60,20],[70,35],[80,55],[90,65],[100,100]]"
        );
        assert_eq!(serde_json::from_str::<FanCurve>(&json).unwrap(), c);
        assert!(serde_json::from_str::<FanCurve>("[[30,0],[40,5]]").is_err());
    }

    #[test]
    fn finds_hwmon_by_name_and_reads_fans() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let fans = FanControl::discover(&fs);
        assert!(fans.supports_curve(&fs, Fan::Cpu));
        assert!(fans.supports_curve(&fs, Fan::Gpu));
        m.set("/sys/class/hwmon/hwmon5/fan1_input", "2400");
        m.set("/sys/class/hwmon/hwmon5/fan2_input", "0");
        assert_eq!(fans.rpm(&fs, Fan::Cpu), Some(2400));
        assert_eq!(fans.rpm(&fs, Fan::Gpu), Some(0));
        assert!(!fans.curve_enabled(&fs, Fan::Cpu));

        // Firmware default as the kernel reports it (PWM units).
        let default = fans.read_curve(&fs, Fan::Cpu).unwrap();
        assert_eq!(
            default.to_string(),
            "0:1,58:6,62:10,66:17,70:24,74:33,78:42,82:51"
        );
    }

    #[test]
    fn writes_all_points_then_enables() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        let fs = m.fs();
        let fans = FanControl::discover(&fs);
        let curve: FanCurve = GOOD.parse().unwrap();
        fans.write_curve(&fs, Fan::Gpu, &curve).unwrap();

        let writes = fs.writes();
        assert_eq!(writes.len(), 17);
        let base = "/sys/class/hwmon/hwmon6";
        assert_eq!(writes[0].path, format!("{base}/pwm2_auto_point1_temp"));
        assert_eq!(writes[0].value, "30");
        assert_eq!(writes[15].path, format!("{base}/pwm2_auto_point8_pwm"));
        assert_eq!(writes[15].value, "255");
        assert_eq!(writes[16].path, format!("{base}/pwm2_enable"));
        assert_eq!(writes[16].value, "1");
        // 55% is stored as PWM 141 so the kernel sends 55% to the firmware.
        assert_eq!(m.get(&format!("{base}/pwm2_auto_point6_pwm")), "141");
        assert!(fans.curve_enabled(&fs, Fan::Gpu));
        assert!(!fans.curve_enabled(&fs, Fan::Cpu));
        assert_eq!(fans.read_curve(&fs, Fan::Gpu).unwrap(), curve);

        // Invalid curves never reach the hardware.
        fs.clear_writes();
        let bad: FanCurve = "30:0,40:5,40:10,60:20,70:35,80:55,90:65,100:100"
            .parse()
            .unwrap();
        assert!(fans.write_curve(&fs, Fan::Cpu, &bad).is_err());
        assert!(fs.writes().is_empty());
    }

    #[test]
    fn missing_curve_interface_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        std::fs::remove_dir_all(dir.path().join("sys/class/hwmon/hwmon6")).unwrap();
        let fs = m.plain_fs();
        let fans = FanControl::discover(&fs);
        assert!(!fans.supports_curve(&fs, Fan::Cpu));
        let curve: FanCurve = GOOD.parse().unwrap();
        assert!(matches!(
            fans.write_curve(&fs, Fan::Cpu, &curve),
            Err(Error::Unsupported(_))
        ));
        // Tachometers still work.
        assert!(fans.has_tachometer(&fs, Fan::Cpu));
    }
}
