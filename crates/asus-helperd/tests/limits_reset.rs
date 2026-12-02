// SPDX-License-Identifier: GPL-3.0-or-later

//! Taking power limits back.
//!
//! On the real machine (GU605CR) the firmware keeps a power limit until a
//! different value is written: changing or re-writing the profile does not
//! reset it, and the kernel's `current_value` keeps reporting it. Removing a
//! limit from a mode therefore has to write the default explicitly. The
//! simulated firmware behaves the same way; the first test pins that down.

mod common;

use asus_helper_core::attrs::ARMOURY_DIR;
use asus_helper_core::ipc::{Request, Response};
use common::*;

fn reset_all(rig: &mut Rig) -> Response {
    rig.ok(Request::ResetLimits {
        mode: None,
        names: vec![],
    })
}

fn limit(rig: &Rig, name: &str) -> String {
    rig.get(&attr(name))
}

/// `pwmN_enable` of the custom fan curve device: 1 = custom curve, 2 = firmware.
fn curve_enable(rig: &Rig, fan: u8) -> String {
    rig.get(&format!("{CURVES}/pwm{fan}_enable"))
}

fn position(writes: &[(String, String)], name: &str) -> Option<usize> {
    writes.iter().position(|(n, _)| n == name)
}

#[test]
fn the_simulated_firmware_keeps_limits_across_profile_changes() {
    let mut rig = Rig::started();
    assert!(
        rig.set_limits(None, &[("ppt_pl1_spl", 40), ("ppt_pl2_sppt", 45)])
            .ok
    );

    // Profile writes from outside; the daemon is not given a chance to react.
    let outside = rig.machine.fs();
    for profile in ["balanced", "performance", "quiet", "balanced"] {
        outside.write(PROFILE, profile).unwrap();
        assert_eq!(limit(&rig, "ppt_pl1_spl"), "40", "after writing {profile}");
        assert_eq!(limit(&rig, "ppt_pl2_sppt"), "45", "after writing {profile}");
    }
    // What a profile write does do is switch the custom fan curves off.
    assert_eq!(curve_enable(&rig, 1), "2");
}

#[test]
fn reset_writes_the_defaults_back() {
    let mut rig = Rig::started();
    assert!(
        rig.set_limits(None, &[("ppt_pl1_spl", 40), ("ppt_pl2_sppt", 45)])
            .ok
    );
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "40");
    assert_eq!(limit(&rig, "ppt_pl2_sppt"), "45");
    // The firmware default curves run as custom curves, which is what makes
    // the kernel accept CPU limits on this model.
    assert_eq!(curve_enable(&rig, 1), "1");
    assert_eq!(curve_enable(&rig, 2), "1");

    rig.clear();
    let r = reset_all(&mut rig);
    assert!(r.warnings.is_empty(), "{r:?}");

    // The defaults go out while the curves are still active; only then are
    // the fans handed back with a profile write. The reset was asked for
    // explicitly, so it also covers nv_tgp, which this machine boots with at
    // a value that is not the kernel's default.
    assert_eq!(
        rig.short_writes(),
        vec![
            w("ppt_pl1_spl", "85"),
            w("ppt_pl2_sppt", "110"),
            w("nv_tgp", "90"),
            w("platform_profile", "balanced"),
        ]
    );
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "85");
    assert_eq!(limit(&rig, "ppt_pl2_sppt"), "110");
    assert_eq!(curve_enable(&rig, 1), "2");
    assert_eq!(curve_enable(&rig, 2), "2");

    // The configuration no longer carries the limits...
    assert!(rig.daemon.config().active().limits.is_empty());
    let saved = std::fs::read_to_string(rig.config_path()).unwrap();
    assert!(!saved.contains("ppt_pl1_spl"), "{saved}");
    // ...and the status reports what the kernel reports.
    let status = r.status.unwrap();
    for (name, value) in [("ppt_pl1_spl", 85), ("ppt_pl2_sppt", 110), ("nv_tgp", 90)] {
        let info = status.limits.iter().find(|l| l.name == name).unwrap();
        assert_eq!((info.current, info.applied), (Some(value), None), "{name}");
        assert_eq!(info.default, Some(value), "{name}");
    }

    // Asking again finds nothing to do.
    rig.clear();
    reset_all(&mut rig);
    rig.ticks(3);
    assert!(rig.writes().is_empty(), "{:?}", rig.short_writes());
}

#[test]
fn limits_that_equal_the_defaults_can_be_cleared() {
    let mut rig = Rig::started();
    let r = rig.set_limits(
        None,
        &[
            ("ppt_pl1_spl", 85),
            ("ppt_pl2_sppt", 110),
            ("nv_tgp", 90),
            ("nv_dynamic_boost", 20),
            ("nv_temp_target", 87),
        ],
    );
    assert!(r.ok, "{r:?}");
    assert_eq!(rig.daemon.config().active().limits.len(), 5);
    assert_eq!(curve_enable(&rig, 1), "1");

    rig.clear();
    let r = reset_all(&mut rig);
    assert!(r.warnings.is_empty(), "{r:?}");
    // Every value already is the default: nothing is written but the profile
    // write that returns the fans to the firmware.
    assert_eq!(rig.short_writes(), vec![w("platform_profile", "balanced")]);
    assert!(rig.daemon.config().active().limits.is_empty());
    assert_eq!(curve_enable(&rig, 1), "2");
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "85");
    assert_eq!(limit(&rig, "nv_tgp"), "90");
}

#[test]
fn a_mode_switch_restores_only_what_the_new_mode_does_not_set() {
    let mut rig = Rig::started();
    assert!(
        rig.set_limits(
            Some("Turbo"),
            &[("ppt_pl1_spl", 70), ("nv_temp_target", 80)]
        )
        .ok
    );
    assert!(
        rig.set_limits(Some("Balanced"), &[("nv_temp_target", 82)])
            .ok
    );
    assert_eq!(rig.short_writes(), vec![w("nv_temp_target", "82")]);

    rig.set_mode("Turbo");
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "70");
    assert_eq!(limit(&rig, "nv_temp_target"), "80");

    rig.clear();
    rig.set_mode("Balanced");
    let writes = rig.short_writes();
    // The CPU limit Balanced does not set goes back to its default before
    // the profile changes; the shared GPU limit just gets Balanced's value.
    assert_eq!(writes.first(), Some(&w("ppt_pl1_spl", "85")));
    assert!(position(&writes, "ppt_pl1_spl") < position(&writes, "platform_profile"));
    assert_eq!(writes.last(), Some(&w("nv_temp_target", "82")));
    assert!(
        !writes.contains(&w("nv_temp_target", "87")),
        "not reset in between"
    );
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "85");
    assert_eq!(limit(&rig, "nv_temp_target"), "82");
    // Balanced has no CPU limit, so it needs no fan curve.
    assert_eq!(curve_enable(&rig, 1), "2");

    // And back: Turbo's own values return.
    rig.set_mode("Turbo");
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "70");
    assert_eq!(limit(&rig, "nv_temp_target"), "80");
}

#[test]
fn a_restarted_daemon_takes_back_limits_set_by_its_predecessor() {
    let mut rig = Rig::started();
    assert!(
        rig.set_limits(None, &[("ppt_pl1_spl", 40), ("ppt_pl2_sppt", 45)])
            .ok
    );

    // The daemon is stopped and the limits are removed from the file by hand.
    std::fs::write(rig.config_path(), "active_mode = \"Balanced\"\n").unwrap();
    rig.restart();
    rig.clear();
    let report = rig.daemon.startup();
    assert!(report.is_ok() && report.warnings.is_empty(), "{report:?}");
    // The predecessor's fan curves were still active, so the defaults are
    // accepted right away; the usual profile write at startup follows.
    assert_eq!(
        rig.short_writes(),
        vec![
            w("ppt_pl1_spl", "85"),
            w("ppt_pl2_sppt", "110"),
            w("platform_profile", "balanced"),
        ]
    );
    assert_eq!(curve_enable(&rig, 1), "2");

    // After a reboot the record of changed limits is gone with /run, and
    // whatever the machine came up with is left alone.
    std::fs::remove_dir_all(rig.dir.path().join("run")).unwrap();
    rig.machine.set(&attr("ppt_pl1_spl"), "60");
    rig.restart();
    rig.clear();
    rig.daemon.startup();
    assert_eq!(rig.short_writes(), vec![w("platform_profile", "balanced")]);
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "60");
}

#[test]
fn limits_never_set_by_the_daemon_are_left_alone_until_a_reset_is_requested() {
    let mut rig = Rig::started();
    // This machine boots with a GPU power value above the kernel's default,
    // and somebody set a CPU limit by hand.
    assert_eq!(limit(&rig, "nv_tgp"), "105");
    rig.machine.set(&attr("ppt_pl1_spl"), "60");

    rig.set_mode("Turbo");
    rig.set_mode("Silent");
    rig.ticks(3);
    assert_eq!(limit(&rig, "nv_tgp"), "105");
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "60");
    assert!(
        rig.short_writes()
            .iter()
            .all(|(name, _)| name == "platform_profile"),
        "{:?}",
        rig.short_writes()
    );

    // An explicit reset covers them. Silent runs no fan curve, so the CPU
    // limit takes the detour through the default curves, which are switched
    // off again afterwards.
    rig.clear();
    let r = reset_all(&mut rig);
    assert!(r.warnings.is_empty(), "{r:?}");
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "85");
    assert_eq!(limit(&rig, "nv_tgp"), "90");
    let writes = rig.short_writes();
    assert!(position(&writes, "pwm1_enable") < position(&writes, "ppt_pl1_spl"));
    assert_eq!(writes.last(), Some(&w("platform_profile", "quiet")));
    assert_eq!(curve_enable(&rig, 1), "2");
    assert_eq!(curve_enable(&rig, 2), "2");
    assert_eq!(rig.get(PROFILE), "quiet");
}

#[test]
fn cpu_limits_are_reset_even_after_the_fan_curves_were_switched_off() {
    let mut rig = Rig::started();
    assert!(
        rig.set_limits(None, &[("ppt_pl1_spl", 40), ("ppt_pl2_sppt", 45)])
            .ok
    );

    // Something else rewrote the profile. The kernel dropped the custom
    // curves and no longer accepts CPU limits. The reset arrives before the
    // daemon's housekeeping has noticed.
    rig.machine.fs().write(PROFILE, "balanced").unwrap();
    assert_eq!(curve_enable(&rig, 1), "2");
    rig.clear();
    let r = reset_all(&mut rig);
    assert!(r.warnings.is_empty(), "{r:?}");

    assert_eq!(limit(&rig, "ppt_pl1_spl"), "85");
    assert_eq!(limit(&rig, "ppt_pl2_sppt"), "110");
    let writes = rig.short_writes();
    assert!(writes.contains(&w("pwm1_enable", "1")), "{writes:?}");
    assert!(position(&writes, "pwm1_enable") < position(&writes, "ppt_pl1_spl"));
    assert_eq!(writes.last(), Some(&w("platform_profile", "balanced")));
    assert_eq!(curve_enable(&rig, 1), "2");
    assert_eq!(curve_enable(&rig, 2), "2");
}

#[test]
fn attributes_without_a_default_are_skipped_and_named() {
    let mut rig = Rig::started();
    assert!(
        rig.set_limits(None, &[("ppt_pl1_spl", 40), ("ppt_pl2_sppt", 45)])
            .ok
    );
    std::fs::remove_file(
        rig.fs
            .resolve(&format!("{ARMOURY_DIR}/ppt_pl2_sppt/default_value")),
    )
    .unwrap();

    rig.clear();
    let r = reset_all(&mut rig);
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "85");
    assert_eq!(limit(&rig, "ppt_pl2_sppt"), "45", "no default to restore");
    assert!(position(&rig.short_writes(), "ppt_pl2_sppt").is_none());
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("ppt_pl2_sppt") && w.contains("no usable default")),
        "{r:?}"
    );
    // The mode's configuration is cleared all the same.
    assert!(rig.daemon.config().active().limits.is_empty());

    // A default outside the range the kernel accepts is not written either.
    assert!(rig.set_limits(None, &[("ppt_pl1_spl", 50)]).ok);
    rig.machine
        .set(&format!("{ARMOURY_DIR}/ppt_pl1_spl/default_value"), "200");
    rig.clear();
    let r = reset_all(&mut rig);
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "50");
    assert!(
        r.warnings.iter().any(|w| w.contains("ppt_pl1_spl")),
        "{r:?}"
    );
}

#[test]
fn a_limit_that_is_fixed_on_battery_is_reset_when_the_charger_returns() {
    let mut rig = Rig::started();
    assert!(rig.set_limits(None, &[("nv_tgp", 100)]).ok);
    assert_eq!(limit(&rig, "nv_tgp"), "100");

    // On battery this model has no range for the GPU limits, and the kernel
    // shows the (empty) value it keeps for that power source.
    rig.machine.set_ac(false);
    rig.ticks(2);
    rig.clear();
    let r = reset_all(&mut rig);
    assert_eq!(limit(&rig, "nv_tgp"), "0");
    assert!(position(&rig.short_writes(), "nv_tgp").is_none());
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("nv_tgp") && w.contains("current power state")),
        "{r:?}"
    );
    assert!(rig.daemon.config().active().limits.is_empty());

    // Plugged in again: the reset is completed without being asked twice.
    rig.clear();
    rig.machine.set_ac(true);
    rig.ticks(2);
    assert_eq!(rig.short_writes(), vec![w("nv_tgp", "90")]);
    assert_eq!(limit(&rig, "nv_tgp"), "90");
}

/// The kernel remembers one value per power source, the firmware holds only
/// one. A limit written on battery is therefore still in force on AC, where
/// `current_value` shows the default that was never changed there.
#[test]
fn a_limit_set_on_battery_is_taken_back_on_ac_whatever_the_kernel_shows() {
    let mut rig = Rig::started();
    rig.ok(Request::SetAutoMode {
        enabled: true,
        on_ac: Some("Turbo".into()),
        on_battery: Some("Balanced".into()),
    });
    rig.machine.set_ac(false);
    rig.ticks(3);
    assert_eq!(rig.daemon.config().active().name, "Balanced");
    assert!(rig.set_limits(None, &[("ppt_pl1_spl", 35)]).ok);
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "35");

    // The charger arrives; Turbo sets no limits.
    rig.clear();
    rig.machine.set_ac(true);
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "85", "the kernel's AC record");
    rig.ticks(3);
    assert_eq!(rig.daemon.config().active().name, "Turbo");
    let writes = rig.short_writes();
    assert!(writes.contains(&w("ppt_pl1_spl", "85")), "{writes:?}");
    assert!(position(&writes, "ppt_pl1_spl") < position(&writes, "platform_profile"));
    assert_eq!(rig.get(PROFILE), "performance");
    assert_eq!(curve_enable(&rig, 1), "2");

    // Once written, the default is not written over and over.
    rig.clear();
    rig.set_mode("Silent");
    rig.set_mode("Turbo");
    rig.ticks(3);
    assert!(position(&rig.short_writes(), "ppt_pl1_spl").is_none());

    // Back on battery the mode's own limit returns.
    rig.machine.set_ac(false);
    rig.ticks(3);
    assert_eq!(rig.daemon.config().active().name, "Balanced");
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "35");
}

/// The same from the other side: a reset on AC also covers a value that was
/// written on battery, where the kernel now shows the untouched default.
#[test]
fn a_reset_after_changing_the_power_source_still_writes_the_default() {
    let mut rig = Rig::started();
    assert!(rig.set_limits(None, &[("ppt_pl1_spl", 40)]).ok);

    // On battery the mode's limit is written again for the new power source.
    rig.machine.set_ac(false);
    rig.ticks(3);
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "40");
    rig.machine.set_ac(true);
    rig.ticks(3);
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "40");

    let r = reset_all(&mut rig);
    assert!(r.warnings.is_empty(), "{r:?}");
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "85");

    // On battery the kernel still remembers 40, which is put right as soon
    // as the machine gets there.
    rig.clear();
    rig.machine.set_ac(false);
    assert_eq!(
        limit(&rig, "ppt_pl1_spl"),
        "40",
        "the kernel's battery record"
    );
    rig.ticks(3);
    assert_eq!(limit(&rig, "ppt_pl1_spl"), "85");
    assert!(rig.short_writes().contains(&w("ppt_pl1_spl", "85")));
}

#[test]
fn the_record_of_written_limits_survives_a_restart() {
    let mut rig = Rig::started();
    assert!(
        rig.set_limits(None, &[("ppt_pl1_spl", 40), ("nv_temp_target", 80)])
            .ok
    );
    let record = rig.dir.path().join("run/asus-helper/limits_written");
    let text = std::fs::read_to_string(&record).unwrap();
    assert_eq!(text, "nv_temp_target=80\nppt_pl1_spl=40\n");

    // Taken back: the record now says the defaults were written.
    reset_all(&mut rig);
    let text = std::fs::read_to_string(&record).unwrap();
    assert!(text.contains("ppt_pl1_spl=85\n"), "{text}");
    assert!(text.contains("nv_temp_target=87\n"), "{text}");
    // Limits asus-helper never wrote, and which are at their default, are not
    // remembered at all.
    assert!(!text.contains("ppt_pl2_sppt"), "{text}");

    // A new daemon reads the record and has nothing to put right.
    rig.restart();
    rig.clear();
    rig.daemon.startup();
    assert_eq!(rig.short_writes(), vec![w("platform_profile", "balanced")]);
}

#[test]
fn resetting_an_inactive_mode_only_changes_the_configuration() {
    let mut rig = Rig::started();
    assert!(rig.set_limits(Some("Turbo"), &[("ppt_pl1_spl", 70)]).ok);
    rig.clear();
    rig.ok(Request::ResetLimits {
        mode: Some("turbo".into()),
        names: vec![],
    });
    assert!(rig.writes().is_empty(), "{:?}", rig.short_writes());
    assert!(rig.daemon.config().mode("Turbo").unwrap().limits.is_empty());
}
