// SPDX-License-Identifier: GPL-3.0-or-later

//! Discrete GPU: discovery, safety checks, telemetry and mode planning.
//!
//! GPU modes map onto two firmware switches:
//!
//! * `gpu_mux_mode` - 0 routes the panel straight to the dGPU ("Ultimate"),
//!   1 is hybrid. A change only takes effect after a reboot.
//! * `dgpu_disable` - 1 powers the dGPU off ("Eco"). Only valid in hybrid.
//!
//! Powering the dGPU off while something still has it open can hang the
//! machine, so [`find_gpu_holders`] is consulted first, and the device is
//! detached from the PCI bus before the firmware cuts its power.

use std::fmt;
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::attrs::{FwAttrs, DGPU_DISABLE, DGPU_POWER_STATE, GPU_MUX_MODE};
use crate::error::{Error, Result};
use crate::sysfs::SysFs;

pub const PCI_DEVICES: &str = "/sys/bus/pci/devices";
pub const PCI_RESCAN: &str = "/sys/bus/pci/rescan";
pub const NVIDIA_VENDOR: &str = "0x10de";
/// Fixture read instead of running `nvidia-smi` when the root is redirected.
pub const FAKE_NVIDIA_SMI: &str = "/fake/nvidia-smi";

pub const MUX_DGPU: i64 = 0;
pub const MUX_HYBRID: i64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuMode {
    /// dGPU powered off.
    Eco,
    /// Hybrid: iGPU drives the panel, dGPU available on demand.
    Standard,
    /// Panel wired to the dGPU. Needs a reboot to enter or leave.
    Ultimate,
    /// Eco on battery, Standard on AC.
    Optimized,
}

impl GpuMode {
    pub const ALL: [GpuMode; 4] = [
        GpuMode::Eco,
        GpuMode::Standard,
        GpuMode::Ultimate,
        GpuMode::Optimized,
    ];

    pub fn label(self) -> &'static str {
        match self {
            GpuMode::Eco => "Eco",
            GpuMode::Standard => "Standard",
            GpuMode::Ultimate => "Ultimate",
            GpuMode::Optimized => "Optimized",
        }
    }

    /// Resolve `Optimized` to the concrete mode for the current power source.
    pub fn resolve(self, ac_online: Option<bool>) -> GpuMode {
        match self {
            GpuMode::Optimized => match ac_online {
                Some(false) => GpuMode::Eco,
                _ => GpuMode::Standard,
            },
            other => other,
        }
    }
}

impl fmt::Display for GpuMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GpuMode::Eco => "eco",
            GpuMode::Standard => "standard",
            GpuMode::Ultimate => "ultimate",
            GpuMode::Optimized => "optimized",
        })
    }
}

impl FromStr for GpuMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "eco" => Ok(GpuMode::Eco),
            "standard" | "hybrid" => Ok(GpuMode::Standard),
            "ultimate" => Ok(GpuMode::Ultimate),
            "optimized" | "optimised" | "auto" => Ok(GpuMode::Optimized),
            other => Err(Error::invalid(format!(
                "unknown GPU mode {other:?} (expected eco, standard, ultimate or optimized)"
            ))),
        }
    }
}

/// The discrete NVIDIA GPU as a PCI device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dgpu {
    /// Address of the display function, e.g. `0000:01:00.0`.
    pub addr: String,
    /// Every NVIDIA function in the same slot (display, HDMI audio, ...),
    /// display function last.
    pub functions: Vec<String>,
}

impl Dgpu {
    /// Find the NVIDIA display controller generically: vendor 0x10de with a
    /// display class code (0x03xxxx).
    pub fn discover(fs: &SysFs) -> Option<Self> {
        let names = fs.list_dir(PCI_DEVICES).ok()?;
        let is_nvidia = |addr: &str| {
            fs.read_opt(&format!("{PCI_DEVICES}/{addr}/vendor"))
                .is_some_and(|v| v.eq_ignore_ascii_case(NVIDIA_VENDOR))
        };
        let addr = names.iter().find(|addr| {
            is_nvidia(addr)
                && fs
                    .read_opt(&format!("{PCI_DEVICES}/{addr}/class"))
                    .and_then(|c| u32::from_str_radix(c.trim_start_matches("0x"), 16).ok())
                    .is_some_and(|class| class >> 16 == 0x03)
        })?;
        let slot = addr.rsplit_once('.').map_or(addr.as_str(), |(s, _)| s);
        let mut functions: Vec<String> = names
            .iter()
            .filter(|n| *n != addr && n.rsplit_once('.').is_some_and(|(s, _)| s == slot))
            .filter(|n| is_nvidia(n))
            .cloned()
            .collect();
        functions.push(addr.clone());
        Some(Self {
            addr: addr.clone(),
            functions,
        })
    }

    /// Runtime power state: `active`, `suspended`, `suspending`, ...
    pub fn runtime_status(&self, fs: &SysFs) -> Option<String> {
        // Without a driver (Eco keeps the NVIDIA driver from loading) runtime
        // PM is not in use and reports "active", although the firmware has
        // the GPU powered off; the PCI power state says so.
        let power = fs.read_opt(&format!("{PCI_DEVICES}/{}/power_state", self.addr));
        if power.as_deref().map(str::trim) == Some("D3cold") {
            return Some("suspended".into());
        }
        fs.read_opt(&format!("{PCI_DEVICES}/{}/power/runtime_status", self.addr))
            .map(|s| s.trim().to_string())
    }

    /// Whether the GPU is awake. Only then may it be queried: talking to a
    /// suspended GPU wakes it up.
    pub fn is_active(&self, fs: &SysFs) -> bool {
        self.runtime_status(fs).as_deref() == Some("active")
    }

    /// Device nodes of the DRM devices this GPU provides.
    pub fn drm_nodes(&self, fs: &SysFs) -> Vec<String> {
        fs.list_dir(&format!("{PCI_DEVICES}/{}/drm", self.addr))
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n.starts_with("card") || n.starts_with("renderD"))
            .map(|n| format!("/dev/dri/{n}"))
            .collect()
    }
}

/// A process that has the dGPU open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub pid: u32,
    pub name: String,
    /// Distinct device nodes held.
    pub nodes: Vec<String>,
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (pid {})", self.name, self.pid)
    }
}

/// Processes holding `/dev/nvidia*` or one of the given DRM nodes open,
/// found by scanning the `/proc/<pid>/fd` symlinks.
pub fn find_gpu_holders(fs: &SysFs, drm_nodes: &[String]) -> Vec<Holder> {
    let mut holders = Vec::new();
    let mut pids: Vec<u32> = fs
        .list_dir("/proc")
        .unwrap_or_default()
        .iter()
        .filter_map(|n| n.parse().ok())
        .collect();
    pids.sort_unstable();
    for pid in pids {
        let Ok(fds) = fs.list_dir(&format!("/proc/{pid}/fd")) else {
            continue;
        };
        let mut nodes: Vec<String> = fds
            .iter()
            .filter_map(|fd| fs.read_link(&format!("/proc/{pid}/fd/{fd}")))
            .filter(|target| {
                target.starts_with("/dev/nvidia") || drm_nodes.iter().any(|n| n == target)
            })
            .collect();
        if nodes.is_empty() {
            continue;
        }
        nodes.sort();
        nodes.dedup();
        let name = fs
            .read_opt(&format!("/proc/{pid}/comm"))
            .unwrap_or_else(|| "?".to_string());
        holders.push(Holder { pid, name, nodes });
    }
    holders
}

/// Parent process of `pid`, from `/proc/<pid>/status`.
pub fn parent_pid(fs: &SysFs, pid: u32) -> Option<u32> {
    fs.read_opt(&format!("/proc/{pid}/status"))?
        .lines()
        .find_map(|l| l.strip_prefix("PPid:"))
        .and_then(|v| v.trim().parse().ok())
}

/// Short human readable list of holders for error messages.
pub fn describe_holders(holders: &[Holder]) -> String {
    const SHOWN: usize = 6;
    let mut parts: Vec<String> = holders.iter().take(SHOWN).map(Holder::to_string).collect();
    if holders.len() > SHOWN {
        parts.push(format!("and {} more", holders.len() - SHOWN));
    }
    parts.join(", ")
}

/// Display servers. They keep the dGPU open for as long as they run, to
/// drive the outputs wired to it, so they cannot be "closed" like a program.
const DISPLAY_SERVERS: [&str; 12] = [
    "Hyprland",
    "sway",
    "niri",
    "kwin_wayland",
    "gnome-shell",
    "Xorg",
    "Xwayland",
    "cosmic-comp",
    "labwc",
    "river",
    "weston",
    "wayfire",
];

impl Holder {
    /// A display server, which only lets go when the session ends.
    pub fn is_display_server(&self) -> bool {
        DISPLAY_SERVERS.contains(&self.name.as_str())
    }

    /// systemd and logind hold copies of the display server's device files
    /// (logind hands them out, systemd keeps them across logind restarts).
    /// They let go together with the display server, so they are not worth
    /// naming to the user.
    pub fn is_session_manager(&self) -> bool {
        self.pid == 1 || self.name == "systemd-logind"
    }
}

/// The holders worth showing the user: session managers are left out unless
/// nothing else holds the GPU.
pub fn shown_holders(holders: &[Holder]) -> Vec<&Holder> {
    let shown: Vec<&Holder> = holders.iter().filter(|h| !h.is_session_manager()).collect();
    if shown.is_empty() {
        holders.iter().collect()
    } else {
        shown
    }
}

/// Why the dGPU cannot be switched off now, for the user.
pub fn describe_busy(holders: &[Holder]) -> String {
    let shown = shown_holders(holders);
    let (servers, programs): (Vec<&Holder>, Vec<&Holder>) =
        shown.into_iter().partition(|h| h.is_display_server());
    let list =
        |hs: &[&Holder]| describe_holders(&hs.iter().map(|h| (*h).clone()).collect::<Vec<_>>());
    if servers.is_empty() {
        return format!(
            "the dGPU is in use by {}; powering it off now could hang the system. \
             Close these programs (or pass --force to switch anyway)",
            list(&programs)
        );
    }
    let names: Vec<&str> = servers.iter().map(|h| h.name.as_str()).collect();
    let mut msg = format!(
        "{} keeps the dGPU open for the display outputs wired to it, so the dGPU can only be \
         switched off when you log out or reboot",
        names.join(" and ")
    );
    if !programs.is_empty() {
        msg.push_str(&format!(" (also in use by {})", list(&programs)));
    }
    msg
}

/// State of the firmware GPU switches. `None` means the switch is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GpuHw {
    pub mux: Option<i64>,
    pub dgpu_disabled: Option<bool>,
    /// Firmware-reported dGPU power state on models that expose it.
    pub dgpu_powered: Option<bool>,
}

impl GpuHw {
    pub fn read(fs: &SysFs, attrs: &FwAttrs) -> Self {
        Self {
            mux: attrs.read_opt(fs, GPU_MUX_MODE),
            dgpu_disabled: attrs.read_opt(fs, DGPU_DISABLE).map(|v| v != 0),
            dgpu_powered: attrs.read_opt(fs, DGPU_POWER_STATE).map(|v| v != 0),
        }
    }

    pub fn can_eco(&self) -> bool {
        self.dgpu_disabled.is_some()
    }

    pub fn can_mux(&self) -> bool {
        self.mux.is_some()
    }

    /// The mode the hardware is in right now. A MUX change only applies
    /// after a reboot, so the value seen at boot wins over the current one.
    pub fn effective(&self, boot_mux: Option<i64>) -> Option<GpuMode> {
        if self.mux.is_none() && self.dgpu_disabled.is_none() {
            return None;
        }
        if boot_mux.or(self.mux) == Some(MUX_DGPU) {
            Some(GpuMode::Ultimate)
        } else if self.dgpu_disabled == Some(true) {
            Some(GpuMode::Eco)
        } else {
            Some(GpuMode::Standard)
        }
    }
}

/// One hardware action of a GPU mode switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuStep {
    /// Detach a PCI function from the bus (unbinds its driver).
    RemovePci(String),
    SetDgpuDisable(bool),
    RescanPci,
    SetMux(i64),
}

/// Ordered actions that move the hardware towards a GPU mode.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GpuPlan {
    pub steps: Vec<GpuStep>,
    /// The MUX was changed; the switch completes after a reboot.
    pub reboot_required: bool,
    /// Part of the request can only be done after that reboot.
    pub deferred: bool,
}

impl GpuPlan {
    /// Whether the plan powers the dGPU off (and so needs the holder check).
    pub fn disables_dgpu(&self) -> bool {
        self.steps.contains(&GpuStep::SetDgpuDisable(true))
    }
}

/// Plan the transition to a concrete mode (`Optimized` must be resolved
/// first). Pure: performs no I/O.
///
/// `boot_mux` is the MUX position the machine booted with, i.e. the one
/// that is physically in effect; `hw.mux` is the firmware setting, which
/// only takes effect at the next boot. Without it, the current setting is
/// assumed to be in effect.
pub fn plan_transition(
    hw: &GpuHw,
    boot_mux: Option<i64>,
    target: GpuMode,
    dgpu: Option<&Dgpu>,
) -> Result<GpuPlan> {
    let mut plan = GpuPlan::default();
    let in_effect = boot_mux.or(hw.mux);
    let mut mux = hw.mux;
    let mut set_mux = |plan: &mut GpuPlan, value: i64| {
        if mux.is_some() && mux != Some(value) {
            plan.steps.push(GpuStep::SetMux(value));
            mux = Some(value);
        }
    };
    let enable_dgpu = |plan: &mut GpuPlan| {
        if hw.dgpu_disabled == Some(true) {
            plan.steps.push(GpuStep::SetDgpuDisable(false));
            // The device only reappears on the bus after a rescan.
            plan.steps.push(GpuStep::RescanPci);
        }
    };
    match target {
        GpuMode::Optimized => {
            return Err(Error::Other(
                "internal: Optimized must be resolved before planning".into(),
            ))
        }
        GpuMode::Eco => {
            if !hw.can_eco() {
                return Err(Error::Unsupported(
                    "Eco mode (no dgpu_disable switch)".into(),
                ));
            }
            // Also cancels a pending switch to Ultimate.
            set_mux(&mut plan, MUX_HYBRID);
            if in_effect == Some(MUX_DGPU) {
                // The dGPU cannot be disabled while it drives the panel;
                // the rest happens after the reboot.
                plan.deferred = true;
            } else if hw.dgpu_disabled != Some(true) {
                if hw.dgpu_powered.is_none() {
                    // Detach the device first so no driver is left talking
                    // to hardware that is about to lose power. Models that
                    // report the dGPU power state are guarded by the kernel
                    // instead, which requires the device to stay bound and
                    // suspended.
                    if let Some(dgpu) = dgpu {
                        plan.steps
                            .extend(dgpu.functions.iter().cloned().map(GpuStep::RemovePci));
                    }
                }
                plan.steps.push(GpuStep::SetDgpuDisable(true));
            }
        }
        GpuMode::Standard => {
            enable_dgpu(&mut plan);
            set_mux(&mut plan, MUX_HYBRID);
        }
        GpuMode::Ultimate => {
            if !hw.can_mux() {
                return Err(Error::Unsupported(
                    "Ultimate mode (no gpu_mux_mode switch)".into(),
                ));
            }
            // The firmware refuses the MUX switch while the dGPU is off.
            enable_dgpu(&mut plan);
            set_mux(&mut plan, MUX_DGPU);
        }
    }
    // A MUX setting that differs from the position in effect needs a reboot;
    // setting it back to that position cancels the pending switch.
    plan.reboot_required = mux.is_some() && mux != in_effect;
    Ok(plan)
}

/// Detach a PCI function. Blocks inside the kernel for as long as the
/// function's driver still has users, so callers run it off the main thread.
pub fn pci_remove(fs: &SysFs, addr: &str) -> Result<()> {
    let path = format!("{PCI_DEVICES}/{addr}/remove");
    if !fs.exists(&path) {
        // Already gone.
        return Ok(());
    }
    fs.write(&path, "1")
}

pub fn pci_rescan(fs: &SysFs) -> Result<()> {
    fs.write(PCI_RESCAN, "1")
}

/// Live dGPU readings from `nvidia-smi`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GpuTelemetry {
    pub temp_c: Option<f32>,
    pub power_w: Option<f32>,
    pub util_percent: Option<f32>,
}

/// Parse one line of
/// `nvidia-smi --query-gpu=temperature.gpu,power.draw,utilization.gpu --format=csv,noheader,nounits`.
pub fn parse_nvidia_smi(output: &str) -> Option<GpuTelemetry> {
    let line = output.lines().find(|l| !l.trim().is_empty())?;
    let fields: Vec<Option<f32>> = line
        .split(',')
        .map(|f| f.trim().parse::<f32>().ok())
        .collect();
    if fields.len() < 3 || fields.iter().all(Option::is_none) {
        return None;
    }
    Some(GpuTelemetry {
        temp_c: fields[0],
        power_w: fields[1],
        util_percent: fields[2],
    })
}

/// Query the dGPU. The caller must have checked [`Dgpu::is_active`]; this
/// function re-checks to be safe, because running `nvidia-smi` against a
/// suspended GPU powers it up.
pub fn query_telemetry(fs: &SysFs, dgpu: &Dgpu) -> Option<GpuTelemetry> {
    if !dgpu.is_active(fs) {
        return None;
    }
    if !fs.is_real() {
        return parse_nvidia_smi(&fs.read_opt(FAKE_NVIDIA_SMI)?);
    }
    let mut child = Command::new("nvidia-smi")
        .args([
            "--query-gpu=temperature.gpu,power.draw,utilization.gpu",
            "--format=csv,noheader,nounits",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Never let a stuck driver block the caller forever.
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                break;
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    use std::io::Read;
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    parse_nvidia_smi(&out)
}

// --- NVIDIA driver blacklist while the dGPU is off --------------------------

/// modprobe configuration asus-helper writes while the dGPU is powered off.
///
/// The firmware keeps `dgpu_disable` across reboots, yet the powered-off
/// device still shows up on the PCI bus at boot. The NVIDIA driver then
/// fails to probe it, and distributions that wait for the GPU driver before
/// starting the desktop (CachyOS's drm-awaiter) stop the boot. Blacklisting
/// the driver while the dGPU is off avoids both; supergfxctl does the same.
pub const NVIDIA_BLACKLIST: &str = "/etc/modprobe.d/asus-helper-gpu.conf";

const NVIDIA_BLACKLIST_TEXT: &str = "\
# Written by asus-helper while the dGPU is powered off (Eco). The firmware keeps
# the dGPU off across reboots; without this the NVIDIA driver fails to probe the
# missing GPU at boot. Removed automatically when the dGPU is switched back on.
blacklist nvidia
blacklist nvidia_drm
blacklist nvidia_modeset
blacklist nvidia_uvm
";

/// Whether this machine has an NVIDIA display device on the PCI bus, or
/// has the NVIDIA driver loaded.
pub fn has_nvidia_gpu(fs: &SysFs) -> bool {
    if fs.exists("/sys/module/nvidia") {
        return true;
    }
    fs.list_dir(PCI_DEVICES)
        .unwrap_or_default()
        .iter()
        .any(|dev| {
            let base = format!("{PCI_DEVICES}/{dev}");
            fs.read_opt(&format!("{base}/vendor"))
                .as_deref()
                .map(str::trim)
                == Some("0x10de")
                && fs
                    .read_opt(&format!("{base}/class"))
                    .is_some_and(|c| c.trim().starts_with("0x03"))
        })
}

pub fn nvidia_blacklisted(fs: &SysFs) -> bool {
    fs.exists(NVIDIA_BLACKLIST)
}

/// Write the blacklist (creating `/etc/modprobe.d` if needed).
pub fn blacklist_nvidia(fs: &SysFs) -> std::io::Result<()> {
    let path = fs.resolve(NVIDIA_BLACKLIST);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, NVIDIA_BLACKLIST_TEXT)
}

/// Remove the blacklist; succeeds when it is already gone.
pub fn unblacklist_nvidia(fs: &SysFs) -> std::io::Result<()> {
    match std::fs::remove_file(fs.resolve(NVIDIA_BLACKLIST)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Whether the NVIDIA display driver (`nvidia_drm`) is loaded.
pub fn nvidia_drm_loaded(fs: &SysFs) -> bool {
    fs.exists("/sys/module/nvidia_drm")
}

/// NVIDIA background services that keep `/dev/nvidia*` open without using
/// the GPU for anything the user would miss, by process name (`comm`, at
/// most 15 characters) and systemd unit. They are stopped before the dGPU
/// is powered off rather than counted as programs using it.
pub const NVIDIA_SERVICES: [(&str, &str); 2] = [
    ("nvidia-powerd", "nvidia-powerd.service"),
    ("nvidia-persiste", "nvidia-persistenced.service"),
];

/// The systemd unit behind a holder that is one of [`NVIDIA_SERVICES`].
pub fn service_of(holder: &Holder) -> Option<&'static str> {
    NVIDIA_SERVICES
        .iter()
        .find(|(comm, _)| holder.name == *comm)
        .map(|(_, unit)| *unit)
}

/// Stop systemd units (real machine only). Returns whether all stopped.
pub fn stop_units(fs: &SysFs, units: &[&str]) -> bool {
    if !fs.is_real() || units.is_empty() {
        return true;
    }
    match Command::new("systemctl").arg("stop").args(units).status() {
        Ok(s) if s.success() => {
            tracing::info!(
                "stopped {} so that the dGPU can be powered off",
                units.join(", ")
            );
            true
        }
        Ok(s) => {
            tracing::warn!("systemctl stop {} exited with {s}", units.join(" "));
            false
        }
        Err(e) => {
            tracing::warn!("could not run systemctl: {e}");
            false
        }
    }
}

/// Load the NVIDIA display driver (real machine only). Loading by name
/// works even while the driver is blacklisted: the blacklist only keeps
/// it from loading automatically.
pub fn load_nvidia(fs: &SysFs) {
    if !fs.is_real() {
        return;
    }
    let mut child = match Command::new("modprobe").arg("nvidia_drm").spawn() {
        Ok(c) => c,
        Err(e) => return tracing::warn!("could not run modprobe: {e}"),
    };
    // A module load can hang in the kernel (a GPU that does not answer).
    // Stop waiting after a while so the daemon keeps working; the load
    // itself cannot be interrupted, so modprobe is left to finish.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return tracing::info!("NVIDIA driver loaded"),
            Ok(Some(s)) => return tracing::warn!("modprobe nvidia_drm exited with {s}"),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Ok(None) => return tracing::warn!("modprobe nvidia_drm still running after 30 s"),
            Err(e) => return tracing::warn!("could not wait for modprobe: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeMachine;

    fn machine() -> (tempfile::TempDir, FakeMachine) {
        let dir = tempfile::tempdir().unwrap();
        let m = FakeMachine::create(dir.path()).unwrap();
        (dir, m)
    }

    #[test]
    fn finds_nvidia_gpu_by_vendor_and_class() {
        let (_d, m) = machine();
        let fs = m.fs();
        let dgpu = Dgpu::discover(&fs).unwrap();
        assert_eq!(dgpu.addr, "0000:01:00.0");
        // Audio function first, display function last.
        assert_eq!(dgpu.functions, vec!["0000:01:00.1", "0000:01:00.0"]);
        assert_eq!(dgpu.runtime_status(&fs).as_deref(), Some("suspended"));
        assert!(!dgpu.is_active(&fs));
        assert_eq!(
            dgpu.drm_nodes(&fs),
            vec!["/dev/dri/card0", "/dev/dri/renderD129"]
        );
    }

    #[test]
    fn no_nvidia_gpu_is_none() {
        let (d, m) = machine();
        std::fs::remove_dir_all(d.path().join("sys/bus/pci/devices/0000:01:00.0")).unwrap();
        // The remaining 10de function is audio only; the Intel iGPU is not NVIDIA.
        assert!(Dgpu::discover(&m.fs()).is_none());
    }

    #[test]
    fn detects_holders_from_proc_fd_links() {
        let (_d, m) = machine();
        let fs = m.fs();
        let dgpu = Dgpu::discover(&fs).unwrap();
        let nodes = dgpu.drm_nodes(&fs);
        assert!(find_gpu_holders(&fs, &nodes).is_empty());

        m.add_process(
            812,
            "Hyprland",
            &[
                "/dev/dri/card1",
                "/dev/dri/card0",
                "/dev/nvidiactl",
                "/dev/nvidia0",
                "/dev/nvidia0",
            ],
        );
        m.add_process(900, "alacritty", &["/dev/dri/renderD128", "/dev/pts/0"]);
        m.add_process(1203, "python", &["/dev/nvidia-uvm", "/tmp/x"]);
        m.add_process(77, "steam", &["/dev/dri/renderD129"]);

        let holders = find_gpu_holders(&fs, &nodes);
        assert_eq!(
            holders,
            vec![
                Holder {
                    pid: 77,
                    name: "steam".into(),
                    nodes: vec!["/dev/dri/renderD129".into()]
                },
                Holder {
                    pid: 812,
                    name: "Hyprland".into(),
                    nodes: vec![
                        "/dev/dri/card0".into(),
                        "/dev/nvidia0".into(),
                        "/dev/nvidiactl".into()
                    ]
                },
                Holder {
                    pid: 1203,
                    name: "python".into(),
                    nodes: vec!["/dev/nvidia-uvm".into()]
                },
            ]
        );
        assert_eq!(
            describe_holders(&holders),
            "steam (pid 77), Hyprland (pid 812), python (pid 1203)"
        );

        // Without DRM node knowledge only /dev/nvidia* counts.
        assert_eq!(find_gpu_holders(&fs, &[]).len(), 2);

        m.remove_process(812);
        m.remove_process(1203);
        m.remove_process(77);
        assert!(find_gpu_holders(&fs, &nodes).is_empty());
    }

    #[test]
    fn busy_message_explains_display_servers_and_hides_session_managers() {
        let h = |pid: u32, name: &str| Holder {
            pid,
            name: name.into(),
            nodes: vec!["/dev/dri/card0".into()],
        };
        let msg = describe_busy(&[
            h(1, "systemd"),
            h(839, "systemd-logind"),
            h(1264, "Hyprland"),
            h(10510, "clion"),
        ]);
        assert!(msg.starts_with("Hyprland keeps the dGPU open"), "{msg}");
        assert!(msg.contains("log out or reboot"), "{msg}");
        assert!(msg.contains("also in use by clion (pid 10510)"), "{msg}");
        assert!(!msg.contains("systemd"), "{msg}");
        assert!(!msg.contains("--force"), "{msg}");

        let msg = describe_busy(&[h(1203, "python")]);
        assert!(msg.contains("in use by python (pid 1203)"), "{msg}");
        assert!(msg.contains("--force"), "{msg}");

        // Left alone, session managers are still named.
        let only = [h(839, "systemd-logind")];
        assert_eq!(shown_holders(&only).len(), 1);
        assert!(describe_busy(&only).contains("systemd-logind"));
    }

    fn hw(mux: i64, disabled: bool) -> GpuHw {
        GpuHw {
            mux: Some(mux),
            dgpu_disabled: Some(disabled),
            dgpu_powered: None,
        }
    }

    fn dgpu() -> Dgpu {
        Dgpu {
            addr: "0000:01:00.0".into(),
            functions: vec!["0000:01:00.1".into(), "0000:01:00.0".into()],
        }
    }

    #[test]
    fn effective_mode_follows_hardware() {
        assert_eq!(hw(1, false).effective(None), Some(GpuMode::Standard));
        assert_eq!(hw(1, true).effective(None), Some(GpuMode::Eco));
        assert_eq!(hw(0, false).effective(None), Some(GpuMode::Ultimate));
        // A pending MUX change does not alter the effective mode.
        assert_eq!(hw(0, false).effective(Some(1)), Some(GpuMode::Standard));
        assert_eq!(hw(1, false).effective(Some(0)), Some(GpuMode::Ultimate));
        assert_eq!(GpuHw::default().effective(None), None);
    }

    #[test]
    fn optimized_resolves_by_power_source() {
        assert_eq!(GpuMode::Optimized.resolve(Some(true)), GpuMode::Standard);
        assert_eq!(GpuMode::Optimized.resolve(Some(false)), GpuMode::Eco);
        assert_eq!(GpuMode::Optimized.resolve(None), GpuMode::Standard);
        assert_eq!(GpuMode::Ultimate.resolve(Some(false)), GpuMode::Ultimate);
    }

    #[test]
    fn plans_standard_to_eco_with_detach_before_power_off() {
        let d = dgpu();
        let plan = plan_transition(&hw(1, false), None, GpuMode::Eco, Some(&d)).unwrap();
        assert_eq!(
            plan.steps,
            vec![
                GpuStep::RemovePci("0000:01:00.1".into()),
                GpuStep::RemovePci("0000:01:00.0".into()),
                GpuStep::SetDgpuDisable(true),
            ]
        );
        assert!(plan.disables_dgpu());
        assert!(!plan.reboot_required);
    }

    #[test]
    fn plans_eco_on_kernel_guarded_models_without_detach() {
        let guarded = GpuHw {
            dgpu_powered: Some(false),
            ..hw(1, false)
        };
        let plan = plan_transition(&guarded, None, GpuMode::Eco, Some(&dgpu())).unwrap();
        assert_eq!(plan.steps, vec![GpuStep::SetDgpuDisable(true)]);
    }

    #[test]
    fn plans_eco_to_standard_with_rescan() {
        let plan = plan_transition(&hw(1, true), None, GpuMode::Standard, None).unwrap();
        assert_eq!(
            plan.steps,
            vec![GpuStep::SetDgpuDisable(false), GpuStep::RescanPci]
        );
        assert!(!plan.reboot_required);
        assert!(!plan.disables_dgpu());
    }

    #[test]
    fn plans_ultimate_transitions_with_reboot() {
        // Standard -> Ultimate.
        let plan = plan_transition(&hw(1, false), None, GpuMode::Ultimate, Some(&dgpu())).unwrap();
        assert_eq!(plan.steps, vec![GpuStep::SetMux(MUX_DGPU)]);
        assert!(plan.reboot_required);

        // Eco -> Ultimate: the dGPU must come back before the MUX switch.
        let plan = plan_transition(&hw(1, true), None, GpuMode::Ultimate, None).unwrap();
        assert_eq!(
            plan.steps,
            vec![
                GpuStep::SetDgpuDisable(false),
                GpuStep::RescanPci,
                GpuStep::SetMux(MUX_DGPU)
            ]
        );
        assert!(plan.reboot_required);

        // Ultimate -> Standard.
        let plan = plan_transition(&hw(0, false), None, GpuMode::Standard, Some(&dgpu())).unwrap();
        assert_eq!(plan.steps, vec![GpuStep::SetMux(MUX_HYBRID)]);
        assert!(plan.reboot_required && !plan.deferred);

        // Ultimate -> Eco: only the MUX now, the rest after the reboot.
        let plan = plan_transition(&hw(0, false), None, GpuMode::Eco, Some(&dgpu())).unwrap();
        assert_eq!(plan.steps, vec![GpuStep::SetMux(MUX_HYBRID)]);
        assert!(plan.reboot_required && plan.deferred);
        assert!(!plan.disables_dgpu());
    }

    #[test]
    fn pending_mux_changes_are_cancelled_rather_than_stacked() {
        // Booted hybrid, Ultimate requested (MUX setting already 0) but not
        // rebooted yet: the display is still on the iGPU.
        let pending = hw(0, false);
        let boot = Some(MUX_HYBRID);

        // Back to Standard: restore the setting, nothing left to reboot for.
        let plan = plan_transition(&pending, boot, GpuMode::Standard, Some(&dgpu())).unwrap();
        assert_eq!(plan.steps, vec![GpuStep::SetMux(MUX_HYBRID)]);
        assert!(!plan.reboot_required && !plan.deferred);

        // Eco can be completed right away for the same reason.
        let plan = plan_transition(&pending, boot, GpuMode::Eco, Some(&dgpu())).unwrap();
        assert_eq!(
            plan.steps,
            vec![
                GpuStep::SetMux(MUX_HYBRID),
                GpuStep::RemovePci("0000:01:00.1".into()),
                GpuStep::RemovePci("0000:01:00.0".into()),
                GpuStep::SetDgpuDisable(true),
            ]
        );
        assert!(!plan.reboot_required && !plan.deferred);

        // Asking for Ultimate again changes nothing but still needs the reboot.
        let plan = plan_transition(&pending, boot, GpuMode::Ultimate, None).unwrap();
        assert!(plan.steps.is_empty());
        assert!(plan.reboot_required);

        // Booted on the dGPU with a pending switch back to hybrid: the dGPU
        // still drives the panel, so Eco stays deferred and is not attempted.
        let leaving = hw(1, false);
        let boot = Some(MUX_DGPU);
        let plan = plan_transition(&leaving, boot, GpuMode::Eco, Some(&dgpu())).unwrap();
        assert!(plan.steps.is_empty());
        assert!(plan.reboot_required && plan.deferred && !plan.disables_dgpu());
        let plan = plan_transition(&leaving, boot, GpuMode::Standard, None).unwrap();
        assert!(plan.steps.is_empty() && plan.reboot_required);
        // Staying in Ultimate cancels it.
        let plan = plan_transition(&leaving, boot, GpuMode::Ultimate, None).unwrap();
        assert_eq!(plan.steps, vec![GpuStep::SetMux(MUX_DGPU)]);
        assert!(!plan.reboot_required);
    }

    #[test]
    fn plans_are_empty_when_already_there() {
        for (state, mode) in [
            (hw(1, false), GpuMode::Standard),
            (hw(1, true), GpuMode::Eco),
            (hw(0, false), GpuMode::Ultimate),
        ] {
            let plan = plan_transition(&state, None, mode, Some(&dgpu())).unwrap();
            assert!(plan.steps.is_empty(), "{mode:?}");
            assert!(!plan.reboot_required);
        }
    }

    #[test]
    fn unsupported_switches_are_reported() {
        let no_mux = GpuHw {
            mux: None,
            dgpu_disabled: Some(false),
            dgpu_powered: None,
        };
        assert!(matches!(
            plan_transition(&no_mux, None, GpuMode::Ultimate, None),
            Err(Error::Unsupported(_))
        ));
        // Without a MUX the machine is always hybrid, so Eco still works.
        assert!(plan_transition(&no_mux, None, GpuMode::Eco, None).is_ok());
        let no_eco = GpuHw {
            mux: Some(1),
            dgpu_disabled: None,
            dgpu_powered: None,
        };
        assert!(matches!(
            plan_transition(&no_eco, None, GpuMode::Eco, None),
            Err(Error::Unsupported(_))
        ));
        assert!(plan_transition(&no_eco, None, GpuMode::Standard, None)
            .unwrap()
            .steps
            .is_empty());
    }

    #[test]
    fn parses_nvidia_smi_output() {
        assert_eq!(
            parse_nvidia_smi("45, 12.34, 3\n"),
            Some(GpuTelemetry {
                temp_c: Some(45.0),
                power_w: Some(12.34),
                util_percent: Some(3.0)
            })
        );
        assert_eq!(
            parse_nvidia_smi("51, [N/A], 0\n"),
            Some(GpuTelemetry {
                temp_c: Some(51.0),
                power_w: None,
                util_percent: Some(0.0)
            })
        );
        assert_eq!(parse_nvidia_smi(""), None);
        assert_eq!(parse_nvidia_smi("No devices were found\n"), None);
    }

    #[test]
    fn telemetry_is_only_queried_while_the_gpu_is_awake() {
        let (d, m) = machine();
        let fs = m.fs();
        let dgpu = Dgpu::discover(&fs).unwrap();
        std::fs::create_dir_all(d.path().join("fake")).unwrap();
        std::fs::write(d.path().join("fake/nvidia-smi"), "62, 80.5, 97\n").unwrap();

        // Suspended: never touched.
        assert_eq!(query_telemetry(&fs, &dgpu), None);

        m.set(
            "/sys/bus/pci/devices/0000:01:00.0/power/runtime_status",
            "active",
        );
        assert_eq!(query_telemetry(&fs, &dgpu).unwrap().temp_c, Some(62.0));
    }
}
