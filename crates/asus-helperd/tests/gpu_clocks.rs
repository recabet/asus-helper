// SPDX-License-Identifier: GPL-3.0-or-later

//! NVIDIA clock offsets and the core clock cap, with a fake NVML.

mod common;

use std::sync::Arc;

use asus_helper_core::gpu::{GpuMode, PCI_DEVICES};
use asus_helper_core::gpu_clocks::{
    ClockBackend, ClockCall, ClockField, ClockReading, ClockTarget, FakeClocks, GpuClocks,
};
use asus_helper_core::ipc::Request;
use asus_helperd::Daemon;
use common::*;

const DGPU: &str = "0000:01:00.0";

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

fn rig(awake: bool) -> (Rig, Arc<FakeClocks>) {
    let mut rig = Rig::new();
    let fake = Arc::new(FakeClocks::new(reading()));
    let mut opts = Rig::options_for(&rig.dir, &rig.fs);
    opts.clock_backend = Some(fake.clone() as Arc<dyn ClockBackend>);
    set_awake(&rig, awake);
    rig.daemon = Daemon::new(opts);
    assert!(rig.daemon.startup().is_ok());
    fake.clear_calls();
    (rig, fake)
}

fn set_awake(rig: &Rig, awake: bool) {
    rig.machine.set(
        &format!("{PCI_DEVICES}/{DGPU}/power/runtime_status"),
        if awake { "active" } else { "suspended" },
    );
}

fn set(rig: &mut Rig, mode: Option<&str>, core: Option<i32>, mem: Option<i32>, max: Option<u32>) {
    rig.ok(Request::SetGpuClocks {
        mode: mode.map(Into::into),
        clocks: GpuClocks {
            core_offset: core,
            mem_offset: mem,
            max_clock: max,
        },
    });
}

fn applies(fake: &FakeClocks) -> Vec<ClockTarget> {
    fake.calls()
        .into_iter()
        .filter_map(|c| match c {
            ClockCall::Apply(_, t) => Some(t),
            ClockCall::Read(_) => None,
        })
        .collect()
}

#[test]
fn settings_are_applied_to_an_awake_gpu_and_reported() {
    let (mut rig, fake) = rig(true);
    set(&mut rig, None, Some(100), Some(500), Some(1800));
    assert_eq!(
        fake.in_force(),
        ClockTarget {
            core_offset: 100,
            mem_offset: 500,
            lock: Some((180, 1800))
        }
    );
    let status = rig.daemon.status(false);
    let clocks = status.gpu.clocks.expect("clock status");
    assert!(clocks.dgpu_awake);
    assert_eq!(clocks.current.unwrap().core_offset, Some(100));
    assert_eq!(clocks.ranges.unwrap().core_offset, (-500, 300));
    // Stored in the active mode.
    assert_eq!(
        rig.daemon.config().active().gpu_clocks.mem_offset,
        Some(500)
    );
}

#[test]
fn a_sleeping_gpu_is_not_touched_until_it_wakes() {
    let (mut rig, fake) = rig(false);
    set(&mut rig, None, Some(150), None, None);
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    rig.daemon.tick();
    assert!(fake.calls().is_empty(), "no NVML call while suspended");
    set_awake(&rig, true);
    rig.daemon.tick();
    assert_eq!(fake.in_force().core_offset, 150);
}

#[test]
fn values_outside_the_safety_range_are_refused() {
    let (mut rig, fake) = rig(true);
    for clocks in [
        GpuClocks {
            core_offset: Some(400),
            ..Default::default()
        },
        GpuClocks {
            mem_offset: Some(2000),
            ..Default::default()
        },
        GpuClocks {
            max_clock: Some(5000),
            ..Default::default()
        },
        GpuClocks {
            max_clock: Some(100),
            ..Default::default()
        },
    ] {
        let r = rig.request(Request::SetGpuClocks { mode: None, clocks });
        assert!(!r.ok, "{clocks:?} accepted");
    }
    assert!(applies(&fake).is_empty());
    assert!(rig.daemon.config().active().gpu_clocks.is_default());
}

#[test]
fn switching_modes_applies_and_resets_the_settings() {
    let (mut rig, fake) = rig(true);
    set(&mut rig, Some("Turbo"), Some(150), Some(1000), None);
    // Not the active mode: nothing written yet.
    assert!(applies(&fake).is_empty());
    rig.set_mode("Turbo");
    assert_eq!(
        fake.in_force(),
        ClockTarget {
            core_offset: 150,
            mem_offset: 1000,
            lock: None
        }
    );
    rig.set_mode("Silent");
    assert_eq!(
        fake.in_force(),
        ClockTarget::default(),
        "Silent sets nothing"
    );
}

#[test]
fn reset_removes_single_settings_or_all() {
    let (mut rig, fake) = rig(true);
    set(&mut rig, None, Some(100), Some(500), Some(2000));
    rig.ok(Request::ResetGpuClocks {
        mode: None,
        fields: vec![ClockField::MaxClock],
    });
    assert_eq!(
        fake.in_force(),
        ClockTarget {
            core_offset: 100,
            mem_offset: 500,
            lock: None
        }
    );
    rig.ok(Request::ResetGpuClocks {
        mode: None,
        fields: vec![],
    });
    assert_eq!(fake.in_force(), ClockTarget::default());
    assert!(rig.daemon.config().active().gpu_clocks.is_default());
}

#[test]
fn settings_lost_by_the_driver_are_applied_again() {
    let (mut rig, fake) = rig(true);
    set(&mut rig, None, Some(100), Some(500), None);
    // The driver reinitialised the GPU (runtime suspend, reload).
    fake.reset();
    rig.daemon.on_resume();
    assert_eq!(fake.in_force().mem_offset, 500);
}

#[test]
fn a_gpu_switch_reapplies_the_settings_once_the_gpu_is_back() {
    let (mut rig, fake) = rig(true);
    set(&mut rig, None, Some(100), None, None);
    rig.ok(Request::SetGpuMode {
        mode: GpuMode::Eco,
        force: false,
    });
    fake.reset();
    rig.ok(Request::SetGpuMode {
        mode: GpuMode::Standard,
        force: false,
    });
    set_awake(&rig, true);
    rig.daemon.tick();
    assert_eq!(fake.in_force().core_offset, 100);
}

#[test]
fn without_a_backend_the_feature_reports_unsupported() {
    let mut rig = Rig::started();
    assert!(rig.daemon.status(false).gpu.clocks.is_none());
    let r = rig.request(Request::SetGpuClocks {
        mode: None,
        clocks: GpuClocks {
            core_offset: Some(50),
            ..Default::default()
        },
    });
    assert!(!r.ok);
}

#[test]
fn a_failing_gpu_is_retried_slowly_and_its_error_goes_with_eco() {
    let (mut rig, fake) = rig(true);
    set(&mut rig, None, Some(100), None, None);
    fake.set_failure(Some("Not Found"));
    rig.daemon.on_resume();
    fake.clear_calls();
    // Not retried on every tick after a failure.
    for _ in 0..5 {
        rig.daemon.tick();
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert!(rig
        .daemon
        .status(false)
        .gpu
        .clocks
        .unwrap()
        .message
        .is_some());
    // Once the dGPU is off the old error is dropped.
    rig.ok(Request::SetGpuMode {
        mode: GpuMode::Eco,
        force: true,
    });
    rig.daemon.tick();
    let status = rig.daemon.status(false).gpu.clocks.unwrap();
    assert!(!status.dgpu_present);
    assert_eq!(status.message, None);
}

/// A cap above what the driver allows is clamped when written; it must not be
/// rewritten on every tick because the clamped value differs from the asked.
#[test]
fn a_clamped_cap_is_written_once() {
    let (mut rig, fake) = rig(false);
    set(&mut rig, None, None, None, Some(3500));
    assert!(applies(&fake).is_empty(), "asleep: nothing written");

    set_awake(&rig, true);
    rig.ticks(5);
    assert_eq!(applies(&fake).len(), 1, "{:?}", applies(&fake));
}
