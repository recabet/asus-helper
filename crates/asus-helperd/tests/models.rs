// SPDX-License-Identifier: GPL-3.0-or-later

//! Other model families: the daemon must start on each of them, show what
//! the machine has, hide what it lacks and validate every write.

mod common;

use asus_helper_core::devices::AccessoryKind;
use asus_helper_core::error::ErrorKind;
use asus_helper_core::fake::FakeModel;
use asus_helper_core::fan::Fan;
use asus_helper_core::gpu::GpuMode;
use asus_helper_core::ipc::{Request, Status};
use asus_helper_core::keyboard::{KbdRgb, LightingZones, PowerStates, RgbBackend};
use asus_helper_core::profile::Profile;
use common::*;

const LEGACY: &str = "/sys/devices/platform/asus-nb-wmi";
const KBD: &str = "/sys/class/leds/asus::kbd_backlight";

fn limit_names(status: &Status) -> Vec<&str> {
    status.limits.iter().map(|l| l.name.as_str()).collect()
}

fn label<'a>(status: &'a Status, name: &str) -> &'a str {
    &status
        .limits
        .iter()
        .find(|l| l.name == name)
        .unwrap_or_else(|| panic!("no limit {name}"))
        .label
}

fn curve_fans(status: &Status) -> Vec<Fan> {
    status
        .fans
        .iter()
        .filter(|f| f.curve_supported)
        .map(|f| f.fan)
        .collect()
}

fn red() -> KbdRgb {
    serde_json::from_str(r##"{"mode":"static","color":"#ff0000"}"##).unwrap()
}

#[test]
fn every_model_starts_cleanly_and_reports_a_status() {
    for model in FakeModel::ALL {
        let mut rig = Rig::model(model);
        let report = rig.daemon.startup();
        assert!(report.is_ok(), "{model}: {report:?}");
        assert!(report.warnings.is_empty(), "{model}: {report:?}");
        let status = rig.daemon.status(true);
        assert!(status.model.is_some(), "{model}");
        assert_eq!(status.mode.profiles, Profile::ALL.to_vec(), "{model}");
        assert_eq!(status.mode.active, "Balanced", "{model}");
        assert_eq!(status.mode.profile, Some(Profile::Balanced), "{model}");
        assert!(status.battery.is_some(), "{model}");
        assert!(status.sensors.cpu_temp.is_some(), "{model}");
        // The status survives the trip over the socket.
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(serde_json::from_str::<Status>(&json).unwrap(), status);

        // Housekeeping, a mode switch and a power source change all work.
        rig.ticks(3);
        rig.set_mode("Turbo");
        assert_eq!(
            rig.daemon.status(false).mode.profile,
            Some(Profile::Performance),
            "{model}"
        );
        rig.machine.set_ac(false);
        rig.ticks(3);
        assert_eq!(
            rig.daemon.status(false).sensors.ac_online,
            Some(false),
            "{model}"
        );
        rig.daemon.on_resume();
    }
}

// ----------------------------------------------------------------------
// TUF on an old kernel: asus-nb-wmi files only
// ----------------------------------------------------------------------

#[test]
fn tuf_uses_the_legacy_attributes() {
    let rig = Rig::started_model(FakeModel::TufA15);
    let status = rig.daemon.status(true);

    // Power limits come from the flat files, under their canonical names
    // and with the bounds the kernel enforces for them.
    assert_eq!(
        limit_names(&status),
        [
            "ppt_pl1_spl",
            "ppt_pl2_sppt",
            "ppt_pl3_fppt",
            "ppt_apu_sppt",
            "ppt_platform_sppt",
            "nv_dynamic_boost",
            "nv_temp_target",
        ]
    );
    assert_eq!(
        label(&status, "ppt_pl3_fppt"),
        "CPU fast boost (PL3 / fPPT)"
    );
    assert_eq!(label(&status, "ppt_apu_sppt"), "APU boost (sPPT)");
    assert_eq!(label(&status, "ppt_platform_sppt"), "Platform boost (sPPT)");
    let pl1 = status
        .limits
        .iter()
        .find(|l| l.name == "ppt_pl1_spl")
        .unwrap();
    assert_eq!((pl1.min, pl1.max, pl1.default), (5, 250, None));
    assert_eq!(pl1.current, Some(65));

    assert_eq!(curve_fans(&status), [Fan::Cpu, Fan::Gpu]);
    assert!(status.gpu.can_eco && status.gpu.can_mux);
    assert!(status.gpu.dgpu.is_some());
    let toggles: Vec<&str> = status.toggles.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(toggles, ["panel_overdrive", "boot_sound"]);
    assert!(status.accessories.is_empty());
    assert_eq!(status.sensors.cpu_temp, Some(49.0), "k10temp");

    let kbd = status.keyboard.unwrap();
    assert_eq!(kbd.rgb_backend, Some(RgbBackend::Wmi));
    assert!(kbd.rgb_state_supported && !kbd.zones_supported);
}

#[test]
fn tuf_profile_changes_go_through_the_thermal_policy_file() {
    let mut rig = Rig::started_model(FakeModel::TufA15);
    let policy = format!("{LEGACY}/throttle_thermal_policy");
    rig.set_mode("Turbo");
    assert_eq!(rig.get(&policy), "1");
    rig.set_mode("Silent");
    assert_eq!(rig.get(&policy), "2");
    rig.set_mode("Balanced");
    assert_eq!(rig.get(&policy), "0");
    assert!(
        !rig.fs.exists(PROFILE),
        "no platform profile is created on the way"
    );

    // A change from outside (the Fn+F5 key) is followed.
    rig.machine.set(&policy, "1");
    rig.ticks(3);
    assert_eq!(rig.daemon.status(false).mode.active, "Turbo");
}

#[test]
fn tuf_limits_are_validated_and_written_to_the_flat_files() {
    let mut rig = Rig::started_model(FakeModel::TufA15);
    let r = rig.set_limits(None, &[("ppt_pl1_spl", 300)]);
    assert_eq!(r.error_kind, Some(ErrorKind::Invalid), "{r:?}");
    let r = rig.set_limits(None, &[("ppt_apu_sppt", 131)]);
    assert_eq!(r.error_kind, Some(ErrorKind::Invalid), "{r:?}");
    let r = rig.set_limits(None, &[("nv_tgp", 100)]);
    assert!(!r.ok, "this machine has no nv_tgp: {r:?}");
    assert!(rig.writes().is_empty(), "{:?}", rig.short_writes());

    let r = rig.set_limits(None, &[("ppt_pl1_spl", 45), ("ppt_pl3_fppt", 70)]);
    assert!(r.ok && r.warnings.is_empty(), "{r:?}");
    assert_eq!(rig.get(&format!("{LEGACY}/ppt_pl1_spl")), "45");
    assert_eq!(rig.get(&format!("{LEGACY}/ppt_fppt")), "70");
    // No fan curve detour on this model.
    assert!(
        rig.short_writes().iter().all(|(n, _)| !n.contains("pwm")),
        "{:?}",
        rig.short_writes()
    );

    // The flat files carry no defaults: a reset says so and leaves the
    // values alone instead of guessing.
    let r = rig.ok(Request::ResetLimits {
        mode: None,
        names: vec![],
    });
    assert!(
        r.warnings.iter().any(|w| w.contains("no usable default")),
        "{r:?}"
    );
    assert_eq!(rig.get(&format!("{LEGACY}/ppt_pl1_spl")), "45");
    assert!(rig.daemon.config().active().limits.is_empty());
}

#[test]
fn tuf_keyboard_and_switches_use_wmi() {
    let mut rig = Rig::started_model(FakeModel::TufA15);
    rig.ok(Request::SetKbdRgb {
        rgb: red(),
        save: false,
    });
    assert_eq!(rig.get(&format!("{KBD}/kbd_rgb_mode")), "0 0 255 0 0 1");
    rig.ok(Request::SetKbdPowerStates {
        state: PowerStates::ALL_ON,
    });
    assert_eq!(rig.get(&format!("{KBD}/kbd_rgb_state")), "1 1 1 1 1");
    let r = rig.err(Request::SetLightingZones {
        zones: LightingZones::default(),
    });
    assert_eq!(r.error_kind, Some(ErrorKind::Unsupported));

    rig.ok(Request::SetAttr {
        name: "panel_overdrive".into(),
        value: 0,
    });
    assert_eq!(rig.get(&format!("{LEGACY}/panel_od")), "0");
    let r = rig.err(Request::SetAttr {
        name: "panel_overdrive".into(),
        value: 7,
    });
    assert_eq!(r.error_kind, Some(ErrorKind::Invalid));
}

// ----------------------------------------------------------------------
// Strix with a third fan
// ----------------------------------------------------------------------

#[test]
fn strix_has_a_third_fan_with_its_own_curve() {
    let mut rig = Rig::started_model(FakeModel::StrixScar);
    let status = rig.daemon.status(true);
    assert_eq!(curve_fans(&status), [Fan::Cpu, Fan::Gpu, Fan::Mid]);
    assert_eq!(status.sensors.mid_fan_rpm, Some(0));
    assert!(status.fan(Fan::Mid).unwrap().kernel_curve.is_some());
    assert!(limit_names(&status).contains(&"ppt_pl3_fppt"));

    let r = rig.set_curve(None, Fan::Mid, GOOD_CURVE);
    assert!(r.ok && r.warnings.is_empty(), "{r:?}");
    let writes = rig.short_writes();
    let expected = curve_writes(3, GOOD_CURVE);
    assert!(
        writes.ends_with(&expected),
        "the curve goes to pwm3: {writes:?}"
    );
    assert_eq!(rig.get(&format!("{CURVES}/pwm3_enable")), "1");
    assert!(rig.daemon.config().active().mid_curve.is_some());
    let saved = std::fs::read_to_string(rig.config_path()).unwrap();
    assert!(saved.contains("mid_curve"), "{saved}");

    // The other fans stay with the firmware.
    assert_eq!(rig.get(&format!("{CURVES}/pwm1_enable")), "2");
    assert_eq!(rig.get(&format!("{CURVES}/pwm2_enable")), "2");

    // Back to the firmware's own curve.
    rig.ok(Request::ResetFanCurve {
        mode: None,
        fan: Some(Fan::Mid),
    });
    assert_eq!(rig.get(&format!("{CURVES}/pwm3_enable")), "2");
    assert!(rig.daemon.config().active().mid_curve.is_none());
}

#[test]
fn the_third_fan_gets_the_same_safety_guard() {
    let mut rig = Rig::started_model(FakeModel::StrixScar);
    // Stays far too slow when hot.
    let lazy = "30:0,40:0,50:0,60:5,70:10,80:15,90:20,100:25";
    let r = rig.request(Request::SetFanCurve {
        mode: None,
        fan: Fan::Mid,
        curve: lazy.parse().unwrap(),
        force: false,
    });
    assert_eq!(r.error_kind, Some(ErrorKind::Unsafe), "{r:?}");
    assert!(rig.writes().is_empty());
    assert!(rig.daemon.config().active().mid_curve.is_none());

    // The firmware's default for the fan can be fetched like the others.
    let r = rig.ok(Request::DefaultFanCurve { fan: Fan::Mid });
    assert!(r.curve.is_some());
}

#[test]
fn strix_takes_cpu_limits_without_a_fan_curve() {
    let mut rig = Rig::started_model(FakeModel::StrixScar);
    let r = rig.set_limits(None, &[("ppt_pl1_spl", 60), ("ppt_pl3_fppt", 120)]);
    assert!(r.ok && r.warnings.is_empty(), "{r:?}");
    assert_eq!(
        rig.short_writes(),
        vec![w("ppt_pl1_spl", "60"), w("ppt_pl3_fppt", "120")]
    );
    for fan in 1..=3 {
        assert_eq!(rig.get(&format!("{CURVES}/pwm{fan}_enable")), "2");
    }
    let r = rig.set_limits(None, &[("ppt_pl3_fppt", 400)]);
    assert_eq!(r.error_kind, Some(ErrorKind::Invalid));
}

// ----------------------------------------------------------------------
// AMD Zephyrus G14
// ----------------------------------------------------------------------

#[test]
fn the_amd_limits_have_friendly_names_and_ranges() {
    let mut rig = Rig::started_model(FakeModel::ZephyrusG14);
    let status = rig.daemon.status(true);
    assert_eq!(
        limit_names(&status),
        [
            "ppt_pl1_spl",
            "ppt_pl2_sppt",
            "ppt_pl3_fppt",
            "ppt_apu_sppt",
            "ppt_platform_sppt",
            "nv_dynamic_boost",
            "nv_temp_target",
        ]
    );
    assert_eq!(label(&status, "ppt_pl1_spl"), "CPU sustained (PL1 / SPL)");
    assert_eq!(label(&status, "ppt_pl2_sppt"), "CPU boost (PL2 / sPPT)");
    assert_eq!(
        label(&status, "ppt_pl3_fppt"),
        "CPU fast boost (PL3 / fPPT)"
    );
    assert_eq!(label(&status, "ppt_apu_sppt"), "APU boost (sPPT)");
    assert_eq!(label(&status, "ppt_platform_sppt"), "Platform boost (sPPT)");
    assert_eq!(status.sensors.cpu_temp, Some(49.0), "k10temp");

    let r = rig.set_limits(None, &[("ppt_apu_sppt", 200)]);
    assert_eq!(r.error_kind, Some(ErrorKind::Invalid), "{r:?}");
    let r = rig.set_limits(None, &[("ppt_apu_sppt", 45), ("ppt_platform_sppt", 90)]);
    assert!(r.ok, "{r:?}");
    assert_eq!(rig.get(&attr("ppt_apu_sppt")), "45");
    assert_eq!(rig.get(&attr("ppt_platform_sppt")), "90");
    // With defaults from the kernel a reset writes them back.
    rig.ok(Request::ResetLimits {
        mode: None,
        names: vec![],
    });
    assert_eq!(rig.get(&attr("ppt_apu_sppt")), "70");
    assert_eq!(rig.get(&attr("ppt_platform_sppt")), "100");
}

#[test]
fn the_anime_matrix_is_reported_but_not_driven() {
    let mut rig = Rig::started_model(FakeModel::ZephyrusG14);
    let status = rig.daemon.status(true);
    assert_eq!(status.accessories.len(), 1);
    assert_eq!(status.accessories[0].kind, AccessoryKind::AnimeMatrix);
    // The keyboard is still the keyboard, and nothing is sent to the matrix.
    rig.ok(Request::SetKbdRgb {
        rgb: red(),
        save: false,
    });
    assert_eq!(
        status.keyboard.unwrap().rgb_device.as_deref(),
        Some("0b05:19b6 on hidraw0")
    );
    assert!(!rig.machine.hid_log("hidraw0").is_empty());
    assert!(rig.machine.hid_log("hidraw2").is_empty());
}

// ----------------------------------------------------------------------
// Zenbook: a profile and a charge limit
// ----------------------------------------------------------------------

#[test]
fn zenbook_only_offers_what_it_has() {
    let rig = Rig::started_model(FakeModel::Zenbook14);
    let status = rig.daemon.status(true);
    assert!(status.limits.is_empty());
    assert!(curve_fans(&status).is_empty());
    assert!(status.toggles.is_empty());
    assert!(status.accessories.is_empty());
    assert!(!status.gpu.supported());
    assert_eq!(status.gpu.dgpu, None);
    assert_eq!(status.gpu.effective, None);
    assert_eq!(status.sensors.cpu_fan_rpm, Some(0));
    assert_eq!(status.sensors.gpu_fan_rpm, None);
    assert_eq!(status.sensors.mid_fan_rpm, None);

    let battery = status.battery.unwrap();
    assert_eq!(battery.name, "BAT0");
    assert!(battery.limit_supported);

    let kbd = status.keyboard.unwrap();
    assert!(!kbd.rgb_supported && !kbd.rgb_state_supported && !kbd.zones_supported);
    assert_eq!(kbd.rgb_backend, None);
    assert_eq!(kbd.max_brightness, 3);
}

#[test]
fn zenbook_refuses_what_it_lacks_without_touching_anything() {
    let mut rig = Rig::started_model(FakeModel::Zenbook14);
    let unsupported = [
        Request::SetFanCurve {
            mode: None,
            fan: Fan::Cpu,
            curve: GOOD_CURVE.parse().unwrap(),
            force: false,
        },
        Request::DefaultFanCurve { fan: Fan::Cpu },
        Request::SetGpuMode {
            mode: GpuMode::Eco,
            force: false,
        },
        Request::SetGpuMode {
            mode: GpuMode::Ultimate,
            force: true,
        },
        Request::SetKbdRgb {
            rgb: red(),
            save: false,
        },
        Request::SetKbdPowerStates {
            state: PowerStates::ALL_OFF,
        },
        Request::SetLightingZones {
            zones: LightingZones::default(),
        },
        Request::SetAttr {
            name: "panel_overdrive".into(),
            value: 1,
        },
    ];
    for request in unsupported {
        let r = rig.request(request.clone());
        assert!(!r.ok, "{request:?} was accepted: {r:?}");
        assert_eq!(
            r.error_kind,
            Some(ErrorKind::Unsupported),
            "{request:?}: {r:?}"
        );
    }
    let r = rig.set_limits(None, &[("ppt_pl1_spl", 40)]);
    assert!(!r.ok, "{r:?}");
    assert!(rig.writes().is_empty(), "{:?}", rig.short_writes());
    // Nothing found its way into the configuration either.
    let mode = rig.daemon.config().active().clone();
    assert!(!mode.has_overrides(), "{mode:?}");
}

#[test]
fn zenbook_profile_battery_and_backlight_work() {
    let mut rig = Rig::started_model(FakeModel::Zenbook14);
    rig.set_mode("Silent");
    assert_eq!(rig.get(PROFILE), "quiet");
    assert_eq!(rig.short_writes(), vec![w("platform_profile", "quiet")]);

    rig.ok(Request::SetBatteryLimit { percent: 80 });
    assert_eq!(
        rig.get("/sys/class/power_supply/BAT0/charge_control_end_threshold"),
        "80"
    );
    let r = rig.err(Request::SetBatteryLimit { percent: 5 });
    assert_eq!(r.error_kind, Some(ErrorKind::Invalid));

    rig.ok(Request::SetKbdBrightness { level: 1 });
    assert_eq!(rig.get(&format!("{KBD}/brightness")), "1");
    let r = rig.err(Request::SetKbdBrightness { level: 9 });
    assert_eq!(r.error_kind, Some(ErrorKind::Invalid));

    // Auto mode follows the charger, whatever the adapter is called.
    rig.ok(Request::SetAutoMode {
        enabled: true,
        on_ac: Some("Turbo".into()),
        on_battery: Some("Silent".into()),
    });
    assert_eq!(rig.get(PROFILE), "performance");
    rig.machine.set_ac(false);
    rig.ticks(3);
    assert_eq!(rig.get(PROFILE), "quiet");
}
