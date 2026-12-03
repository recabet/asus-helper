// SPDX-License-Identifier: GPL-3.0-or-later

//! NVIDIA GPU clock tuning: core and memory clock offsets and a cap on the
//! core clock, per performance mode (what G-Helper calls "GPU overclock").
//!
//! The settings are written through NVML (see [`crate::nvml`]) behind the
//! [`ClockBackend`] trait, so the daemon logic can be tested with
//! [`FakeClocks`]. Two rules govern every use of a backend:
//!
//! * it is only called while the dGPU is awake (PCI runtime status
//!   `active`): any NVML call wakes a runtime-suspended GPU;
//! * the driver forgets the settings when it is reloaded or the GPU is
//!   powered off (Eco), so the daemon re-applies them when the GPU comes back.
//!
//! asus-helper's own safety ranges are much narrower than what the driver
//! accepts; a value has to pass both.

use std::fmt;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Core clock offset asus-helper accepts, in MHz.
pub const CORE_OFFSET_SAFE: (i32, i32) = (-500, 300);
/// Memory clock offset asus-helper accepts, in MHz as NVML counts them. The
/// memory clock `nvidia-smi` reports rises by half of the offset.
pub const MEM_OFFSET_SAFE: (i32, i32) = (-1000, 1500);
/// Lowest core clock cap, in MHz.
pub const MIN_CLOCK_CAP: u32 = 600;
/// Highest core clock cap accepted while the GPU's own maximum is not known
/// yet (the GPU has not been seen awake). Checked again once it is.
pub const MAX_CLOCK_CAP: u32 = 4000;
/// Lower end of the locked clock range when the GPU does not report its
/// supported clocks.
pub const LOCK_FLOOR_MHZ: u32 = 210;

/// Per-mode clock settings. `None` leaves the driver default in place: no
/// offset and no cap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GpuClocks {
    /// Core (graphics) clock offset in MHz.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core_offset: Option<i32>,
    /// Memory clock offset in MHz, NVML units: the memory clock that
    /// `nvidia-smi` reports rises by half of this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_offset: Option<i32>,
    /// Highest core clock in MHz, applied as a locked clock range.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_clock: Option<u32>,
}

impl GpuClocks {
    pub fn is_default(&self) -> bool {
        self.normalized() == GpuClocks::default()
    }

    /// Zero offsets mean "no offset" and are stored as such.
    pub fn normalized(self) -> GpuClocks {
        GpuClocks {
            core_offset: self.core_offset.filter(|v| *v != 0),
            mem_offset: self.mem_offset.filter(|v| *v != 0),
            max_clock: self.max_clock,
        }
    }

    /// `self` with the values `other` sets.
    pub fn merged(self, other: GpuClocks) -> GpuClocks {
        GpuClocks {
            core_offset: other.core_offset.or(self.core_offset),
            mem_offset: other.mem_offset.or(self.mem_offset),
            max_clock: other.max_clock.or(self.max_clock),
        }
        .normalized()
    }

    /// `self` without the given settings.
    pub fn without(mut self, fields: &[ClockField]) -> GpuClocks {
        for field in fields {
            match field {
                ClockField::CoreOffset => self.core_offset = None,
                ClockField::MemOffset => self.mem_offset = None,
                ClockField::MaxClock => self.max_clock = None,
            }
        }
        self
    }

    /// What has to be written to the driver for these settings.
    pub fn target(&self, min_core_clock: u32) -> ClockTarget {
        ClockTarget {
            core_offset: self.core_offset.unwrap_or(0),
            mem_offset: self.mem_offset.unwrap_or(0),
            lock: self.max_clock.map(|max| (min_core_clock.min(max), max)),
        }
    }
}

impl fmt::Display for GpuClocks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_default() {
            return f.write_str("driver defaults");
        }
        let mut parts = Vec::new();
        if let Some(v) = self.core_offset.filter(|v| *v != 0) {
            parts.push(format!("core {v:+} MHz"));
        }
        if let Some(v) = self.mem_offset.filter(|v| *v != 0) {
            parts.push(format!("memory {v:+} MHz"));
        }
        if let Some(v) = self.max_clock {
            parts.push(format!("max {v} MHz"));
        }
        f.write_str(&parts.join(", "))
    }
}

/// One of the settings in [`GpuClocks`], for resetting it alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockField {
    CoreOffset,
    MemOffset,
    MaxClock,
}

impl ClockField {
    pub const ALL: [ClockField; 3] = [
        ClockField::CoreOffset,
        ClockField::MemOffset,
        ClockField::MaxClock,
    ];
}

/// Exactly what is written to the driver: offsets (0 = none) and a locked
/// core clock range (`None` = unlocked).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClockTarget {
    pub core_offset: i32,
    pub mem_offset: i32,
    pub lock: Option<(u32, u32)>,
}

impl ClockTarget {
    pub fn is_default(&self) -> bool {
        *self == ClockTarget::default()
    }
}

/// What the driver reports for the dGPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockReading {
    pub core_offset: i32,
    pub mem_offset: i32,
    /// Offsets the driver accepts (P0).
    pub core_offset_range: (i32, i32),
    pub mem_offset_range: (i32, i32),
    /// Highest core clock without an offset, in MHz.
    pub max_core_clock: u32,
    /// Lowest supported core clock, in MHz.
    pub min_core_clock: u32,
}

/// Allowed values: asus-helper's safety ranges, narrowed further by what the
/// driver accepts once that is known. Inclusive `(min, max)` pairs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockRanges {
    pub core_offset: (i32, i32),
    pub mem_offset: (i32, i32),
    pub max_clock: (u32, u32),
    /// Whether the driver's own ranges are included.
    pub from_driver: bool,
}

fn intersect<T: Ord + Copy>(a: (T, T), b: (T, T)) -> (T, T) {
    let lo = a.0.max(b.0);
    let hi = a.1.min(b.1);
    // Disjoint ranges (a driver that reports something odd) collapse to a
    // single value rather than an inverted range.
    (lo, hi.max(lo))
}

impl ClockRanges {
    /// The safety ranges alone, used while the GPU has not been read.
    pub fn safe() -> Self {
        Self {
            core_offset: CORE_OFFSET_SAFE,
            mem_offset: MEM_OFFSET_SAFE,
            max_clock: (MIN_CLOCK_CAP, MAX_CLOCK_CAP),
            from_driver: false,
        }
    }

    /// Safety ranges narrowed by what the driver reports.
    pub fn from_reading(reading: &ClockReading) -> Self {
        let ordered = |(a, b): (i32, i32)| (a.min(b), a.max(b));
        Self {
            core_offset: intersect(CORE_OFFSET_SAFE, ordered(reading.core_offset_range)),
            mem_offset: intersect(MEM_OFFSET_SAFE, ordered(reading.mem_offset_range)),
            max_clock: (
                MIN_CLOCK_CAP,
                reading.max_core_clock.clamp(MIN_CLOCK_CAP, MAX_CLOCK_CAP),
            ),
            from_driver: true,
        }
    }

    pub fn for_reading(reading: Option<&ClockReading>) -> Self {
        reading.map_or_else(Self::safe, Self::from_reading)
    }

    /// Check settings, with an error that names the allowed range.
    pub fn validate(&self, clocks: &GpuClocks) -> Result<()> {
        let source = if self.from_driver {
            ""
        } else {
            " (the GPU's own limits are checked once it has been awake)"
        };
        if let Some(v) = clocks.core_offset {
            let (lo, hi) = self.core_offset;
            if !(lo..=hi).contains(&v) {
                return Err(Error::invalid(format!(
                    "a GPU core clock offset of {v:+} MHz is outside the allowed range \
                     {lo:+}..{hi:+} MHz{source}"
                )));
            }
        }
        if let Some(v) = clocks.mem_offset {
            let (lo, hi) = self.mem_offset;
            if !(lo..=hi).contains(&v) {
                return Err(Error::invalid(format!(
                    "a GPU memory clock offset of {v:+} MHz is outside the allowed range \
                     {lo:+}..{hi:+} MHz{source}"
                )));
            }
        }
        if let Some(v) = clocks.max_clock {
            let (lo, hi) = self.max_clock;
            if !(lo..=hi).contains(&v) {
                return Err(Error::invalid(format!(
                    "a GPU core clock cap of {v} MHz is outside the allowed range \
                     {lo}..{hi} MHz{source}"
                )));
            }
        }
        Ok(())
    }

    /// Bring settings into range; returns the values that had to change.
    pub fn clamp(&self, clocks: &GpuClocks) -> (GpuClocks, Vec<String>) {
        let mut notes = Vec::new();
        let mut out = *clocks;
        let mut fix_i = |slot: &mut Option<i32>, (lo, hi): (i32, i32), what: &str| {
            if let Some(v) = *slot {
                let c = v.clamp(lo, hi);
                if c != v {
                    notes.push(format!("{what} {v:+} MHz is out of range, using {c:+} MHz"));
                    *slot = Some(c);
                }
            }
        };
        fix_i(
            &mut out.core_offset,
            self.core_offset,
            "GPU core clock offset",
        );
        fix_i(
            &mut out.mem_offset,
            self.mem_offset,
            "GPU memory clock offset",
        );
        if let Some(v) = out.max_clock {
            let c = v.clamp(self.max_clock.0, self.max_clock.1);
            if c != v {
                notes.push(format!(
                    "GPU core clock cap {v} MHz is out of range, using {c} MHz"
                ));
                out.max_clock = Some(c);
            }
        }
        (out.normalized(), notes)
    }
}

/// Access to the dGPU's clock settings. Implementations must only be called
/// while the GPU is awake; they open and close the driver connection on
/// every call so that nothing keeps the device open in between.
pub trait ClockBackend: Send + Sync + fmt::Debug {
    /// Read the current settings and ranges of the GPU at PCI address `pci`.
    fn read(&self, pci: &str) -> Result<ClockReading>;
    /// Write offsets and the clock lock (or unlock).
    fn apply(&self, pci: &str, target: &ClockTarget) -> Result<()>;
}

/// One call a [`FakeClocks`] received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClockCall {
    Read(String),
    Apply(String, ClockTarget),
}

#[derive(Debug)]
struct FakeState {
    reading: ClockReading,
    lock: Option<(u32, u32)>,
    calls: Vec<ClockCall>,
    fail: Option<String>,
}

/// An in-memory GPU for tests and the simulated machine. Clones share
/// state.
#[derive(Debug, Clone)]
pub struct FakeClocks {
    state: Arc<Mutex<FakeState>>,
}

impl Default for FakeClocks {
    fn default() -> Self {
        Self::new(ClockReading {
            core_offset: 0,
            mem_offset: 0,
            core_offset_range: (-1000, 1000),
            mem_offset_range: (-2000, 6000),
            max_core_clock: 3090,
            min_core_clock: 180,
        })
    }
}

impl FakeClocks {
    pub fn new(reading: ClockReading) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState {
                reading,
                lock: None,
                calls: Vec::new(),
                fail: None,
            })),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn calls(&self) -> Vec<ClockCall> {
        self.lock_state().calls.clone()
    }

    pub fn clear_calls(&self) {
        self.lock_state().calls.clear();
    }

    /// The settings in force: offsets and lock.
    pub fn in_force(&self) -> ClockTarget {
        let s = self.lock_state();
        ClockTarget {
            core_offset: s.reading.core_offset,
            mem_offset: s.reading.mem_offset,
            lock: s.lock,
        }
    }

    /// Forget everything, the way a driver reload does.
    pub fn reset(&self) {
        let mut s = self.lock_state();
        s.reading.core_offset = 0;
        s.reading.mem_offset = 0;
        s.lock = None;
    }

    /// Make every call fail with this message (`None`: work again).
    pub fn set_failure(&self, message: Option<&str>) {
        self.lock_state().fail = message.map(str::to_string);
    }
}

impl ClockBackend for FakeClocks {
    fn read(&self, pci: &str) -> Result<ClockReading> {
        let mut s = self.lock_state();
        s.calls.push(ClockCall::Read(pci.to_string()));
        if let Some(msg) = &s.fail {
            return Err(Error::Other(msg.clone()));
        }
        Ok(s.reading)
    }

    fn apply(&self, pci: &str, target: &ClockTarget) -> Result<()> {
        let mut s = self.lock_state();
        s.calls.push(ClockCall::Apply(pci.to_string(), *target));
        if let Some(msg) = &s.fail {
            return Err(Error::Other(msg.clone()));
        }
        s.reading.core_offset = target.core_offset;
        s.reading.mem_offset = target.mem_offset;
        s.lock = target.lock;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading() -> ClockReading {
        ClockReading {
            core_offset: 0,
            mem_offset: 0,
            core_offset_range: (-1000, 1000),
            mem_offset_range: (-2000, 6000),
            max_core_clock: 3090,
            min_core_clock: 180,
        }
    }

    fn clocks(core: Option<i32>, mem: Option<i32>, max: Option<u32>) -> GpuClocks {
        GpuClocks {
            core_offset: core,
            mem_offset: mem,
            max_clock: max,
        }
    }

    #[test]
    fn safety_ranges_are_narrower_than_the_driver() {
        let r = ClockRanges::from_reading(&reading());
        assert_eq!(r.core_offset, (-500, 300));
        assert_eq!(r.mem_offset, (-1000, 1500));
        assert_eq!(r.max_clock, (600, 3090));
        assert!(r
            .validate(&clocks(Some(300), Some(1500), Some(3090)))
            .is_ok());
        assert!(r
            .validate(&clocks(Some(-500), Some(-1000), Some(600)))
            .is_ok());
        for bad in [
            clocks(Some(301), None, None),
            clocks(Some(-501), None, None),
            clocks(None, Some(1501), None),
            clocks(None, Some(-1001), None),
            clocks(None, None, Some(599)),
            clocks(None, None, Some(3091)),
        ] {
            let err = r.validate(&bad).unwrap_err().to_string();
            assert!(err.contains("outside the allowed range"), "{err}");
        }
        let err = r
            .validate(&clocks(Some(400), None, None))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("+400 MHz") && err.contains("-500..+300"),
            "{err}"
        );
    }

    #[test]
    fn a_narrower_driver_range_wins() {
        let narrow = ClockReading {
            core_offset_range: (-200, 100),
            mem_offset_range: (0, 500),
            max_core_clock: 2000,
            ..reading()
        };
        let r = ClockRanges::from_reading(&narrow);
        assert_eq!(r.core_offset, (-200, 100));
        assert_eq!(r.mem_offset, (0, 500));
        assert_eq!(r.max_clock, (600, 2000));
        assert!(r.validate(&clocks(Some(150), None, None)).is_err());
        let (fixed, notes) = r.clamp(&clocks(Some(150), Some(-100), Some(2500)));
        assert_eq!(fixed, clocks(Some(100), None, Some(2000)));
        assert_eq!(notes.len(), 3, "{notes:?}");
    }

    #[test]
    fn without_the_driver_only_safety_ranges_apply() {
        let r = ClockRanges::safe();
        assert!(!r.from_driver);
        assert!(r.validate(&clocks(Some(300), None, Some(3500))).is_ok());
        let err = r
            .validate(&clocks(None, None, Some(5000)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("once it has been awake"), "{err}");
    }

    #[test]
    fn merging_normalizing_and_targets() {
        let base = clocks(Some(100), Some(500), None);
        assert_eq!(
            base.merged(clocks(None, Some(0), Some(2400))),
            clocks(Some(100), None, Some(2400))
        );
        assert!(clocks(Some(0), Some(0), None).is_default());
        assert_eq!(
            base.without(&[ClockField::CoreOffset]),
            clocks(None, Some(500), None)
        );
        let t = clocks(Some(-50), None, Some(1500)).target(210);
        assert_eq!(
            t,
            ClockTarget {
                core_offset: -50,
                mem_offset: 0,
                lock: Some((210, 1500))
            }
        );
        assert!(GpuClocks::default().target(210).is_default());
        assert_eq!(
            clocks(Some(100), Some(500), Some(2400)).to_string(),
            "core +100 MHz, memory +500 MHz, max 2400 MHz"
        );
        assert_eq!(GpuClocks::default().to_string(), "driver defaults");
    }

    #[test]
    fn serialises_only_what_is_set() {
        let json = serde_json::to_string(&clocks(Some(100), None, None)).unwrap();
        assert_eq!(json, r#"{"core_offset":100}"#);
        let back: GpuClocks = serde_json::from_str(r#"{"max_clock":2000}"#).unwrap();
        assert_eq!(back, clocks(None, None, Some(2000)));
        let field: ClockField = serde_json::from_str(r#""mem_offset""#).unwrap();
        assert_eq!(field, ClockField::MemOffset);
    }

    #[test]
    fn the_fake_records_and_forgets() {
        let fake = FakeClocks::default();
        let t = clocks(Some(100), Some(500), Some(2000)).target(180);
        fake.apply("0000:01:00.0", &t).unwrap();
        assert_eq!(fake.in_force(), t);
        assert_eq!(fake.read("0000:01:00.0").unwrap().core_offset, 100);
        fake.reset();
        assert!(fake.in_force().is_default());
        fake.set_failure(Some("boom"));
        assert!(fake.read("x").is_err());
        assert_eq!(fake.calls().len(), 3);
    }
}
