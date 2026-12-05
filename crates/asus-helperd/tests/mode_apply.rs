// SPDX-License-Identifier: GPL-3.0-or-later

//! Mode application: write ordering, redundancy elimination and recovery
//! when something else changes the profile.

mod common;

use asus_helper_core::error::ErrorKind;
use asus_helper_core::fan::Fan;
use asus_helper_core::ipc::Request;
use common::*;

const BALANCED_CPU_DEFAULT: &str = "0:2,50:10,55:16,60:24,65:34,70:45,75:56,80:68";
const BALANCED_GPU_DEFAULT: &str = "0:2,48:8,52:14,56:22,60:32,65:44,70:56,75:66";
const QUIET_CPU_DEFAULT: &str = "0:1,58:6,62:10,66:17,70:24,74:33,78:42,82:51";
const QUIET_GPU_DEFAULT: &str = "0:1,52:3,56:8,60:12,64:19,68:26,71:33,74:42";
const PERF_CPU_DEFAULT: &str = "0:5,45:15,50:24,55:34,60:46,65:58,70:72,75:88";
const PERF_GPU_DEFAULT: &str = "0:5,44:14,48:22,52:32,56:44,60:56,65:70,70:85";

/// Turbo with custom limits and a CPU curve, activated.
fn turbo_rig() -> Rig {
    let mut rig = Rig::started();
    let r = rig.set_limits(
        Some("Turbo"),
        &[("ppt_pl1_spl", 70), ("ppt_pl2_sppt", 100), ("nv_tgp", 100)],
    );
    assert!(r.ok, "{r:?}");
    let r = rig.set_curve(Some("turbo"), Fan::Cpu, GOOD_CURVE);
    assert!(r.ok, "{r:?}");
    assert!(
        rig.writes().is_empty(),
        "editing an inactive mode must not touch the hardware"
    );
    rig.set_mode("Turbo");
    rig
}

fn turbo_overrides() -> Vec<(String, String)> {
    let mut expected = curve_writes(1, GOOD_CURVE);
    expected.extend([
        w("ppt_pl1_spl", "70"),
        w("ppt_pl2_sppt", "100"),
        w("nv_tgp", "100"),
    ]);
    expected
}

/// The writes that activate the firmware default curves for a profile.
fn default_curve_activation(cpu: &str, gpu: &str) -> Vec<(String, String)> {
    let mut expected = vec![w("pwm1_enable", "3"), w("pwm2_enable", "3")];
    expected.extend(curve_writes(1, cpu));
    expected.extend(curve_writes(2, gpu));
    expected
}

#[test]
fn startup_only_sets_the_profile_by_default() {
    let mut rig = Rig::new();
    assert_eq!(rig.get(PROFILE), "quiet");
    let report = rig.daemon.startup();
    assert!(report.is_ok() && report.warnings.is_empty(), "{report:?}");
    assert_eq!(rig.short_writes(), vec![w("platform_profile", "balanced")]);
    let status = rig.daemon.status(false);
    assert_eq!(status.mode.active, "Balanced");
    assert_eq!(
        status.model.as_deref(),
        Some("ROG Zephyrus G16 GU605CR_GU605CR")
    );
}

#[test]
fn mode_switch_writes_profile_then_curves_then_limits() {
    let rig = turbo_rig();
    let mut expected = vec![w("platform_profile", "performance")];
    expected.extend(turbo_overrides());
    assert_eq!(rig.short_writes(), expected);

    // CPU limits go out before GPU limits, and everything after the profile.
    let profile_at = rig.first_write(PROFILE).unwrap();
    let enable_at = rig.first_write(&format!("{CURVES}/pwm1_enable")).unwrap();
    let pl1_at = rig.first_write(&attr("ppt_pl1_spl")).unwrap();
    assert!(profile_at < enable_at && enable_at < pl1_at);

    assert_eq!(rig.get(&attr("ppt_pl1_spl")), "70");
    assert_eq!(rig.get(&format!("{CURVES}/pwm1_enable")), "1");
    assert_eq!(rig.get(&format!("{CURVES}/pwm2_enable")), "2");
    let status = rig.daemon.status(false);
    assert_eq!(status.mode.active, "Turbo");
    assert!(status.fan(Fan::Cpu).unwrap().curve_enabled);
    assert!(!status.fan(Fan::Gpu).unwrap().curve_enabled);
}

#[test]
fn nothing_is_written_when_nothing_changes() {
    let mut rig = turbo_rig();
    rig.clear();
    rig.set_mode("Turbo");
    rig.set_mode("turbo");
    let r = rig.set_limits(None, &[("ppt_pl1_spl", 70)]);
    assert!(r.ok);
    let r = rig.set_curve(None, Fan::Cpu, GOOD_CURVE);
    assert!(r.ok);
    rig.ticks(3);
    assert!(rig.writes().is_empty(), "{:?}", rig.short_writes());
}

#[test]
fn changing_one_limit_writes_only_that_limit() {
    let mut rig = turbo_rig();
    rig.clear();
    assert!(rig.set_limits(None, &[("ppt_pl1_spl", 60)]).ok);
    assert_eq!(rig.short_writes(), vec![w("ppt_pl1_spl", "60")]);

    rig.clear();
    assert!(rig.set_curve(None, Fan::Gpu, OTHER_CURVE).ok);
    assert_eq!(rig.short_writes(), curve_writes(2, OTHER_CURVE));
    // The CPU curve stayed active throughout.
    assert_eq!(rig.get(&format!("{CURVES}/pwm1_enable")), "1");
}

#[test]
fn leaving_a_mode_takes_its_limits_back_before_the_profile_changes() {
    let mut rig = turbo_rig();
    rig.clear();
    rig.set_mode("Silent");
    // Silent has no overrides. The firmware would keep Turbo's limits, so
    // they are written back to their defaults first, while Turbo's fan
    // curve still makes the kernel accept CPU limits; then the profile.
    assert_eq!(
        rig.short_writes(),
        vec![
            w("ppt_pl1_spl", "85"),
            w("ppt_pl2_sppt", "110"),
            w("nv_tgp", "90"),
            w("platform_profile", "quiet"),
        ]
    );
    assert_eq!(rig.get(&attr("ppt_pl1_spl")), "85");
    assert_eq!(rig.get(&format!("{CURVES}/pwm1_enable")), "2");

    rig.clear();
    rig.set_mode("Turbo");
    // Everything Turbo wants is written again.
    let mut expected = vec![w("platform_profile", "performance")];
    expected.extend(turbo_overrides());
    assert_eq!(rig.short_writes(), expected);
}

#[test]
fn dropping_one_limit_writes_its_default_and_nothing_else() {
    let mut rig = turbo_rig();
    rig.clear();
    rig.ok(Request::ResetLimits {
        mode: None,
        names: vec!["nv_tgp".into()],
    });
    // No profile rewrite: the curve and the other limits stay as they are.
    assert_eq!(rig.short_writes(), vec![w("nv_tgp", "90")]);
    assert!(!rig.daemon.config().active().limits.contains_key("nv_tgp"));
    assert_eq!(rig.get(&attr("ppt_pl1_spl")), "70");
    assert_eq!(rig.get(&format!("{CURVES}/pwm1_enable")), "1");

    // Resetting a limit that already is at its default writes nothing.
    rig.clear();
    let r = rig.ok(Request::ResetLimits {
        mode: None,
        names: vec!["nv_temp_target".into()],
    });
    assert!(r.warnings.is_empty(), "{r:?}");
    assert!(rig.writes().is_empty());

    // Something that is not a power limit is pointed out.
    let r = rig.ok(Request::ResetLimits {
        mode: None,
        names: vec!["ppt_does_not_exist".into()],
    });
    assert_eq!(r.warnings.len(), 1, "{r:?}");
    assert!(rig.writes().is_empty());
}

#[test]
fn cpu_limits_fall_back_to_default_fan_curves_when_the_kernel_demands_one() {
    let mut rig = Rig::started();
    let r = rig.set_limits(None, &[("ppt_pl1_spl", 50)]);
    assert!(r.ok, "{r:?}");

    // The refused first attempt never reached the file. Then: load firmware
    // defaults, activate them as custom curves, and write the limit.
    let mut expected = default_curve_activation(BALANCED_CPU_DEFAULT, BALANCED_GPU_DEFAULT);
    expected.push(w("ppt_pl1_spl", "50"));
    assert_eq!(rig.short_writes(), expected);
    assert_eq!(rig.get(&attr("ppt_pl1_spl")), "50");
    assert_eq!(rig.get(&format!("{CURVES}/pwm1_enable")), "1");
    assert_eq!(rig.get(&format!("{CURVES}/pwm2_enable")), "1");

    // Further limits need no second fallback.
    rig.clear();
    assert!(rig.set_limits(None, &[("ppt_pl2_sppt", 90)]).ok);
    assert_eq!(rig.short_writes(), vec![w("ppt_pl2_sppt", "90")]);

    // Having learned the requirement, the daemon activates the curves up
    // front after the next profile change instead of failing first.
    rig.set_mode("Silent");
    rig.clear();
    rig.set_mode("Balanced");
    let mut expected = vec![w("platform_profile", "balanced")];
    expected.extend(default_curve_activation(
        BALANCED_CPU_DEFAULT,
        BALANCED_GPU_DEFAULT,
    ));
    expected.extend([w("ppt_pl1_spl", "50"), w("ppt_pl2_sppt", "90")]);
    assert_eq!(rig.short_writes(), expected);
}

#[test]
fn gpu_limits_alone_need_no_fan_curve() {
    let mut rig = Rig::started();
    assert!(
        rig.set_limits(None, &[("nv_temp_target", 80), ("nv_dynamic_boost", 15)])
            .ok
    );
    assert_eq!(
        rig.short_writes(),
        vec![w("nv_dynamic_boost", "15"), w("nv_temp_target", "80")]
    );
}

#[test]
fn models_without_the_fan_curve_requirement_write_limits_directly() {
    let mut rig = Rig::started();
    rig.machine.firmware().set_requires_fan_curve(false);
    assert!(rig.set_limits(None, &[("ppt_pl1_spl", 50)]).ok);
    assert_eq!(rig.short_writes(), vec![w("ppt_pl1_spl", "50")]);
}

#[test]
fn removing_the_curve_keeps_limits_working_through_the_fallback() {
    let mut rig = turbo_rig();
    rig.clear();
    rig.ok(Request::ResetFanCurve {
        mode: None,
        fan: Some(Fan::Cpu),
    });
    let mut expected = vec![w("platform_profile", "performance")];
    expected.extend(default_curve_activation(PERF_CPU_DEFAULT, PERF_GPU_DEFAULT));
    expected.extend([
        w("ppt_pl1_spl", "70"),
        w("ppt_pl2_sppt", "100"),
        w("nv_tgp", "100"),
    ]);
    assert_eq!(rig.short_writes(), expected);
}

#[test]
fn external_profile_changes_are_followed() {
    let mut rig = turbo_rig();
    rig.clear();
    // The kernel cycles the profile on the fan hotkey.
    let outside = rig.machine.fs();
    outside.write(PROFILE, "quiet").unwrap();
    rig.ticks(1);
    assert_eq!(rig.daemon.status(false).mode.active, "Silent");
    assert!(rig.daemon.take_changed());
    // Silent has no limits, but Turbo's are still in force. The profile
    // write switched the fan curves off, so the defaults for the new profile
    // are activated to make the kernel accept the CPU limits; afterwards the
    // fans go back to the firmware. The profile itself is not changed.
    let mut expected = default_curve_activation(QUIET_CPU_DEFAULT, QUIET_GPU_DEFAULT);
    expected.extend([
        w("ppt_pl1_spl", "85"),
        w("ppt_pl2_sppt", "110"),
        w("nv_tgp", "90"),
        w("platform_profile", "quiet"),
    ]);
    assert_eq!(rig.short_writes(), expected);
    assert_eq!(rig.get(PROFILE), "quiet");
    assert_eq!(rig.get(&format!("{CURVES}/pwm1_enable")), "2");
    assert_eq!(rig.get(&format!("{CURVES}/pwm2_enable")), "2");

    // Settled: nothing more happens.
    rig.clear();
    rig.ticks(3);
    assert!(rig.writes().is_empty(), "{:?}", rig.short_writes());

    outside.write(PROFILE, "performance").unwrap();
    rig.ticks(1);
    // Turbo's overrides come back without another profile write.
    assert_eq!(rig.short_writes(), turbo_overrides());
    assert_eq!(rig.daemon.status(false).mode.active, "Turbo");
}

#[test]
fn a_custom_mode_keeps_running_when_its_own_profile_is_rewritten_externally() {
    let mut rig = turbo_rig();
    rig.ok(Request::SaveMode {
        name: "Gaming".into(),
        base: "performance".parse().unwrap(),
        copy_from: Some("Turbo".into()),
    });
    rig.set_mode("Gaming");
    rig.clear();

    // Same profile written from outside: curves get disabled by the kernel.
    rig.machine.fs().write(PROFILE, "performance").unwrap();
    assert_eq!(rig.get(&format!("{CURVES}/pwm1_enable")), "2");
    rig.ticks(1);
    assert_eq!(rig.short_writes(), turbo_overrides());
    assert_eq!(rig.daemon.status(false).mode.active, "Gaming");
    assert_eq!(rig.get(&format!("{CURVES}/pwm1_enable")), "1");

    // Stable afterwards.
    rig.clear();
    rig.ticks(3);
    assert!(rig.writes().is_empty());
}

#[test]
fn following_external_changes_can_be_disabled() {
    let mut rig = Rig::new();
    std::fs::create_dir_all(rig.config_path().parent().unwrap()).unwrap();
    std::fs::write(
        rig.config_path(),
        "[settings]\nfollow_external_profile = false\n",
    )
    .unwrap();
    rig.restart();
    rig.daemon.startup();
    rig.clear();
    rig.machine.fs().write(PROFILE, "performance").unwrap();
    rig.ticks(2);
    assert_eq!(rig.daemon.status(false).mode.active, "Balanced");
    assert!(rig.writes().is_empty());
}

#[test]
fn power_source_change_switches_mode_and_respects_battery_ranges() {
    let mut rig = Rig::started();
    assert!(
        rig.set_limits(Some("Silent"), &[("ppt_pl1_spl", 35), ("nv_tgp", 90)])
            .ok
    );
    rig.ok(Request::SetAutoMode {
        enabled: true,
        on_ac: Some("turbo".into()),
        on_battery: Some("Silent".into()),
    });
    // On AC right now: Turbo is selected immediately.
    assert_eq!(rig.daemon.status(false).mode.active, "Turbo");
    assert_eq!(rig.get(PROFILE), "performance");

    rig.clear();
    rig.machine.set_ac(false);
    rig.ticks(1);
    assert!(
        rig.writes().is_empty(),
        "one sample is not enough (debounce)"
    );
    rig.ticks(1);

    let mut expected = vec![w("platform_profile", "quiet")];
    expected.extend(default_curve_activation(
        QUIET_CPU_DEFAULT,
        QUIET_GPU_DEFAULT,
    ));
    // nv_tgp has no range on battery for this model: skipped, not an error.
    expected.push(w("ppt_pl1_spl", "35"));
    assert_eq!(rig.short_writes(), expected);
    let status = rig.daemon.status(false);
    assert_eq!(status.mode.active, "Silent");
    assert_eq!(status.sensors.ac_online, Some(false));
    let tgp = status.limits.iter().find(|l| l.name == "nv_tgp").unwrap();
    assert!(!tgp.adjustable);

    // Back on AC: Turbo again, and a flapping adapter is ignored.
    rig.clear();
    rig.machine.set_ac(true);
    rig.ticks(1);
    rig.machine.set_ac(false);
    rig.ticks(1);
    rig.machine.set_ac(true);
    rig.ticks(1);
    assert!(rig.writes().is_empty());
    rig.ticks(1);
    // Silent's CPU limit is taken back on the way out.
    assert_eq!(
        rig.short_writes(),
        vec![w("ppt_pl1_spl", "85"), w("platform_profile", "performance")]
    );
}

#[test]
fn power_source_change_reapplies_overrides_of_an_unchanged_mode() {
    let mut rig = turbo_rig();
    rig.clear();
    rig.machine.set_ac(false);
    rig.ticks(2);
    // Same mode, but the kernel now uses its battery tables and the
    // firmware may have dropped the limits: profile rewrite, curve, then the
    // limits that are adjustable on battery.
    let mut expected = vec![w("platform_profile", "performance")];
    expected.extend(curve_writes(1, GOOD_CURVE));
    expected.extend([w("ppt_pl1_spl", "70"), w("ppt_pl2_sppt", "100")]);
    assert_eq!(rig.short_writes(), expected);

    rig.clear();
    rig.machine.set_ac(true);
    rig.ticks(2);
    let mut expected = vec![w("platform_profile", "performance")];
    expected.extend(turbo_overrides());
    assert_eq!(rig.short_writes(), expected);
}

#[test]
fn resume_reapplies_everything() {
    let mut rig = turbo_rig();
    rig.ok(Request::SetBatteryLimit { percent: 80 });
    rig.ok(Request::SetKbdRgb {
        rgb: serde_json::from_str(r##"{"mode":"static","color":"#ff0000"}"##).unwrap(),
        save: false,
    });
    rig.clear();

    rig.machine.clear_aura_log();

    let report = rig.daemon.on_resume();
    assert!(report.is_ok(), "{report:?}");
    let mut expected = vec![
        w("charge_control_end_threshold", "80"),
        w("platform_profile", "performance"),
    ];
    expected.extend(turbo_overrides());
    assert_eq!(rig.short_writes(), expected);
    // The keyboard controller lost power too: it is greeted again and gets
    // its effect back.
    let reports = rig.machine.aura_reports();
    assert_eq!(reports.len(), 6);
    assert_eq!(&reports[0][..2], &[0x5d, 0xb9]);
    assert_eq!(
        &reports[3][..8],
        &[0x5d, 0xb3, 0x00, 0x00, 0xff, 0x00, 0x00, 0xeb]
    );
}

#[test]
fn limits_are_validated_against_the_hardware_range() {
    let mut rig = Rig::started();
    for (name, value, kind) in [
        ("ppt_pl1_spl", 29, ErrorKind::Invalid),
        ("ppt_pl1_spl", 86, ErrorKind::Invalid),
        ("nv_temp_target", 90, ErrorKind::Invalid),
        ("ppt_pl3_fppt", 60, ErrorKind::Unsupported),
        ("panel_overdrive", 1, ErrorKind::Invalid),
        ("nv_base_tgp", 80, ErrorKind::Invalid),
        ("dgpu_disable", 1, ErrorKind::Invalid),
    ] {
        let r = rig.set_limits(None, &[(name, value)]);
        assert!(!r.ok, "{name}={value}");
        assert_eq!(r.error_kind, Some(kind), "{name}={value}: {r:?}");
    }
    // One bad value rejects the whole request.
    let r = rig.set_limits(None, &[("ppt_pl2_sppt", 60), ("ppt_pl1_spl", 500)]);
    assert!(!r.ok);
    assert!(rig.writes().is_empty());
    assert!(rig.daemon.config().active().limits.is_empty());
    assert!(!rig.set_limits(Some("nope"), &[("ppt_pl1_spl", 50)]).ok);
    assert!(!rig.set_limits(None, &[]).ok);
}

#[test]
fn unsafe_fan_curves_need_force() {
    let mut rig = Rig::started();
    let quiet = "30:0,40:0,50:5,60:10,70:15,80:20,90:25,100:30";
    let r = rig.set_curve(None, Fan::Cpu, quiet);
    assert!(!r.ok);
    assert_eq!(r.error_kind, Some(ErrorKind::Unsafe));
    assert!(r.error.unwrap().contains("85"));
    assert!(rig.writes().is_empty());
    assert!(rig.daemon.config().active().cpu_curve.is_none());

    // Structurally invalid curves are refused even with force.
    let r = rig.request(Request::SetFanCurve {
        mode: None,
        fan: Fan::Cpu,
        curve: "30:0,40:5,40:10,60:20,70:35,80:55,90:65,100:100"
            .parse()
            .unwrap(),
        force: true,
    });
    assert_eq!(r.error_kind, Some(ErrorKind::Invalid));

    let r = rig.ok(Request::SetFanCurve {
        mode: None,
        fan: Fan::Cpu,
        curve: quiet.parse().unwrap(),
        force: true,
    });
    assert_eq!(r.warnings.len(), 1);
    assert_eq!(rig.short_writes(), curve_writes(1, quiet));
    assert!(rig.daemon.config().active().allow_unsafe_curves);

    // The forced curve survives a restart...
    rig.restart();
    assert_eq!(
        rig.daemon.config().active().cpu_curve.unwrap().to_string(),
        quiet
    );
    // ...and replacing it with a safe one clears the override flag.
    assert!(rig.set_curve(None, Fan::Cpu, GOOD_CURVE).ok);
    assert!(!rig.daemon.config().active().allow_unsafe_curves);
}

#[test]
fn firmware_default_curve_is_read_once_and_overrides_are_restored() {
    let mut rig = turbo_rig();
    rig.clear();
    let r = rig.ok(Request::DefaultFanCurve { fan: Fan::Gpu });
    assert_eq!(r.curve.unwrap().to_string(), PERF_GPU_DEFAULT);
    let mut expected = vec![w("pwm1_enable", "3"), w("pwm2_enable", "3")];
    expected.extend(turbo_overrides());
    assert_eq!(rig.short_writes(), expected);
    assert_eq!(rig.get(&format!("{CURVES}/pwm1_enable")), "1");

    // Cached: the second read (either fan) does not disturb the firmware.
    rig.clear();
    let r = rig.ok(Request::DefaultFanCurve { fan: Fan::Cpu });
    assert_eq!(r.curve.unwrap().to_string(), PERF_CPU_DEFAULT);
    assert!(rig.writes().is_empty());
}

#[test]
fn custom_modes_can_be_created_cycled_and_removed() {
    let mut rig = turbo_rig();
    rig.ok(Request::SaveMode {
        name: "Gaming".into(),
        base: "performance".parse().unwrap(),
        copy_from: Some("Turbo".into()),
    });
    assert_eq!(
        rig.daemon.config().mode("gaming").unwrap().limits,
        rig.daemon.config().mode("Turbo").unwrap().limits
    );
    for bad in ["Turbo", "silent", "bad/name", ""] {
        let r = rig.request(Request::SaveMode {
            name: bad.into(),
            base: "quiet".parse().unwrap(),
            copy_from: None,
        });
        assert!(!r.ok, "{bad:?}");
    }

    // Cycling order: built-ins first, then custom modes.
    rig.set_mode("Silent");
    let mut seen = Vec::new();
    for _ in 0..4 {
        let r = rig.ok(Request::NextMode);
        seen.push(r.status.unwrap().mode.active);
    }
    assert_eq!(seen, vec!["Balanced", "Turbo", "Gaming", "Silent"]);

    // Removing the active custom mode falls back to Balanced.
    rig.set_mode("GAMING");
    rig.ok(Request::SetAutoMode {
        enabled: false,
        on_ac: Some("Gaming".into()),
        on_battery: None,
    });
    let r = rig.ok(Request::DeleteMode {
        name: "gaming".into(),
    });
    let status = r.status.unwrap();
    assert_eq!(status.mode.active, "Balanced");
    assert_eq!(status.mode.auto.on_ac, None);
    assert_eq!(rig.get(PROFILE), "balanced");
    assert!(
        !rig.request(Request::DeleteMode {
            name: "Turbo".into()
        })
        .ok
    );
    assert!(
        !rig.request(Request::SetMode {
            name: "Gaming".into()
        })
        .ok
    );
}

#[test]
fn configuration_persists_across_restarts() {
    let mut rig = turbo_rig();
    rig.ok(Request::SetBatteryLimit { percent: 75 });
    let before = rig.daemon.config().clone();

    rig.restart();
    assert_eq!(rig.daemon.config(), &before);
    rig.clear();
    let report = rig.daemon.startup();
    assert!(report.is_ok(), "{report:?}");
    // A start always begins from firmware defaults for the profile.
    let mut expected = vec![
        w("charge_control_end_threshold", "75"),
        w("platform_profile", "performance"),
    ];
    expected.extend(turbo_overrides());
    assert_eq!(rig.short_writes(), expected);
}

#[test]
fn unreadable_configuration_is_kept_and_defaults_are_used() {
    let mut rig = Rig::new();
    std::fs::create_dir_all(rig.config_path().parent().unwrap()).unwrap();
    std::fs::write(rig.config_path(), "active_mode = [broken").unwrap();
    rig.restart();
    assert_eq!(rig.daemon.config().active_mode, "Balanced");
    let status = rig.daemon.status(false);
    assert!(status
        .notices
        .iter()
        .any(|n| n.contains("could not be read")));
    assert_eq!(
        std::fs::read_to_string(rig.config_path().with_extension("toml.invalid")).unwrap(),
        "active_mode = [broken"
    );
}

/// Some firmware takes the fans back ~20 s after a profile switch although
/// the custom curves still read back as enabled, so the curves are written
/// again after the switch (here with no delay), once per scheduled recheck.
#[test]
fn custom_curves_are_written_again_after_a_profile_switch() {
    let mut rig = Rig::new();
    let mut opts = Rig::options_for(&rig.dir, &rig.fs);
    opts.curve_recheck = vec![std::time::Duration::ZERO];
    rig.daemon = asus_helperd::Daemon::new(opts);
    rig.daemon.startup();
    assert!(rig.set_curve(Some("turbo"), Fan::Cpu, GOOD_CURVE).ok);
    rig.set_mode("Turbo");
    rig.clear();

    rig.ticks(1);
    assert_eq!(rig.short_writes(), curve_writes(1, GOOD_CURVE));
    rig.clear();
    rig.ticks(3);
    assert!(rig.writes().is_empty(), "{:?}", rig.short_writes());

    // A thermal policy write from outside schedules it as well.
    // With no delay the recheck runs in the same tick, right after the
    // curves were put back.
    rig.machine.fs().write(PROFILE, "performance").unwrap();
    rig.ticks(1);
    let mut twice = curve_writes(1, GOOD_CURVE);
    twice.extend(curve_writes(1, GOOD_CURVE));
    assert_eq!(rig.short_writes(), twice);
}
