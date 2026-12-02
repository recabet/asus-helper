// SPDX-License-Identifier: GPL-3.0-or-later

//! Battery, keyboard, firmware switches, sensors and degraded hardware.

mod common;

use asus_helper_core::aura::Transport;
use asus_helper_core::error::ErrorKind;
use asus_helper_core::fan::Fan;
use asus_helper_core::ipc::Request;
use asus_helper_core::keyboard::{KbdRgb, LightingZones, RgbBackend};
use asus_helper_core::SysFs;
use asus_helperd::{Daemon, Options};
use common::*;

#[test]
fn battery_limit_is_persisted_deduplicated_and_reapplied_on_start() {
    let mut rig = Rig::started();
    rig.ok(Request::SetBatteryLimit { percent: 80 });
    assert_eq!(
        rig.short_writes(),
        vec![w("charge_control_end_threshold", "80")]
    );
    rig.clear();
    rig.ok(Request::SetBatteryLimit { percent: 80 });
    assert!(rig.writes().is_empty());

    for bad in [0, 19, 101, 255] {
        let r = rig.err(Request::SetBatteryLimit { percent: bad });
        assert_eq!(r.error_kind, Some(ErrorKind::Invalid));
    }
    assert!(rig.writes().is_empty());

    // After a reboot the kernel reports 100 again; the daemon restores 80.
    rig.machine.set(THRESHOLD, "100");
    rig.restart();
    rig.clear();
    rig.daemon.startup();
    assert_eq!(rig.get(THRESHOLD), "80");
    let battery = rig.daemon.status(false).battery.unwrap();
    assert_eq!(battery.name, "BAT1");
    assert_eq!(battery.limit, Some(80));
    assert_eq!(battery.configured_limit, Some(80));
    assert!(battery.limit_supported);
}

#[test]
fn one_time_full_charge_ends_at_the_next_unplug() {
    let mut rig = Rig::started();
    rig.ok(Request::SetBatteryLimit { percent: 60 });
    rig.clear();

    let r = rig.ok(Request::SetFullCharge { enabled: true });
    assert_eq!(
        rig.short_writes(),
        vec![w("charge_control_end_threshold", "100")]
    );
    let battery = r.status.unwrap().battery.unwrap();
    assert!(battery.full_charge);
    assert_eq!(
        battery.configured_limit,
        Some(60),
        "the stored limit is untouched"
    );
    assert_eq!(rig.daemon.config().battery_limit, Some(60));

    rig.clear();
    rig.machine.set_ac(false);
    rig.ticks(2);
    assert_eq!(rig.get(THRESHOLD), "60");
    assert!(!rig.daemon.status(false).battery.unwrap().full_charge);

    // It is not persisted: a restart is back at the configured limit.
    rig.ok(Request::SetFullCharge { enabled: true });
    assert_eq!(rig.get(THRESHOLD), "100");
    rig.restart();
    rig.daemon.startup();
    assert_eq!(rig.get(THRESHOLD), "60");

    // Cancelling works too.
    rig.ok(Request::SetFullCharge { enabled: true });
    rig.ok(Request::SetFullCharge { enabled: false });
    assert_eq!(rig.get(THRESHOLD), "60");
}

/// `feature <hex>` line of a lighting report, padded to the 128 bytes the
/// simulated keyboard declares.
fn feature(head: &str) -> String {
    let head: String = head.split_whitespace().collect();
    format!("feature {head}{}", "00".repeat(128 - head.len() / 2))
}

const HANDSHAKE: [&str; 3] = [
    "5d b9",
    "5d 41 53 55 53 20 54 65 63 68 2e 49 6e 63 2e",
    "5d 05 20 31 00 08",
];

#[test]
fn keyboard_brightness_goes_through_the_led_class() {
    let mut rig = Rig::started();
    rig.ok(Request::SetKbdBrightness { level: 1 });
    assert_eq!(rig.short_writes(), vec![w("brightness", "1")]);
    rig.clear();
    rig.ok(Request::SetKbdBrightness { level: 1 });
    assert!(rig.writes().is_empty());
    assert!(!rig.request(Request::SetKbdBrightness { level: 4 }).ok);
    let kbd = rig.daemon.status(false).keyboard.unwrap();
    assert_eq!(kbd.brightness, Some(1));
    assert_eq!(kbd.max_brightness, 3);
    assert!(
        rig.machine.aura_log().is_empty(),
        "brightness is not a lighting report"
    );
}

#[test]
fn keyboard_lighting_uses_the_usb_controller_when_there_is_one() {
    let mut rig = Rig::started();
    let led = "/sys/class/leds/asus::kbd_backlight";
    let kbd = rig.daemon.status(false).keyboard.unwrap();
    assert!(kbd.rgb_supported);
    assert_eq!(kbd.rgb_backend, Some(RgbBackend::Usb));
    assert_eq!(kbd.rgb_device.as_deref(), Some("0b05:19b6 on hidraw0"));
    assert!(rig.machine.aura_log().is_empty(), "nothing is sent unasked");

    // The first effect is preceded by the handshake.
    let red: KbdRgb = serde_json::from_str(r##"{"mode":"static","color":"#ff0000"}"##).unwrap();
    rig.ok(Request::SetKbdRgb {
        rgb: red,
        save: false,
    });
    let mut expected: Vec<String> = HANDSHAKE.iter().map(|p| feature(p)).collect();
    expected.extend([
        feature("5d b3 00 00 ff 00 00 eb"),
        feature("5d b5"),
        feature("5d b4"),
    ]);
    assert_eq!(rig.machine.aura_log(), expected);
    // The WMI attribute, which does nothing on such keyboards, is not used.
    assert_eq!(rig.get(&format!("{led}/kbd_rgb_mode")), "");
    assert!(rig.writes().is_empty(), "{:?}", rig.short_writes());

    // Later effects need no handshake. Breathe, colour cycle and strobe use
    // the controller's own mode numbers and speed codes.
    rig.machine.clear_aura_log();
    for (json, head) in [
        (
            r##"{"mode":"breathe","color":"#00ff80","speed":"fast"}"##,
            "5d b3 00 01 00 ff 80 f5",
        ),
        (
            r##"{"mode":"cycle","color":"#000000","speed":"slow"}"##,
            "5d b3 00 02 00 00 00 e1",
        ),
        (
            r##"{"mode":"strobe","color":"#102030","speed":"normal"}"##,
            "5d b3 00 0a 10 20 30 eb",
        ),
    ] {
        let rgb: KbdRgb = serde_json::from_str(json).unwrap();
        rig.ok(Request::SetKbdRgb { rgb, save: true });
        assert_eq!(
            rig.machine.aura_log(),
            vec![feature(head), feature("5d b5"), feature("5d b4")],
            "{json}"
        );
        assert_eq!(rig.daemon.status(false).keyboard.unwrap().rgb, Some(rgb));
        rig.machine.clear_aura_log();
    }

    // The effect cannot be read back, so it is sent again on start, with a
    // new handshake.
    rig.restart();
    rig.daemon.startup();
    let log = rig.machine.aura_log();
    assert_eq!(log.len(), 6);
    assert_eq!(log[0], feature(HANDSHAKE[0]));
    assert_eq!(log[3], feature("5d b3 00 0a 10 20 30 eb"));
}

#[test]
fn a_failing_lighting_controller_is_reported_and_greeted_again() {
    let mut rig = Rig::started();
    let red: KbdRgb = serde_json::from_str(r##"{"mode":"static","color":"#ff0000"}"##).unwrap();
    rig.ok(Request::SetKbdRgb {
        rgb: red,
        save: false,
    });
    rig.machine.clear_aura_log();

    // The device node disappears (keyboard controller reset).
    let node = rig.fs.resolve("/dev/hidraw0");
    std::fs::remove_file(&node).unwrap();
    let r = rig.err(Request::SetKbdRgb {
        rgb: red,
        save: false,
    });
    assert!(r.error.unwrap().contains("/dev/hidraw0"));

    // Back again: the next effect starts with the handshake.
    std::fs::write(&node, "").unwrap();
    rig.ok(Request::SetKbdRgb {
        rgb: red,
        save: false,
    });
    let log = rig.machine.aura_log();
    assert_eq!(log.len(), 6);
    assert_eq!(log[0], feature(HANDSHAKE[0]));
}

#[test]
fn a_controller_that_refuses_feature_reports_gets_output_reports() {
    let mut rig = Rig::started();
    rig.machine.refuse_aura_reports(Some(Transport::Feature));
    let red: KbdRgb = serde_json::from_str(r##"{"mode":"static","color":"#ff0000"}"##).unwrap();
    rig.ok(Request::SetKbdRgb {
        rgb: red,
        save: false,
    });
    // The whole sequence, handshake included, went out as output reports.
    let log = rig.machine.aura_log();
    assert_eq!(log.len(), 6, "{log:?}");
    assert!(log.iter().all(|l| l.starts_with("output 5d")), "{log:?}");
    assert!(log[0].starts_with("output 5db9"));
    assert!(log[3].starts_with("output 5db30000ff0000eb"));

    // The daemon remembers what worked: no further attempt with feature
    // reports, even once the controller would take them.
    rig.machine.refuse_aura_reports(None);
    rig.machine.clear_aura_log();
    let blue: KbdRgb = serde_json::from_str(r##"{"mode":"static","color":"#0000ff"}"##).unwrap();
    rig.ok(Request::SetKbdRgb {
        rgb: blue,
        save: false,
    });
    let log = rig.machine.aura_log();
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(log.iter().all(|l| l.starts_with("output 5d")), "{log:?}");

    // A controller that takes neither report type is an error.
    let mut rig = Rig::started();
    rig.machine.refuse_aura_reports(Some(Transport::Feature));
    let node = rig.fs.resolve("/dev/hidraw0");
    std::fs::remove_file(&node).unwrap();
    let r = rig.err(Request::SetKbdRgb {
        rgb: red,
        save: false,
    });
    assert!(r.error.unwrap().contains("/dev/hidraw0"));
}

#[test]
fn the_report_type_for_the_lighting_controller_is_configurable() {
    let mut rig = Rig::new();
    std::fs::create_dir_all(rig.config_path().parent().unwrap()).unwrap();
    std::fs::write(
        rig.config_path(),
        "[keyboard]\naura_transport = \"output\"\n\n[keyboard.rgb]\nmode = \"static\"\ncolor = \"#0000ff\"\n",
    )
    .unwrap();
    rig.restart();
    rig.daemon.startup();
    let log = rig.machine.aura_log();
    assert_eq!(log.len(), 6);
    assert!(log.iter().all(|l| l.starts_with("output 5d")), "{log:?}");
    assert!(log[3].starts_with("output 5db300000000ffeb"));
    // The setting survives the daemon rewriting its configuration.
    rig.ok(Request::SetKbdBrightness { level: 2 });
    rig.ok(Request::SetBatteryLimit { percent: 80 });
    let saved = std::fs::read_to_string(rig.config_path()).unwrap();
    assert!(saved.contains("aura_transport = \"output\""), "{saved}");
}

#[test]
fn lighting_zones_go_to_the_usb_controller_and_are_restored() {
    let mut rig = Rig::started();
    let status = rig.daemon.status(false).keyboard.unwrap();
    assert!(status.zones_supported && status.rgb_state_supported);
    assert_eq!(status.zones, None);

    let zones: LightingZones = serde_json::from_str(
        r#"{"lightbar":{"boot":false,"awake":false,"sleep":false,"shutdown":false}}"#,
    )
    .unwrap();
    let r = rig.ok(Request::SetLightingZones { zones });
    assert_eq!(r.message.as_deref(), Some("Lighting zones updated"));
    let log = rig.machine.aura_log();
    assert_eq!(log.len(), 4, "handshake and one report: {log:?}");
    assert_eq!(log[3], feature("5d bd 01 0f 00 03 03"));
    assert!(rig.writes().is_empty(), "nothing goes through sysfs");
    assert_eq!(
        rig.daemon.status(false).keyboard.unwrap().zones,
        Some(zones)
    );

    // The keyboard's own switch changes one zone and keeps the others.
    rig.machine.clear_aura_log();
    rig.ok(Request::SetKbdPowerStates {
        state: serde_json::from_str(r#"{"boot":true,"awake":true,"sleep":true,"shutdown":true}"#)
            .unwrap(),
    });
    assert_eq!(
        rig.machine.aura_log(),
        vec![feature("5d bd 01 af 00 03 03")]
    );
    let kbd = rig.daemon.status(false).keyboard.unwrap();
    assert!(kbd.rgb_state.unwrap().shutdown);
    assert!(!kbd.zones.unwrap().lightbar.awake);

    // After a restart and after resume the controller is told again.
    rig.restart();
    rig.machine.clear_aura_log();
    rig.daemon.startup();
    let log = rig.machine.aura_log();
    assert_eq!(log.last(), Some(&feature("5d bd 01 af 00 03 03")));
    assert_eq!(log[0], feature(HANDSHAKE[0]));
    rig.machine.clear_aura_log();
    rig.daemon.on_resume();
    assert_eq!(
        rig.machine.aura_log().last(),
        Some(&feature("5d bd 01 af 00 03 03"))
    );
}

#[test]
fn keyboards_without_a_usb_controller_use_the_wmi_attribute() {
    let mut rig = Rig::new();
    rig.machine.remove_aura();
    rig.restart();
    rig.daemon.startup();
    rig.clear();
    let led = "/sys/class/leds/asus::kbd_backlight";
    let kbd = rig.daemon.status(false).keyboard.unwrap();
    assert!(kbd.rgb_supported);
    assert_eq!(kbd.rgb_backend, Some(RgbBackend::Wmi));
    assert_eq!(kbd.rgb_device, None);

    let rgb =
        serde_json::from_str(r##"{"mode":"breathe","color":"#00ff80","speed":"fast"}"##).unwrap();
    rig.ok(Request::SetKbdRgb { rgb, save: false });
    assert_eq!(rig.get(&format!("{led}/kbd_rgb_mode")), "0 1 0 255 128 2");
    rig.ok(Request::SetKbdRgb { rgb, save: true });
    assert_eq!(rig.get(&format!("{led}/kbd_rgb_mode")), "1 1 0 255 128 2");
    rig.ok(Request::SetKbdPowerStates {
        state: serde_json::from_str(r#"{"boot":true,"awake":true,"sleep":false,"shutdown":false}"#)
            .unwrap(),
    });
    assert_eq!(rig.get(&format!("{led}/kbd_rgb_state")), "1 1 1 0 0");
    // Over WMI only the keyboard can be switched.
    let kbd = rig.daemon.status(false).keyboard.unwrap();
    assert!(kbd.rgb_state_supported && !kbd.zones_supported);
    let r = rig.err(Request::SetLightingZones {
        zones: LightingZones::default(),
    });
    assert_eq!(r.error_kind, Some(ErrorKind::Unsupported));
    assert_eq!(rig.daemon.status(false).keyboard.unwrap().rgb, Some(rgb));

    // The effect cannot be read back, so it is restored on start.
    rig.machine.set(&format!("{led}/kbd_rgb_mode"), "");
    rig.restart();
    rig.daemon.startup();
    assert_eq!(rig.get(&format!("{led}/kbd_rgb_mode")), "0 1 0 255 128 2");
}

#[test]
fn changes_made_by_others_are_announced_but_not_fought() {
    let mut rig = Rig::started();
    // Let the first observation happen and drop the startup flag.
    rig.ticks(2);
    rig.daemon.take_changed();
    rig.ticks(2);
    assert!(!rig.daemon.take_changed(), "nothing happened");

    // The keyboard backlight key was pressed.
    rig.machine
        .set("/sys/class/leds/asus::kbd_backlight/brightness", "1");
    rig.ticks(1);
    assert!(rig.daemon.take_changed());
    assert_eq!(
        rig.daemon.status(false).keyboard.unwrap().brightness,
        Some(1)
    );
    rig.ticks(2);
    assert!(!rig.daemon.take_changed(), "announced once");

    // Another tool flipped a firmware switch.
    rig.machine.set(&attr("panel_overdrive"), "0");
    rig.ticks(1);
    assert!(rig.daemon.take_changed());
    assert!(
        rig.writes().is_empty(),
        "observed only: {:?}",
        rig.short_writes()
    );
}

#[test]
fn firmware_switches_are_restricted_to_safe_ones() {
    let mut rig = Rig::started();
    let r = rig.ok(Request::SetAttr {
        name: "panel_overdrive".into(),
        value: 0,
    });
    assert_eq!(rig.short_writes(), vec![w("panel_overdrive", "0")]);
    assert_eq!(
        r.status.unwrap().toggle("panel_overdrive").unwrap().value,
        Some(0)
    );
    rig.clear();
    rig.ok(Request::SetAttr {
        name: "panel_overdrive".into(),
        value: 0,
    });
    assert!(rig.writes().is_empty());

    for (name, value) in [
        ("panel_overdrive", 2),
        ("dgpu_disable", 1),
        ("gpu_mux_mode", 0),
        ("ppt_pl1_spl", 50),
        ("apu_mem", 3),
        ("mini_led_mode", 1),
        ("../../etc/passwd", 1),
    ] {
        let r = rig.request(Request::SetAttr {
            name: name.into(),
            value,
        });
        assert!(!r.ok, "{name}");
    }
    assert!(rig.writes().is_empty());

    let status = rig.daemon.status(false);
    let names: Vec<&str> = status.toggles.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["panel_overdrive", "boot_sound"]);
}

#[test]
fn status_describes_limits_fans_and_sensors() {
    let mut rig = Rig::started();
    rig.machine
        .set("/sys/class/hwmon/hwmon5/fan1_input", "2300");
    rig.machine
        .set("/sys/class/hwmon/hwmon5/fan2_input", "1900");
    rig.machine
        .set("/sys/class/hwmon/hwmon8/temp1_input", "63000");
    let r = rig.ok(Request::Status);
    let status = r.status.unwrap();

    let names: Vec<&str> = status.limits.iter().map(|l| l.name.as_str()).collect();
    // CPU limits first, then the GPU's.
    assert_eq!(
        names,
        vec![
            "ppt_pl1_spl",
            "ppt_pl2_sppt",
            "nv_tgp",
            "nv_dynamic_boost",
            "nv_temp_target"
        ]
    );
    let pl2 = status
        .limits
        .iter()
        .find(|l| l.name == "ppt_pl2_sppt")
        .unwrap();
    assert_eq!(
        (pl2.min, pl2.max, pl2.step, pl2.default),
        (38, 110, 1, Some(110))
    );
    assert_eq!(pl2.unit, "W");
    assert!(pl2.adjustable);
    assert_eq!(
        (pl2.current, pl2.applied),
        (Some(110), None),
        "default in force"
    );

    // A custom limit is reported as in force. Once it is dropped the value
    // the kernel reports is the default again, because it was written back.
    let r = rig.set_limits(None, &[("ppt_pl2_sppt", 70)]);
    let find = |status: &asus_helper_core::ipc::Status| {
        status
            .limits
            .iter()
            .find(|l| l.name == "ppt_pl2_sppt")
            .map(|l| (l.current, l.applied))
            .unwrap()
    };
    assert_eq!(find(&r.status.unwrap()), (Some(70), Some(70)));
    let r = rig.ok(Request::ResetLimits {
        mode: None,
        names: vec![],
    });
    assert_eq!(find(&r.status.unwrap()), (Some(110), None));

    assert_eq!(status.sensors.cpu_temp, Some(63.0));
    assert_eq!(status.sensors.cpu_fan_rpm, Some(2300));
    assert_eq!(status.sensors.gpu_fan_rpm, Some(1900));
    assert_eq!(status.sensors.battery_percent, Some(100));
    assert_eq!(status.sensors.ac_online, Some(true));
    let cpu = status.fan(Fan::Cpu).unwrap();
    assert!(cpu.curve_supported && !cpu.curve_enabled);
    assert!(cpu.kernel_curve.is_some());
    assert_eq!(status.mode.profiles.len(), 3);
}

#[test]
fn gpu_telemetry_is_only_read_while_the_gpu_is_awake() {
    let rig = Rig::started();
    rig.machine.set_nvidia_smi(71, 95.5, 88);

    let sensors = rig.daemon.sensors(true);
    assert!(!sensors.gpu_active);
    assert_eq!(sensors.gpu_temp, None, "a sleeping GPU must not be queried");

    rig.machine.set_dgpu_active(true);
    // Periodic polling relies on the background poller's cache...
    assert_eq!(rig.daemon.sensors(false).gpu_temp, None);
    // ...while an explicit status request may query once.
    let sensors = rig.daemon.sensors(true);
    assert!(sensors.gpu_active);
    assert_eq!(sensors.gpu_temp, Some(71.0));
    assert_eq!(sensors.gpu_power_w, Some(95.5));
    assert_eq!(sensors.gpu_util, Some(88.0));
    // Now cached for the cheap path.
    assert_eq!(rig.daemon.sensors(false).gpu_temp, Some(71.0));

    // Asleep again: the stale reading is dropped.
    rig.machine.set_dgpu_active(false);
    assert_eq!(rig.daemon.sensors(false).gpu_temp, None);
}

#[test]
fn a_machine_without_asus_interfaces_degrades_gracefully() {
    let dir = tempfile::tempdir().unwrap();
    let fs = SysFs::with_root(dir.path()).with_log();
    let mut opts = Options::new(
        fs.clone(),
        dir.path().join("config.toml"),
        dir.path().join("run"),
    );
    opts.settle = Some(std::time::Duration::ZERO);
    let mut daemon = Daemon::new(opts);
    let report = daemon.startup();
    assert!(report.is_ok(), "{report:?}");
    daemon.tick();
    daemon.on_resume();
    assert!(fs.writes().is_empty());

    let status = daemon.status(true);
    assert!(status.limits.is_empty());
    assert!(status.fans.is_empty());
    assert!(status.toggles.is_empty());
    assert!(status.battery.is_none() && status.keyboard.is_none());
    assert!(!status.gpu.supported());
    assert!(status.mode.profiles.is_empty());

    for request in [
        Request::SetMode {
            name: "Turbo".into(),
        },
        Request::NextMode,
        Request::SetBatteryLimit { percent: 80 },
        Request::SetFullCharge { enabled: true },
        Request::SetKbdBrightness { level: 1 },
        Request::SetGpuMode {
            mode: asus_helper_core::gpu::GpuMode::Eco,
            force: true,
        },
        Request::SetFanCurve {
            mode: None,
            fan: Fan::Cpu,
            curve: GOOD_CURVE.parse().unwrap(),
            force: false,
        },
        Request::DefaultFanCurve { fan: Fan::Cpu },
        Request::SetAttr {
            name: "panel_overdrive".into(),
            value: 1,
        },
    ] {
        let r = daemon.handle(1, &request);
        assert!(!r.ok, "{request:?}");
        assert_eq!(
            r.error_kind,
            Some(ErrorKind::Unsupported),
            "{request:?}: {r:?}"
        );
    }
    assert!(fs.writes().is_empty());
}

#[test]
fn legacy_attribute_files_are_used_when_armoury_is_absent() {
    let mut rig = Rig::new();
    std::fs::remove_dir_all(rig.dir.path().join("sys/class/firmware-attributes")).unwrap();
    rig.restart();
    rig.daemon.startup();
    rig.clear();
    rig.ok(Request::SetAttr {
        name: "panel_overdrive".into(),
        value: 0,
    });
    assert_eq!(rig.get("/sys/devices/platform/asus-nb-wmi/panel_od"), "0");
    assert!(rig.set_limits(None, &[("nv_temp_target", 80)]).ok);
    assert_eq!(
        rig.get("/sys/devices/platform/asus-nb-wmi/nv_temp_target"),
        "80"
    );
    assert!(!rig.set_limits(None, &[("nv_temp_target", 95)]).ok);
}
