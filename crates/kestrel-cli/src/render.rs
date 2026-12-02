//! Plain-text rendering of daemon state for the terminal.

use std::fmt::Write as _;

use kestrel_core::config::ModeConfig;
use kestrel_core::fan::Fan;
use kestrel_core::ipc::{GpuStatus, LimitInfo, Sensors, Status};

const LABEL_WIDTH: usize = 10;

fn row(out: &mut String, label: &str, text: impl AsRef<str>) {
    let _ = writeln!(out, "{label:<LABEL_WIDTH$}{}", text.as_ref());
}

fn on_off(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}

fn temp(value: Option<f32>) -> String {
    value.map_or_else(|| "n/a".into(), |t| format!("{t:.0} °C"))
}

fn rpm(value: Option<u32>) -> String {
    value.map_or_else(|| "n/a".into(), |r| format!("{r} rpm"))
}

/// The mode named `name`, or the active one.
pub fn find_mode<'a>(status: &'a Status, name: Option<&str>) -> Option<&'a ModeConfig> {
    match name {
        Some(name) => status
            .mode
            .modes
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name)),
        None => status.active_mode(),
    }
}

pub fn mode_line(status: &Status) -> String {
    let mut line = status.mode.active.clone();
    match status.mode.profile {
        Some(profile) => {
            let _ = write!(line, "  (firmware profile: {profile})");
        }
        None if status.mode.profiles.is_empty() => {
            line.push_str("  (performance profiles are not supported here)")
        }
        None => {}
    }
    line
}

pub fn modes(status: &Status) -> String {
    let mut out = String::new();
    for mode in &status.mode.modes {
        let active = mode.name == status.mode.active;
        let mut notes = Vec::new();
        if !mode.limits.is_empty() {
            notes.push(format!("{} custom limit(s)", mode.limits.len()));
        }
        for fan in Fan::ALL {
            if mode.curve(fan).is_some() {
                notes.push(format!("{fan} fan curve"));
            }
        }
        let _ = writeln!(
            out,
            "{} {:<16} {:<12} {}",
            if active { "*" } else { " " },
            mode.name,
            mode.base.to_string(),
            notes.join(", ")
        );
    }
    let auto = &status.mode.auto;
    if auto.enabled {
        let _ = writeln!(
            out,
            "auto-switch: {} on AC, {} on battery",
            auto.on_ac.as_deref().unwrap_or("unchanged"),
            auto.on_battery.as_deref().unwrap_or("unchanged")
        );
    }
    out
}

/// GPU state as (label, text) rows.
fn gpu_rows(gpu: &GpuStatus) -> Vec<(&'static str, String)> {
    let effective = gpu.effective.map_or("unknown", |m| m.label());
    let mode = match gpu.mode {
        Some(selected) if Some(selected) != gpu.effective => {
            format!("{} selected, currently {effective}", selected.label())
        }
        Some(_) => effective.to_string(),
        None => format!("{effective} (not managed by Kestrel)"),
    };
    let mut rows = vec![("Mode", mode)];
    rows.push((
        "dGPU",
        match &gpu.dgpu {
            Some(dgpu) => format!(
                "{} {}",
                dgpu.pci,
                dgpu.runtime_status.as_deref().unwrap_or("unknown")
            ),
            None => "powered off".to_string(),
        },
    ));
    if gpu.pending_reboot {
        let target = gpu.after_reboot.map_or("the new mode", |m| m.label());
        rows.push(("Reboot", format!("required to switch to {target}")));
    }
    if let Some(message) = &gpu.message {
        rows.push(("Note", message.clone()));
    }
    for holder in &gpu.holders {
        rows.push(("", format!("in use by {holder}")));
    }
    rows
}

pub fn gpu(gpu: &GpuStatus) -> String {
    if !gpu.supported() {
        return "GPU switching is not supported on this machine\n".into();
    }
    let mut out = String::new();
    for (label, text) in gpu_rows(gpu) {
        row(&mut out, label, text);
    }
    out
}

fn limit_value(limit: &LimitInfo, mode: Option<&ModeConfig>, active: bool) -> (String, Vec<String>) {
    let custom = mode.and_then(|m| m.limits.get(&limit.name)).copied();
    let value = custom.map_or_else(
        || "firmware default".to_string(),
        |v| format!("{v} {}", limit.unit),
    );
    let mut notes = vec![format!("{}..{}", limit.min, limit.max)];
    if custom.is_some() {
        notes.push("custom".into());
    }
    // Say so when the hardware is not (yet) running the configured value.
    if active && custom.is_some() && limit.applied != custom {
        notes.push(match limit.applied {
            Some(v) => format!("{v} {} in force", limit.unit),
            None => "not in force".into(),
        });
    }
    if !limit.adjustable {
        notes.push("fixed in the current power state".into());
    }
    (value, notes)
}

fn limit_line(limit: &LimitInfo, mode: Option<&ModeConfig>, active: bool) -> String {
    let (value, notes) = limit_value(limit, mode, active);
    format!(
        "{:<18} {:<26} {:>16}  ({})",
        limit.name,
        limit.label,
        value,
        notes.join(", ")
    )
}

/// Power limits of `mode` (the active one when `None`).
pub fn limits(status: &Status, mode: Option<&str>) -> String {
    let mut out = String::new();
    if status.limits.is_empty() {
        return "This machine exposes no adjustable power limits\n".into();
    }
    let shown = find_mode(status, mode);
    let active = shown.is_none_or(|m| m.name == status.mode.active);
    for limit in &status.limits {
        let _ = writeln!(out, "{}", limit_line(limit, shown, active));
    }
    out
}

/// Fan state and curves of `mode` (the active one when `None`).
pub fn fans(status: &Status, mode: Option<&str>) -> String {
    let mut out = String::new();
    if status.fans.is_empty() {
        return "No fans found\n".into();
    }
    let shown = find_mode(status, mode);
    let active = shown.is_none_or(|m| m.name == status.mode.active);
    for fan in &status.fans {
        let _ = writeln!(out, "{} fan: {}", fan.fan, rpm(fan.rpm));
        if !fan.curve_supported {
            let _ = writeln!(out, "  custom curves are not supported");
            continue;
        }
        match shown.and_then(|m| m.curve(fan.fan)) {
            Some(curve) => {
                let state = match (active, fan.curve_enabled) {
                    (true, true) => "custom curve (active)",
                    (true, false) => "custom curve (NOT active)",
                    (false, _) => "custom curve",
                };
                let _ = writeln!(out, "  {state}: {curve}");
            }
            None => {
                let _ = writeln!(out, "  firmware curve");
            }
        }
    }
    out
}

pub fn battery(status: &Status) -> String {
    let Some(battery) = &status.battery else {
        return "No battery found\n".into();
    };
    let mut parts = Vec::new();
    if let Some(percent) = battery.percent {
        parts.push(format!("{percent} %"));
    }
    parts.push(battery.state.clone());
    if let Some(power) = battery.power_w.filter(|p| p.abs() >= 0.05) {
        parts.push(format!("{power:+.1} W"));
    }
    if battery.full_charge {
        parts.push("charging to 100 % once".into());
    }
    match (battery.limit_supported, battery.limit) {
        (true, Some(limit)) => parts.push(format!("charge limit {limit} %")),
        (false, _) => parts.push("charge limit not supported".into()),
        _ => {}
    }
    if let (Some(configured), true) = (battery.configured_limit, battery.full_charge) {
        parts.push(format!("back to {configured} % after unplugging"));
    }
    format!("{}\n", parts.join(", "))
}

pub fn sensors(sensors: &Sensors, has_gpu: bool) -> Vec<String> {
    let mut lines = vec![format!(
        "CPU {}, fan {}",
        temp(sensors.cpu_temp),
        rpm(sensors.cpu_fan_rpm)
    )];
    if has_gpu || sensors.gpu_fan_rpm.is_some() {
        let mut gpu = if sensors.gpu_active {
            let mut parts = vec![temp(sensors.gpu_temp)];
            if let Some(power) = sensors.gpu_power_w {
                parts.push(format!("{power:.1} W"));
            }
            if let Some(util) = sensors.gpu_util {
                parts.push(format!("{util:.0} %"));
            }
            format!("GPU {}", parts.join(", "))
        } else {
            "GPU asleep".to_string()
        };
        let _ = write!(gpu, ", fan {}", rpm(sensors.gpu_fan_rpm));
        lines.push(gpu);
    }
    lines
}

/// The `kestrel status` overview.
pub fn status(status: &Status) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Kestrel {}{}",
        status.version,
        status
            .model
            .as_ref()
            .map(|m| format!(" on {m}"))
            .unwrap_or_default()
    );
    out.push('\n');

    row(&mut out, "Mode", mode_line(status));
    let auto = &status.mode.auto;
    if auto.enabled {
        row(
            &mut out,
            "",
            format!(
                "auto-switch: {} on AC, {} on battery",
                auto.on_ac.as_deref().unwrap_or("unchanged"),
                auto.on_battery.as_deref().unwrap_or("unchanged")
            ),
        );
    }

    if status.gpu.supported() {
        // The pending reboot is listed under the notices below.
        let rows = gpu_rows(&status.gpu)
            .into_iter()
            .filter(|(label, _)| *label != "Reboot");
        for (i, (label, text)) in rows.enumerate() {
            let text = if label == "dGPU" {
                format!("dGPU {text}")
            } else {
                text
            };
            row(&mut out, if i == 0 { "GPU" } else { "" }, text);
        }
    }

    for (i, line) in sensors(&status.sensors, status.gpu.supported())
        .into_iter()
        .enumerate()
    {
        row(&mut out, if i == 0 { "Sensors" } else { "" }, line);
    }

    if status.battery.is_some() {
        row(&mut out, "Battery", battery(status).trim_end());
    }

    let active = status.active_mode();
    for (i, limit) in status.limits.iter().enumerate() {
        let (value, notes) = limit_value(limit, active, true);
        row(
            &mut out,
            if i == 0 { "Limits" } else { "" },
            format!("{:<26} {:>16}  ({})", limit.label, value, notes.join(", ")),
        );
    }

    for (i, fan) in status.fans.iter().filter(|f| f.curve_supported).enumerate() {
        let text = match active.and_then(|m| m.curve(fan.fan)) {
            Some(curve) if fan.curve_enabled => format!("{} custom {curve}", fan.fan),
            Some(curve) => format!("{} custom {curve} (NOT active)", fan.fan),
            None => format!("{} firmware curve", fan.fan),
        };
        row(&mut out, if i == 0 { "Fans" } else { "" }, text);
    }

    if let Some(kbd) = &status.keyboard {
        let mut text = match kbd.brightness {
            Some(level) => format!("brightness {level}/{}", kbd.max_brightness),
            None => "brightness n/a".into(),
        };
        if let Some(rgb) = &kbd.rgb {
            let _ = write!(text, ", {} {}", rgb.mode.label(), rgb.color);
        }
        row(&mut out, "Keyboard", text);
    }

    for (i, toggle) in status.toggles.iter().enumerate() {
        let value = match toggle.value {
            Some(v) if toggle.values == [0, 1] => on_off(v != 0).to_string(),
            Some(v) => v.to_string(),
            None => "n/a".into(),
        };
        row(
            &mut out,
            if i == 0 { "Switches" } else { "" },
            format!("{}: {value}", toggle.label),
        );
    }

    for (i, notice) in status.notices.iter().enumerate() {
        row(&mut out, if i == 0 { "Notices" } else { "" }, notice);
    }
    out
}
