// SPDX-License-Identifier: GPL-3.0-or-later

//! Plain-text rendering of daemon state for the terminal.

use std::fmt::Write as _;

use asus_helper_core::config::ModeConfig;
use asus_helper_core::fan::Fan;
use asus_helper_core::ipc::{GpuStatus, KeyboardStatus, LimitInfo, Sensors, Status};
use asus_helper_core::keyboard::{LightZone, RgbBackend};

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

fn rpm(value: Option<u32>) -> String {
    value.map_or_else(|| "n/a".into(), |r| format!("{r} rpm"))
}

fn temp(value: Option<f32>) -> String {
    value.map_or_else(|| "n/a".into(), |t| format!("{t:.0} °C"))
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
        None => format!("{effective} (not managed by asus-helper)"),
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
    for holder in asus_helper_core::gpu::shown_holders(&gpu.holders) {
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

/// `asus-helper gpu clocks get`.
pub fn gpu_clocks(status: &Status, mode: Option<&str>) -> String {
    let Some(clocks) = &status.gpu.clocks else {
        return "GPU clock tuning is not available (needs an NVIDIA GPU and its driver)\n".into();
    };
    let mut out = String::new();
    let mode = find_mode(status, mode);
    let name = mode.map_or("?", |m| m.name.as_str());
    let wanted = mode.map(|m| m.gpu_clocks).unwrap_or_default();
    row(&mut out, "Mode", name);
    row(&mut out, "Settings", wanted.to_string());
    let active = mode.is_some_and(|m| m.name == status.mode.active);
    let state = if !clocks.dgpu_present {
        "dGPU off (Eco): applied when it is on".to_string()
    } else if !clocks.dgpu_awake {
        "dGPU asleep: applied when it wakes".to_string()
    } else if active {
        match clocks.applied {
            Some(a) if a == wanted.normalized() => "in force".to_string(),
            Some(a) => format!("in force: {a}"),
            None => "not applied yet".to_string(),
        }
    } else {
        "not the active mode".to_string()
    };
    row(&mut out, "State", state);
    if let Some(r) = clocks.ranges {
        row(
            &mut out,
            "Ranges",
            format!(
                "core {:+}..{:+} MHz, memory {:+}..{:+} MHz, cap {}..{} MHz",
                r.core_offset.0,
                r.core_offset.1,
                r.mem_offset.0,
                r.mem_offset.1,
                r.max_clock.0,
                r.max_clock.1
            ),
        );
    }
    if let Some(m) = &clocks.message {
        row(&mut out, "Problem", m);
    }
    out
}

/// Value and remarks for one limit. For the active mode the value is what
/// the kernel reports as being in force; for another mode it is what that
/// mode would set.
fn limit_value(
    limit: &LimitInfo,
    mode: Option<&ModeConfig>,
    active: bool,
) -> (String, Vec<String>) {
    let custom = mode.and_then(|m| m.limits.get(&limit.name)).copied();
    let with_unit = |v: i64| format!("{v} {}", limit.unit).trim_end().to_string();
    if !limit.adjustable {
        // The range has collapsed, and the number the kernel remembers for
        // this power source says nothing about what is in force.
        let mut notes = vec!["fixed in the current power state".to_string()];
        return match custom {
            Some(wanted) => {
                notes.push("custom value waits".into());
                (with_unit(wanted), notes)
            }
            None => ("-".to_string(), notes),
        };
    }
    let mut notes = vec![format!("{}..{}", limit.min, limit.max)];

    let in_force = if active { limit.current } else { None };
    let value = match (in_force, custom) {
        (Some(now), Some(wanted)) => {
            notes.push(if now == wanted {
                "custom".to_string()
            } else {
                // Clamped to the current range, or the write failed.
                format!("custom {} not in force", with_unit(wanted))
            });
            with_unit(now)
        }
        (Some(now), None) => {
            match limit.default {
                Some(default) if default == now => notes.push("default".into()),
                Some(default) => notes.push(format!("default {}", with_unit(default))),
                None => {}
            }
            with_unit(now)
        }
        (None, Some(wanted)) => {
            notes.push("custom".into());
            with_unit(wanted)
        }
        (None, None) => match limit.default {
            Some(default) => {
                notes.push("default".into());
                with_unit(default)
            }
            None => "firmware default".to_string(),
        },
    };
    (value, notes)
}

fn limit_line(limit: &LimitInfo, mode: Option<&ModeConfig>, active: bool) -> String {
    let (value, notes) = limit_value(limit, mode, active);
    format!(
        "{:<18} {:<28} {:>16}  ({})",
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

/// In which power states each lighting zone is on.
pub fn lighting_zones(keyboard: Option<&KeyboardStatus>) -> String {
    let Some(keyboard) = keyboard.filter(|k| k.rgb_state_supported) else {
        return "This machine has no lighting that can be switched per power state\n".into();
    };
    let mut out = String::new();
    let zones = keyboard.zones.unwrap_or_default();
    out.push_str("Zone       Boot  Awake  Sleep  Shutdown\n");
    for zone in LightZone::ALL {
        if zone != LightZone::Keyboard && !keyboard.zones_supported {
            continue;
        }
        let states = zones.get(zone);
        let _ = writeln!(
            out,
            "{:<10} {:<5} {:<6} {:<6} {}",
            zone.as_str(),
            on_off(states.boot),
            on_off(states.awake),
            on_off(states.sleep),
            on_off(states.shutdown)
        );
    }
    if keyboard.zones.is_none() {
        out.push_str(
            "\nNothing has been set yet: the lighting controller keeps what it was last told,\n\
             and the values above are what a first change starts from.\n",
        );
    }
    if keyboard.zones_supported {
        out.push_str("\nZones this model does not have are ignored by its lighting controller.\n");
    }
    out
}

pub fn sensors(sensors: &Sensors, has_gpu: bool) -> Vec<String> {
    // Fans a machine does not report are left out rather than shown as n/a.
    let with_fan = |mut line: String, fan: Option<u32>| {
        if let Some(fan) = fan {
            let _ = write!(line, ", fan {fan} rpm");
        }
        line
    };
    let mut lines = vec![with_fan(
        format!("CPU {}", temp(sensors.cpu_temp)),
        sensors.cpu_fan_rpm,
    )];
    if has_gpu {
        let gpu = if sensors.gpu_active {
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
        lines.push(with_fan(gpu, sensors.gpu_fan_rpm));
    } else if let Some(fan) = sensors.gpu_fan_rpm {
        lines.push(format!("Second fan {fan} rpm"));
    }
    if let Some(fan) = sensors.mid_fan_rpm {
        lines.push(format!("Mid fan {fan} rpm"));
    }
    lines
}

/// The `asus-helper status` overview.
pub fn status(status: &Status) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "asus-helper {}{}",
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
            format!("{:<28} {:>16}  ({})", limit.label, value, notes.join(", ")),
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
        match (kbd.rgb_backend, &kbd.rgb_device) {
            (Some(RgbBackend::Usb), Some(device)) => {
                let _ = write!(text, " (lighting over USB, {device})");
            }
            (Some(RgbBackend::Usb), None) => text.push_str(" (lighting over USB)"),
            (Some(RgbBackend::Wmi), _) => text.push_str(" (lighting over WMI)"),
            (None, _) => {}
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

    for (i, accessory) in status.accessories.iter().enumerate() {
        row(
            &mut out,
            if i == 0 { "Other" } else { "" },
            accessory.to_string(),
        );
    }

    for (i, notice) in status.notices.iter().enumerate() {
        row(&mut out, if i == 0 { "Notices" } else { "" }, notice);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use asus_helper_core::profile::Profile;

    fn limit(current: Option<i64>, adjustable: bool) -> LimitInfo {
        LimitInfo {
            name: "ppt_pl1_spl".into(),
            label: "CPU sustained".into(),
            unit: "W".into(),
            min: if adjustable { 30 } else { 0 },
            max: if adjustable { 85 } else { 0 },
            step: 1,
            default: Some(85),
            current,
            applied: None,
            adjustable,
        }
    }

    fn mode(custom: Option<i64>) -> ModeConfig {
        let mut mode = ModeConfig::new("Balanced", Profile::Balanced);
        if let Some(value) = custom {
            mode.limits.insert("ppt_pl1_spl".into(), value);
        }
        mode
    }

    fn shown(limit: &LimitInfo, custom: Option<i64>, active: bool) -> (String, String) {
        let (value, notes) = limit_value(limit, Some(&mode(custom)), active);
        (value, notes.join(", "))
    }

    #[test]
    fn the_active_mode_shows_what_the_kernel_reports() {
        let at = |current| limit(Some(current), true);
        assert_eq!(
            shown(&at(85), None, true),
            ("85 W".into(), "30..85, default".into())
        );
        assert_eq!(
            shown(&at(40), None, true),
            ("40 W".into(), "30..85, default 85 W".into())
        );
        assert_eq!(
            shown(&at(40), Some(40), true),
            ("40 W".into(), "30..85, custom".into())
        );
        assert_eq!(
            shown(&at(85), Some(40), true),
            ("85 W".into(), "30..85, custom 40 W not in force".into())
        );
    }

    #[test]
    fn other_modes_show_what_they_would_set() {
        let now = limit(Some(40), true);
        assert_eq!(
            shown(&now, Some(60), false),
            ("60 W".into(), "30..85, custom".into())
        );
        assert_eq!(
            shown(&now, None, false),
            ("85 W".into(), "30..85, default".into())
        );
    }

    #[test]
    fn a_collapsed_range_hides_the_remembered_number() {
        let fixed = limit(Some(0), false);
        assert_eq!(
            shown(&fixed, None, true),
            ("-".into(), "fixed in the current power state".into())
        );
        assert_eq!(
            shown(&fixed, Some(60), true),
            (
                "60 W".into(),
                "fixed in the current power state, custom value waits".into()
            )
        );
    }
}
