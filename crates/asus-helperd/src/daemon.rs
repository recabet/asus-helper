// SPDX-License-Identifier: GPL-3.0-or-later

//! The daemon's state machine: owns the configuration and performs every
//! hardware write. It is synchronous and free of I/O plumbing so it can be
//! driven directly in tests; `server.rs` wraps it in a socket server.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use asus_helper_core::attrs::{
    is_ppt, limit_rank, AttrKind, FwAttrs, Written, DGPU_DISABLE, GPU_MUX_MODE, USER_TOGGLES,
};
use asus_helper_core::aura::Transport;
use asus_helper_core::config::{validate_mode_name, Config, ModeConfig, DEFAULT_MODE, MAX_MODES};
use asus_helper_core::devices::{self, Accessory};
use asus_helper_core::error::{Error, ErrorKind, Result, EBUSY};
use asus_helper_core::fan::{Fan, FanControl, FanCurve};
use asus_helper_core::gpu::{
    self, describe_holders, find_gpu_holders, plan_transition, Dgpu, GpuHw, GpuMode, GpuPlan,
    GpuStep, Holder, MUX_DGPU,
};
use asus_helper_core::gpu_clocks::{
    ClockBackend, ClockField, ClockRanges, ClockReading, GpuClocks,
};
use asus_helper_core::ipc::{
    BatteryStatus, DgpuStatus, FanStatus, GpuClockStatus, GpuStatus, KeyboardStatus, LimitInfo,
    ModeStatus, Request, Response, Sensors, Status, ToggleInfo,
};
use asus_helper_core::keyboard::{KbdRgb, Keyboard, LightingZones, RgbWrite};
use asus_helper_core::power::{validate_charge_limit, PowerSupplies};
use asus_helper_core::profile::{PlatformProfile, Profile};
use asus_helper_core::rapl::{self, Rapl, CPU_FLOOR_W};
use asus_helper_core::ratelimit::{Debounced, RateLimiter};
use asus_helper_core::{hwmon, SysFs};
use tracing::{debug, info, warn};

use crate::telemetry::TelemetryCache;

/// Minimum spacing between two profile writes.
const PROFILE_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// Minimum spacing between keyboard writes (sliders can fire quickly).
const KBD_MIN_INTERVAL: Duration = Duration::from_millis(40);
/// AC state must be seen this many ticks in a row before it is acted on.
const AC_DEBOUNCE_SAMPLES: u32 = 2;
/// File in the state directory recording the power limits asus-helper has
/// written since the machine booted: one `name=value` per line, or just
/// `name` for a limit that still has to be reset.
const WRITTEN_LIMITS_FILE: &str = "limits_written";
/// RAPL PL1/PL2 (microwatts) as found before asus-helper first changed them
/// this boot.
const RAPL_ORIGINAL_FILE: &str = "rapl_original";
/// MUX position asus-helper last wrote this boot. Some firmware (GU605CR)
/// reports the position in effect rather than the one queued for the next
/// boot, so the queued one has to be remembered.
const MUX_WRITTEN_FILE: &str = "mux_written";

/// How the daemon is wired to its environment.
#[derive(Debug, Clone)]
pub struct Options {
    pub fs: SysFs,
    pub config_path: PathBuf,
    /// Volatile state that must not survive a reboot (`/run/asus-helper`).
    pub state_dir: PathBuf,
    /// Overrides the configured settle delay (tests).
    pub settle: Option<Duration>,
    /// How long a GPU switch may block before it is reported as pending.
    pub gpu_timeout: Duration,
    /// NVIDIA clock access. `None`: load NVML on a real machine with an
    /// NVIDIA GPU (tests inject a fake).
    pub clock_backend: Option<Arc<dyn ClockBackend>>,
    /// When to write the custom fan curves again after a profile switch
    /// (see [`CURVE_RECHECK`]); tests shorten it.
    pub curve_recheck: Vec<Duration>,
    /// How often a switch-off refused because the dGPU was in use is tried
    /// again.
    pub gpu_retry: Duration,
}

/// After a profile switch some firmware (seen on the GU605) takes the fans
/// back about 20 s later and runs them on its own, while the custom curves
/// still read back as enabled. Writing the curves again after that holds, so
/// they are written again at these delays.
pub const CURVE_RECHECK: [Duration; 2] = [Duration::from_secs(25), Duration::from_secs(60)];

impl Options {
    pub fn new(fs: SysFs, config_path: impl Into<PathBuf>, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            fs,
            config_path: config_path.into(),
            state_dir: state_dir.into(),
            settle: None,
            gpu_timeout: Duration::from_secs(10),
            clock_backend: None,
            curve_recheck: CURVE_RECHECK.to_vec(),
            gpu_retry: Duration::from_secs(10),
        }
    }
}

/// Outcome of applying something to the hardware.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// Non-fatal: the request took effect, with caveats.
    pub warnings: Vec<String>,
    /// Something could not be applied.
    pub errors: Vec<String>,
}

impl Report {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    fn merge(&mut self, other: Report) {
        self.warnings.extend(other.warnings);
        self.errors.extend(other.errors);
    }

    fn log(&self, context: &str) {
        for w in &self.warnings {
            warn!("{context}: {w}");
        }
        for e in &self.errors {
            tracing::error!("{context}: {e}");
        }
    }
}

struct Hardware {
    profile: Option<PlatformProfile>,
    attrs: FwAttrs,
    fans: FanControl,
    power: PowerSupplies,
    keyboard: Option<Keyboard>,
    /// Recognised hardware without support (AniMe Matrix, Slash).
    accessories: Vec<Accessory>,
    /// Intel RAPL, used for CPU limits below the firmware's minimum.
    rapl: Option<Rapl>,
}

/// What the daemon has written and believes to be in force. Every thermal
/// policy write switches custom fan curves off, and the firmware may drop
/// power limits on resume or when the power source changes, so this record
/// is cleared on those events and decides whether a write is redundant.
#[derive(Debug, Clone, Default, PartialEq)]
struct Applied {
    profile: Option<Profile>,
    limits: BTreeMap<String, i64>,
    curves: BTreeMap<Fan, FanCurve>,
    /// The firmware default curves are active as custom curves, which some
    /// models require before they accept CPU power limits.
    default_curves: bool,
}

impl Applied {
    fn clear_overrides(&mut self) {
        self.limits.clear();
        self.curves.clear();
        self.default_curves = false;
    }

    /// Fan curves that are active but no longer wanted. A profile write
    /// hands the fans back to the firmware. (Power limits are not reset by
    /// it; see `Daemon::restore_default_limits`.)
    fn has_stale_curves(&self, desired: &Applied) -> bool {
        self.curves.keys().any(|f| !desired.curves.contains_key(f))
            || (self.default_curves && !desired.default_curves)
    }
}

#[derive(Default)]
struct GpuState {
    /// MUX position at boot; a later write only takes effect after a reboot.
    boot_mux: Option<i64>,
    message: Option<String>,
    holders: Vec<Holder>,
    /// A switch is still executing (possibly blocked in the kernel).
    busy: Arc<AtomicBool>,
    pending: Option<Receiver<Result<()>>>,
    /// Target of the switch that is still executing.
    pending_target: Option<GpuMode>,
    /// The dGPU was in use when it was to be switched off: try again then.
    retry_at: Option<Instant>,
}

pub struct Daemon {
    fs: SysFs,
    opts: Options,
    config: Config,
    hw: Hardware,
    applied: Applied,
    ac: Debounced<bool>,
    full_charge: bool,
    /// Power limits asus-helper has changed since boot, with the value it wrote
    /// last (`None`: a reset was asked for that could not be carried out
    /// yet). The firmware keeps a limit until it is overwritten, so these
    /// are the ones to put back to their defaults when a mode no longer
    /// sets them. Kept in the state directory so that a restarted daemon
    /// still knows.
    written_limits: BTreeMap<String, Option<i64>>,
    /// The USB lighting controller has been greeted since it powered up.
    aura_ready: bool,
    /// Report type the lighting controller accepted after it refused the
    /// configured one.
    aura_fallback: Option<Transport>,
    /// Learned at runtime from the kernel's refusal.
    detected_needs_fan_curve: Option<bool>,
    /// Firmware default curves per profile, read once (reading disturbs the
    /// firmware state).
    default_curves: HashMap<(Profile, Fan), FanCurve>,
    gpu: GpuState,
    /// Cached dGPU lookup with the time it was made (scanning the PCI bus
    /// every second would be wasteful).
    dgpu: RefCell<Option<(Instant, Option<Dgpu>)>>,
    model: Option<String>,
    notices: Vec<String>,
    limiter: RateLimiter,
    telemetry: Arc<TelemetryCache>,
    /// NVIDIA dGPU clock tuning; `None` without an NVIDIA GPU or NVML.
    clock_backend: Option<Arc<dyn ClockBackend>>,
    clocks: ClockState,
    changed: bool,
    /// Settings other programs (or hotkeys) change behind our back, as last
    /// seen; a difference is announced to subscribers.
    external: Option<ExternalState>,
    /// Pending re-writes of the fan curves after a profile switch.
    curve_rechecks: Vec<Instant>,
}

/// See [`Daemon::external`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExternalState {
    kbd_brightness: Option<u8>,
    charge_limit: Option<u8>,
    toggles: Vec<Option<i64>>,
}

type Outcome = Result<(Option<String>, Report)>;

/// The message for a GPU mode that waits for the dGPU to be released.
fn busy_message(mode: GpuMode, e: &Error) -> String {
    format!(
        "{e}. {} stays selected and is applied as soon as the dGPU is free, \
         at the latest at the next boot",
        mode.label()
    )
}

/// How often the clock settings are checked while the dGPU is awake: the
/// driver drops them when the GPU is reinitialised.
const CLOCK_CHECK_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Default)]
struct ClockState {
    /// Settings written for the active mode and believed to be in force,
    /// as (asked for, written after clamping to the driver's ranges);
    /// `None` while unknown (never written, or the dGPU was off or asleep).
    applied: Option<(GpuClocks, GpuClocks)>,
    /// Last reading of the driver, for the ranges and the status.
    reading: Option<ClockReading>,
    message: Option<String>,
    last_check: Option<Instant>,
    /// When the last attempt failed; retries wait `CLOCK_CHECK_INTERVAL`.
    failed_at: Option<Instant>,
}

impl Daemon {
    pub fn new(opts: Options) -> Self {
        let fs = opts.fs.clone();
        let mut notices = Vec::new();

        let config = match Config::load(&opts.config_path) {
            Ok((config, repairs)) => {
                for r in repairs {
                    warn!("configuration: {r}");
                    notices.push(format!("Configuration corrected: {r}"));
                }
                config
            }
            Err(e) => {
                // Keep the unreadable file for the user; never overwrite it silently.
                let backup = opts.config_path.with_extension("toml.invalid");
                let kept = std::fs::copy(&opts.config_path, &backup).is_ok();
                tracing::error!("{e}; starting with defaults");
                notices.push(format!(
                    "The configuration file could not be read ({e}); defaults are in use{}",
                    if kept {
                        format!(", the old file was kept as {}", backup.display())
                    } else {
                        String::new()
                    }
                ));
                Config::default()
            }
        };

        let hw = Hardware {
            profile: PlatformProfile::discover(&fs),
            attrs: FwAttrs::discover(&fs),
            fans: FanControl::discover(&fs),
            power: PowerSupplies::discover(&fs),
            keyboard: Keyboard::discover(&fs),
            accessories: devices::accessories(&fs),
            rapl: Rapl::discover(&fs),
        };
        for accessory in &hw.accessories {
            info!("{accessory}");
        }
        info!(
            profile = hw.profile.is_some(),
            attributes = hw.attrs.iter().count(),
            attr_source = ?hw.attrs.source(),
            cpu_fan_curve = hw.fans.supports_curve(&fs, Fan::Cpu),
            gpu_fan_curve = hw.fans.supports_curve(&fs, Fan::Gpu),
            mid_fan_curve = hw.fans.supports_curve(&fs, Fan::Mid),
            battery = hw.power.has_battery(),
            keyboard = hw.keyboard.is_some(),
            "hardware discovered"
        );
        match hw.keyboard.as_ref().map(|k| (&k.aura, k.has_rgb)) {
            Some((Some(aura), _)) => info!(
                device = %aura.describe(),
                name = aura.name.as_deref().unwrap_or("?"),
                feature_report = aura.sizes.feature + 1,
                output_report = aura.sizes.output + 1,
                "keyboard lighting: USB controller"
            ),
            Some((None, true)) => info!("keyboard lighting: asus-wmi kbd_rgb_mode"),
            _ => {}
        }

        let mut ac = Debounced::new(AC_DEBOUNCE_SAMPLES);
        if let Some(online) = hw.power.ac_online(&fs) {
            ac.reset(online);
        }

        let model = fs
            .read_opt("/sys/class/dmi/id/product_name")
            .or_else(|| fs.read_opt("/sys/class/dmi/id/board_name"))
            .filter(|m| !m.is_empty());

        let mut daemon = Self {
            fs,
            opts,
            config,
            hw,
            applied: Applied::default(),
            ac,
            full_charge: false,
            written_limits: BTreeMap::new(),
            aura_ready: false,
            aura_fallback: None,
            detected_needs_fan_curve: None,
            default_curves: HashMap::new(),
            gpu: GpuState::default(),
            dgpu: RefCell::new(None),
            model,
            notices,
            limiter: RateLimiter::new(),
            telemetry: Arc::new(TelemetryCache::default()),
            clock_backend: None,
            clocks: ClockState::default(),
            changed: false,
            external: None,
            curve_rechecks: Vec::new(),
        };
        daemon.gpu.boot_mux = daemon.load_boot_mux();
        daemon.written_limits = daemon.load_written_limits();
        daemon.clock_backend = daemon.opts.clock_backend.clone().or_else(|| {
            if !daemon.fs.is_real() || !gpu::has_nvidia_gpu(&daemon.fs) {
                return None;
            }
            match asus_helper_core::nvml::Nvml::load() {
                Ok(nvml) => Some(Arc::new(nvml) as Arc<dyn ClockBackend>),
                Err(e) => {
                    info!("GPU clock tuning unavailable: {e}");
                    None
                }
            }
        });
        daemon
    }

    pub fn fs(&self) -> &SysFs {
        &self.fs
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn telemetry(&self) -> Arc<TelemetryCache> {
        self.telemetry.clone()
    }

    /// Whether state changed since the last call (drives status broadcasts).
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    fn settle(&self) {
        let delay = self
            .opts
            .settle
            .unwrap_or(Duration::from_millis(self.config.settings.settle_ms));
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }

    fn ac_online(&self) -> Option<bool> {
        self.ac.current().copied()
    }

    fn save_config(&mut self, report: &mut Report) {
        if let Err(e) = self.config.save(&self.opts.config_path) {
            report
                .warnings
                .push(format!("the change is active but could not be saved: {e}"));
        }
    }

    // ------------------------------------------------------------------
    // Lifecycle events
    // ------------------------------------------------------------------

    /// Bring the hardware in line with the configuration after a start.
    pub fn startup(&mut self) -> Report {
        let mut report = Report::default();
        self.apply_battery(true, &mut report);
        self.apply_keyboard(&mut report);
        if let Some(online) = self.ac_online() {
            self.select_auto_mode(online, &mut report);
        }
        // The previous instance may have left overrides behind; start from
        // firmware defaults for the profile.
        report.merge(self.apply_mode(true));
        // GPU mode first: lifting the driver block before an Eco switch
        // would load the NVIDIA driver, whose services then hold the dGPU.
        if let Some(mode) = self.config.gpu_mode {
            self.apply_gpu_logged(mode, "startup");
        }
        self.sync_nvidia_blacklist();
        report.log("startup");
        self.changed = true;
        report
    }

    /// Re-apply everything after resume from suspend: the firmware comes
    /// back with its defaults.
    pub fn on_resume(&mut self) -> Report {
        info!("resumed from sleep; re-applying state");
        let mut report = Report::default();
        // The power source may have changed while asleep.
        if let Some(online) = self.hw.power.ac_online(&self.fs) {
            if self.ac.current() != Some(&online) {
                if !online {
                    self.full_charge = false;
                }
                self.ac.reset(online);
                self.select_auto_mode(online, &mut report);
            }
        }
        self.apply_battery(true, &mut report);
        // The keyboard controller was powered down as well.
        self.aura_ready = false;
        self.apply_keyboard(&mut report);
        self.applied.clear_overrides();
        // The driver may have dropped the clock settings while asleep.
        self.clocks.applied = None;
        report.merge(self.apply_mode(true));
        if self.config.gpu_mode == Some(GpuMode::Optimized) {
            self.apply_gpu_logged(GpuMode::Optimized, "resume");
        }
        report.log("resume");
        self.changed = true;
        report
    }

    /// Periodic housekeeping: power source, external profile changes, lost
    /// overrides and finished GPU switches.
    pub fn tick(&mut self) {
        if let Some(sample) = self.hw.power.ac_online(&self.fs) {
            if let Some(online) = self.ac.feed(sample) {
                self.on_ac_change(online);
            }
        }
        self.check_external_profile();
        self.check_overrides_intact();
        self.recheck_curves();
        self.poll_gpu_switch();
        self.retry_gpu();
        self.check_gpu_clocks();
        self.check_external_settings();
    }

    /// Notice changes made outside asus-helper (keyboard backlight keys, other
    /// tools) so that clients do not show stale values. Nothing is written.
    fn check_external_settings(&mut self) {
        let fs = &self.fs;
        let seen = ExternalState {
            kbd_brightness: self.hw.keyboard.as_ref().and_then(|k| k.brightness(fs)),
            charge_limit: self.hw.power.charge_limit(fs),
            toggles: USER_TOGGLES
                .iter()
                .map(|name| self.hw.attrs.read_opt(fs, name))
                .collect(),
        };
        if self.external.as_ref() != Some(&seen) {
            // The first observation is not a change.
            if self.external.is_some() {
                self.changed = true;
            }
            self.external = Some(seen);
        }
    }

    fn on_ac_change(&mut self, online: bool) {
        info!(
            "power source changed: {}",
            if online { "AC" } else { "battery" }
        );
        let mut report = Report::default();
        if !online && self.full_charge {
            info!("unplugged: one-time full charge is over");
            self.full_charge = false;
            self.apply_battery(false, &mut report);
        }
        self.select_auto_mode(online, &mut report);
        // The kernel swaps its AC/DC limit tables (ranges and remembered
        // values) and the firmware may drop custom limits, so write the
        // mode's overrides again for the new power source.
        let has_overrides = self.config.active().has_overrides();
        if has_overrides {
            self.applied.clear_overrides();
        }
        report.merge(self.apply_mode(has_overrides));
        if self.config.gpu_mode == Some(GpuMode::Optimized) {
            self.apply_gpu_logged(GpuMode::Optimized, "power source change");
        }
        report.log("power source change");
        self.changed = true;
    }

    fn select_auto_mode(&mut self, online: bool, report: &mut Report) {
        let Some(target) = self.config.auto_mode.target(online).map(str::to_string) else {
            return;
        };
        let Some(name) = self.config.mode(&target).map(|m| m.name.clone()) else {
            return;
        };
        if name != self.config.active_mode {
            info!("auto mode: switching to {name}");
            self.config.active_mode = name;
            self.save_config(report);
        }
    }

    /// Something else (the kernel's hotkey handling, another tool) changed
    /// the profile, which switched the custom fan curves off. Adopt the
    /// profile and apply the matching mode's overrides.
    fn check_external_profile(&mut self) {
        if !self.config.settings.follow_external_profile {
            return;
        }
        let (Some(pp), Some(expected)) = (&self.hw.profile, self.applied.profile) else {
            return;
        };
        let Ok(Some(current)) = pp.get(&self.fs) else {
            return;
        };
        if current == expected {
            return;
        }
        info!("profile changed externally to {current}; following");
        self.applied = Applied {
            profile: Some(current),
            ..Applied::default()
        };
        let mut report = Report::default();
        if self.config.active().base != current {
            self.config.active_mode = Config::builtin_for(current).to_string();
            self.save_config(&mut report);
        }
        report.merge(self.apply_mode(false));
        self.schedule_curve_rechecks();
        report.log("external profile change");
        self.changed = true;
    }

    /// A thermal policy write from elsewhere (even to the same profile)
    /// disables custom fan curves; that is the visible sign that the
    /// overrides are gone.
    fn check_overrides_intact(&mut self) {
        let fs = &self.fs;
        let lost = self
            .applied
            .curves
            .keys()
            .any(|fan| !self.hw.fans.curve_enabled(fs, *fan))
            || (self.applied.default_curves
                && !Fan::ALL
                    .into_iter()
                    .any(|fan| self.hw.fans.curve_enabled(fs, fan)));
        if !lost {
            return;
        }
        info!("custom fan curves were switched off externally; re-applying the mode");
        self.applied.clear_overrides();
        let report = self.apply_mode(false);
        // The thermal policy was written: the firmware may take the fans
        // back again a little later.
        self.schedule_curve_rechecks();
        report.log("restore overrides");
        self.changed = true;
    }

    // ------------------------------------------------------------------
    // Performance mode
    // ------------------------------------------------------------------

    fn needs_fan_curve(&self) -> Option<bool> {
        self.config
            .settings
            .ppt_needs_fan_curve
            .or(self.detected_needs_fan_curve)
    }

    fn curve_fans(&self) -> Vec<Fan> {
        Fan::ALL
            .into_iter()
            .filter(|f| self.hw.fans.supports_curve(&self.fs, *f))
            .collect()
    }

    fn any_curve_enabled(&self) -> bool {
        Fan::ALL
            .into_iter()
            .any(|f| self.hw.fans.curve_enabled(&self.fs, f))
    }

    /// The overrides the active mode asks for, restricted to what this
    /// machine supports.
    fn desired_state(&self, mode: &ModeConfig, report: &mut Report) -> Applied {
        let mut desired = Applied {
            profile: Some(mode.base),
            ..Applied::default()
        };
        for (name, value) in &mode.limits {
            if self.hw.attrs.get(name).is_some_and(|a| a.is_power_limit()) {
                desired.limits.insert(name.clone(), *value);
            } else {
                report.warnings.push(format!(
                    "mode {}: {name} is not available on this machine and was ignored",
                    mode.name
                ));
            }
        }
        for fan in Fan::ALL {
            if let Some(curve) = mode.curve(fan) {
                if self.hw.fans.supports_curve(&self.fs, fan) {
                    desired.curves.insert(fan, *curve);
                } else {
                    report.warnings.push(format!(
                        "mode {}: this machine has no custom {} fan curve; ignored",
                        mode.name,
                        fan.label()
                    ));
                }
            }
        }
        desired.default_curves = desired.limits.keys().any(|n| is_ppt(n))
            && desired.curves.is_empty()
            && self.needs_fan_curve() == Some(true)
            && !self.curve_fans().is_empty();
        desired
    }

    /// Apply the active mode: limits the mode no longer sets go back to
    /// their defaults, then the profile, then (after the firmware has
    /// settled) fan curves, then power limits.
    ///
    /// Writes are skipped when the hardware is already in the wanted state.
    /// `rewrite_profile` forces the profile write even if it is unchanged,
    /// which hands the fans back to the firmware.
    pub fn apply_mode(&mut self, rewrite_profile: bool) -> Report {
        let mut report = Report::default();
        let mode = self.config.active().clone();
        let desired = self.desired_state(&mode, &mut report);

        // First take back limits this mode does not set. This happens before
        // the profile is touched, while the previous state's fan curves are
        // still active (some models only accept CPU limits then).
        self.restore_default_limits(&desired, &mut report);

        let mut wrote_profile = false;
        if let Some(pp) = self.hw.profile.clone() {
            let current = pp.get(&self.fs).ok().flatten();
            let stale = self.applied.has_stale_curves(&desired);
            if current != Some(mode.base) || rewrite_profile || stale {
                self.limiter.wait("profile", PROFILE_MIN_INTERVAL);
                if let Err(e) = pp.set(&self.fs, mode.base) {
                    report.errors.push(format!(
                        "could not switch to the {} profile: {e}",
                        mode.base.label()
                    ));
                    return report;
                }
                wrote_profile = true;
                // The fans are back under firmware control. Limits are
                // written again below in case the firmware dropped them.
                self.applied = Applied {
                    profile: Some(mode.base),
                    ..Applied::default()
                };
                self.settle();
                match pp.get(&self.fs) {
                    Ok(Some(p)) if p == mode.base => {}
                    other => report.warnings.push(format!(
                        "the profile reads back as {other:?} after setting {}",
                        mode.base
                    )),
                }
                info!(mode = %mode.name, profile = %mode.base, "profile set");
                self.schedule_curve_rechecks();
            }
            self.applied.profile = Some(mode.base);
        }

        if !wrote_profile && self.applied == desired {
            // Limits taken back above may have been enforced through RAPL,
            // which `applied` does not track: bring RAPL in line too.
            self.apply_rapl(&desired, &mut report);
            self.apply_gpu_clocks(false, &mut report);
            return report;
        }

        self.apply_curves(&desired, &mut report);
        self.apply_limits(&desired, &mut report);
        self.apply_gpu_clocks(false, &mut report);
        report
    }

    fn schedule_curve_rechecks(&mut self) {
        let now = Instant::now();
        self.curve_rechecks = self.opts.curve_recheck.iter().map(|d| now + *d).collect();
    }

    /// Write the custom fan curves again once a recheck is due (see
    /// [`CURVE_RECHECK`]).
    fn recheck_curves(&mut self) {
        let now = Instant::now();
        let before = self.curve_rechecks.len();
        self.curve_rechecks.retain(|t| *t > now);
        if self.curve_rechecks.len() == before {
            return;
        }
        let mode = self.config.active().clone();
        let mut report = Report::default();
        let desired = self.desired_state(&mode, &mut report);
        if !desired.curves.is_empty() {
            debug!("writing the fan curves again after the profile switch");
            self.applied.curves.clear();
            self.apply_curves(&desired, &mut report);
        } else if desired.default_curves && self.applied.default_curves {
            // The firmware's defaults activated as custom curves (for CPU
            // limits): write the remembered curves again, without reloading
            // them (that would re-send the thermal policy once more).
            let profile = self.applied.profile.unwrap_or(mode.base);
            for fan in self.curve_fans() {
                if let Some(curve) = self.default_curves.get(&(profile, fan)).copied() {
                    if let Err(e) = self.hw.fans.write_firmware_curve(&self.fs, fan, &curve) {
                        report.warnings.push(format!(
                            "the default {} fan curve could not be written again: {e}",
                            fan.label()
                        ));
                    }
                }
            }
        }
        report.log("fan curve recheck");
    }

    fn apply_curves(&mut self, desired: &Applied, report: &mut Report) {
        let fans = self.curve_fans();
        if fans.is_empty() {
            return;
        }

        // Fans that should be on firmware control but still run a custom
        // curve. Handing one back re-sends the thermal policy, which switches
        // every custom curve off, so this happens before anything is applied.
        if !desired.default_curves {
            for fan in &fans {
                if desired.curves.contains_key(fan) || !self.hw.fans.curve_enabled(&self.fs, *fan) {
                    continue;
                }
                match self.hw.fans.set_auto(&self.fs, *fan) {
                    Ok(()) => {
                        self.applied.clear_overrides();
                        self.settle();
                        self.schedule_curve_rechecks();
                    }
                    Err(e) => report.errors.push(format!(
                        "could not return the {} fan to automatic control: {e}",
                        fan.label()
                    )),
                }
            }
        }

        for (fan, curve) in &desired.curves {
            if self.applied.curves.get(fan) == Some(curve)
                && self.hw.fans.curve_enabled(&self.fs, *fan)
            {
                continue;
            }
            match self.hw.fans.write_curve(&self.fs, *fan, curve) {
                Ok(()) => {
                    debug!(fan = %fan, %curve, "fan curve applied");
                    self.applied.curves.insert(*fan, *curve);
                }
                Err(e) => {
                    self.applied.curves.remove(fan);
                    report
                        .errors
                        .push(format!("{} fan curve was not applied: {e}", fan.label()));
                }
            }
        }

        if desired.default_curves && !(self.applied.default_curves && self.any_curve_enabled()) {
            self.activate_default_curves(report);
        }
    }

    /// Activate the firmware's default curves as custom curves. Fan
    /// behaviour stays the same, but the kernel then accepts CPU power
    /// limits on models that insist on an active curve.
    fn activate_default_curves(&mut self, report: &mut Report) -> bool {
        let fans = self.curve_fans();
        let profile = self
            .applied
            .profile
            .or_else(|| self.current_profile())
            .unwrap_or(Profile::Balanced);
        // Loading the defaults re-sends the thermal policy for every fan,
        // so load them all before enabling any.
        for fan in &fans {
            if let Err(e) = self.hw.fans.reset_to_default(&self.fs, *fan) {
                report.errors.push(format!(
                    "could not load the default {} fan curve: {e}",
                    fan.label()
                ));
                return false;
            }
        }
        self.applied.clear_overrides();
        self.settle();
        self.schedule_curve_rechecks();

        let mut activated = false;
        for fan in &fans {
            let result = self.hw.fans.read_curve(&self.fs, *fan).and_then(|curve| {
                self.default_curves.insert((profile, *fan), curve);
                self.hw.fans.write_firmware_curve(&self.fs, *fan, &curve)
            });
            match result {
                Ok(()) => activated = true,
                Err(e) => report.warnings.push(format!(
                    "the default {} fan curve could not be activated: {e}",
                    fan.label()
                )),
            }
        }
        self.applied.default_curves = activated;
        if activated {
            info!("firmware default fan curves activated so that power limits are accepted");
        }
        activated
    }

    fn apply_limits(&mut self, desired: &Applied, report: &mut Report) {
        // CPU limits first: they can trigger the fan-curve fallback, which
        // resets the firmware and with it anything written before.
        let mut names: Vec<&String> = desired.limits.keys().collect();
        names.sort_by_key(|n| !is_ppt(n));

        let mut fallback_tried = false;
        'restart: loop {
            for name in &names {
                let want = desired.limits[*name];
                let value = match self.hw.attrs.clamp(&self.fs, name, want) {
                    Ok(Some(v)) => v,
                    Ok(None) => {
                        debug!(%name, "not adjustable in the current power state; skipped");
                        self.applied.limits.remove(*name);
                        continue;
                    }
                    Err(e) => {
                        report.errors.push(format!("{name}: {e}"));
                        continue;
                    }
                };
                // Below the firmware's minimum RAPL takes over (see
                // `apply_rapl`): the firmware write of its minimum is expected.
                let rapl_covers = want < value && self.limit_floor(name, value) <= want;
                if value != want && !rapl_covers {
                    report.warnings.push(format!(
                        "{name}: {want} is outside the range currently allowed, using {value}"
                    ));
                }
                // What counts as applied: the wanted value when RAPL enforces
                // it, so that the state compares equal to the desired one.
                let record = if rapl_covers { want } else { value };
                if self.applied.limits.get(*name) == Some(&record) {
                    continue;
                }
                // Always write: after a resume or a power source change the
                // value the kernel remembers may no longer be in force.
                match self.hw.attrs.write(&self.fs, name, value, true) {
                    Ok(written) => {
                        if let Written::Mismatch { read_back } = written {
                            report.warnings.push(format!(
                                "{name}: wrote {value} but the kernel reports {read_back}"
                            ));
                        }
                        debug!(%name, value, "power limit applied");
                        self.applied.limits.insert((*name).clone(), record);
                        self.record_limit_write(name, value);
                    }
                    Err(e) if !fallback_tried && self.wants_curve_fallback(name, &e) => {
                        fallback_tried = true;
                        self.note_fan_curve_requirement();
                        if self.activate_default_curves(report) {
                            continue 'restart;
                        }
                        report.errors.push(format!(
                            "{name}: this model only accepts CPU power limits while a custom \
                             fan curve is active; set a fan curve for this mode"
                        ));
                        break 'restart;
                    }
                    Err(e) => {
                        self.applied.limits.remove(*name);
                        report.errors.push(format!("{name}: {e}"));
                    }
                }
            }
            break;
        }
        self.apply_rapl(desired, report);
    }

    /// Validate a power limit, accepting CPU limits down to
    /// [`CPU_FLOOR_W`] when RAPL can enforce them.
    fn check_limit(&self, name: &str, value: i64) -> Result<()> {
        if let Ok(AttrKind::Integer { min, max, .. }) = self.hw.attrs.kind_now(&self.fs, name) {
            let floor = self.limit_floor(name, min);
            if floor < min && (floor..min).contains(&value) && value <= max {
                return Ok(());
            }
            if value < floor {
                return Err(Error::invalid(format!(
                    "{name} = {value} is outside the allowed range {floor}..{max}"
                )));
            }
        }
        self.hw.attrs.check(&self.fs, name, value)
    }

    /// The lowest value accepted for a power limit: the kernel's minimum,
    /// or [`CPU_FLOOR_W`] for the CPU limits RAPL can take further down.
    fn limit_floor(&self, name: &str, kernel_min: i64) -> i64 {
        if self.hw.rapl.is_some() && rapl::constraint_for(name).is_some() {
            kernel_min.min(CPU_FLOOR_W)
        } else {
            kernel_min
        }
    }

    /// A wanted CPU limit below the firmware's current minimum, which only
    /// RAPL can enforce.
    fn rapl_target(&self, desired: &Applied, name: &str) -> Option<i64> {
        self.hw.rapl.as_ref()?;
        let want = *desired.limits.get(name)?;
        match self.hw.attrs.kind_now(&self.fs, name).ok()? {
            AttrKind::Integer { min, .. } if want < min => Some(want.max(CPU_FLOOR_W)),
            _ => None,
        }
    }

    fn rapl_original_path(&self) -> PathBuf {
        self.opts.state_dir.join(RAPL_ORIGINAL_FILE)
    }

    /// RAPL limits from before asus-helper touched them this boot. Recorded
    /// on first use, in the state directory (cleared at boot), so that a
    /// restarted daemon does not take its own caps for the originals.
    fn rapl_original(&self, rapl: &Rapl) -> Option<(i64, i64)> {
        let path = self.rapl_original_path();
        if let Ok(text) = std::fs::read_to_string(&path) {
            let mut it = text.split_whitespace().filter_map(|v| v.parse().ok());
            if let (Some(a), Some(b)) = (it.next(), it.next()) {
                return Some((a, b));
            }
        }
        let original = rapl.read_uw(&self.fs)?;
        let _ = std::fs::create_dir_all(&self.opts.state_dir);
        if let Err(e) = std::fs::write(&path, format!("{} {}\n", original.0, original.1)) {
            warn!("could not record the original RAPL limits: {e}");
        }
        Some(original)
    }

    /// Cap the CPU through RAPL where the wanted limit is below what the
    /// firmware accepts, and hand RAPL back to its original values when no
    /// such limit is wanted any more.
    fn apply_rapl(&mut self, desired: &Applied, report: &mut Report) {
        let Some(rapl) = self.hw.rapl.clone() else {
            return;
        };
        let pl1 = self.rapl_target(desired, "ppt_pl1_spl");
        let pl2 = self.rapl_target(desired, "ppt_pl2_sppt");
        let have_record = self.rapl_original_path().exists();
        if pl1.is_none() && pl2.is_none() && !have_record {
            return; // never touched: leave RAPL alone
        }
        let Some((orig1, orig2)) = self.rapl_original(&rapl) else {
            report
                .errors
                .push("the RAPL power limits could not be read".to_string());
            return;
        };
        let w = |v: i64| v * 1_000_000;
        let (want1, want2) = (pl1.map_or(orig1, w), pl2.map_or(orig2, w));
        if rapl.read_uw(&self.fs) == Some((want1, want2)) {
            return;
        }
        match rapl.write_uw(&self.fs, want1, want2) {
            Ok(()) if pl1.is_none() && pl2.is_none() => {
                info!("RAPL limits restored to their original values");
            }
            Ok(()) => info!(
                pl1_w = want1 / 1_000_000,
                pl2_w = want2 / 1_000_000,
                "CPU capped through RAPL below the firmware minimum"
            ),
            Err(e) => report
                .errors
                .push(format!("could not set the RAPL CPU limits: {e}")),
        }
    }

    /// A CPU limit was refused because no custom fan curve is active, and
    /// activating the firmware's default curves can fix that.
    fn wants_curve_fallback(&self, name: &str, error: &Error) -> bool {
        error.errno() == Some(EBUSY)
            && is_ppt(name)
            && self.config.settings.ppt_needs_fan_curve != Some(false)
            && !self.any_curve_enabled()
            && !self.curve_fans().is_empty()
    }

    fn note_fan_curve_requirement(&mut self) {
        if self.detected_needs_fan_curve != Some(true) {
            info!(
                "the kernel only accepts CPU power limits with an active fan curve on this model"
            );
            self.detected_needs_fan_curve = Some(true);
        }
    }

    /// Put limits asus-helper changed earlier, and which the wanted state does
    /// not set, back to the default the kernel reports for them.
    ///
    /// The firmware keeps a power limit until another value is written: a
    /// profile change does not reset it. Taking a limit out of a mode, or
    /// switching to a mode without it, would therefore leave the old value
    /// in force. Attributes without a usable default, or which cannot be
    /// changed in the current power state, are left alone (and tried again
    /// the next time a mode is applied).
    ///
    /// A write is only skipped when both the kernel and asus-helper's own record
    /// say the default is in force. The kernel remembers one value per power
    /// source while the firmware holds a single one, so after the charger was
    /// plugged in or pulled its `current_value` can show the default although
    /// a limit written on the other power source is still active.
    fn restore_default_limits(&mut self, desired: &Applied, report: &mut Report) {
        let mut names: Vec<String> = self
            .written_limits
            .keys()
            .filter(|n| !desired.limits.contains_key(*n))
            .filter(|n| self.hw.attrs.get(n).is_some_and(|a| a.is_power_limit()))
            .cloned()
            .collect();
        if names.is_empty() {
            return;
        }
        // CPU limits first, as in `apply_limits`.
        names.sort_by_key(|n| !is_ppt(n));

        let mut restored: Vec<String> = Vec::new();
        let mut fallback_tried = false;
        'restart: loop {
            for name in &names {
                let Some(default) = self.hw.attrs.restorable_default(&self.fs, name) else {
                    debug!(%name, "no default that can be written right now; left alone");
                    continue;
                };
                let last_written = self.written_limits.get(name).copied().flatten();
                let reported = self.hw.attrs.read_opt(&self.fs, name);
                if reported == Some(default) && last_written.is_none_or(|v| v == default) {
                    self.applied.limits.remove(name);
                    if last_written.is_none() && self.written_limits.remove(name).is_some() {
                        // Never written by asus-helper and at its default:
                        // nothing left to remember.
                        self.save_written_limits();
                    }
                    continue;
                }
                match self.hw.attrs.write(&self.fs, name, default, true) {
                    Ok(written) => {
                        if let Written::Mismatch { read_back } = written {
                            report.warnings.push(format!(
                                "{name}: wrote the default {default} but the kernel reports {read_back}"
                            ));
                        }
                        self.applied.limits.remove(name);
                        self.record_limit_write(name, default);
                        restored.push(format!("{name}={default}"));
                    }
                    Err(e) if !fallback_tried && self.wants_curve_fallback(name, &e) => {
                        fallback_tried = true;
                        self.note_fan_curve_requirement();
                        if self.activate_default_curves(report) {
                            continue 'restart;
                        }
                        report.errors.push(format!(
                            "{name}: could not be returned to its default: this model only \
                             accepts CPU power limits while a custom fan curve is active"
                        ));
                        break 'restart;
                    }
                    Err(e) => report
                        .errors
                        .push(format!("{name}: could not be returned to its default: {e}")),
                }
            }
            break;
        }
        if !restored.is_empty() {
            info!(limits = %restored.join(" "), "power limits returned to their defaults");
        }
    }

    fn written_limits_path(&self) -> PathBuf {
        self.opts.state_dir.join(WRITTEN_LIMITS_FILE)
    }

    fn load_written_limits(&self) -> BTreeMap<String, Option<i64>> {
        let Ok(text) = std::fs::read_to_string(self.written_limits_path()) else {
            return BTreeMap::new();
        };
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| match line.split_once('=') {
                Some((name, value)) => (name.trim().to_string(), value.trim().parse().ok()),
                None => (line.to_string(), None),
            })
            .collect()
    }

    fn save_written_limits(&self) {
        let text: String = self
            .written_limits
            .iter()
            .map(|(name, value)| match value {
                Some(value) => format!("{name}={value}\n"),
                None => format!("{name}\n"),
            })
            .collect();
        let saved = std::fs::create_dir_all(&self.opts.state_dir)
            .and_then(|()| std::fs::write(self.written_limits_path(), text));
        if let Err(e) = saved {
            // Not fatal: only a restarted daemon would miss the information.
            debug!("could not record the changed power limits: {e}");
        }
    }

    /// Note the value a limit was just set to.
    fn record_limit_write(&mut self, name: &str, value: i64) {
        if self.written_limits.insert(name.to_string(), Some(value)) != Some(Some(value)) {
            self.save_written_limits();
        }
    }

    fn current_profile(&self) -> Option<Profile> {
        self.hw
            .profile
            .as_ref()
            .and_then(|pp| pp.get(&self.fs).ok().flatten())
    }

    fn set_mode(&mut self, name: &str) -> Outcome {
        if self.hw.profile.is_none() {
            return Err(Error::Unsupported("performance profiles".into()));
        }
        let mode = self.config.require_mode(name)?;
        if !self
            .hw
            .profile
            .as_ref()
            .is_some_and(|pp| pp.available().contains(&mode.base))
        {
            return Err(Error::Unsupported(format!(
                "the {} profile",
                mode.base.label()
            )));
        }
        let (name, base) = (mode.name.clone(), mode.base);
        let previous = self.config.active_mode.clone();
        let mut report = Report::default();
        self.config.active_mode = name.clone();
        report.merge(self.apply_mode(false));
        if !report.is_ok() && self.current_profile() != Some(base) {
            // The profile switch itself failed: stay on the previous mode.
            self.config.active_mode = previous;
            return Ok((None, report));
        }
        if previous != name {
            self.save_config(&mut report);
        }
        Ok((Some(format!("Mode: {name}")), report))
    }

    /// Resolve the mode a request targets; the active one by default.
    fn target_mode(&self, mode: &Option<String>) -> Result<String> {
        match mode {
            Some(name) => Ok(self.config.require_mode(name)?.name.clone()),
            None => Ok(self.config.active().name.clone()),
        }
    }

    /// Re-apply when the edited mode is the active one.
    fn reapply_if_active(&mut self, mode: &str, report: &mut Report) {
        if self.config.active().name == mode {
            report.merge(self.apply_mode(false));
        }
    }

    fn set_limits(&mut self, mode: &Option<String>, limits: &BTreeMap<String, i64>) -> Outcome {
        let target = self.target_mode(mode)?;
        if limits.is_empty() {
            return Err(Error::invalid("no limits given"));
        }
        // Validate everything before changing anything.
        for (name, value) in limits {
            let attr = self
                .hw
                .attrs
                .get(name)
                .ok_or_else(|| Error::Unsupported(format!("the power limit {name}")))?;
            if !attr.is_power_limit() {
                return Err(Error::invalid(format!("{name} is not a power limit")));
            }
            self.check_limit(name, *value)?;
        }
        let mut report = Report::default();
        if let Some(m) = self.config.mode_mut(&target) {
            m.limits.extend(limits.iter().map(|(k, v)| (k.clone(), *v)));
        }
        self.save_config(&mut report);
        self.reapply_if_active(&target, &mut report);
        Ok((Some(format!("Limits updated for {target}")), report))
    }

    /// Remove custom limits from a mode. For the active mode the hardware is
    /// reset as well: each limit is written back to the default the kernel
    /// reports, whether or not asus-helper was the one that changed it.
    fn reset_limits(&mut self, mode: &Option<String>, names: &[String]) -> Outcome {
        let target = self.target_mode(mode)?;
        let mut report = Report::default();
        let available: Vec<String> = self
            .hw
            .attrs
            .iter()
            .filter(|a| a.is_power_limit())
            .map(|a| a.name.clone())
            .collect();
        let mut selected: Vec<String> = Vec::new();
        if let Some(m) = self.config.mode_mut(&target) {
            if names.is_empty() {
                m.limits.clear();
                selected = available.clone();
            } else {
                for name in names {
                    let had_custom = m.limits.remove(name).is_some();
                    if available.contains(name) {
                        selected.push(name.clone());
                    } else if !had_custom {
                        report
                            .warnings
                            .push(format!("{name} is not a power limit of this machine"));
                    }
                }
            }
        }
        self.save_config(&mut report);

        if self.config.active().name == target {
            // Limits asus-helper has not written are covered as well: the
            // reset was asked for explicitly.
            let before = self.written_limits.len();
            for name in &selected {
                self.written_limits.entry(name.clone()).or_insert(None);
            }
            if self.written_limits.len() != before {
                self.save_written_limits();
            }
            report.merge(self.apply_mode(false));
            for name in &selected {
                match self.hw.attrs.kind_now(&self.fs, name) {
                    Ok(AttrKind::Integer { min, max, .. }) if min >= max => {
                        report.warnings.push(format!(
                            "{name} cannot be changed in the current power state; \
                             it is reset as soon as it can be"
                        ));
                    }
                    _ if self.hw.attrs.restorable_default(&self.fs, name).is_none() => {
                        report.warnings.push(format!(
                            "{name}: the kernel reports no usable default; \
                             it keeps its current value until the next reboot"
                        ));
                    }
                    _ => {}
                }
            }
        }
        Ok((
            Some(format!("Limits for {target} reset to their defaults")),
            report,
        ))
    }

    fn set_fan_curve(
        &mut self,
        mode: &Option<String>,
        fan: Fan,
        curve: &FanCurve,
        force: bool,
    ) -> Outcome {
        let target = self.target_mode(mode)?;
        if !self.hw.fans.supports_curve(&self.fs, fan) {
            return Err(Error::Unsupported(format!(
                "a custom {} fan curve",
                fan.label()
            )));
        }
        curve.validate()?;
        let mut report = Report::default();
        let unsafe_curve = match curve.check_safety() {
            Ok(()) => false,
            Err(e) if force => {
                warn!(fan = %fan, %curve, "unsafe fan curve accepted with force");
                report
                    .warnings
                    .push(format!("safety guard overridden: {e}"));
                true
            }
            Err(e) => return Err(e),
        };
        if let Some(m) = self.config.mode_mut(&target) {
            m.set_curve(fan, Some(*curve));
            // The flag stays set only while an unsafe curve is stored.
            m.allow_unsafe_curves = unsafe_curve
                || Fan::ALL
                    .into_iter()
                    .filter(|f| *f != fan)
                    .any(|f| m.curve(f).is_some_and(|c| !c.is_safe()));
        }
        self.save_config(&mut report);
        self.reapply_if_active(&target, &mut report);
        Ok((
            Some(format!("{} fan curve set for {target}", fan.label())),
            report,
        ))
    }

    fn reset_fan_curve(&mut self, mode: &Option<String>, fan: Option<Fan>) -> Outcome {
        let target = self.target_mode(mode)?;
        let mut report = Report::default();
        if let Some(m) = self.config.mode_mut(&target) {
            for f in Fan::ALL {
                if fan.is_none() || fan == Some(f) {
                    m.set_curve(f, None);
                }
            }
            m.allow_unsafe_curves = Fan::ALL
                .into_iter()
                .any(|f| m.curve(f).is_some_and(|c| !c.is_safe()));
        }
        self.save_config(&mut report);
        self.reapply_if_active(&target, &mut report);
        Ok((
            Some(format!("Fan control for {target} returned to the firmware")),
            report,
        ))
    }

    /// The firmware's default curve for the active profile. Reading it
    /// re-sends the thermal policy, so the result is cached and the mode is
    /// re-applied afterwards.
    fn default_fan_curve(&mut self, fan: Fan) -> Result<(FanCurve, Report)> {
        if !self.hw.fans.supports_curve(&self.fs, fan) {
            return Err(Error::Unsupported(format!(
                "a custom {} fan curve",
                fan.label()
            )));
        }
        let profile = self
            .current_profile()
            .ok_or_else(|| Error::Other("the current profile is unknown".into()))?;
        let mut report = Report::default();
        if let Some(curve) = self.default_curves.get(&(profile, fan)) {
            return Ok((curve.editable(), report));
        }
        let fans = self.curve_fans();
        for f in &fans {
            self.hw.fans.reset_to_default(&self.fs, *f)?;
        }
        self.applied.clear_overrides();
        self.settle();
        self.schedule_curve_rechecks();
        for f in &fans {
            match self.hw.fans.read_curve(&self.fs, *f) {
                Ok(curve) => {
                    self.default_curves.insert((profile, *f), curve);
                }
                Err(e) => report.warnings.push(format!("{} fan: {e}", f.label())),
            }
        }
        // Put the active mode's overrides back.
        report.merge(self.apply_mode(false));
        let curve = self
            .default_curves
            .get(&(profile, fan))
            .copied()
            .ok_or_else(|| Error::Other("the firmware default curve could not be read".into()))?;
        Ok((curve.editable(), report))
    }

    fn save_mode(&mut self, name: &str, base: Profile, copy_from: &Option<String>) -> Outcome {
        validate_mode_name(name)?;
        if asus_helper_core::config::is_builtin(name) {
            return Err(Error::invalid(format!(
                "{name} is a built-in mode; its profile cannot be changed"
            )));
        }
        let mut report = Report::default();
        let message;
        if let Some(existing) = self.config.mode_mut(name) {
            existing.base = base;
            message = format!(
                "Mode {} now uses the {} profile",
                existing.name,
                base.label()
            );
        } else {
            if self.config.modes.len() >= MAX_MODES {
                return Err(Error::invalid(format!(
                    "at most {MAX_MODES} modes are supported"
                )));
            }
            let mut mode = ModeConfig::new(name, base);
            if let Some(source) = copy_from {
                let source = self.config.require_mode(source)?;
                mode.limits = source.limits.clone();
                mode.cpu_curve = source.cpu_curve;
                mode.gpu_curve = source.gpu_curve;
                mode.mid_curve = source.mid_curve;
                mode.allow_unsafe_curves = source.allow_unsafe_curves;
            }
            self.config.modes.push(mode);
            message = format!("Mode {name} created");
        }
        self.save_config(&mut report);
        let canonical = self.config.require_mode(name)?.name.clone();
        self.reapply_if_active(&canonical, &mut report);
        Ok((Some(message), report))
    }

    fn delete_mode(&mut self, name: &str) -> Outcome {
        let mode = self.config.require_mode(name)?;
        if mode.is_builtin() {
            return Err(Error::invalid(format!(
                "{} is a built-in mode and cannot be removed",
                mode.name
            )));
        }
        let name = mode.name.clone();
        let mut report = Report::default();
        let was_active = self.config.active().name == name;
        self.config.modes.retain(|m| m.name != name);
        for slot in [
            &mut self.config.auto_mode.on_ac,
            &mut self.config.auto_mode.on_battery,
        ] {
            if slot.as_deref() == Some(name.as_str()) {
                *slot = None;
            }
        }
        if was_active {
            self.config.active_mode = DEFAULT_MODE.to_string();
        }
        self.save_config(&mut report);
        if was_active {
            report.merge(self.apply_mode(false));
        }
        Ok((Some(format!("Mode {name} removed")), report))
    }

    fn set_auto_mode(
        &mut self,
        enabled: bool,
        on_ac: &Option<String>,
        on_battery: &Option<String>,
    ) -> Outcome {
        let resolve = |name: &Option<String>| -> Result<Option<String>> {
            name.as_ref()
                .map(|n| self.config.require_mode(n).map(|m| m.name.clone()))
                .transpose()
        };
        let (on_ac, on_battery) = (resolve(on_ac)?, resolve(on_battery)?);
        let mut report = Report::default();
        self.config.auto_mode.enabled = enabled;
        // Omitted modes keep their previous assignment.
        if on_ac.is_some() {
            self.config.auto_mode.on_ac = on_ac;
        }
        if on_battery.is_some() {
            self.config.auto_mode.on_battery = on_battery;
        }
        if enabled {
            if let Some(online) = self.ac_online() {
                self.select_auto_mode(online, &mut report);
            }
        }
        self.save_config(&mut report);
        report.merge(self.apply_mode(false));
        Ok((
            Some(format!(
                "Automatic mode switching {}",
                if enabled { "enabled" } else { "disabled" }
            )),
            report,
        ))
    }

    // ------------------------------------------------------------------
    // GPU
    // ------------------------------------------------------------------

    /// The dGPU, from a short-lived cache. A present device is re-validated
    /// cheaply; an absent one is looked for again every few seconds.
    fn dgpu(&self) -> Option<Dgpu> {
        const RESCAN_AFTER: Duration = Duration::from_secs(5);
        let mut cache = self.dgpu.borrow_mut();
        let valid = match cache.as_ref() {
            Some((_, Some(d))) => d.runtime_status(&self.fs).is_some(),
            Some((at, None)) => at.elapsed() < RESCAN_AFTER,
            None => false,
        };
        if !valid {
            *cache = Some((Instant::now(), Dgpu::discover(&self.fs)));
        }
        cache.as_ref().and_then(|(_, d)| d.clone())
    }

    fn forget_dgpu(&self) {
        *self.dgpu.borrow_mut() = None;
    }

    /// The GPU switches as the kernel reports them, with the MUX position
    /// asus-helper queued this boot in place of the kernel's reading.
    fn gpu_hw(&self) -> GpuHw {
        let mut hw = GpuHw::read(&self.fs, &self.hw.attrs);
        if hw.mux.is_some() {
            if let Some(written) =
                std::fs::read_to_string(self.opts.state_dir.join(MUX_WRITTEN_FILE))
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
            {
                hw.mux = Some(written);
            }
        }
        hw
    }

    /// Make the NVIDIA blacklist match the firmware's `dgpu_disable`, which
    /// something else (G-Helper on Windows, the BIOS) may have changed.
    /// Whether the dGPU will be off when the machine next boots: Eco is in
    /// force and stays, or a switch to Eco waits for the reboot.
    fn next_boot_dgpu_off(&self) -> bool {
        let status = self.gpu_status();
        if status.pending_reboot {
            return status.after_reboot == Some(GpuMode::Eco);
        }
        let hw = self.gpu_hw();
        hw.dgpu_disabled == Some(true)
            || self.config.gpu_mode.map(|m| m.resolve(self.ac_online())) == Some(GpuMode::Eco)
    }

    /// Keep the NVIDIA driver blacklist in line with the next boot, and
    /// make sure the driver is loaded when this boot needs it.
    ///
    /// The blacklist matters at boot: without it CachyOS's DRM check waits
    /// for an NVIDIA driver that cannot load while the dGPU is off and
    /// stops the boot after a minute. It is written as soon as the next boot
    /// is known to be in Eco, including when a switch to Eco is queued for
    /// the reboot, since the daemon starts too late to write it then.
    fn sync_nvidia_blacklist(&self) {
        if !gpu::has_nvidia_gpu(&self.fs) && !gpu::nvidia_blacklisted(&self.fs) {
            return;
        }
        let want = self.next_boot_dgpu_off();
        let blacklisted = gpu::nvidia_blacklisted(&self.fs);
        let mut lifted = false;
        if want && !blacklisted {
            match gpu::blacklist_nvidia(&self.fs) {
                Ok(()) => info!("next boot is in Eco: NVIDIA driver blacklisted"),
                Err(e) => warn!("could not write {}: {e}", gpu::NVIDIA_BLACKLIST),
            }
        } else if !want && blacklisted {
            match gpu::unblacklist_nvidia(&self.fs) {
                Ok(()) => {
                    info!("dGPU stays on: NVIDIA driver blacklist removed");
                    lifted = true;
                }
                Err(e) => warn!("could not remove {}: {e}", gpu::NVIDIA_BLACKLIST),
            }
        }
        // This boot: the display wired to the dGPU always needs the driver;
        // a dGPU that is on needs it unless it is about to be switched off.
        let hw = self.gpu_hw();
        let wired = hw.effective(self.gpu.boot_mux) == Some(GpuMode::Ultimate);
        let needed = wired || (hw.dgpu_disabled == Some(false) && !want);
        // Only when asus-helper manages the GPU (a mode is chosen) or its own
        // blacklist kept the driver out: otherwise whoever left the driver
        // unloaded (nouveau, passthrough, their own blacklist) meant it.
        let ours = self.config.gpu_mode.is_some() || lifted;
        if needed && ours && gpu::has_nvidia_gpu(&self.fs) && !gpu::nvidia_drm_loaded(&self.fs) {
            gpu::load_nvidia(&self.fs);
        }
    }

    // ---- GPU clocks ---------------------------------------------------

    /// The dGPU when it is awake: only then may NVML talk to it, since a
    /// query wakes a suspended GPU.
    fn awake_dgpu(&self) -> Option<Dgpu> {
        self.dgpu().filter(|d| d.is_active(&self.fs))
    }

    /// Write the active mode's clock settings if the dGPU is awake and they
    /// are not known to be in force (`force`: write anyway).
    fn apply_gpu_clocks(&mut self, force: bool, report: &mut Report) {
        let Some(backend) = self.clock_backend.clone() else {
            return;
        };
        let wanted = self.config.active().gpu_clocks.normalized();
        let Some(dgpu) = self.awake_dgpu() else {
            // Applied as soon as the dGPU is seen awake (see `tick`).
            if force {
                self.clocks.applied = None;
            }
            return;
        };
        if !force && self.clocks.applied.map(|a| a.0) == Some(wanted) {
            return;
        }
        let reading = match backend.read(&dgpu.addr) {
            Ok(r) => r,
            Err(e) => {
                self.clocks.message = Some(format!("could not read the GPU clocks: {e}"));
                self.clocks.failed_at = Some(Instant::now());
                report.errors.push(format!("GPU clocks: {e}"));
                return;
            }
        };
        self.clocks.reading = Some(reading);
        let (clocks, notes) = ClockRanges::from_reading(&reading).clamp(&wanted);
        report.warnings.extend(notes);
        let target = clocks.target(reading.min_core_clock);
        match backend.apply(&dgpu.addr, &target) {
            Ok(()) => {
                if self.clocks.applied.map(|a| a.1) != Some(clocks) {
                    info!(clocks = %clocks, "GPU clocks applied");
                }
                self.clocks.applied = Some((wanted, clocks));
                self.clocks.message = None;
                self.clocks.failed_at = None;
                self.clocks.last_check = Some(Instant::now());
                // Refresh the reading so the status shows what is in force.
                if let Ok(r) = backend.read(&dgpu.addr) {
                    self.clocks.reading = Some(r);
                }
                self.changed = true;
            }
            Err(e) => {
                self.clocks.applied = None;
                self.clocks.failed_at = Some(Instant::now());
                self.clocks.message = Some(format!("could not apply the GPU clocks: {e}"));
                report.errors.push(format!("GPU clocks: {e}"));
            }
        }
    }

    /// From the ticker: apply settings that are not in force yet once the
    /// dGPU is awake, and re-apply them when the driver lost them (the GPU
    /// was reinitialised). Nothing is read while the dGPU sleeps.
    fn check_gpu_clocks(&mut self) {
        // Not while the dGPU is being added or removed: NVML would see a
        // GPU that is half gone.
        if self.clock_backend.is_none() || self.gpu.pending.is_some() {
            return;
        }
        let wanted = self.config.active().gpu_clocks.normalized();
        let Some(dgpu) = self.awake_dgpu() else {
            // Asleep or off: the driver may lose the settings meanwhile.
            if self.dgpu().is_none() {
                self.clocks.applied = None;
                // An error about a GPU that is now off is no longer news.
                if self.clocks.message.take().is_some() {
                    self.changed = true;
                }
                self.clocks.failed_at = None;
            }
            return;
        };
        let retry_due = self
            .clocks
            .failed_at
            .is_none_or(|t| t.elapsed() >= CLOCK_CHECK_INTERVAL);
        let mut report = Report::default();
        if self.clocks.applied.map(|a| a.0) != Some(wanted) {
            if !retry_due {
                return;
            }
            self.apply_gpu_clocks(false, &mut report);
        } else if self
            .clocks
            .last_check
            .is_none_or(|t| t.elapsed() >= CLOCK_CHECK_INTERVAL)
        {
            self.clocks.last_check = Some(Instant::now());
            let backend = self.clock_backend.clone().expect("checked above");
            if let Ok(reading) = backend.read(&dgpu.addr) {
                // Compare with what was written (clamped), not what was asked.
                let written = self.clocks.applied.map_or(wanted, |a| a.1);
                let target = written.target(reading.min_core_clock);
                let lost = reading.core_offset != target.core_offset
                    || reading.mem_offset != target.mem_offset;
                self.clocks.reading = Some(reading);
                if lost {
                    info!("GPU clock settings were reset by the driver; applying them again");
                    self.apply_gpu_clocks(true, &mut report);
                }
            }
        }
        if !report.is_ok() {
            report.log("GPU clocks");
        }
    }

    fn clock_status(&self) -> Option<GpuClockStatus> {
        self.clock_backend.as_ref()?;
        let dgpu = self.dgpu();
        let awake = dgpu.as_ref().is_some_and(|d| d.is_active(&self.fs));
        let reading = self.clocks.reading.filter(|_| awake);
        Some(GpuClockStatus {
            dgpu_present: dgpu.is_some(),
            dgpu_awake: awake,
            ranges: self.clocks.reading.map(|r| ClockRanges::from_reading(&r)),
            current: reading.map(|r| {
                GpuClocks {
                    core_offset: Some(r.core_offset),
                    mem_offset: Some(r.mem_offset),
                    max_clock: None,
                }
                .normalized()
            }),
            applied: self.clocks.applied.map(|a| a.1).filter(|_| awake),
            message: self.clocks.message.clone(),
        })
    }

    fn set_gpu_clocks(&mut self, mode: &Option<String>, clocks: &GpuClocks) -> Outcome {
        if self.clock_backend.is_none() {
            return Err(Error::Unsupported(
                "GPU clock tuning (needs an NVIDIA GPU and its driver)".into(),
            ));
        }
        let target = self.target_mode(mode)?;
        let current = self
            .config
            .mode(&target)
            .map(|m| m.gpu_clocks)
            .unwrap_or_default();
        let merged = current.merged(*clocks);
        ClockRanges::for_reading(self.clocks.reading.as_ref()).validate(&merged)?;
        if let Some(m) = self.config.mode_mut(&target) {
            m.gpu_clocks = merged;
        }
        let mut report = Report::default();
        self.save_config(&mut report);
        if self.config.active().name == target {
            self.apply_gpu_clocks(false, &mut report);
            if self.awake_dgpu().is_none() {
                report.warnings.push(
                    "the dGPU is off or asleep; the clocks are applied when it wakes up".into(),
                );
            }
        }
        Ok((Some(format!("GPU clocks for {target}: {merged}")), report))
    }

    fn reset_gpu_clocks(&mut self, mode: &Option<String>, fields: &[ClockField]) -> Outcome {
        let target = self.target_mode(mode)?;
        let fields: &[ClockField] = if fields.is_empty() {
            &ClockField::ALL
        } else {
            fields
        };
        if let Some(m) = self.config.mode_mut(&target) {
            m.gpu_clocks = m.gpu_clocks.without(fields).normalized();
        }
        let mut report = Report::default();
        self.save_config(&mut report);
        if self.config.active().name == target {
            self.apply_gpu_clocks(false, &mut report);
        }
        let now = self
            .config
            .mode(&target)
            .map(|m| m.gpu_clocks)
            .unwrap_or_default();
        Ok((Some(format!("GPU clocks for {target}: {now}")), report))
    }

    fn load_boot_mux(&self) -> Option<i64> {
        let mux = self.hw.attrs.read_opt(&self.fs, GPU_MUX_MODE)?;
        let path = self.opts.state_dir.join("boot_mux");
        if let Some(saved) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            return Some(saved);
        }
        if self.hw.attrs.pending_reboot(&self.fs) {
            // A change is already queued and we did not see the boot value.
            return None;
        }
        if std::fs::create_dir_all(&self.opts.state_dir).is_ok() {
            let _ = std::fs::write(&path, mux.to_string());
        }
        Some(mux)
    }

    fn poll_gpu_switch(&mut self) {
        let Some(rx) = &self.gpu.pending else { return };
        match rx.try_recv() {
            Ok(result) => {
                let target = self.gpu.pending_target.take();
                self.gpu.pending = None;
                self.forget_dgpu();
                self.gpu.message = match result {
                    Ok(()) => {
                        info!("delayed GPU switch completed");
                        None
                    }
                    Err(e) => {
                        warn!("delayed GPU switch failed: {e}");
                        Some(format!(
                            "Switching to {} failed: {e}",
                            target.map_or("the new GPU mode", GpuMode::label)
                        ))
                    }
                };
                // The selection may have changed while the switch was
                // blocked (it was refused as busy then): catch up now.
                let wanted = self.config.gpu_mode.map(|m| m.resolve(self.ac_online()));
                if wanted.is_some() && wanted != target {
                    self.gpu.retry_at = Some(Instant::now());
                }
                self.changed = true;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.gpu.pending = None;
                self.gpu.pending_target = None;
            }
        }
    }

    /// Processes holding the dGPU, without the daemon's own helpers (the
    /// telemetry poller's `nvidia-smi`), which exit by themselves.
    fn foreign_gpu_holders(&self, nodes: &[String]) -> Vec<Holder> {
        let me = std::process::id();
        let mut holders = find_gpu_holders(&self.fs, nodes);
        holders.retain(|h| h.pid != me && gpu::parent_pid(&self.fs, h.pid) != Some(me));
        holders
    }

    fn apply_gpu_logged(&mut self, mode: GpuMode, context: &str) {
        match self.apply_gpu(mode, false) {
            Ok(Some(msg)) => info!("{context}: GPU: {msg}"),
            Ok(None) => {}
            Err(e @ Error::Busy(_)) => {
                warn!("{context}: GPU mode {mode} not applied yet: {e}");
                self.gpu.message = Some(busy_message(mode, &e));
                // The next boot may be in Eco now: blacklist the driver for it.
                self.sync_nvidia_blacklist();
            }
            Err(e) => {
                warn!("{context}: GPU mode {mode} not applied: {e}");
                self.gpu.message = Some(format!("{} was not applied: {e}", mode.label()));
            }
        }
    }

    /// Try again a switch-off that was refused because the dGPU was in use,
    /// so the selected mode takes effect as soon as the dGPU is free, and
    /// the message names whoever still holds it.
    fn retry_gpu(&mut self) {
        let Some(at) = self.gpu.retry_at else {
            return;
        };
        if Instant::now() < at {
            return;
        }
        self.gpu.retry_at = None;
        let Some(mode) = self.config.gpu_mode else {
            return;
        };
        let before = (self.gpu.message.clone(), self.gpu.holders.clone());
        match self.apply_gpu(mode, false) {
            Ok(note) => {
                info!("the dGPU is free now: GPU mode {mode} applied");
                self.gpu.message = note;
            }
            Err(e @ Error::Busy(_)) => {
                self.gpu.message = Some(busy_message(mode, &e));
                self.sync_nvidia_blacklist();
            }
            Err(e) => {
                self.gpu.message = Some(format!("{} was not applied: {e}", mode.label()));
            }
        }
        if (self.gpu.message.clone(), self.gpu.holders.clone()) != before {
            self.changed = true;
        }
    }

    /// Move the hardware towards a GPU mode. Returns a note for the user
    /// when the switch is not complete (reboot needed).
    fn apply_gpu(&mut self, mode: GpuMode, force: bool) -> Result<Option<String>> {
        if self.gpu.busy.load(Ordering::SeqCst) {
            return Err(Error::Busy(
                "a previous GPU switch is still waiting for the dGPU to be released".into(),
            ));
        }
        self.poll_gpu_switch();

        let hw = self.gpu_hw();
        let target = mode.resolve(self.ac_online());
        let dgpu = Dgpu::discover(&self.fs);
        let plan = plan_transition(&hw, self.gpu.boot_mux, target, dgpu.as_ref())?;
        self.gpu.holders.clear();
        self.gpu.retry_at = None;

        if plan.disables_dgpu() {
            if hw.dgpu_powered == Some(true) {
                self.gpu.retry_at = Some(Instant::now() + self.opts.gpu_retry);
                return Err(Error::Busy(
                    "the dGPU is powered up and in use; close the programs using it first".into(),
                ));
            }
            let nodes = dgpu
                .as_ref()
                .map(|d| d.drm_nodes(&self.fs))
                .unwrap_or_default();
            let mut holders = self.foreign_gpu_holders(&nodes);
            let units: Vec<&str> = holders.iter().filter_map(gpu::service_of).collect();
            if !units.is_empty() && units.len() == holders.len() {
                // Only NVIDIA's own background services hold the dGPU.
                if gpu::stop_units(&self.fs, &units) {
                    holders = self.foreign_gpu_holders(&nodes);
                }
            }
            if !holders.is_empty() {
                let list = describe_holders(&holders);
                if !force {
                    let why = gpu::describe_busy(&holders);
                    self.gpu.holders = holders;
                    self.gpu.retry_at = Some(Instant::now() + self.opts.gpu_retry);
                    return Err(Error::Busy(why));
                }
                warn!("powering the dGPU off although it is in use by {list} (forced)");
            }
        }

        if !plan.steps.is_empty() {
            info!(?plan, "switching GPU mode to {target}");
            let result = self.run_gpu_plan(&plan, target);
            self.forget_dgpu();
            // A powered-off or reinitialised GPU lost its clock settings;
            // the ticker applies them again once it is awake.
            self.clocks.applied = None;
            result?;
        }
        // The pending reboot itself is part of the status (`pending_reboot`),
        // so the message slot stays free for problems.
        self.gpu.message = None;
        self.sync_nvidia_blacklist();
        Ok(if plan.deferred {
            Some(format!(
                "Reboot required: the display is wired to the dGPU. {} will be applied after the reboot",
                target.label()
            ))
        } else if plan.reboot_required {
            Some(format!(
                "Reboot required to finish switching to {}",
                target.label()
            ))
        } else {
            None
        })
    }

    /// Execute a plan on a helper thread. Detaching a PCI device blocks in
    /// the kernel while its driver still has users; the daemon must stay
    /// responsive in that case.
    fn run_gpu_plan(&mut self, plan: &GpuPlan, target: GpuMode) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let fs = self.fs.clone();
        let attrs = self.hw.attrs.clone();
        let steps = plan.steps.clone();
        let mux_record = self.opts.state_dir.join(MUX_WRITTEN_FILE);
        let busy = self.gpu.busy.clone();
        let settle = self
            .opts
            .settle
            .unwrap_or(Duration::from_millis(self.config.settings.settle_ms));
        busy.store(true, Ordering::SeqCst);
        std::thread::Builder::new()
            .name("gpu-switch".into())
            .spawn(move || {
                let result = execute_gpu_steps(&fs, &attrs, &steps, settle, &mux_record);
                busy.store(false, Ordering::SeqCst);
                let _ = tx.send(result);
            })
            .map_err(|e| {
                self.gpu.busy.store(false, Ordering::SeqCst);
                Error::Other(format!("could not start the GPU switch: {e}"))
            })?;

        match rx.recv_timeout(self.opts.gpu_timeout) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.gpu.pending = Some(rx);
                self.gpu.pending_target = Some(target);
                Err(Error::Busy(
                    "the kernel is still waiting for the dGPU to be released; the switch \
                     completes once the programs holding it exit"
                        .into(),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.gpu.busy.store(false, Ordering::SeqCst);
                Err(Error::Other("the GPU switch ended unexpectedly".into()))
            }
        }
    }

    fn set_gpu_mode(&mut self, mode: GpuMode, force: bool) -> Outcome {
        let hw = self.gpu_hw();
        if !hw.can_eco() && !hw.can_mux() {
            return Err(Error::Unsupported("GPU mode switching".into()));
        }
        // Reject modes this machine cannot do before remembering them.
        plan_transition(&hw, self.gpu.boot_mux, mode.resolve(self.ac_online()), None)?;
        if mode == GpuMode::Optimized && !hw.can_eco() {
            return Err(Error::Unsupported(
                "Optimized mode (no dgpu_disable switch)".into(),
            ));
        }

        let mut report = Report::default();
        if self.config.gpu_mode != Some(mode) {
            self.config.gpu_mode = Some(mode);
            self.save_config(&mut report);
        }
        match self.apply_gpu(mode, force) {
            Ok(note) => {
                let message = note.unwrap_or_else(|| format!("GPU mode: {}", mode.label()));
                Ok((Some(message), report))
            }
            Err(e @ Error::Busy(_)) => {
                // The selection is kept: it is applied at the next start,
                // before anything has opened the GPU.
                let msg = busy_message(mode, &e);
                self.gpu.message = Some(msg.clone());
                self.changed = true;
                // The next boot is in Eco now: blacklist the driver for it.
                self.sync_nvidia_blacklist();
                Err(Error::Busy(msg))
            }
            Err(e) => {
                self.gpu.message = Some(format!("{} was not applied: {e}", mode.label()));
                self.changed = true;
                Err(e)
            }
        }
    }

    // ------------------------------------------------------------------
    // Battery, keyboard, switches
    // ------------------------------------------------------------------

    fn apply_battery(&mut self, force: bool, report: &mut Report) {
        let target = if self.full_charge {
            Some(100)
        } else {
            self.config.battery_limit
        };
        let Some(target) = target else { return };
        if !self.hw.power.supports_charge_limit(&self.fs) {
            return;
        }
        match self.hw.power.set_charge_limit(&self.fs, target, force) {
            Ok(true) => info!("battery charge limit set to {target}%"),
            Ok(false) => {}
            Err(e) => report.errors.push(format!("battery charge limit: {e}")),
        }
    }

    /// Send an effect to the keyboard through whichever backend it uses.
    fn set_kbd_rgb(&mut self, kbd: &Keyboard, rgb: &KbdRgb, save: bool) -> Result<()> {
        self.lighting_write(kbd, save, |fs, how| kbd.set_rgb(fs, rgb, how))
    }

    /// Tell the lighting hardware in which power states each zone is on.
    fn set_lighting_zones(&mut self, kbd: &Keyboard, zones: &LightingZones) -> Result<()> {
        self.lighting_write(kbd, true, |fs, how| kbd.set_power_states(fs, zones, how))
    }

    /// Run one lighting write. For a USB controller this takes care of the
    /// handshake and of falling back to the other report type.
    fn lighting_write(
        &mut self,
        kbd: &Keyboard,
        save: bool,
        write: impl Fn(&SysFs, RgbWrite) -> Result<()>,
    ) -> Result<()> {
        let preferred = self
            .aura_fallback
            .unwrap_or(self.config.keyboard.aura_transport);
        let how = RgbWrite {
            save,
            transport: preferred,
            handshake: !self.aura_ready,
        };
        let mut result = write(&self.fs, how);
        let Some(aura) = &kbd.aura else {
            return result;
        };
        if let Err(first) = &result {
            // The controller may only take the other report type. A device
            // that is gone fails this attempt in the same way.
            let used = aura.transport(preferred);
            let other = used.other();
            if matches!(first, Error::Io { .. }) && aura.report_len(other).is_some() {
                let again = RgbWrite {
                    save,
                    transport: other,
                    handshake: true,
                };
                if write(&self.fs, again).is_ok() {
                    warn!(
                        "the keyboard lighting controller refused {} reports ({first}); \
                         {} reports work and are used from now on",
                        used.label(),
                        other.label()
                    );
                    self.aura_fallback = Some(other);
                    result = Ok(());
                }
            }
        }
        // After a failure the controller's state is unknown: greet it again
        // before the next write.
        self.aura_ready = result.is_ok();
        result
    }

    fn apply_keyboard(&mut self, report: &mut Report) {
        let Some(kbd) = self.hw.keyboard.clone() else {
            return;
        };
        if let Some(rgb) = self.config.keyboard.rgb {
            if kbd.rgb_backend().is_some() {
                if let Err(e) = self.set_kbd_rgb(&kbd, &rgb, false) {
                    report.warnings.push(format!("keyboard lighting: {e}"));
                }
            }
        }
        if let Some(zones) = self.config.keyboard.zones {
            if kbd.supports_power_states() {
                if let Err(e) = self.set_lighting_zones(&kbd, &zones) {
                    report.warnings.push(format!("lighting power states: {e}"));
                }
            }
        }
    }

    /// Store and apply the power states of the lighting zones.
    fn update_lighting_zones(&mut self, zones: LightingZones, message: &str) -> Outcome {
        let kbd = self.keyboard()?.clone();
        self.limiter.wait("kbd", KBD_MIN_INTERVAL);
        self.set_lighting_zones(&kbd, &zones)?;
        let mut report = Report::default();
        if self.config.keyboard.zones != Some(zones) {
            self.config.keyboard.zones = Some(zones);
            self.save_config(&mut report);
        }
        Ok((Some(message.to_string()), report))
    }

    fn set_battery_limit(&mut self, percent: u8) -> Outcome {
        validate_charge_limit(percent)?;
        if !self.hw.power.supports_charge_limit(&self.fs) {
            return Err(Error::Unsupported("a battery charge limit".into()));
        }
        let mut report = Report::default();
        self.full_charge = false;
        if self.config.battery_limit != Some(percent) {
            self.config.battery_limit = Some(percent);
            self.save_config(&mut report);
        }
        self.apply_battery(false, &mut report);
        Ok((Some(format!("Battery charge limit: {percent}%")), report))
    }

    fn set_full_charge(&mut self, enabled: bool) -> Outcome {
        if !self.hw.power.supports_charge_limit(&self.fs) {
            return Err(Error::Unsupported("a battery charge limit".into()));
        }
        let mut report = Report::default();
        self.full_charge = enabled;
        self.apply_battery(false, &mut report);
        let message = if enabled {
            "Charging to 100% once; the limit returns at the next unplug".to_string()
        } else {
            match self.config.battery_limit {
                Some(l) => format!("Full charge cancelled; limit back at {l}%"),
                None => "Full charge cancelled".to_string(),
            }
        };
        Ok((Some(message), report))
    }

    fn keyboard(&self) -> Result<&Keyboard> {
        self.hw
            .keyboard
            .as_ref()
            .ok_or_else(|| Error::Unsupported("keyboard backlight control".into()))
    }

    fn set_attr(&mut self, name: &str, value: i64) -> Outcome {
        if !USER_TOGGLES.contains(&name) {
            let hint = if name == DGPU_DISABLE || name == GPU_MUX_MODE {
                "it is managed through the GPU mode"
            } else if self.hw.attrs.get(name).is_some_and(|a| a.is_power_limit()) {
                "it is a per-mode power limit; use the limits command"
            } else {
                "it is not a switch asus-helper exposes"
            };
            return Err(Error::invalid(format!(
                "{name} cannot be set directly: {hint}"
            )));
        }
        let attr = self
            .hw
            .attrs
            .get(name)
            .ok_or_else(|| Error::Unsupported(name.to_string()))?;
        let label = attr.label().0;
        let mut report = Report::default();
        if let Written::Mismatch { read_back } =
            self.hw.attrs.write(&self.fs, name, value, false)?
        {
            report.warnings.push(format!(
                "{name}: wrote {value} but the kernel reports {read_back}"
            ));
        }
        Ok((Some(format!("{label}: {value}")), report))
    }

    // ------------------------------------------------------------------
    // Requests
    // ------------------------------------------------------------------

    /// Handle one client request.
    pub fn handle(&mut self, id: u64, request: &Request) -> Response {
        let outcome: Outcome = match request {
            Request::Ping => {
                return Response {
                    message: Some("pong".into()),
                    ..Response::ok(id)
                }
            }
            Request::Status | Request::Subscribe { .. } => {
                return Response {
                    status: Some(Box::new(self.status(true))),
                    ..Response::ok(id)
                }
            }
            Request::DefaultFanCurve { fan } => {
                return match self.default_fan_curve(*fan) {
                    Ok((curve, report)) => {
                        self.changed = true;
                        Response {
                            curve: Some(curve),
                            ..self.respond(id, None, report)
                        }
                    }
                    Err(e) => Response::error(id, &e),
                }
            }
            Request::SetMode { name } => self.set_mode(name),
            Request::NextMode => {
                let next = self.config.next_mode_name();
                self.set_mode(&next)
            }
            Request::SetAutoMode {
                enabled,
                on_ac,
                on_battery,
            } => self.set_auto_mode(*enabled, on_ac, on_battery),
            Request::SaveMode {
                name,
                base,
                copy_from,
            } => self.save_mode(name, *base, copy_from),
            Request::DeleteMode { name } => self.delete_mode(name),
            Request::SetGpuMode { mode, force } => self.set_gpu_mode(*mode, *force),
            Request::SetLimits { mode, limits } => self.set_limits(mode, limits),
            Request::ResetLimits { mode, names } => self.reset_limits(mode, names),
            Request::SetGpuClocks { mode, clocks } => self.set_gpu_clocks(mode, clocks),
            Request::ResetGpuClocks { mode, fields } => self.reset_gpu_clocks(mode, fields),
            Request::SetFanCurve {
                mode,
                fan,
                curve,
                force,
            } => self.set_fan_curve(mode, *fan, curve, *force),
            Request::ResetFanCurve { mode, fan } => self.reset_fan_curve(mode, *fan),
            Request::SetBatteryLimit { percent } => self.set_battery_limit(*percent),
            Request::SetFullCharge { enabled } => self.set_full_charge(*enabled),
            Request::SetKbdBrightness { level } => self.keyboard().cloned().and_then(|kbd| {
                self.limiter.wait("kbd", KBD_MIN_INTERVAL);
                kbd.set_brightness(&self.fs, *level)?;
                Ok((
                    Some(format!("Keyboard brightness: {level}")),
                    Report::default(),
                ))
            }),
            Request::SetKbdRgb { rgb, save } => self.keyboard().cloned().and_then(|kbd| {
                self.limiter.wait("kbd", KBD_MIN_INTERVAL);
                self.set_kbd_rgb(&kbd, rgb, *save)?;
                let mut report = Report::default();
                if self.config.keyboard.rgb != Some(*rgb) {
                    self.config.keyboard.rgb = Some(*rgb);
                    self.save_config(&mut report);
                }
                Ok((Some("Keyboard lighting updated".to_string()), report))
            }),
            Request::SetKbdPowerStates { state } => {
                let zones = LightingZones {
                    keyboard: *state,
                    ..self.config.keyboard.zones.unwrap_or_default()
                };
                self.update_lighting_zones(zones, "Keyboard lighting states updated")
            }
            Request::SetLightingZones { zones } => {
                if self.keyboard().is_ok_and(|kbd| !kbd.supports_zones()) {
                    Err(Error::Unsupported(
                        "lighting zones (they need a USB lighting controller)".into(),
                    ))
                } else {
                    self.update_lighting_zones(*zones, "Lighting zones updated")
                }
            }
            Request::SetAttr { name, value } => self.set_attr(name, *value),
        };
        match outcome {
            Ok((message, report)) => {
                self.changed = true;
                self.respond(id, message, report)
            }
            Err(e) => {
                debug!("request refused: {e}");
                Response::error(id, &e)
            }
        }
    }

    fn respond(&mut self, id: u64, message: Option<String>, report: Report) -> Response {
        report.log("request");
        let ok = report.is_ok();
        Response {
            id,
            ok,
            error: (!ok).then(|| report.errors.join("; ")),
            error_kind: (!ok).then_some(ErrorKind::Io),
            warnings: report.warnings,
            message,
            status: Some(Box::new(self.status(false))),
            curve: None,
        }
    }

    // ------------------------------------------------------------------
    // Status
    // ------------------------------------------------------------------

    /// Live readings. `refresh_gpu` allows one synchronous dGPU query (only
    /// ever while the GPU is awake); otherwise the cached value is used.
    pub fn sensors(&self, refresh_gpu: bool) -> Sensors {
        let fs = &self.fs;
        let battery = self.hw.power.battery(fs);
        let dgpu = self.dgpu();
        let gpu_active = dgpu.as_ref().is_some_and(|d| d.is_active(fs));
        let telemetry = match (&dgpu, gpu_active) {
            (Some(d), true) => {
                self.telemetry.request();
                self.telemetry.latest().or_else(|| {
                    if refresh_gpu {
                        let t = gpu::query_telemetry(fs, d);
                        self.telemetry.store(t);
                        t
                    } else {
                        None
                    }
                })
            }
            _ => {
                self.telemetry.store(None);
                None
            }
        };
        Sensors {
            cpu_temp: hwmon::cpu_temp(fs),
            gpu_temp: telemetry.and_then(|t| t.temp_c),
            gpu_power_w: telemetry.and_then(|t| t.power_w),
            gpu_util: telemetry.and_then(|t| t.util_percent),
            gpu_active,
            cpu_fan_rpm: self.hw.fans.rpm(fs, Fan::Cpu),
            gpu_fan_rpm: self.hw.fans.rpm(fs, Fan::Gpu),
            mid_fan_rpm: self.hw.fans.rpm(fs, Fan::Mid),
            battery_percent: battery.as_ref().and_then(|b| b.capacity),
            battery_power_w: battery.as_ref().and_then(|b| b.power_w),
            battery_state: battery.map(|b| b.state),
            ac_online: self.hw.power.ac_online(fs).or(self.ac_online()),
        }
    }

    fn gpu_status(&self) -> GpuStatus {
        let fs = &self.fs;
        let hw = self.gpu_hw();
        // The kernel's pending_reboot flag never clears, even when a MUX
        // change is reverted, so prefer comparing against the boot value.
        let pending_reboot = match (self.gpu.boot_mux, hw.mux) {
            (Some(boot), Some(now)) => boot != now,
            _ => hw.mux.is_some() && self.hw.attrs.pending_reboot(fs),
        };
        let effective = hw.effective(self.gpu.boot_mux);
        let after_reboot = pending_reboot.then(|| {
            if hw.mux == Some(MUX_DGPU) {
                GpuMode::Ultimate
            } else {
                match self.config.gpu_mode.map(|m| m.resolve(self.ac_online())) {
                    Some(GpuMode::Eco) => GpuMode::Eco,
                    _ => GpuMode::Standard,
                }
            }
        });
        let dgpu = self.dgpu().map(|d| DgpuStatus {
            runtime_status: d.runtime_status(fs),
            pci: d.addr,
            present: true,
        });
        GpuStatus {
            can_eco: hw.can_eco(),
            can_mux: hw.can_mux(),
            mode: self.config.gpu_mode,
            effective,
            pending_reboot,
            after_reboot,
            dgpu,
            message: self.gpu.message.clone(),
            holders: self.gpu.holders.clone(),
            clocks: self.clock_status(),
        }
    }

    /// Full state snapshot.
    pub fn status(&self, refresh_gpu: bool) -> Status {
        let fs = &self.fs;
        let attrs = &self.hw.attrs;

        let mut limits: Vec<LimitInfo> = attrs
            .iter()
            .filter(|a| a.is_power_limit())
            .filter_map(|a| {
                let AttrKind::Integer {
                    min,
                    max,
                    step,
                    default,
                } = attrs.kind_now(fs, &a.name).ok()?
                else {
                    return None;
                };
                let (label, unit) = a.label();
                let applied = self.applied.limits.get(&a.name).copied();
                let wanted = self.config.active().limits.get(&a.name).copied();
                // A limit below the firmware's minimum is in force through
                // RAPL, while the kernel reports the minimum.
                let current = match (attrs.read_opt(fs, &a.name), wanted) {
                    (Some(_), Some(w)) if w < min && self.limit_floor(&a.name, min) <= w => Some(w),
                    (kernel, _) => kernel,
                };
                Some(LimitInfo {
                    name: a.name.clone(),
                    label,
                    unit: unit.to_string(),
                    min: if min < max {
                        self.limit_floor(&a.name, min)
                    } else {
                        min
                    },
                    max,
                    step,
                    default,
                    current,
                    applied,
                    adjustable: min < max,
                })
            })
            .collect();
        // CPU limits first, the way people think about them.
        limits.sort_by_key(|limit| limit_rank(&limit.name));

        let profile = self.current_profile();
        let fans = Fan::ALL
            .into_iter()
            .filter(|f| self.hw.fans.has_tachometer(fs, *f) || self.hw.fans.supports_curve(fs, *f))
            .map(|fan| {
                let curve_supported = self.hw.fans.supports_curve(fs, fan);
                FanStatus {
                    default_curve: profile
                        .and_then(|p| self.default_curves.get(&(p, fan)))
                        .map(FanCurve::editable),
                    fan,
                    rpm: self.hw.fans.rpm(fs, fan),
                    curve_supported,
                    curve_enabled: self.hw.fans.curve_enabled(fs, fan),
                    kernel_curve: curve_supported
                        .then(|| self.hw.fans.read_curve(fs, fan).ok())
                        .flatten(),
                }
            })
            .collect();

        let battery = self.hw.power.battery(fs).map(|b| BatteryStatus {
            name: self
                .hw
                .power
                .battery_name()
                .unwrap_or("battery")
                .to_string(),
            percent: b.capacity,
            state: b.state,
            power_w: b.power_w,
            limit_supported: self.hw.power.supports_charge_limit(fs),
            limit: self.hw.power.charge_limit(fs),
            configured_limit: self.config.battery_limit,
            full_charge: self.full_charge,
        });

        let keyboard = self.hw.keyboard.as_ref().map(|k| KeyboardStatus {
            brightness: k.brightness(fs),
            max_brightness: k.max_brightness,
            rgb_supported: k.rgb_backend().is_some(),
            rgb_backend: k.rgb_backend(),
            rgb_device: k.aura.as_ref().map(|a| a.describe()),
            rgb_state_supported: k.supports_power_states(),
            zones_supported: k.supports_zones(),
            rgb: self.config.keyboard.rgb,
            rgb_state: self.config.keyboard.zones.map(|z| z.keyboard),
            zones: self.config.keyboard.zones,
        });

        let toggles = USER_TOGGLES
            .iter()
            .filter_map(|name| attrs.get(name))
            .filter(|a| !a.read_only)
            .filter_map(|a| {
                let AttrKind::Enumeration { values } = attrs.kind_now(fs, &a.name).ok()? else {
                    return None;
                };
                Some(ToggleInfo {
                    name: a.name.clone(),
                    label: a.label().0,
                    value: attrs.read_opt(fs, &a.name),
                    values,
                })
            })
            .collect();

        let gpu = self.gpu_status();
        let mut notices = self.notices.clone();
        if gpu.pending_reboot {
            notices.push(match gpu.after_reboot {
                Some(mode) => format!("Reboot required to switch the GPU to {}", mode.label()),
                None => "A firmware setting change is waiting for a reboot".to_string(),
            });
        }
        if !fs.is_real() {
            notices.push(format!(
                "Running against a simulated machine at {}",
                fs.root().display()
            ));
        }

        Status {
            version: asus_helper_core::VERSION.to_string(),
            model: self.model.clone(),
            mode: ModeStatus {
                active: self.config.active().name.clone(),
                profile: self.current_profile(),
                profiles: self
                    .hw
                    .profile
                    .as_ref()
                    .map(|p| p.available())
                    .unwrap_or_default(),
                modes: self.config.modes.clone(),
                auto: self.config.auto_mode.clone(),
            },
            accessories: self.hw.accessories.clone(),
            limits,
            fans,
            gpu,
            battery,
            keyboard,
            toggles,
            sensors: self.sensors(refresh_gpu),
            notices,
        }
    }
}

/// Run GPU switch steps in order, stopping at the first failure.
fn execute_gpu_steps(
    fs: &SysFs,
    attrs: &FwAttrs,
    steps: &[GpuStep],
    settle: Duration,
    mux_record: &std::path::Path,
) -> Result<()> {
    let mut detached = false;
    let mut unblocked = false;
    let nvidia = gpu::has_nvidia_gpu(fs);
    for step in steps {
        match step {
            GpuStep::RemovePci(addr) => {
                gpu::pci_remove(fs, addr)?;
                detached = true;
            }
            GpuStep::SetDgpuDisable(disable) => {
                if !*disable && gpu::nvidia_blacklisted(fs) {
                    // Lift the blacklist first, so the driver can bind once
                    // the device is back on the bus.
                    match gpu::unblacklist_nvidia(fs) {
                        Ok(()) => unblocked = true,
                        Err(e) => warn!("could not remove {}: {e}", gpu::NVIDIA_BLACKLIST),
                    }
                }
                if let Err(e) = attrs.write(fs, DGPU_DISABLE, i64::from(*disable), false) {
                    if *disable && detached {
                        // The firmware refused; bring the device back.
                        let _ = gpu::pci_rescan(fs);
                    }
                    return Err(match e.errno() {
                        Some(EBUSY) => Error::Busy(
                            "the firmware refused to power the dGPU off because it is in use"
                                .into(),
                        ),
                        _ => e,
                    });
                }
                if *disable && nvidia {
                    // The firmware keeps the dGPU off across reboots: keep the
                    // NVIDIA driver from probing the missing device at boot.
                    if let Err(e) = gpu::blacklist_nvidia(fs) {
                        warn!("could not write {}: {e}", gpu::NVIDIA_BLACKLIST);
                    }
                }
                if !*disable {
                    // Give the firmware time to power the device before the
                    // bus is rescanned.
                    std::thread::sleep(settle);
                }
            }
            GpuStep::RescanPci => {
                gpu::pci_rescan(fs)?;
                if unblocked {
                    gpu::load_nvidia(fs);
                }
            }
            GpuStep::SetMux(value) => {
                // Always write: the kernel may report the position in effect,
                // not the queued one, so "already set" cannot be trusted.
                attrs.write(fs, GPU_MUX_MODE, *value, true)?;
                if let Some(dir) = mux_record.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if let Err(e) = std::fs::write(mux_record, value.to_string()) {
                    warn!("could not record the MUX position: {e}");
                }
            }
        }
    }
    Ok(())
}
