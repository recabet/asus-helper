// SPDX-License-Identifier: GPL-3.0-or-later

//! GPU mode transitions and the "dGPU in use" safety check.

mod common;

use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use asus_helper_core::error::ErrorKind;
use asus_helper_core::fake::FakeFirmware;
use asus_helper_core::gpu::GpuMode;
use asus_helper_core::ipc::Request;
use asus_helper_core::sysfs::WriteHook;
use asus_helper_core::SysFs;
use asus_helperd::Daemon;
use common::*;

fn gpu(mode: GpuMode) -> Request {
    Request::SetGpuMode { mode, force: false }
}

fn eco_writes() -> Vec<(String, String)> {
    vec![
        w("remove 0000:01:00.1", "1"),
        w("remove 0000:01:00.0", "1"),
        w("dgpu_disable", "1"),
    ]
}

#[test]
fn the_gpu_is_left_alone_until_a_mode_is_chosen() {
    let rig = Rig::started();
    let status = rig.daemon.status(false);
    assert_eq!(status.gpu.mode, None);
    assert_eq!(status.gpu.effective, Some(GpuMode::Standard));
    assert!(status.gpu.can_eco && status.gpu.can_mux);
    assert!(!status.gpu.pending_reboot);
    let dgpu = status.gpu.dgpu.unwrap();
    assert_eq!(dgpu.pci, "0000:01:00.0");
    assert_eq!(dgpu.runtime_status.as_deref(), Some("suspended"));
}

#[test]
fn eco_is_refused_while_processes_hold_the_gpu() {
    let mut rig = Rig::started();
    rig.machine
        .add_process(812, "Hyprland", &["/dev/dri/card0", "/dev/nvidia0"]);
    rig.machine
        .add_process(950, "noctalia", &["/dev/nvidiactl"]);
    // Holding only the iGPU does not count.
    rig.machine
        .add_process(990, "alacritty", &["/dev/dri/renderD128"]);

    let r = rig.err(gpu(GpuMode::Eco));
    assert_eq!(r.error_kind, Some(ErrorKind::Busy));
    let error = r.error.unwrap();
    assert!(error.contains("Hyprland (pid 812)"), "{error}");
    assert!(error.contains("noctalia (pid 950)"), "{error}");
    assert!(!error.contains("alacritty"), "{error}");
    assert!(error.contains("--force"), "{error}");
    assert!(rig.writes().is_empty(), "{:?}", rig.short_writes());

    // The choice is remembered and the blockers are reported.
    let status = rig.daemon.status(false);
    assert_eq!(status.gpu.mode, Some(GpuMode::Eco));
    assert_eq!(status.gpu.effective, Some(GpuMode::Standard));
    assert_eq!(status.gpu.holders.len(), 2);
    assert!(status.gpu.message.is_some());

    // Once the GPU is free the same request goes through.
    rig.machine.remove_process(812);
    rig.machine.remove_process(950);
    rig.ok(gpu(GpuMode::Eco));
    assert_eq!(rig.short_writes(), eco_writes());
    let status = rig.daemon.status(false);
    assert!(status.gpu.holders.is_empty());
    assert_eq!(status.gpu.message, None);
}

#[test]
fn eco_detaches_the_gpu_before_cutting_power_and_standard_brings_it_back() {
    let mut rig = Rig::started();
    rig.ok(gpu(GpuMode::Eco));
    assert_eq!(rig.short_writes(), eco_writes());
    let status = rig.daemon.status(false);
    assert_eq!(status.gpu.effective, Some(GpuMode::Eco));
    assert_eq!(status.gpu.dgpu, None, "the device left the bus");
    assert!(!status.sensors.gpu_active);

    // Idempotent.
    rig.clear();
    rig.ok(gpu(GpuMode::Eco));
    assert!(rig.writes().is_empty());

    rig.ok(gpu(GpuMode::Standard));
    assert_eq!(
        rig.short_writes(),
        vec![w("dgpu_disable", "0"), w("rescan", "1")]
    );
    let status = rig.daemon.status(false);
    assert_eq!(status.gpu.effective, Some(GpuMode::Standard));
    assert!(
        status.gpu.dgpu.is_some(),
        "the device is back after the rescan"
    );
    assert!(!status.gpu.pending_reboot);
}

#[test]
fn force_overrides_the_holder_check() {
    let mut rig = Rig::started();
    rig.machine.add_process(812, "Hyprland", &["/dev/nvidia0"]);
    rig.err(gpu(GpuMode::Eco));
    rig.ok(Request::SetGpuMode {
        mode: GpuMode::Eco,
        force: true,
    });
    assert_eq!(rig.short_writes(), eco_writes());
}

#[test]
fn ultimate_needs_a_reboot_and_reports_the_pending_state() {
    let mut rig = Rig::started();
    let r = rig.ok(gpu(GpuMode::Ultimate));
    assert_eq!(rig.short_writes(), vec![w("gpu_mux_mode", "0")]);
    assert!(r.message.unwrap().contains("Reboot required"));
    let status = r.status.unwrap();
    assert_eq!(status.gpu.mode, Some(GpuMode::Ultimate));
    assert_eq!(
        status.gpu.effective,
        Some(GpuMode::Standard),
        "not active yet"
    );
    assert!(status.gpu.pending_reboot);
    assert_eq!(status.gpu.after_reboot, Some(GpuMode::Ultimate));
    assert!(status.notices.iter().any(|n| n.contains("Reboot required")));

    // A restarted daemon still knows the boot-time MUX position.
    rig.restart();
    rig.daemon.startup();
    let status = rig.daemon.status(false);
    assert_eq!(status.gpu.effective, Some(GpuMode::Standard));
    assert!(status.gpu.pending_reboot);

    // Asking again changes nothing and still says a reboot is needed.
    rig.clear();
    let r = rig.ok(gpu(GpuMode::Ultimate));
    assert!(rig.writes().is_empty());
    assert!(r.message.unwrap().contains("Reboot required"));

    // Changing one's mind before rebooting cancels the pending switch.
    let r = rig.ok(gpu(GpuMode::Standard));
    assert_eq!(rig.short_writes(), vec![w("gpu_mux_mode", "1")]);
    assert_eq!(r.message.as_deref(), Some("GPU mode: Standard"));
    let status = rig.daemon.status(false);
    assert!(!status.gpu.pending_reboot);
    assert_eq!(status.gpu.after_reboot, None);
    assert_eq!(status.gpu.message, None);
    assert!(!status.notices.iter().any(|n| n.contains("Reboot")));
}

#[test]
fn eco_right_after_an_unfinished_switch_to_ultimate_needs_no_reboot() {
    let mut rig = Rig::started();
    rig.ok(gpu(GpuMode::Ultimate));
    rig.clear();
    // The display is still on the iGPU, so Eco can be completed at once.
    let r = rig.ok(gpu(GpuMode::Eco));
    let mut expected = vec![w("gpu_mux_mode", "1")];
    expected.extend(eco_writes());
    assert_eq!(rig.short_writes(), expected);
    assert_eq!(r.message.as_deref(), Some("GPU mode: Eco"));
    let status = r.status.unwrap();
    assert_eq!(status.gpu.effective, Some(GpuMode::Eco));
    assert!(!status.gpu.pending_reboot);
}

/// GU605CR: after a MUX write the firmware keeps reporting the position in
/// effect, not the queued one. A switch to Ultimate followed by Eco must
/// still queue Hybrid again, or the machine boots into Ultimate.
#[test]
fn eco_cancels_a_queued_ultimate_when_the_firmware_reports_the_boot_position() {
    let mut rig = Rig::started();
    rig.ok(gpu(GpuMode::Ultimate));
    // The firmware reports the position in effect again.
    rig.machine.set(&attr("gpu_mux_mode"), "1");
    rig.clear();
    let r = rig.ok(gpu(GpuMode::Eco));
    let writes = rig.short_writes();
    assert_eq!(writes.first(), Some(&w("gpu_mux_mode", "1")), "{writes:?}");
    let status = r.status.unwrap();
    assert!(!status.gpu.pending_reboot);
    assert_eq!(status.gpu.effective, Some(GpuMode::Eco));
}

#[test]
fn ultimate_from_eco_powers_the_gpu_up_first() {
    let mut rig = Rig::started();
    rig.ok(gpu(GpuMode::Eco));
    rig.clear();
    rig.ok(gpu(GpuMode::Ultimate));
    assert_eq!(
        rig.short_writes(),
        vec![
            w("dgpu_disable", "0"),
            w("rescan", "1"),
            w("gpu_mux_mode", "0")
        ]
    );
}

#[test]
fn eco_from_ultimate_is_completed_after_the_reboot() {
    let mut rig = Rig::new();
    // Booted with the panel on the dGPU (the fixture daemon already recorded
    // a hybrid boot, so drop its volatile state first).
    std::fs::remove_dir_all(rig.dir.path().join("run")).unwrap();
    rig.machine.set(&attr("gpu_mux_mode"), "0");
    rig.restart();
    rig.daemon.startup();
    rig.clear();
    assert_eq!(
        rig.daemon.status(false).gpu.effective,
        Some(GpuMode::Ultimate)
    );

    let r = rig.ok(gpu(GpuMode::Eco));
    // Only the MUX can change now; powering the dGPU off would kill the display.
    assert_eq!(rig.short_writes(), vec![w("gpu_mux_mode", "1")]);
    assert!(r.message.unwrap().contains("after the reboot"));
    let status = r.status.unwrap();
    assert_eq!(status.gpu.effective, Some(GpuMode::Ultimate));
    assert_eq!(status.gpu.after_reboot, Some(GpuMode::Eco));

    // Reboot: volatile state is gone, the firmware applied the MUX change.
    std::fs::remove_dir_all(rig.dir.path().join("run")).unwrap();
    rig.machine.set(
        "/sys/class/firmware-attributes/asus-armoury/attributes/pending_reboot",
        "0",
    );
    rig.restart();
    rig.clear();
    rig.daemon.startup();
    let writes = rig.short_writes();
    assert!(writes.ends_with(&eco_writes()), "{writes:?}");
    assert_eq!(rig.daemon.status(false).gpu.effective, Some(GpuMode::Eco));
}

#[test]
fn optimized_follows_the_power_source() {
    let mut rig = Rig::started();
    rig.ok(gpu(GpuMode::Optimized));
    assert!(rig.writes().is_empty(), "on AC and already hybrid");

    rig.machine.set_ac(false);
    rig.ticks(2);
    assert_eq!(rig.short_writes(), eco_writes());
    assert_eq!(rig.daemon.status(false).gpu.effective, Some(GpuMode::Eco));

    rig.clear();
    rig.machine.set_ac(true);
    rig.ticks(2);
    assert_eq!(
        rig.short_writes(),
        vec![w("dgpu_disable", "0"), w("rescan", "1")]
    );
    let status = rig.daemon.status(false);
    assert_eq!(status.gpu.mode, Some(GpuMode::Optimized));
    assert_eq!(status.gpu.effective, Some(GpuMode::Standard));
}

#[test]
fn optimized_skips_eco_and_reports_when_the_gpu_is_busy() {
    let mut rig = Rig::started();
    rig.ok(gpu(GpuMode::Optimized));
    rig.machine
        .add_process(4242, "blender", &["/dev/nvidia0", "/dev/nvidia-uvm"]);
    rig.machine.set_ac(false);
    rig.ticks(2);

    assert!(rig.writes().is_empty(), "{:?}", rig.short_writes());
    let status = rig.daemon.status(false);
    assert_eq!(status.gpu.effective, Some(GpuMode::Standard));
    let message = status.gpu.message.unwrap();
    assert!(message.contains("blender (pid 4242)"), "{message}");
    assert_eq!(
        status.gpu.holders[0].nodes,
        vec!["/dev/nvidia-uvm", "/dev/nvidia0"]
    );
}

#[test]
fn unsupported_gpu_modes_are_rejected_without_being_stored() {
    let mut rig = Rig::new();
    // A machine without a display MUX.
    std::fs::remove_dir_all(
        rig.dir
            .path()
            .join("sys/class/firmware-attributes/asus-armoury/attributes/gpu_mux_mode"),
    )
    .unwrap();
    rig.restart();
    rig.daemon.startup();
    rig.clear();

    let r = rig.err(gpu(GpuMode::Ultimate));
    assert_eq!(r.error_kind, Some(ErrorKind::Unsupported));
    assert_eq!(rig.daemon.config().gpu_mode, None);
    let status = rig.daemon.status(false);
    assert!(status.gpu.can_eco && !status.gpu.can_mux);
    // Eco still works on such a machine.
    rig.ok(gpu(GpuMode::Eco));
    assert_eq!(rig.short_writes(), eco_writes());
}

/// Firmware emulation whose PCI detach blocks until released, like the
/// NVIDIA driver does while it still has users.
struct BlockingDetach {
    inner: FakeFirmware,
    released: Mutex<bool>,
    wake: Condvar,
}

impl WriteHook for BlockingDetach {
    fn before_write(&self, fs: &SysFs, path: &str, value: &str) -> io::Result<()> {
        if path.ends_with("/remove") {
            let mut released = self.released.lock().unwrap();
            while !*released {
                released = self.wake.wait(released).unwrap();
            }
        }
        self.inner.before_write(fs, path, value)
    }

    fn after_write(&self, fs: &SysFs, path: &str, value: &str) {
        self.inner.after_write(fs, path, value)
    }
}

#[test]
fn a_blocked_detach_does_not_hang_the_daemon() {
    let mut rig = Rig::new();
    let hook = Arc::new(BlockingDetach {
        inner: FakeFirmware::default(),
        released: Mutex::new(false),
        wake: Condvar::new(),
    });
    let fs = SysFs::with_root(rig.dir.path())
        .with_hook(hook.clone())
        .with_log();
    let mut opts = Rig::options_for(&rig.dir, &fs);
    opts.gpu_timeout = Duration::from_millis(150);
    rig.daemon = Daemon::new(opts);
    rig.daemon.startup();
    rig.machine.add_process(812, "Hyprland", &["/dev/nvidia0"]);

    let started = Instant::now();
    let r = rig.err(Request::SetGpuMode {
        mode: GpuMode::Eco,
        force: true,
    });
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(r.error_kind, Some(ErrorKind::Busy));
    assert!(r.error.unwrap().contains("still waiting"));

    // The daemon keeps answering, and refuses to stack another switch.
    assert!(rig.request(Request::Status).ok);
    let r = rig.err(gpu(GpuMode::Standard));
    assert_eq!(r.error_kind, Some(ErrorKind::Busy));

    // The holder exits: the kernel lets go and the switch completes.
    *hook.released.lock().unwrap() = true;
    hook.wake.notify_all();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        rig.daemon.tick();
        let status = rig.daemon.status(false);
        if status.gpu.effective == Some(GpuMode::Eco) && status.gpu.message.is_none() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "switch never completed: {status:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(rig.machine.get(&attr("dgpu_disable")), "1");
}

// --- NVIDIA driver blacklist -------------------------------------------------
//
// GU605CR: the firmware keeps the dGPU off across reboots. Without a
// blacklist the NVIDIA driver fails to probe the missing GPU at boot and
// CachyOS's drm-awaiter stops the boot before the desktop.

fn blacklisted(rig: &Rig) -> bool {
    rig.fs.exists(asus_helper_core::gpu::NVIDIA_BLACKLIST)
}

#[test]
fn eco_blacklists_the_nvidia_driver_and_standard_lifts_it() {
    let mut rig = Rig::started();
    assert!(!blacklisted(&rig));
    rig.ok(gpu(GpuMode::Eco));
    assert!(blacklisted(&rig));
    let text =
        std::fs::read_to_string(rig.fs.resolve(asus_helper_core::gpu::NVIDIA_BLACKLIST)).unwrap();
    for module in ["nvidia", "nvidia_drm", "nvidia_modeset", "nvidia_uvm"] {
        assert!(
            text.lines().any(|l| l == format!("blacklist {module}")),
            "{text}"
        );
    }
    rig.ok(gpu(GpuMode::Standard));
    assert!(!blacklisted(&rig));
}

#[test]
fn startup_blacklists_when_the_dgpu_was_left_off() {
    let mut rig = Rig::new();
    rig.machine.set(&attr("dgpu_disable"), "1");
    let report = rig.daemon.startup();
    assert!(report.is_ok(), "{report:?}");
    assert!(blacklisted(&rig));
}

#[test]
fn startup_lifts_the_blacklist_when_something_else_turned_the_dgpu_on() {
    // E.g. G-Helper on Windows switched to Standard.
    let mut rig = Rig::new();
    asus_helper_core::gpu::blacklist_nvidia(&rig.fs).unwrap();
    rig.machine.set(&attr("dgpu_disable"), "0");
    let report = rig.daemon.startup();
    assert!(report.is_ok(), "{report:?}");
    assert!(!blacklisted(&rig));
}

/// Windows (G-Helper) left the MUX in Ultimate while Eco is chosen on Linux:
/// the display needs the driver now, and the reboot that brings Eco back must
/// find the driver blacklisted, or the boot stops at CachyOS's DRM check.
fn reboot_into_ultimate_from_windows(rig: &mut Rig) {
    rig.machine.set(&attr("gpu_mux_mode"), "0");
    rig.machine.set(&attr("dgpu_disable"), "0");
    // The state directory is in /run, which a reboot empties.
    let _ = std::fs::remove_dir_all(rig.dir.path().join("run/asus-helper"));
    rig.restart();
}

#[test]
fn a_reboot_queued_for_eco_keeps_the_driver_blacklisted() {
    let mut rig = Rig::started();
    rig.ok(gpu(GpuMode::Eco));
    assert!(blacklisted(&rig));
    reboot_into_ultimate_from_windows(&mut rig);
    rig.clear();
    let report = rig.daemon.startup();
    assert!(report.is_ok(), "{report:?}");
    let status = rig.daemon.status(false);
    assert_eq!(status.gpu.effective, Some(GpuMode::Ultimate));
    assert!(status.gpu.pending_reboot);
    assert_eq!(status.gpu.after_reboot, Some(GpuMode::Eco));
    assert!(blacklisted(&rig), "the next boot is in Eco");
}

#[test]
fn queueing_eco_from_ultimate_writes_the_blacklist_and_changing_ones_mind_lifts_it() {
    let mut rig = Rig::started();
    rig.ok(gpu(GpuMode::Ultimate));
    reboot_into_ultimate_from_windows(&mut rig);
    rig.daemon.startup();
    assert!(!blacklisted(&rig));
    let r = rig.ok(gpu(GpuMode::Eco));
    assert!(r.message.unwrap().contains("Reboot required"));
    assert!(blacklisted(&rig), "written before the reboot");
    rig.ok(gpu(GpuMode::Ultimate));
    assert!(!blacklisted(&rig));
}

#[test]
fn nvidia_background_services_are_recognised() {
    use asus_helper_core::gpu::{service_of, Holder};
    let holder = |name: &str| Holder {
        pid: 1,
        name: name.into(),
        nodes: vec![],
    };
    assert_eq!(
        service_of(&holder("nvidia-powerd")),
        Some("nvidia-powerd.service")
    );
    assert_eq!(
        service_of(&holder("nvidia-persiste")),
        Some("nvidia-persistenced.service")
    );
    assert_eq!(service_of(&holder("Hyprland")), None);
}
