// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared fixture: a daemon wired to a fake machine in a temp directory.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use asus_helper_core::attrs::ARMOURY_DIR;
use asus_helper_core::fake::{FakeMachine, FakeModel};
use asus_helper_core::ipc::{Request, Response};
use asus_helper_core::sysfs::WriteRecord;
use asus_helper_core::SysFs;
use asus_helperd::{Daemon, Options};

pub const PROFILE: &str = "/sys/firmware/acpi/platform_profile";
pub const CURVES: &str = "/sys/class/hwmon/hwmon6";
pub const THRESHOLD: &str = "/sys/class/power_supply/BAT1/charge_control_end_threshold";
pub const DGPU: &str = "/sys/bus/pci/devices/0000:01:00.0";
pub const DGPU_AUDIO: &str = "/sys/bus/pci/devices/0000:01:00.1";
pub const RESCAN: &str = "/sys/bus/pci/rescan";
pub const GOOD_CURVE: &str = "30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:100";
pub const OTHER_CURVE: &str = "35:0,45:10,55:20,65:30,75:45,85:60,95:80,105:100";

pub fn attr(name: &str) -> String {
    format!("{ARMOURY_DIR}/{name}/current_value")
}

pub struct Rig {
    pub dir: tempfile::TempDir,
    pub machine: FakeMachine,
    /// The daemon's filesystem handle (firmware emulation + write log).
    pub fs: SysFs,
    pub daemon: Daemon,
}

impl Rig {
    /// Fake machine with firmware emulation; the daemon has not started yet.
    pub fn new() -> Self {
        Self::model(FakeModel::default())
    }

    /// The same for another model family.
    pub fn model(model: FakeModel) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let machine = FakeMachine::create_model(dir.path(), model).unwrap();
        let fs = machine.fs();
        let daemon = Daemon::new(Self::options_for(&dir, &fs));
        Self {
            dir,
            machine,
            fs,
            daemon,
        }
    }

    /// Like [`Rig::new`] but already started, with the write log cleared.
    pub fn started() -> Self {
        Self::started_model(FakeModel::default())
    }

    /// Like [`Rig::model`] but already started, with the write log cleared.
    pub fn started_model(model: FakeModel) -> Self {
        let mut rig = Self::model(model);
        let report = rig.daemon.startup();
        assert!(report.is_ok(), "{report:?}");
        rig.fs.clear_writes();
        rig
    }

    pub fn options_for(dir: &tempfile::TempDir, fs: &SysFs) -> Options {
        let mut opts = Options::new(
            fs.clone(),
            dir.path().join("etc/asus-helper/config.toml"),
            dir.path().join("run/asus-helper"),
        );
        opts.settle = Some(Duration::ZERO);
        opts.gpu_timeout = Duration::from_secs(5);
        opts
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.path().join("etc/asus-helper/config.toml")
    }

    /// Restart the daemon on the same machine and configuration.
    pub fn restart(&mut self) {
        self.daemon = Daemon::new(Self::options_for(&self.dir, &self.fs));
    }

    pub fn request(&mut self, request: Request) -> Response {
        self.daemon.handle(1, &request)
    }

    /// Send a request that must succeed.
    pub fn ok(&mut self, request: Request) -> Response {
        let response = self.request(request.clone());
        assert!(response.ok, "{request:?} failed: {response:?}");
        response
    }

    /// Send a request that must be refused; returns the error text.
    pub fn err(&mut self, request: Request) -> Response {
        let response = self.request(request.clone());
        assert!(!response.ok, "{request:?} unexpectedly succeeded");
        response
    }

    pub fn set_mode(&mut self, name: &str) -> Response {
        self.ok(Request::SetMode { name: name.into() })
    }

    pub fn set_limits(&mut self, mode: Option<&str>, limits: &[(&str, i64)]) -> Response {
        self.request(Request::SetLimits {
            mode: mode.map(str::to_string),
            limits: limits
                .iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect::<BTreeMap<_, _>>(),
        })
    }

    pub fn set_curve(
        &mut self,
        mode: Option<&str>,
        fan: asus_helper_core::fan::Fan,
        curve: &str,
    ) -> Response {
        self.request(Request::SetFanCurve {
            mode: mode.map(str::to_string),
            fan,
            curve: curve.parse().unwrap(),
            force: false,
        })
    }

    /// Writes recorded since the log was last cleared.
    pub fn writes(&self) -> Vec<WriteRecord> {
        self.fs.writes()
    }

    /// Recorded writes as `(file name or attribute, value)` for readable assertions.
    pub fn short_writes(&self) -> Vec<(String, String)> {
        self.writes()
            .into_iter()
            .map(|w| (short(&w.path), w.value))
            .collect()
    }

    pub fn clear(&self) {
        self.fs.clear_writes();
    }

    pub fn get(&self, path: &str) -> String {
        self.machine.get(path)
    }

    /// Index of the first recorded write to `path`.
    pub fn first_write(&self, path: &str) -> Option<usize> {
        self.writes().iter().position(|w| w.path == path)
    }

    pub fn last_write(&self, path: &str) -> Option<usize> {
        self.writes().iter().rposition(|w| w.path == path)
    }

    /// Run enough ticks for a debounced signal to be acted on.
    pub fn ticks(&mut self, n: usize) {
        for _ in 0..n {
            self.daemon.tick();
        }
    }
}

/// `.../attributes/ppt_pl1_spl/current_value` -> `ppt_pl1_spl`; otherwise the file name.
pub fn short(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(ARMOURY_DIR) {
        return rest
            .trim_start_matches('/')
            .trim_end_matches("/current_value")
            .to_string();
    }
    if path.ends_with("/remove") {
        let addr = path
            .trim_end_matches("/remove")
            .rsplit('/')
            .next()
            .unwrap_or("");
        return format!("remove {addr}");
    }
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// The 17 writes that make up one fan curve, in short form.
pub fn curve_writes(fan_index: u8, curve: &str) -> Vec<(String, String)> {
    let curve: asus_helper_core::fan::FanCurve = curve.parse().unwrap();
    let mut out = Vec::new();
    for (i, p) in curve.points().iter().enumerate() {
        out.push((
            format!("pwm{fan_index}_auto_point{}_temp", i + 1),
            p.temp.to_string(),
        ));
        out.push((
            format!("pwm{fan_index}_auto_point{}_pwm", i + 1),
            asus_helper_core::fan::percent_to_pwm(p.percent).to_string(),
        ));
    }
    out.push((format!("pwm{fan_index}_enable"), "1".to_string()));
    out
}

pub fn w(name: &str, value: &str) -> (String, String) {
    (name.to_string(), value.to_string())
}
