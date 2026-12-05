// SPDX-License-Identifier: GPL-3.0-or-later

//! CPU limits below the firmware's minimum, enforced through Intel RAPL.

mod common;

use asus_helper_core::ipc::{Request, Response};
use common::*;

const ZONES: [&str; 2] = [
    "/sys/class/powercap/intel-rapl:0",
    "/sys/class/powercap/intel-rapl-mmio:0",
];

fn rig_with_rapl() -> Rig {
    let mut rig = Rig::new();
    for z in ZONES {
        rig.machine.set(&format!("{z}/name"), "package-0");
        rig.machine
            .set(&format!("{z}/constraint_0_power_limit_uw"), "110000000");
        rig.machine
            .set(&format!("{z}/constraint_1_power_limit_uw"), "110000000");
    }
    rig.restart();
    let report = rig.daemon.startup();
    assert!(report.is_ok(), "{report:?}");
    rig.fs.clear_writes();
    rig
}

fn rapl(rig: &Rig, c: u8) -> Vec<String> {
    ZONES
        .iter()
        .map(|z| rig.get(&format!("{z}/constraint_{c}_power_limit_uw")))
        .collect()
}

/// The firmware's own minimum in the current power state.
fn fw_min(rig: &Rig, name: &str) -> String {
    rig.get(&attr(name).replace("current_value", "min_value"))
}

fn pl1_min(response: &Response) -> i64 {
    let status = response.status.as_ref().expect("status");
    status
        .limits
        .iter()
        .find(|l| l.name == "ppt_pl1_spl")
        .unwrap()
        .min
}

#[test]
fn limits_below_the_firmware_minimum_go_to_rapl_and_come_back() {
    let mut rig = rig_with_rapl();
    let status = rig.ok(Request::Status);
    assert_eq!(pl1_min(&status), 5);

    let r = rig.set_limits(None, &[("ppt_pl1_spl", 15), ("ppt_pl2_sppt", 20)]);
    assert!(r.ok && r.warnings.is_empty(), "{r:?}");
    // The firmware gets its minimum, the CPU the wanted cap.
    assert_eq!(rig.get(&attr("ppt_pl1_spl")), fw_min(&rig, "ppt_pl1_spl"));
    assert_eq!(rig.get(&attr("ppt_pl2_sppt")), fw_min(&rig, "ppt_pl2_sppt"));
    assert_eq!(rapl(&rig, 0), vec!["15000000"; 2]);
    assert_eq!(rapl(&rig, 1), vec!["20000000"; 2]);

    // Status reports what is in force.
    let status = rig.ok(Request::Status);
    let s = status.status.unwrap();
    let pl1 = s.limits.iter().find(|l| l.name == "ppt_pl1_spl").unwrap();
    assert_eq!(pl1.current, Some(15));

    // Nothing to do on a second apply.
    rig.fs.clear_writes();
    rig.set_mode(&rig.daemon.config().active().name.clone());
    assert!(rig
        .short_writes()
        .iter()
        .all(|(n, _)| !n.contains("power_limit")));

    // A limit above the firmware minimum hands RAPL back.
    assert!(
        rig.set_limits(None, &[("ppt_pl1_spl", 40), ("ppt_pl2_sppt", 50)])
            .ok
    );
    assert_eq!(rig.get(&attr("ppt_pl1_spl")), "40");
    assert_eq!(rapl(&rig, 0), vec!["110000000"; 2]);
    assert_eq!(rapl(&rig, 1), vec!["110000000"; 2]);

    // Below the floor is refused.
    let r = rig.request(Request::SetLimits {
        mode: None,
        limits: [("ppt_pl1_spl".to_string(), 4)].into_iter().collect(),
    });
    assert!(!r.ok);
}

#[test]
fn without_rapl_the_kernel_minimum_stays() {
    let mut rig = Rig::started();
    let status = rig.ok(Request::Status);
    assert_eq!(pl1_min(&status).to_string(), fw_min(&rig, "ppt_pl1_spl"));
    let r = rig.request(Request::SetLimits {
        mode: None,
        limits: [("ppt_pl1_spl".to_string(), 15)].into_iter().collect(),
    });
    assert!(!r.ok);
}

/// Removing a RAPL-enforced limit without a profile write (the mode keeps a
/// fan curve, so no profile rewrite is needed) must still lift the cap.
#[test]
fn resetting_limits_lifts_the_rapl_cap_without_a_profile_write() {
    let mut rig = rig_with_rapl();
    assert!(
        rig.set_curve(None, asus_helper_core::fan::Fan::Cpu, GOOD_CURVE)
            .ok
    );
    let r = rig.set_limits(None, &[("ppt_pl1_spl", 15), ("ppt_pl2_sppt", 20)]);
    assert!(r.ok, "{r:?}");
    assert_eq!(rapl(&rig, 0), vec!["15000000"; 2]);

    rig.ok(Request::ResetLimits {
        mode: None,
        names: vec![],
    });
    assert_eq!(rapl(&rig, 0), vec!["110000000"; 2]);
    assert_eq!(rapl(&rig, 1), vec!["110000000"; 2]);
}
