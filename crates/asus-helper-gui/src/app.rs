//! The control panel window.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use asus_helper_core::fan::{Fan, FanCurve, SAFETY_MIN_PERCENT, SAFETY_TEMP_C};
use asus_helper_core::gpu::GpuMode;
use asus_helper_core::ipc::{Request, Sensors, Status, ToggleInfo};
use asus_helper_core::keyboard::{Color, KbdRgb, RgbBackend, RgbMode, RgbSpeed};
use asus_helper_core::profile::Profile;
use eframe::egui::{
    self, vec2, Align, Button, Color32, ComboBox, Frame, Layout, Margin, Response, RichText,
    ScrollArea, Slider, Stroke, TextEdit, Ui, Vec2,
};

use crate::curve::{self, CurveEditor, CurveView};
use crate::link::{Link, NoticeKind, Snapshot};
use crate::{icon, theme};

/// How long an informational message stays in the footer.
const INFO_NOTICE_TIME: Duration = Duration::from_secs(6);
/// Local edits win over incoming state for this long after the last change.
const EDIT_HOLD: Duration = Duration::from_millis(600);

/// Width of the label column in the power limit rows.
const LIMIT_LABEL_WIDTH: f32 = 196.0;

const KEY_RGB: &str = "kbd_rgb";
const KEY_BRIGHTNESS: &str = "kbd_brightness";
const KEY_BATTERY: &str = "battery_limit";

/// A locally edited copy of a value the daemon owns.
struct Draft<T> {
    /// The daemon's value this draft was loaded from.
    base: Option<T>,
    value: Option<T>,
    edited: Option<Instant>,
}

impl<T> Default for Draft<T> {
    fn default() -> Self {
        Self {
            base: None,
            value: None,
            edited: None,
        }
    }
}

impl<T: Clone + PartialEq> Draft<T> {
    /// Adopt the daemon's value when it changed. While `hold` is set (the
    /// user is editing or a request is on its way) the local value stays.
    fn sync(&mut self, server: &T, hold: bool) {
        if self.base.as_ref() == Some(server) {
            return;
        }
        let editing = self.edited.is_some_and(|at| at.elapsed() < EDIT_HOLD);
        if self.base.is_some() && (hold || editing) {
            return;
        }
        self.base = Some(server.clone());
        self.value = Some(server.clone());
    }

    fn touch(&mut self) {
        self.edited = Some(Instant::now());
    }
}

#[derive(Clone, PartialEq)]
struct LimitsKey {
    mode: String,
    custom: BTreeMap<String, i64>,
}

struct LimitEdit {
    custom: bool,
    value: i64,
}

/// Power limit sliders for the active mode.
#[derive(Default)]
struct LimitsDraft {
    base: Option<LimitsKey>,
    edits: BTreeMap<String, LimitEdit>,
}

impl LimitsDraft {
    fn sync(&mut self, status: &Status) {
        let Some(mode) = status.active_mode() else {
            return;
        };
        let key = LimitsKey {
            mode: mode.name.clone(),
            custom: mode.limits.clone(),
        };
        if self.base.as_ref() != Some(&key) {
            self.edits.clear();
            self.base = Some(key);
        }
        let custom = &self.base.as_ref().expect("set above").custom;
        for limit in &status.limits {
            self.edits.entry(limit.name.clone()).or_insert_with(|| {
                let stored = custom.get(&limit.name).copied();
                LimitEdit {
                    custom: stored.is_some(),
                    // A slider starts at the value that is in force now.
                    value: stored
                        .or(limit.current)
                        .or(limit.default)
                        .unwrap_or(limit.max),
                }
            });
        }
    }

    /// Limits the draft wants customised.
    fn custom(&self) -> BTreeMap<String, i64> {
        self.edits
            .iter()
            .filter(|(_, edit)| edit.custom)
            .map(|(name, edit)| (name.clone(), edit.value))
            .collect()
    }

    fn dirty(&self) -> bool {
        self.base
            .as_ref()
            .is_some_and(|base| base.custom != self.custom())
    }

    /// Requests that bring the daemon in line with the draft.
    fn requests(&self) -> Vec<Request> {
        let Some(base) = &self.base else {
            return Vec::new();
        };
        let wanted = self.custom();
        let dropped: Vec<String> = base
            .custom
            .keys()
            .filter(|name| !wanted.contains_key(*name))
            .cloned()
            .collect();
        let mut requests = Vec::new();
        if !dropped.is_empty() {
            requests.push(Request::ResetLimits {
                mode: Some(base.mode.clone()),
                names: dropped,
            });
        }
        if !wanted.is_empty() && wanted != base.custom {
            requests.push(Request::SetLimits {
                mode: Some(base.mode.clone()),
                limits: wanted,
            });
        }
        requests
    }
}

#[derive(Clone, PartialEq)]
struct CurveKey {
    mode: String,
    custom: Option<FanCurve>,
    default: Option<FanCurve>,
}

impl CurveKey {
    /// The curve an untouched editor shows for this state.
    fn shown(&self) -> FanCurve {
        self.custom.or(self.default).unwrap_or_else(curve::template)
    }
}

/// Fan curve editor state for one fan.
struct CurveDraft {
    base: Option<CurveKey>,
    points: FanCurve,
    editor: CurveEditor,
    /// The user accepted a curve that fails the overheating guard.
    allow_unsafe: bool,
}

impl Default for CurveDraft {
    fn default() -> Self {
        Self {
            base: None,
            points: curve::template(),
            editor: CurveEditor::default(),
            allow_unsafe: false,
        }
    }
}

impl CurveDraft {
    fn sync(&mut self, status: &Status, fan: Fan) {
        let (Some(mode), Some(fan_status)) = (status.active_mode(), status.fan(fan)) else {
            return;
        };
        let key = CurveKey {
            mode: mode.name.clone(),
            custom: mode.curve(fan).copied(),
            default: fan_status.default_curve,
        };
        if self.base.as_ref() == Some(&key) {
            return;
        }
        // Learning the firmware default must not throw away an edit in
        // progress; a different mode or a new custom curve replaces it.
        let same_curve = self
            .base
            .as_ref()
            .is_some_and(|b| b.mode == key.mode && b.custom == key.custom);
        if !(same_curve && self.dirty()) {
            self.points = key.shown();
            self.allow_unsafe = false;
        }
        self.base = Some(key);
    }

    fn is_custom(&self) -> bool {
        self.base.as_ref().is_some_and(|b| b.custom.is_some())
    }

    fn dirty(&self) -> bool {
        self.base.as_ref().is_some_and(|b| b.shown() != self.points)
    }
}

struct NewMode {
    name: String,
    base: Profile,
}

/// The two pages of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    /// GPU, battery, keyboard and firmware switches.
    #[default]
    Overview,
    /// Power limits and fan curves of the active mode.
    Tuning,
}

impl std::str::FromStr for Tab {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "overview" | "main" => Ok(Tab::Overview),
            "tuning" | "fans" | "power" => Ok(Tab::Tuning),
            other => Err(format!(
                "unknown tab '{other}' (expected overview or tuning)"
            )),
        }
    }
}

pub struct App {
    link: Link,
    socket: PathBuf,
    limits: LimitsDraft,
    curves: [CurveDraft; 3],
    fan_tab: Fan,
    battery: Draft<u8>,
    rgb: Draft<KbdRgb>,
    brightness: Draft<u8>,
    new_mode: Option<NewMode>,
    tab: Tab,
}

fn slot(fan: Fan) -> usize {
    match fan {
        Fan::Cpu => 0,
        Fan::Gpu => 1,
        Fan::Mid => 2,
    }
}

/// Strip the board suffix the firmware appends ("… GU605CR_GU605CR").
fn short_model(model: &str) -> &str {
    model.split('_').next().unwrap_or(model).trim()
}

fn temp_color(temp: f32) -> Color32 {
    if temp >= 90.0 {
        theme::DANGER
    } else if temp >= 78.0 {
        theme::WARNING
    } else {
        theme::TEXT
    }
}

// ---------------------------------------------------------------------------
// Layout helpers
// ---------------------------------------------------------------------------

fn card(ui: &mut Ui, title: &str, header_right: impl FnOnce(&mut Ui), body: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::CARD_STROKE))
        .corner_radius(8)
        .inner_margin(Margin {
            left: 10,
            right: 10,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).strong().size(14.0));
                ui.with_layout(Layout::right_to_left(Align::Center), header_right);
            });
            ui.add_space(2.0);
            body(ui);
        });
    ui.add_space(2.0);
}

/// What a limit the mode does not customise is currently set to.
fn limit_in_force(limit: &asus_helper_core::ipc::LimitInfo) -> String {
    let with_unit = |v: i64| format!("{v} {}", limit.unit).trim_end().to_string();
    match (limit.current, limit.default) {
        (Some(now), Some(default)) if now == default => format!("{} (default)", with_unit(now)),
        (Some(now), Some(default)) => {
            format!("{} (default is {})", with_unit(now), with_unit(default))
        }
        (Some(now), None) => with_unit(now),
        (None, Some(default)) => format!("{} (default)", with_unit(default)),
        (None, None) => "firmware default".to_string(),
    }
}

fn weak(text: impl Into<String>) -> RichText {
    RichText::new(text).color(theme::TEXT_WEAK)
}

/// Rows of equally wide cells.
fn button_grid(
    ui: &mut Ui,
    count: usize,
    per_row: usize,
    height: f32,
    mut cell: impl FnMut(&mut Ui, usize, Vec2),
) {
    if count == 0 {
        return;
    }
    let per_row = per_row.clamp(1, count);
    let spacing = ui.spacing().item_spacing.x;
    let width = ((ui.available_width() - spacing * (per_row as f32 - 1.0)) / per_row as f32)
        .floor()
        .max(40.0);
    let mut index = 0;
    while index < count {
        ui.horizontal(|ui| {
            for _ in 0..per_row {
                if index >= count {
                    break;
                }
                cell(ui, index, vec2(width, height));
                index += 1;
            }
        });
    }
}

/// A button that is filled with `color` while selected.
fn choice_button(
    ui: &mut Ui,
    size: Vec2,
    label: &str,
    selected: bool,
    color: Color32,
    enabled: bool,
) -> Response {
    let button = if selected {
        Button::new(RichText::new(label).strong().color(theme::text_on(color))).fill(color)
    } else {
        Button::new(label)
    };
    ui.add_enabled_ui(enabled, |ui| ui.add_sized(size, button))
        .inner
}

fn banner(ui: &mut Ui, color: Color32, text: &str) {
    Frame::new()
        .fill(color.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.6)))
        .corner_radius(6)
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(text).color(color));
        });
}

fn sensor_tile(ui: &mut Ui, title: &str, value: &str, color: Color32) {
    Frame::new()
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::CARD_STROKE))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.label(weak(title).size(11.0));
                ui.label(RichText::new(value).strong().size(15.0).color(color));
            });
        });
}

// ---------------------------------------------------------------------------
// The application
// ---------------------------------------------------------------------------

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, socket: PathBuf, tab: Tab) -> Self {
        theme::apply(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let link = Link::start(
            socket.clone(),
            true,
            Arc::new(move || ctx.request_repaint()),
        );
        Self {
            link,
            socket,
            limits: LimitsDraft::default(),
            curves: Default::default(),
            fan_tab: Fan::Cpu,
            battery: Draft::default(),
            rgb: Draft::default(),
            brightness: Draft::default(),
            new_mode: None,
            tab,
        }
    }

    fn sync(&mut self, status: &Status) {
        self.limits.sync(status);
        for fan in Fan::ALL {
            self.curves[slot(fan)].sync(status, fan);
        }
        if let Some(limit) = status
            .battery
            .as_ref()
            .and_then(|b| b.configured_limit.or(b.limit))
        {
            self.battery.sync(&limit, self.link.is_busy(KEY_BATTERY));
        }
        if let Some(keyboard) = &status.keyboard {
            if let Some(level) = keyboard.brightness {
                self.brightness
                    .sync(&level, self.link.is_busy(KEY_BRIGHTNESS));
            }
            let rgb = keyboard.rgb.unwrap_or(KbdRgb {
                mode: RgbMode::Static,
                color: Color::new(255, 255, 255),
                speed: RgbSpeed::Normal,
            });
            self.rgb.sync(&rgb, self.link.is_busy(KEY_RGB));
        }
        if let Some((fan, curve)) = self.link.take_loaded_curve() {
            let draft = &mut self.curves[slot(fan)];
            draft.points = curve;
            draft.allow_unsafe = false;
        }
    }

    // -- sections ----------------------------------------------------------

    fn header(&self, ui: &mut Ui, status: &Status, snap: &Snapshot) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("asus-helper").size(21.0).strong());
            if let Some(model) = &status.model {
                ui.label(weak(short_model(model)));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (color, text) = if snap.connected {
                    (theme::OK, "connected")
                } else {
                    (theme::DANGER, "offline")
                };
                ui.label(weak(text).size(11.5));
                let (rect, _) = ui.allocate_exact_size(vec2(8.0, 8.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 4.0, color);
            });
        });
    }

    fn tabs(&mut self, ui: &mut Ui) {
        let tab = &mut self.tab;
        button_grid(ui, 2, 2, 28.0, |ui, i, size| {
            let (target, label) = [(Tab::Overview, "Overview"), (Tab::Tuning, "Fans & power")][i];
            if choice_button(ui, size, label, *tab == target, theme::TAB_SELECTED, true).clicked() {
                *tab = target;
            }
        });
    }

    fn sensors(&self, ui: &mut Ui, status: &Status, sensors: &Sensors) {
        let mut tiles: Vec<(&str, String, Color32)> = Vec::new();
        match sensors.cpu_temp {
            Some(t) => tiles.push(("CPU", format!("{t:.0} °C"), temp_color(t))),
            None => tiles.push(("CPU", "n/a".into(), theme::TEXT_WEAK)),
        }
        if let Some(rpm) = sensors.cpu_fan_rpm {
            tiles.push(("CPU fan", format!("{rpm} rpm"), theme::TEXT));
        }
        if status.gpu.supported() || status.gpu.dgpu.is_some() {
            let (text, color) = match (&status.gpu.dgpu, sensors.gpu_active, sensors.gpu_temp) {
                (None, _, _) => ("off".to_string(), theme::TEXT_WEAK),
                (_, false, _) => ("asleep".to_string(), theme::TEXT_WEAK),
                (_, true, Some(t)) => (format!("{t:.0} °C"), temp_color(t)),
                (_, true, None) => ("awake".to_string(), theme::TEXT),
            };
            tiles.push(("GPU", text, color));
        }
        if let Some(rpm) = sensors.gpu_fan_rpm {
            tiles.push(("GPU fan", format!("{rpm} rpm"), theme::TEXT));
        }
        ui.columns(tiles.len(), |columns| {
            for (column, (title, value, color)) in columns.iter_mut().zip(&tiles) {
                sensor_tile(column, title, value, *color);
            }
        });
    }

    /// The mode buttons; `compact` leaves out mode management.
    fn performance(&mut self, ui: &mut Ui, status: &Status, compact: bool) {
        let link = &self.link;
        let new_mode = &mut self.new_mode;
        let supported = !status.mode.profiles.is_empty();
        let profile_text = match status.mode.profile {
            Some(profile) => format!("firmware profile: {profile}"),
            None if !supported => "not supported on this machine".to_string(),
            None => String::new(),
        };
        card(
            ui,
            "Performance mode",
            |ui| {
                ui.label(weak(profile_text).size(11.5));
            },
            |ui| {
                let modes = &status.mode.modes;
                let per_row = if modes.len() <= 4 { modes.len() } else { 3 };
                let height = if compact { 32.0 } else { 38.0 };
                button_grid(ui, modes.len(), per_row, height, |ui, i, size| {
                    let mode = &modes[i];
                    let selected = mode.name == status.mode.active;
                    let response = choice_button(
                        ui,
                        size,
                        &mode.name,
                        selected,
                        theme::mode_color(mode),
                        supported,
                    );
                    if response.clicked() && !selected {
                        link.send(Request::SetMode {
                            name: mode.name.clone(),
                        });
                    }
                });

                if compact {
                    return;
                }
                let auto = &status.mode.auto;
                ui.horizontal(|ui| {
                    let mut enabled = auto.enabled;
                    let toggled = ui
                        .checkbox(&mut enabled, "Switch with power source")
                        .on_hover_text(
                            "Change the mode automatically when the charger is plugged in or removed",
                        )
                        .changed();
                    if toggled {
                        // Sensible starting assignment the first time round.
                        let pick = |current: &Option<String>, fallback: &str| {
                            (enabled && current.is_none()).then(|| fallback.to_string())
                        };
                        link.send(Request::SetAutoMode {
                            enabled,
                            on_ac: pick(&auto.on_ac, &status.mode.active),
                            on_battery: pick(&auto.on_battery, "Silent"),
                        });
                    }
                    if auto.enabled {
                        for (label, id, current, on_ac) in [
                            ("AC", "auto_ac", &auto.on_ac, true),
                            ("Battery", "auto_battery", &auto.on_battery, false),
                        ] {
                            ui.label(weak(label));
                            ComboBox::from_id_salt(id)
                                .width(92.0)
                                .selected_text(current.as_deref().unwrap_or("—"))
                                .show_ui(ui, |ui| {
                                    for mode in modes {
                                        let selected = current.as_deref() == Some(&mode.name);
                                        if ui.selectable_label(selected, &mode.name).clicked()
                                            && !selected
                                        {
                                            let choice = Some(mode.name.clone());
                                            link.send(Request::SetAutoMode {
                                                enabled: true,
                                                on_ac: if on_ac { choice.clone() } else { None },
                                                on_battery: if on_ac { None } else { choice },
                                            });
                                        }
                                    }
                                });
                        }
                    }
                });

                ui.horizontal(|ui| {
                    if new_mode.is_none() && ui.small_button("New custom mode").clicked() {
                        *new_mode = Some(NewMode {
                            name: String::new(),
                            base: status
                                .active_mode()
                                .map_or(Profile::Balanced, |mode| mode.base),
                        });
                    }
                    if let Some(active) = status.active_mode().filter(|m| !m.is_builtin()) {
                        if ui
                            .small_button(format!("Delete \"{}\"", active.name))
                            .clicked()
                        {
                            link.send(Request::DeleteMode {
                                name: active.name.clone(),
                            });
                        }
                    }
                });

                let mut close = false;
                if let Some(new) = new_mode.as_mut() {
                    ui.horizontal(|ui| {
                        ui.add(
                            TextEdit::singleline(&mut new.name)
                                .hint_text("Name")
                                .desired_width(130.0),
                        );
                        ComboBox::from_id_salt("new_mode_base")
                            .width(96.0)
                            .selected_text(new.base.label())
                            .show_ui(ui, |ui| {
                                for profile in &status.mode.profiles {
                                    ui.selectable_value(&mut new.base, *profile, profile.label());
                                }
                            });
                        let name = new.name.trim();
                        if ui
                            .add_enabled(!name.is_empty(), Button::new("Create"))
                            .clicked()
                        {
                            link.send(Request::SaveMode {
                                name: name.to_string(),
                                base: new.base,
                                copy_from: None,
                            });
                            close = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                }
                if close {
                    *new_mode = None;
                }
            },
        );
    }

    fn gpu(&self, ui: &mut Ui, status: &Status, sensors: &Sensors) {
        let gpu = &status.gpu;
        if !gpu.supported() {
            return;
        }
        let link = &self.link;
        let state = match (&gpu.dgpu, gpu.effective) {
            (_, Some(GpuMode::Eco)) | (None, _) => "dGPU powered off".to_string(),
            (Some(_), _) if sensors.gpu_active => {
                let mut parts = vec!["dGPU active".to_string()];
                if let Some(power) = sensors.gpu_power_w {
                    parts.push(format!("{power:.0} W"));
                }
                if let Some(util) = sensors.gpu_util {
                    parts.push(format!("{util:.0}%"));
                }
                parts.join(" · ")
            }
            // The sensor stream is fresher than the status snapshot.
            (Some(_), _) => "dGPU asleep".to_string(),
        };
        card(
            ui,
            "GPU mode",
            |ui| {
                ui.label(weak(state).size(11.5));
            },
            |ui| {
                const HELP: [(GpuMode, &str); 4] = [
                    (
                        GpuMode::Eco,
                        "Integrated graphics only; the dGPU is powered off",
                    ),
                    (GpuMode::Standard, "Hybrid: the dGPU wakes up on demand"),
                    (
                        GpuMode::Ultimate,
                        "The display is wired directly to the dGPU (needs a reboot)",
                    ),
                    (GpuMode::Optimized, "Eco on battery, Standard on AC power"),
                ];
                button_grid(ui, HELP.len(), 4, 34.0, |ui, i, size| {
                    let (mode, help) = HELP[i];
                    let selected = gpu.mode == Some(mode);
                    let response = choice_button(
                        ui,
                        size,
                        mode.label(),
                        selected,
                        theme::ACCENT,
                        gpu.supports(mode),
                    )
                    .on_hover_text(help)
                    .on_disabled_hover_text("Not available on this machine");
                    if response.clicked() {
                        link.send(Request::SetGpuMode { mode, force: false });
                    }
                });

                let effective = gpu.effective.map_or("unknown", |m| m.label());
                match gpu.mode {
                    None => {
                        ui.label(weak(format!(
                            "Currently {effective}. asus-helper leaves the GPU alone until you pick a mode."
                        )));
                    }
                    Some(mode)
                        if Some(mode.resolve(status.sensors.ac_online)) != gpu.effective
                            && !gpu.pending_reboot =>
                    {
                        ui.label(weak(format!("Currently {effective}")));
                    }
                    _ => {}
                }
                if gpu.pending_reboot {
                    let target = gpu.after_reboot.map_or("the new mode", |m| m.label());
                    banner(
                        ui,
                        theme::WARNING,
                        &format!("Reboot required to switch to {target} (currently {effective})"),
                    );
                }
                if let Some(message) = &gpu.message {
                    banner(ui, theme::DANGER, message);
                }
                if let (Some(mode), false) = (gpu.mode, gpu.holders.is_empty()) {
                    ui.horizontal(|ui| {
                        if ui
                            .button(RichText::new("Switch anyway").color(theme::DANGER))
                            .on_hover_text(
                                "Programs that still use the dGPU may crash, and the session can hang",
                            )
                            .clicked()
                        {
                            link.send(Request::SetGpuMode { mode, force: true });
                        }
                        if ui.button("Try again").clicked() {
                            link.send(Request::SetGpuMode { mode, force: false });
                        }
                    });
                }
            },
        );
    }

    fn power_limits(&mut self, ui: &mut Ui, status: &Status) {
        if status.limits.is_empty() {
            return;
        }
        let link = &self.link;
        let draft = &mut self.limits;
        let mode_name = status.mode.active.clone();
        card(
            ui,
            "Power limits",
            |ui| {
                ui.label(weak(format!("for {mode_name}")).size(11.5));
            },
            |ui| {
                for limit in &status.limits {
                    let Some(edit) = draft.edits.get_mut(&limit.name) else {
                        continue;
                    };
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            vec2(LIMIT_LABEL_WIDTH, 26.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                // Same width for every row so the sliders line up.
                                ui.set_min_width(LIMIT_LABEL_WIDTH);
                                ui.checkbox(&mut edit.custom, &limit.label)
                                    .on_hover_text(format!(
                                        "{} ({}..{} {})",
                                        limit.name, limit.min, limit.max, limit.unit
                                    ));
                            },
                        );
                        if !limit.adjustable {
                            ui.label(weak("fixed in the current power state"));
                        } else if edit.custom {
                            edit.value = edit.value.clamp(limit.min, limit.max);
                            ui.spacing_mut().slider_width = (ui.available_width() - 78.0).max(80.0);
                            ui.add(
                                Slider::new(&mut edit.value, limit.min..=limit.max)
                                    .step_by(limit.step.max(1) as f64)
                                    .suffix(format!(" {}", limit.unit)),
                            );
                        } else {
                            ui.label(weak(limit_in_force(limit)));
                        }
                    });
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(draft.dirty(), Button::new("Apply"))
                        .clicked()
                    {
                        for request in draft.requests() {
                            link.send(request);
                        }
                    }
                    // Also offered when a value in force is not the default
                    // although the mode does not set it.
                    let has_custom = draft.base.as_ref().is_some_and(|b| !b.custom.is_empty());
                    let off_default = status.limits.iter().any(|l| {
                        l.adjustable && l.default.is_some() && l.current != l.default
                    });
                    if ui
                        .add_enabled(has_custom || off_default, Button::new("Reset to defaults"))
                        .on_hover_text("Remove the custom limits of this mode and write the default values back")
                        .clicked()
                    {
                        link.send(Request::ResetLimits {
                            mode: Some(mode_name.clone()),
                            names: Vec::new(),
                        });
                    }
                    if draft.dirty() {
                        ui.label(weak("not applied yet"));
                    }
                });
            },
        );
    }

    fn fans(&mut self, ui: &mut Ui, status: &Status, sensors: &Sensors) {
        let fans: Vec<Fan> = status
            .fans
            .iter()
            .filter(|f| f.curve_supported)
            .map(|f| f.fan)
            .collect();
        if fans.is_empty() {
            return;
        }
        if !fans.contains(&self.fan_tab) {
            self.fan_tab = fans[0];
        }
        let link = &self.link;
        let fan_tab = &mut self.fan_tab;
        let fan = *fan_tab;
        let draft = &mut self.curves[slot(fan)];
        let Some(fan_status) = status.fan(fan) else {
            return;
        };
        let mode_name = status.mode.active.clone();
        let accent = status
            .active_mode()
            .map_or(theme::ACCENT, theme::mode_color);

        card(
            ui,
            "Fan curves",
            |ui| {
                // Right-to-left layout: add in reverse.
                for candidate in fans.iter().rev() {
                    let label = match candidate {
                        Fan::Cpu => "CPU fan",
                        Fan::Gpu => "GPU fan",
                        Fan::Mid => "Mid fan",
                    };
                    if ui.selectable_label(*fan_tab == *candidate, label).clicked() {
                        *fan_tab = *candidate;
                    }
                }
            },
            |ui| {
                let dirty = draft.dirty();
                ui.horizontal(|ui| {
                    let (text, color) = match (draft.is_custom(), fan_status.curve_enabled) {
                        (true, true) => ("Custom curve active", accent),
                        (true, false) => ("Custom curve is not active", theme::WARNING),
                        (false, true) => ("Firmware curve", theme::TEXT_WEAK),
                        (false, false) => ("Controlled by the firmware", theme::TEXT_WEAK),
                    };
                    ui.label(RichText::new(text).color(color));
                    if dirty {
                        ui.label(weak("· edited, not applied"));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(rpm) = fan_status.rpm {
                            ui.label(weak(format!("{rpm} rpm")));
                        }
                    });
                });

                let view = CurveView {
                    marker_temp: match fan {
                        Fan::Cpu => sensors.cpu_temp,
                        Fan::Gpu => sensors.gpu_temp,
                        // The third fan cools both; show the hotter one.
                        Fan::Mid => match (sensors.cpu_temp, sensors.gpu_temp) {
                            (Some(cpu), Some(gpu)) => Some(cpu.max(gpu)),
                            (cpu, gpu) => cpu.or(gpu),
                        },
                    },
                    accent,
                    live: draft.is_custom() && fan_status.curve_enabled && !dirty,
                };
                if draft.editor.show(ui, &mut draft.points, &view) {
                    draft.allow_unsafe = false;
                }

                let valid = draft.points.validate();
                let safe = draft.points.is_safe();
                if let Err(e) = &valid {
                    ui.label(RichText::new(e.to_string()).color(theme::DANGER));
                } else if !safe {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "Less than {SAFETY_MIN_PERCENT}% at {SAFETY_TEMP_C} °C: the laptop may overheat."
                            ))
                            .color(theme::WARNING),
                        );
                        ui.checkbox(&mut draft.allow_unsafe, "Allow anyway");
                    });
                }

                ui.horizontal(|ui| {
                    let can_apply = valid.is_ok()
                        && (safe || draft.allow_unsafe)
                        && (dirty || !draft.is_custom());
                    if ui.add_enabled(can_apply, Button::new("Apply")).clicked() {
                        link.send(Request::SetFanCurve {
                            mode: Some(mode_name.clone()),
                            fan,
                            curve: draft.points,
                            force: !safe && draft.allow_unsafe,
                        });
                    }
                    if ui
                        .add_enabled(draft.is_custom() || dirty, Button::new("Reset"))
                        .on_hover_text("Hand this fan back to the firmware")
                        .clicked()
                    {
                        if draft.is_custom() {
                            link.send(Request::ResetFanCurve {
                                mode: Some(mode_name.clone()),
                                fan: Some(fan),
                            });
                        }
                        if let Some(base) = &draft.base {
                            // Until the daemon answers, show what was there.
                            draft.points = base.default.unwrap_or_else(|| base.shown());
                        }
                        draft.allow_unsafe = false;
                    }
                    if ui
                        .button("Load firmware default")
                        .on_hover_text(
                            "Read the firmware's own curve for this profile into the editor",
                        )
                        .clicked()
                    {
                        link.send(Request::DefaultFanCurve { fan });
                    }
                });
            },
        );
    }

    fn battery(&mut self, ui: &mut Ui, status: &Status) {
        let Some(battery) = &status.battery else {
            return;
        };
        let link = &self.link;
        let draft = &mut self.battery;
        let mut summary = Vec::new();
        if let Some(percent) = battery.percent {
            summary.push(format!("{percent}%"));
        }
        summary.push(battery.state.to_lowercase());
        if let Some(power) = battery.power_w.filter(|w| w.abs() >= 0.5) {
            summary.push(format!("{power:+.0} W"));
        }
        card(
            ui,
            "Battery",
            |ui| {
                ui.label(weak(summary.join(" · ")).size(11.5));
            },
            |ui| {
                if !battery.limit_supported {
                    ui.label(weak("This battery does not support a charge limit."));
                    return;
                }
                let Some(value) = draft.value.as_mut() else {
                    return;
                };
                ui.horizontal(|ui| {
                    ui.label("Charge limit");
                    ui.spacing_mut().slider_width = (ui.available_width() - 78.0).max(80.0);
                    let response = ui.add_enabled(
                        !battery.full_charge,
                        Slider::new(value, asus_helper_core::power::MIN_CHARGE_LIMIT..=100)
                            .suffix(" %"),
                    );
                    if response.changed() {
                        draft.edited = Some(Instant::now());
                    }
                    // Write once the slider is let go, not on every step.
                    let settled =
                        response.drag_stopped() || (response.changed() && !response.dragged());
                    if settled && draft.base != Some(*value) {
                        link.send_latest(KEY_BATTERY, Request::SetBatteryLimit { percent: *value });
                    }
                });
                ui.horizontal(|ui| {
                    let label = if battery.full_charge {
                        "Charging to 100% once — cancel"
                    } else {
                        "Charge to 100% once"
                    };
                    if ui
                        .add(Button::new(label).selected(battery.full_charge))
                        .on_hover_text("The limit comes back when the charger is unplugged")
                        .clicked()
                    {
                        link.send(Request::SetFullCharge {
                            enabled: !battery.full_charge,
                        });
                    }
                });
            },
        );
    }

    fn keyboard(&mut self, ui: &mut Ui, status: &Status) {
        let Some(keyboard) = &status.keyboard else {
            return;
        };
        let link = &self.link;
        let brightness = &mut self.brightness;
        let rgb_draft = &mut self.rgb;
        card(
            ui,
            "Keyboard",
            |_| {},
            |ui| {
                ui.horizontal(|ui| {
                    ui.label("Backlight");
                    let max = keyboard.max_brightness;
                    for level in 0..=max {
                        let label = match (level, max) {
                            (0, _) => "Off".to_string(),
                            (1, 3) => "Low".to_string(),
                            (2, 3) => "Medium".to_string(),
                            (3, 3) => "High".to_string(),
                            (n, _) => n.to_string(),
                        };
                        let selected = brightness.value == Some(level);
                        if ui.add(Button::new(label).selected(selected)).clicked() && !selected {
                            brightness.value = Some(level);
                            brightness.touch();
                            link.send_latest(KEY_BRIGHTNESS, Request::SetKbdBrightness { level });
                        }
                    }
                });

                if !keyboard.rgb_supported {
                    return;
                }
                let Some(rgb) = rgb_draft.value.as_mut() else {
                    return;
                };
                let before = *rgb;
                let mut save = false;
                ui.horizontal(|ui| {
                    ui.label("Lighting");
                    let mut color = [rgb.color.r, rgb.color.g, rgb.color.b];
                    ui.add_enabled_ui(rgb.mode != RgbMode::Cycle, |ui| {
                        ui.color_edit_button_srgb(&mut color);
                    });
                    rgb.color = Color::new(color[0], color[1], color[2]);
                    ComboBox::from_id_salt("rgb_mode")
                        .width(96.0)
                        .selected_text(rgb.mode.label())
                        .show_ui(ui, |ui| {
                            for mode in RgbMode::ALL {
                                ui.selectable_value(&mut rgb.mode, mode, mode.label());
                            }
                        });
                    ui.add_enabled_ui(rgb.mode != RgbMode::Static, |ui| {
                        ComboBox::from_id_salt("rgb_speed")
                            .width(76.0)
                            .selected_text(rgb.speed.label())
                            .show_ui(ui, |ui| {
                                for speed in RgbSpeed::ALL {
                                    ui.selectable_value(&mut rgb.speed, speed, speed.label());
                                }
                            });
                    });
                    // Over USB the set and apply reports are always sent;
                    // only the WMI route has a separate "save".
                    if keyboard.rgb_backend != Some(RgbBackend::Usb) {
                        save = ui
                            .button("Save")
                            .on_hover_text(
                                "Store this effect in the keyboard so it survives a reboot",
                            )
                            .clicked();
                    }
                });
                let rgb = *rgb;
                if rgb != before || save {
                    rgb_draft.touch();
                    link.send_latest(KEY_RGB, Request::SetKbdRgb { rgb, save });
                }
            },
        );
    }

    fn switches(&self, ui: &mut Ui, status: &Status) {
        if status.toggles.is_empty() {
            return;
        }
        let link = &self.link;
        let set = |toggle: &ToggleInfo, value: i64| {
            link.send(Request::SetAttr {
                name: toggle.name.clone(),
                value,
            });
        };
        card(
            ui,
            "Display and firmware",
            |_| {},
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    for toggle in &status.toggles {
                        let Some(value) = toggle.value else {
                            continue;
                        };
                        if toggle.values == [0, 1] {
                            let mut on = value != 0;
                            if ui.checkbox(&mut on, &toggle.label).changed() {
                                set(toggle, i64::from(on));
                            }
                        } else {
                            ui.label(&toggle.label);
                            ComboBox::from_id_salt(&toggle.name)
                                .width(60.0)
                                .selected_text(value.to_string())
                                .show_ui(ui, |ui| {
                                    for option in &toggle.values {
                                        if ui
                                            .selectable_label(*option == value, option.to_string())
                                            .clicked()
                                        {
                                            set(toggle, *option);
                                        }
                                    }
                                });
                        }
                        ui.add_space(10.0);
                    }
                });
            },
        );
    }

    fn footer(&self, ui: &mut Ui, snap: &Snapshot) {
        let notice = snap.notice.as_ref().filter(|notice| {
            notice.kind != NoticeKind::Info || notice.at.elapsed() < INFO_NOTICE_TIME
        });
        ui.horizontal(|ui| match notice {
            Some(notice) => {
                let color = match notice.kind {
                    NoticeKind::Info => theme::OK,
                    NoticeKind::Warning => theme::WARNING,
                    NoticeKind::Error => theme::DANGER,
                };
                if notice.kind == NoticeKind::Info {
                    ui.ctx().request_repaint_after(
                        INFO_NOTICE_TIME.saturating_sub(notice.at.elapsed())
                            + Duration::from_millis(50),
                    );
                } else if ui.small_button("Dismiss").clicked() {
                    self.link.dismiss_notice();
                }
                ui.add(
                    egui::Label::new(RichText::new(&notice.text).color(color).size(12.5)).wrap(),
                );
            }
            None => {
                let version = snap
                    .status
                    .as_ref()
                    .map(|s| format!("asus-helperd {}", s.version))
                    .unwrap_or_default();
                ui.label(weak(version).size(11.0));
            }
        });
    }

    fn unreachable(&self, ui: &mut Ui, snap: &Snapshot) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.22);
            ui.label(RichText::new("asus-helper").size(26.0).strong());
            ui.add_space(10.0);
            ui.label(
                RichText::new("The asus-helper daemon is not reachable")
                    .size(16.0)
                    .color(theme::WARNING),
            );
            ui.add_space(6.0);
            if let Some(error) = &snap.error {
                ui.label(weak(error.as_str()));
            }
            ui.add_space(12.0);
            ui.label("Start it with");
            ui.monospace("sudo systemctl enable --now asus-helperd");
            ui.add_space(4.0);
            ui.label(weak(format!("Socket: {}", self.socket.display())));
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                // Centre the spinner row.
                ui.add_space((ui.available_width() - 110.0).max(0.0) / 2.0);
                ui.spinner();
                ui.label(weak("retrying…"));
            });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let snap = self.link.snapshot();
        if let Some(status) = &snap.status {
            self.sync(status);
        }

        egui::Panel::bottom("footer")
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(ui, |ui| self.footer(ui, &snap));

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin {
                        left: 12,
                        right: 6,
                        top: 10,
                        bottom: 0,
                    }),
            )
            .show(ui, |ui| {
                let Some(status) = snap.status.clone() else {
                    self.unreachable(ui, &snap);
                    return;
                };
                let status: &Status = &status;
                let sensors = snap.sensors.clone().unwrap_or_else(|| status.sensors.clone());
                ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        // Room for the scroll bar.
                        ui.set_width(ui.available_width() - 8.0);
                        self.header(ui, status, &snap);
                        if !snap.connected {
                            banner(
                                ui,
                                theme::DANGER,
                                "The daemon is not reachable; reconnecting. The values below may be out of date.",
                            );
                            ui.disable();
                        }
                        for notice in &status.notices {
                            banner(ui, theme::WARNING, notice);
                        }
                        self.tabs(ui);
                        self.sensors(ui, status, &sensors);
                        self.performance(ui, status, self.tab == Tab::Tuning);
                        match self.tab {
                            Tab::Overview => {
                                self.gpu(ui, status, &sensors);
                                self.battery(ui, status);
                                self.keyboard(ui, status);
                                self.switches(ui, status);
                            }
                            Tab::Tuning => {
                                self.power_limits(ui, status);
                                self.fans(ui, status, &sensors);
                            }
                        }
                        ui.add_space(6.0);
                    });
            });
    }
}

/// Window icon in the active accent colour.
pub fn window_icon() -> egui::IconData {
    let size = 128;
    egui::IconData {
        rgba: icon::render_rgba(
            size,
            icon::accent(Some(Profile::Balanced), false),
            0.35,
            true,
        ),
        width: size,
        height: size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_names_lose_the_board_suffix() {
        assert_eq!(
            short_model("ROG Zephyrus G16 GU605CR_GU605CR"),
            "ROG Zephyrus G16 GU605CR"
        );
        assert_eq!(short_model("Some Laptop"), "Some Laptop");
    }

    #[test]
    fn drafts_follow_the_daemon_unless_being_edited() {
        let mut draft = Draft::<u8>::default();
        draft.sync(&80, false);
        assert_eq!((draft.base, draft.value), (Some(80), Some(80)));

        // A request in flight: the local value is kept.
        draft.value = Some(60);
        draft.sync(&70, true);
        assert_eq!((draft.base, draft.value), (Some(80), Some(60)));
        // A fresh edit holds as well.
        draft.touch();
        draft.sync(&70, false);
        assert_eq!(draft.value, Some(60));
        // Once things are quiet the daemon's value wins.
        draft.edited = Some(Instant::now() - EDIT_HOLD * 2);
        draft.sync(&70, false);
        assert_eq!((draft.base, draft.value), (Some(70), Some(70)));
    }

    #[test]
    fn the_first_value_is_adopted_even_while_busy() {
        let mut draft = Draft::<u8>::default();
        draft.sync(&55, true);
        assert_eq!(draft.value, Some(55));
    }

    #[test]
    fn limits_without_a_custom_value_show_what_is_in_force() {
        let limit = |current, default| asus_helper_core::ipc::LimitInfo {
            name: "ppt_pl1_spl".into(),
            label: "CPU sustained".into(),
            unit: "W".into(),
            min: 30,
            max: 85,
            step: 1,
            default,
            current,
            applied: None,
            adjustable: true,
        };
        assert_eq!(limit_in_force(&limit(Some(85), Some(85))), "85 W (default)");
        assert_eq!(
            limit_in_force(&limit(Some(40), Some(85))),
            "40 W (default is 85 W)"
        );
        assert_eq!(limit_in_force(&limit(Some(40), None)), "40 W");
        assert_eq!(limit_in_force(&limit(None, Some(85))), "85 W (default)");
        assert_eq!(limit_in_force(&limit(None, None)), "firmware default");
    }
}
