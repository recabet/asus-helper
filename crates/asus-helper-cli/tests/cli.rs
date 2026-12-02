// SPDX-License-Identifier: GPL-3.0-or-later

//! Runs the real `asus-helper` binary against a daemon that drives a simulated
//! machine, so the whole path (argument parsing, protocol, daemon, sysfs
//! writes) is exercised.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use asus_helper_core::attrs::ARMOURY_DIR;
use asus_helper_core::fake::{FakeMachine, FakeModel};
use asus_helperd::{Daemon, Options, ServerHandle, ServerOptions};

const PROFILE: &str = "/sys/firmware/acpi/platform_profile";
const CURVES: &str = "/sys/class/hwmon/hwmon6";
const THRESHOLD: &str = "/sys/class/power_supply/BAT1/charge_control_end_threshold";
const KBD: &str = "/sys/class/leds/asus::kbd_backlight";
const GOOD_CURVE: &str = "30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:100";

struct Bench {
    dir: tempfile::TempDir,
    machine: FakeMachine,
    _server: ServerHandle,
    socket: PathBuf,
}

impl Bench {
    fn new() -> Self {
        Self::model(FakeModel::default())
    }

    fn model(model: FakeModel) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let machine = FakeMachine::create_model(dir.path(), model).unwrap();
        let mut opts = Options::new(
            machine.fs(),
            dir.path().join("etc/asus-helper/config.toml"),
            dir.path().join("run/asus-helper"),
        );
        opts.settle = Some(Duration::ZERO);
        let mut daemon = Daemon::new(opts);
        assert!(daemon.startup().is_ok());
        let socket = dir.path().join("run/asus-helper/asus-helper.sock");
        let mut server_opts = ServerOptions::new(&socket);
        server_opts.group = None;
        server_opts.tick = Duration::from_millis(50);
        server_opts.watch_sleep = false;
        let server = asus_helperd::start(daemon, server_opts).unwrap();
        Self {
            dir,
            machine,
            _server: server,
            socket,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_asus-helper"));
        cmd.env("ASUS_HELPER_SOCKET", &self.socket);
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    /// Run a command that must succeed; returns its stdout.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "asus-helper {args:?} failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// Run a command that must fail; returns (exit code, stderr).
    fn fail(&self, args: &[&str]) -> (i32, String) {
        let out = self.run(args);
        assert!(!out.status.success(), "asus-helper {args:?} succeeded");
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    fn get(&self, path: &str) -> String {
        self.machine.get(path)
    }

    fn attr(&self, name: &str) -> String {
        self.get(&format!("{ARMOURY_DIR}/{name}/current_value"))
    }
}

#[test]
fn status_in_text_and_json() {
    let bench = Bench::new();
    let text = bench.ok(&["status"]);
    for needle in [
        "asus-helper",
        "GU605CR",
        "Balanced",
        "firmware profile: balanced",
        "Standard",
        "GPU asleep",
        "CPU boost (PL2 / sPPT)",
        "38..110",
        "charge limit 100 %",
        "Panel overdrive: on",
        "Slash lighting (0b05:19b6 on hidraw0): not supported yet",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }

    let json: serde_json::Value = serde_json::from_str(&bench.ok(&["status", "--json"])).unwrap();
    assert_eq!(json["mode"]["active"], "Balanced");
    assert_eq!(json["gpu"]["effective"], "standard");
    assert_eq!(json["sensors"]["ac_online"], true);
    assert!(json["limits"].as_array().unwrap().len() >= 5);
}

/// The row labels (first column) of a status printout.
fn status_rows(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| !l.starts_with(' ') && !l.is_empty())
        .filter_map(|l| l.split_whitespace().next())
        .collect()
}

#[test]
fn status_shows_only_what_a_model_has() {
    // A Zenbook: profile, battery and a plain backlight.
    let bench = Bench::model(FakeModel::Zenbook14);
    let text = bench.ok(&["status"]);
    assert_eq!(
        status_rows(&text),
        [
            "asus-helper",
            "Mode",
            "Sensors",
            "Battery",
            "Keyboard",
            "Notices"
        ],
        "{text}"
    );
    assert!(text.contains("Zenbook 14 UX3405MA"), "{text}");
    assert!(text.contains("CPU 51 °C, fan 0 rpm"), "{text}");
    assert!(
        !text.contains("GPU") && !text.contains("lighting"),
        "{text}"
    );
    // Commands for missing hardware say so instead of failing oddly.
    assert!(bench
        .ok(&["limits", "get"])
        .contains("no adjustable power limits"));
    let fans = bench.ok(&["fan", "show"]);
    assert!(fans.contains("cpu fan: 0 rpm"), "{fans}");
    assert!(fans.contains("custom curves are not supported"), "{fans}");
    assert!(!fans.contains("gpu") && !fans.contains("mid"), "{fans}");
    assert!(bench
        .ok(&["gpu", "get"])
        .contains("not supported on this machine"));
    assert!(bench.ok(&["lighting", "zones"]).contains("no lighting"));
    let (code, err) = bench.fail(&["gpu", "set", "eco"]);
    assert_eq!(code, 1, "{err}");
    let (code, err) = bench.fail(&["kbd", "rgb", "--color", "ff0000"]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("not supported on this machine"), "{err}");
    bench.ok(&["mode", "set", "turbo"]);
    bench.ok(&["battery", "limit", "60"]);

    // A TUF on an old kernel: everything through the legacy files.
    let bench = Bench::model(FakeModel::TufA15);
    let text = bench.ok(&["status"]);
    for needle in [
        "TUF Gaming A15",
        "CPU fast boost (PL3 / fPPT)",
        "APU boost (sPPT)",
        "5..250",
        "lighting over WMI",
        "Panel overdrive: on",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
    assert!(!text.contains("Other"), "{text}");
    bench.ok(&["limits", "set", "--apu", "40", "--platform", "80"]);
    let shown = bench.ok(&["limits", "get"]);
    assert!(shown.contains("40 W") && shown.contains("80 W"), "{shown}");

    // A Strix with a third fan.
    let bench = Bench::model(FakeModel::StrixScar);
    let text = bench.ok(&["status"]);
    assert!(text.contains("Mid fan 0 rpm"), "{text}");
    assert!(text.contains("mid firmware curve"), "{text}");
    bench.ok(&[
        "fan",
        "set",
        "--fan",
        "mid",
        "--curve",
        "30:0,40:5,50:10,60:20,70:35,80:55,90:70,100:100",
    ]);
    assert!(bench.ok(&["fan", "show"]).contains("mid fan"));
    let (code, err) = bench.fail(&[
        "fan",
        "set",
        "--fan",
        "mid",
        "--curve",
        "30:0,40:0,50:0,60:0,70:0,80:0,90:5,100:10",
    ]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("--force"), "{err}");

    // An AMD Zephyrus with an AniMe Matrix.
    let bench = Bench::model(FakeModel::ZephyrusG14);
    let text = bench.ok(&["status"]);
    assert!(
        text.contains("AniMe Matrix display (0b05:193b on hidraw2): not supported yet"),
        "{text}"
    );
    assert!(text.contains("Platform boost (sPPT)"), "{text}");
}

#[test]
fn mode_commands() {
    let bench = Bench::new();
    assert_eq!(bench.ok(&["mode", "get"]), "Balanced\n");

    let out = bench.ok(&["mode", "set", "turbo"]);
    assert!(out.contains("Turbo"), "{out}");
    assert_eq!(bench.get(PROFILE), "performance");
    assert_eq!(bench.ok(&["mode", "get"]), "Turbo\n");

    // The hotkey command cycles through all modes.
    bench.ok(&["mode", "next"]);
    assert_eq!(bench.ok(&["mode", "get"]), "Silent\n");
    assert_eq!(bench.get(PROFILE), "quiet");
    bench.ok(&["mode", "next"]);
    assert_eq!(bench.ok(&["mode", "get"]), "Balanced\n");

    bench.ok(&["mode", "add", "Travel", "--base", "silent"]);
    let list = bench.ok(&["mode", "list"]);
    assert!(list.contains("* Balanced"), "{list}");
    assert!(list.contains("Travel"), "{list}");
    bench.ok(&["mode", "set", "Travel"]);
    assert_eq!(bench.get(PROFILE), "quiet");
    bench.ok(&["mode", "next"]);
    assert_eq!(bench.ok(&["mode", "get"]), "Silent\n");

    let (code, err) = bench.fail(&["mode", "set", "Ludicrous"]);
    assert_eq!(code, 1);
    assert!(err.contains("Ludicrous"), "{err}");
    let (code, _) = bench.fail(&["mode", "remove", "Turbo"]);
    assert_eq!(code, 1);
    bench.ok(&["mode", "remove", "Travel"]);
    assert!(!bench.ok(&["mode", "list"]).contains("Travel"));

    bench.ok(&["mode", "auto", "on", "--ac", "Turbo", "--battery", "Silent"]);
    assert_eq!(bench.ok(&["mode", "get"]), "Turbo\n");
    assert!(bench
        .ok(&["mode", "list"])
        .contains("Turbo on AC, Silent on battery"));
    bench.ok(&["mode", "auto", "off"]);
}

#[test]
fn limits_commands() {
    let bench = Bench::new();
    let out = bench.ok(&[
        "limits", "set", "--pl1", "45", "--pl2", "60", "--temp", "80",
    ]);
    assert!(!out.is_empty());
    assert_eq!(bench.attr("ppt_pl1_spl"), "45");
    assert_eq!(bench.attr("ppt_pl2_sppt"), "60");
    assert_eq!(bench.attr("nv_temp_target"), "80");

    let shown = bench.ok(&["limits", "get"]);
    assert!(shown.contains("ppt_pl1_spl"), "{shown}");
    assert!(shown.contains("45 W"), "{shown}");
    assert!(shown.contains("custom"), "{shown}");
    assert!(shown.contains("30..85"), "{shown}");

    // Out of range values are refused by the daemon and nothing changes.
    let (code, err) = bench.fail(&["limits", "set", "--pl1", "500"]);
    assert_eq!(code, 1);
    assert!(err.contains("ppt_pl1_spl") && err.contains("85"), "{err}");
    assert_eq!(bench.attr("ppt_pl1_spl"), "45");
    let (code, _) = bench.fail(&["limits", "set"]);
    assert_eq!(code, 2);
    let (code, _) = bench.fail(&["limits", "set", "--set", "bogus_limit=3"]);
    assert_eq!(code, 1);

    // Limits of another mode are stored but not applied now.
    bench.ok(&[
        "limits", "set", "--tgp", "95", "--boost", "10", "--mode", "Turbo",
    ]);
    assert_eq!(bench.attr("nv_tgp"), "105");
    let shown = bench.ok(&["limits", "get", "--mode", "turbo"]);
    assert!(shown.contains("95 W"), "{shown}");
    bench.ok(&["mode", "set", "Turbo"]);
    assert_eq!(bench.attr("nv_tgp"), "95");
    assert_eq!(bench.attr("nv_dynamic_boost"), "10");
    bench.ok(&["mode", "set", "Balanced"]);
    assert_eq!(bench.attr("ppt_pl1_spl"), "45");

    // Resetting one limit writes its default back and shows it.
    bench.ok(&["limits", "reset", "pl1"]);
    assert_eq!(bench.attr("ppt_pl1_spl"), "85");
    assert_eq!(bench.attr("ppt_pl2_sppt"), "60");
    let shown = bench.ok(&["limits", "get"]);
    assert!(shown.contains("60 W"), "{shown}");
    assert!(!shown.contains("45 W"), "{shown}");
    let pl1 = shown
        .lines()
        .find(|l| l.starts_with("ppt_pl1_spl"))
        .unwrap();
    assert!(pl1.contains("85 W") && pl1.contains("default"), "{pl1}");
    assert!(!pl1.contains("custom"), "{pl1}");

    // Resetting everything: every limit reads its default again, and the
    // values in force are shown rather than a placeholder.
    bench.ok(&["limits", "reset"]);
    for (name, default) in [
        ("ppt_pl1_spl", "85"),
        ("ppt_pl2_sppt", "110"),
        ("nv_tgp", "90"),
        ("nv_dynamic_boost", "20"),
        ("nv_temp_target", "87"),
    ] {
        assert_eq!(bench.attr(name), default, "{name}");
    }
    let shown = bench.ok(&["limits", "get"]);
    assert!(!shown.contains("custom"), "{shown}");
    assert!(!shown.contains("firmware default"), "{shown}");
    assert!(
        shown.contains("110 W") && shown.contains("87 °C"),
        "{shown}"
    );
    assert_eq!(shown.matches("default").count(), 5, "{shown}");

    // A value in force that neither the mode nor the default explains is
    // shown as it is, with the default next to it.
    bench
        .machine
        .set(&format!("{ARMOURY_DIR}/ppt_pl2_sppt/current_value"), "70");
    let shown = bench.ok(&["limits", "get"]);
    let pl2 = shown
        .lines()
        .find(|l| l.starts_with("ppt_pl2_sppt"))
        .unwrap();
    assert!(
        pl2.contains("70 W") && pl2.contains("default 110 W"),
        "{pl2}"
    );
    let (code, _) = bench.fail(&["limits", "get", "--mode", "Nope"]);
    assert_eq!(code, 2);
}

#[test]
fn fan_commands() {
    let bench = Bench::new();
    bench.ok(&["fan", "set", "--fan", "cpu", "--curve", GOOD_CURVE]);
    assert_eq!(bench.get(&format!("{CURVES}/pwm1_enable")), "1");
    assert_eq!(bench.get(&format!("{CURVES}/pwm1_auto_point8_temp")), "100");
    assert_eq!(bench.get(&format!("{CURVES}/pwm1_auto_point8_pwm")), "255");
    assert_eq!(bench.get(&format!("{CURVES}/pwm1_auto_point6_pwm")), "141");

    let shown = bench.ok(&["fan", "show"]);
    assert!(
        shown.contains(&format!("custom curve (active): {GOOD_CURVE}")),
        "{shown}"
    );
    assert!(shown.contains("gpu fan"), "{shown}");

    // Raw PWM input is converted, not misread as percent.
    bench.ok(&[
        "fan",
        "set",
        "--fan",
        "gpu",
        "--pwm",
        "--curve",
        "30:0,40:13,50:26,60:51,70:90,80:141,90:166,100:255",
    ]);
    assert_eq!(bench.get(&format!("{CURVES}/pwm2_enable")), "1");
    assert_eq!(bench.get(&format!("{CURVES}/pwm2_auto_point8_pwm")), "255");
    assert!(bench.ok(&["fan", "show"]).contains(GOOD_CURVE));

    // The overheating guard.
    let lazy = "30:0,40:0,50:0,60:5,70:10,80:15,90:20,100:30";
    let (code, err) = bench.fail(&["fan", "set", "--fan", "cpu", "--curve", lazy]);
    assert_eq!(code, 1);
    assert!(err.contains("85") && err.contains("--force"), "{err}");
    assert_eq!(bench.get(&format!("{CURVES}/pwm1_auto_point8_pwm")), "255");
    bench.ok(&["fan", "set", "--fan", "cpu", "--curve", lazy, "--force"]);
    assert_eq!(bench.get(&format!("{CURVES}/pwm1_auto_point8_pwm")), "77");

    // Malformed curves never reach the daemon.
    for bad in [
        "30:0,40:10",
        "30:0,40:10,50:20,60:35,70:50,80:70,90:85,100:255",
        "30:0,30:10,50:20,60:35,70:50,80:70,90:85,100:100",
        "30:0,40:10,50:20,60:35,70:50,80:70,90:85,100:60",
        "banana",
    ] {
        let (code, err) = bench.fail(&["fan", "set", "--fan", "cpu", "--curve", bad]);
        assert_eq!(code, 2, "{bad}: {err}");
    }

    bench.ok(&["fan", "reset", "--fan", "cpu"]);
    assert_ne!(bench.get(&format!("{CURVES}/pwm1_enable")), "1");
    assert_eq!(
        bench.get(&format!("{CURVES}/pwm2_enable")),
        "1",
        "gpu curve kept"
    );
    bench.ok(&["fan", "reset"]);
    assert!(!bench.ok(&["fan", "show"]).contains("custom"));

    let default = bench.ok(&["fan", "default", "--fan", "cpu"]);
    assert_eq!(
        default.trim(),
        "0:2,50:10,55:16,60:24,65:34,70:45,75:56,80:68"
    );
}

#[test]
fn gpu_commands() {
    let bench = Bench::new();
    let shown = bench.ok(&["gpu", "get"]);
    assert!(shown.contains("Standard"), "{shown}");
    assert!(shown.contains("0000:01:00.0 suspended"), "{shown}");

    bench
        .machine
        .add_process(812, "Hyprland", &["/dev/dri/card0", "/dev/nvidia0"]);
    let (code, err) = bench.fail(&["gpu", "set", "eco"]);
    assert_eq!(code, 1);
    assert!(err.contains("Hyprland (pid 812)"), "{err}");
    assert!(err.contains("--force"), "{err}");
    assert_eq!(bench.attr("dgpu_disable"), "0");
    let shown = bench.ok(&["gpu", "get"]);
    assert!(
        shown.contains("Eco selected, currently Standard"),
        "{shown}"
    );
    assert!(shown.contains("in use by Hyprland (pid 812)"), "{shown}");

    bench.ok(&["gpu", "set", "eco", "--force"]);
    assert_eq!(bench.attr("dgpu_disable"), "1");
    let shown = bench.ok(&["gpu", "get"]);
    assert!(
        shown.contains("Eco") && shown.contains("powered off"),
        "{shown}"
    );

    bench.ok(&["gpu", "set", "standard"]);
    assert_eq!(bench.attr("dgpu_disable"), "0");

    let out = bench.ok(&["gpu", "set", "ultimate"]);
    assert!(out.contains("Reboot required"), "{out}");
    assert_eq!(bench.attr("gpu_mux_mode"), "0");
    let shown = bench.ok(&["gpu", "get"]);
    assert!(shown.contains("required to switch to Ultimate"), "{shown}");
    assert!(bench.ok(&["status"]).contains("Reboot required"));
}

#[test]
fn lighting_zones() {
    let bench = Bench::new();
    let shown = bench.ok(&["lighting", "zones"]);
    assert!(shown.contains("Nothing has been set yet"), "{shown}");
    for zone in ["keyboard", "logo", "lightbar", "lid", "rear-glow"] {
        assert!(shown.contains(zone), "{shown}");
    }

    // The lightbar off in every power state.
    let out = bench.ok(&["lighting", "zones", "lightbar", "off"]);
    assert!(out.contains("Lighting zones updated"), "{out}");
    let reports = bench.machine.aura_reports();
    // Handshake first, then the single power-state report.
    assert_eq!(reports.len(), 4);
    assert_eq!(
        &reports[3][..7],
        &[0x5d, 0xbd, 0x01, 0x0f, 0x00, 0x03, 0x03]
    );
    assert!(reports[3][7..].iter().all(|b| *b == 0));

    // One power state of one zone; the rest is kept.
    bench.machine.clear_aura_log();
    bench.ok(&["lighting", "zones", "lightbar", "--awake", "on"]);
    let reports = bench.machine.aura_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(
        &reports[0][..7],
        &[0x5d, 0xbd, 0x01, 0x0f, 0x04, 0x03, 0x03]
    );

    // Everything on except when shut down.
    bench.machine.clear_aura_log();
    bench.ok(&["lighting", "zones", "all", "on", "--shutdown", "off"]);
    let reports = bench.machine.aura_reports();
    assert_eq!(
        &reports[0][..7],
        &[0x5d, 0xbd, 0x01, 0x3f, 0x0e, 0x07, 0x07]
    );

    let shown = bench.ok(&["lighting", "zones"]);
    assert!(!shown.contains("Nothing has been set yet"), "{shown}");
    let lightbar = shown.lines().find(|l| l.starts_with("lightbar")).unwrap();
    assert_eq!(
        lightbar.split_whitespace().collect::<Vec<_>>(),
        ["lightbar", "on", "on", "on", "off"]
    );
    let saved =
        std::fs::read_to_string(bench.dir.path().join("etc/asus-helper/config.toml")).unwrap();
    assert!(saved.contains("[keyboard.zones.lightbar]"), "{saved}");

    let (code, err) = bench.fail(&["lighting", "zones", "lightbar"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("say what to change"), "{err}");
    let (code, _) = bench.fail(&["lighting", "zones", "tail-lights", "on"]);
    assert_eq!(code, 2);
}

#[test]
fn battery_keyboard_and_switches() {
    let bench = Bench::new();
    bench.ok(&["battery", "limit", "80"]);
    assert_eq!(bench.get(THRESHOLD), "80");
    assert!(bench.ok(&["battery", "get"]).contains("charge limit 80 %"));
    let (code, err) = bench.fail(&["battery", "limit", "5"]);
    assert_eq!(code, 1);
    assert!(err.contains("20"), "{err}");
    bench.ok(&["battery", "full-charge"]);
    assert_eq!(bench.get(THRESHOLD), "100");
    assert!(bench
        .ok(&["battery", "get"])
        .contains("back to 80 % after unplugging"));
    bench.ok(&["battery", "full-charge", "--off"]);
    assert_eq!(bench.get(THRESHOLD), "80");

    bench.ok(&["kbd", "brightness", "1"]);
    assert_eq!(bench.get(&format!("{KBD}/brightness")), "1");
    let (code, _) = bench.fail(&["kbd", "brightness", "9"]);
    assert_eq!(code, 1);

    // This keyboard has a USB lighting controller: the effect goes there as
    // handshake (first time), effect, set, apply; the WMI file stays unused.
    bench.ok(&["kbd", "rgb", "--mode", "static", "--color", "ff0000"]);
    let reports = bench.machine.aura_reports();
    assert_eq!(reports.len(), 6, "{:?}", bench.machine.aura_log());
    assert!(reports.iter().all(|r| r.len() == 128));
    assert_eq!(&reports[0][..2], &[0x5d, 0xb9]);
    assert_eq!(&reports[1][..15], b"]ASUS Tech.Inc.");
    assert_eq!(&reports[2][..6], &[0x5d, 0x05, 0x20, 0x31, 0x00, 0x08]);
    assert_eq!(
        &reports[3][..9],
        &[0x5d, 0xb3, 0x00, 0x00, 0xff, 0x00, 0x00, 0xeb, 0x00]
    );
    assert_eq!(&reports[4][..2], &[0x5d, 0xb5]);
    assert_eq!(&reports[5][..2], &[0x5d, 0xb4]);
    assert_eq!(bench.get(&format!("{KBD}/kbd_rgb_mode")), "");

    // Unspecified parts keep their previous value.
    bench.machine.clear_aura_log();
    bench.ok(&["kbd", "rgb", "--color", "ff8000"]);
    bench.ok(&[
        "kbd", "rgb", "--mode", "breathe", "--speed", "fast", "--save",
    ]);
    let reports = bench.machine.aura_reports();
    assert_eq!(reports.len(), 6, "two effects, no second handshake");
    assert_eq!(
        &reports[0][..8],
        &[0x5d, 0xb3, 0x00, 0x00, 0xff, 0x80, 0x00, 0xeb]
    );
    assert_eq!(
        &reports[3][..8],
        &[0x5d, 0xb3, 0x00, 0x01, 0xff, 0x80, 0x00, 0xf5]
    );
    // Power states go to the USB controller too: keyboard on while awake
    // and asleep (bits 3 and 5 of the first flag byte), the other zones at
    // their defaults.
    bench.machine.clear_aura_log();
    bench.ok(&["kbd", "state", "--sleep", "on", "--boot", "off"]);
    assert_eq!(bench.get(&format!("{KBD}/kbd_rgb_state")), "");
    let reports = bench.machine.aura_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(
        &reports[0][..7],
        &[0x5d, 0xbd, 0x01, 0x2d, 0x06, 0x03, 0x03]
    );
    let status = bench.ok(&["status"]);
    assert!(status.contains("Breathe #ff8000"), "{status}");
    assert!(
        status.contains("lighting over USB, 0b05:19b6 on hidraw0"),
        "{status}"
    );

    bench.ok(&["overdrive", "off"]);
    assert_eq!(bench.attr("panel_overdrive"), "0");
    assert!(bench.ok(&["status"]).contains("Panel overdrive: off"));
    bench.ok(&["overdrive", "on"]);
    assert_eq!(bench.attr("panel_overdrive"), "1");
    bench.ok(&["boot-sound", "off"]);
    assert_eq!(bench.attr("boot_sound"), "0");
}

#[test]
fn settings_survive_in_the_config_file() {
    let bench = Bench::new();
    bench.ok(&["mode", "set", "Turbo"]);
    bench.ok(&["limits", "set", "--pl2", "70"]);
    bench.ok(&["fan", "set", "--fan", "cpu", "--curve", GOOD_CURVE]);
    bench.ok(&["battery", "limit", "60"]);
    let config =
        std::fs::read_to_string(bench.dir.path().join("etc/asus-helper/config.toml")).unwrap();
    for needle in [
        "active_mode = \"Turbo\"",
        "battery_limit = 60",
        "ppt_pl2_sppt = 70",
        "cpu_curve",
    ] {
        assert!(config.contains(needle), "missing {needle:?} in:\n{config}");
    }
}

#[test]
fn watch_streams_json_lines() {
    use std::io::{BufRead, BufReader};
    let bench = Bench::new();
    let mut child = bench
        .command()
        .args(["watch", "--sensors"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next =
        || -> serde_json::Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };

    let first = next();
    assert_eq!(first["type"], "status");
    assert_eq!(first["status"]["mode"]["active"], "Balanced");

    bench.ok(&["mode", "set", "Silent"]);
    let mut saw_sensors = false;
    let mut saw_change = false;
    for _ in 0..200 {
        let msg = next();
        match msg["type"].as_str() {
            Some("sensors") => saw_sensors = true,
            Some("status") if msg["status"]["mode"]["active"] == "Silent" => saw_change = true,
            _ => {}
        }
        if saw_sensors && saw_change {
            break;
        }
    }
    assert!(saw_sensors && saw_change);
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn an_unreachable_daemon_is_reported_clearly() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("nobody-home.sock");
    let out = Command::new(env!("CARGO_BIN_EXE_asus-helper"))
        .args(["--socket", socket.to_str().unwrap(), "status"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("cannot reach the asus-helper daemon"), "{err}");
    assert!(err.contains("asus-helperd"), "{err}");
    assert!(out.stdout.is_empty());
}

#[test]
fn report_describes_the_machine_without_the_daemon() {
    let bench = Bench::model(FakeModel::StrixScar);
    let root = bench.dir.path();
    let run = |socket: &std::path::Path| {
        let out = Command::new(env!("CARGO_BIN_EXE_asus-helper"))
            .env("ASUS_HELPER_SOCKET", socket)
            .env("ASUS_HELPER_SYSFS_ROOT", root)
            .arg("report")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };

    let text = run(&bench.socket);
    assert!(
        text.starts_with("## asus-helper hardware report\n"),
        "{text}"
    );
    assert!(text.contains("| Board | G834JY |"), "{text}");
    assert!(
        text.contains("- Custom fan curves: cpu, gpu, mid"),
        "{text}"
    );
    assert!(text.contains("- asus-helperd: running, version "), "{text}");
    assert!(!text.contains("S3CRET"), "{text}");

    // Without a daemon the report is the same, minus the last line.
    let offline = run(&root.join("nobody-listens.sock"));
    assert!(
        offline.contains("- asus-helperd: not reachable"),
        "{offline}"
    );
    assert_eq!(offline.lines().count(), text.lines().count(), "{offline}");
}
