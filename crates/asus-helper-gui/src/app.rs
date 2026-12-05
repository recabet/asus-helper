// SPDX-License-Identifier: GPL-3.0-or-later

//! The control panel: a small overlay by default, a regular window on request.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use asus_helper_core::fan::{Fan, FanCurve, SAFETY_MIN_PERCENT, SAFETY_TEMP_C};
use asus_helper_core::gpu::GpuMode;
use asus_helper_core::gpu_clocks::{ClockField, ClockRanges, GpuClocks};
use asus_helper_core::ipc::{KeyboardStatus, Request, Sensors, Status, ToggleInfo};
use asus_helper_core::keyboard::{
    Color, KbdRgb, LightZone, LightingZones, RgbBackend, RgbMode, RgbSpeed,
};
use asus_helper_core::profile::Profile;
use eframe::egui::{
    self, vec2, Align, Align2, Button, Color32, ComboBox, FontId, Frame, Label, Layout, Margin,
    Response, RichText, ScrollArea, Sense, Slider, Stroke, TextEdit, Ui, Vec2, ViewportCommand,
};

use crate::curve::{self, CurveEditor, CurveView};
use crate::instance::{Message, Primary};
use crate::link::{Link, NoticeKind, Snapshot};
use crate::{icon, theme};

/// How long an informational message stays in the footer.
const INFO_NOTICE_TIME: Duration = Duration::from_secs(6);
/// Local edits win over incoming state for this long after the last change.
const EDIT_HOLD: Duration = Duration::from_millis(600);

/// Width of the label column in the power limit rows.
const LIMIT_LABEL_WIDTH: f32 = 172.0;

const KEY_RGB: &str = "kbd_rgb";
const KEY_BRIGHTNESS: &str = "kbd_brightness";
const KEY_BATTERY: &str = "battery_limit";
const KEY_ZONES: &str = "lighting_zones";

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
        let editing = self.edited.is_some_and(|at| at.elapsed() < EDIT_HOLD);
        if self.base.as_ref() == Some(server) {
            // The daemon kept its value (a refused request): once nothing is
            // pending, show what is really in force again.
            if !hold && !editing && self.value.as_ref() != Some(server) {
                self.value = Some(server.clone());
            }
            return;
        }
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

/// GPU clock sliders for the active mode.
#[derive(Default)]
struct ClocksDraft {
    /// Mode and stored settings the sliders were last loaded from.
    base: Option<(String, GpuClocks)>,
    core: i32,
    mem: i32,
    cap_on: bool,
    cap: u32,
}

impl ClocksDraft {
    fn sync(&mut self, status: &Status) {
        let Some(mode) = status.active_mode() else {
            return;
        };
        let key = (mode.name.clone(), mode.gpu_clocks.normalized());
        if self.base.as_ref() != Some(&key) {
            let c = key.1;
            self.core = c.core_offset.unwrap_or(0);
            self.mem = c.mem_offset.unwrap_or(0);
            self.cap_on = c.max_clock.is_some();
            self.cap = c.max_clock.unwrap_or(self.cap.max(1800));
            self.base = Some(key);
        }
    }

    fn wanted(&self) -> GpuClocks {
        GpuClocks {
            core_offset: Some(self.core),
            mem_offset: Some(self.mem),
            max_clock: self.cap_on.then_some(self.cap),
        }
        .normalized()
    }

    fn dirty(&self) -> bool {
        self.base.as_ref().is_some_and(|(_, c)| *c != self.wanted())
    }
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

// ---------------------------------------------------------------------------
// Sections and window behaviour
// ---------------------------------------------------------------------------

/// The collapsible parts of the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    /// Power limits and fan curves of the active mode.
    Fans,
    /// Backlight, colour and lighting zones.
    Keyboard,
    /// Firmware switches such as panel overdrive.
    Other,
    /// The settings behind the button in the header; not remembered.
    Settings,
}

impl Section {
    const ALL: [Section; 3] = [Section::Fans, Section::Keyboard, Section::Other];

    fn key(self) -> &'static str {
        match self {
            Section::Fans => "fans",
            Section::Keyboard => "keyboard",
            Section::Other => "other",
            Section::Settings => "settings",
        }
    }

    /// Parse a `--section` value; `none` opens nothing.
    pub fn parse(s: &str) -> Result<Option<Self>, String> {
        match s.to_ascii_lowercase().as_str() {
            "fans" | "power" | "tuning" => Ok(Some(Section::Fans)),
            "keyboard" | "kbd" | "lighting" => Ok(Some(Section::Keyboard)),
            "other" => Ok(Some(Section::Other)),
            "settings" => Ok(Some(Section::Settings)),
            "none" | "overview" | "main" => Ok(None),
            other => Err(format!(
                "unknown section '{other}' (expected fans, keyboard, other, settings or none)"
            )),
        }
    }
}

/// Which sections are unfolded. Remembered between runs, because the
/// overlay is a new process every time it opens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct OpenSections {
    fans: bool,
    keyboard: bool,
    other: bool,
    /// Never written to the file: settings are something to visit.
    settings: bool,
}

impl OpenSections {
    fn get_mut(&mut self, section: Section) -> &mut bool {
        match section {
            Section::Fans => &mut self.fans,
            Section::Keyboard => &mut self.keyboard,
            Section::Other => &mut self.other,
            Section::Settings => &mut self.settings,
        }
    }

    fn encode(mut self) -> String {
        let open: Vec<&str> = Section::ALL
            .into_iter()
            .filter(|s| *self.get_mut(*s))
            .map(Section::key)
            .collect();
        format!("open={}\n", open.join(","))
    }

    fn parse(text: &str) -> Self {
        let mut sections = Self::default();
        let names = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("open="))
            .flat_map(|names| names.split(','));
        for name in names {
            if let Some(section) = Section::ALL.into_iter().find(|s| s.key() == name.trim()) {
                *sections.get_mut(section) = true;
            }
        }
        sections
    }

    fn file() -> Option<PathBuf> {
        let base = match std::env::var_os("XDG_STATE_HOME").filter(|d| !d.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from(std::env::var_os("HOME")?).join(".local/state"),
        };
        Some(base.join("asus-helper/panel"))
    }

    fn load() -> Self {
        Self::file()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    /// Best effort: a panel that cannot remember its sections still works.
    fn save(self) {
        if let Some(path) = Self::file() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, self.encode());
        }
    }
}

/// Size of the overlay panel in logical pixels.
pub const OVERLAY_SIZE: Vec2 = vec2(400.0, 680.0);
/// Titles of the two kinds of window. Compositor rules for the overlay
/// match the first one, so the regular window must not share it.
pub const OVERLAY_TITLE: &str = "asus-helper";
pub const WINDOW_TITLE: &str = "asus-helper (window)";

/// How long the overlay waits after losing the focus before it closes.
const AUTOHIDE_GRACE: Duration = Duration::from_millis(350);
/// Gap between the overlay and the screen corner where asus-helper places
/// the window itself (X11); the bottom leaves room for a panel.
const CORNER_MARGIN: Vec2 = vec2(16.0, 56.0);

/// Top-left corner that puts a window of `size` into the bottom-right corner
/// of a monitor of `monitor` points.
fn corner_position(monitor: Vec2, size: Vec2) -> egui::Pos2 {
    let free = monitor - size - CORNER_MARGIN;
    egui::pos2(free.x.max(0.0), free.y.max(0.0))
}

/// Closes the overlay when it loses the focus, the way a menu does.
///
/// A fresh overlay has the keyboard focus but usually not the pointer. Where
/// the focus follows the pointer, the first mouse movement over another
/// window would close it before the user got there, so hiding only starts
/// once the user has been in the panel.
#[derive(Debug, Default)]
struct AutoHide {
    enabled: bool,
    engaged: bool,
    lost_at: Option<Instant>,
}

impl AutoHide {
    /// Returns true when the panel should close now. `engaged`: the pointer
    /// is inside the panel or a key is down; `busy`: a drag is in progress
    /// or a question is waiting for an answer.
    fn update(&mut self, now: Instant, focused: bool, engaged: bool, busy: bool) -> bool {
        if !self.enabled {
            return false;
        }
        if focused {
            self.engaged |= engaged;
            self.lost_at = None;
            return false;
        }
        if !self.engaged || busy {
            self.lost_at = None;
            return false;
        }
        let since = *self.lost_at.get_or_insert(now);
        now.duration_since(since) >= AUTOHIDE_GRACE
    }

    fn pending(&self) -> bool {
        self.lost_at.is_some()
    }
}

/// How the panel was asked to open.
pub struct Launch {
    pub socket: PathBuf,
    /// Small borderless panel (the default) rather than a regular window.
    pub overlay: bool,
    pub autohide: bool,
    /// Section to unfold regardless of what was open last time.
    pub section: Option<Section>,
    /// The single-instance claim of an overlay.
    pub instance: Option<Primary>,
}

pub struct App {
    link: Link,
    socket: PathBuf,
    overlay: bool,
    autohide: AutoHide,
    instance: Option<Primary>,
    /// Set by a later invocation that wants this panel closed.
    close_requested: Arc<AtomicBool>,
    /// The window has been moved to its corner (X11).
    placed: bool,
    /// A question is on screen; the overlay must not vanish under it.
    confirming: bool,
    limits: LimitsDraft,
    clocks: ClocksDraft,
    curves: [CurveDraft; 3],
    fan_tab: Fan,
    battery: Draft<u8>,
    rgb: Draft<KbdRgb>,
    brightness: Draft<u8>,
    zones: Draft<LightingZones>,
    new_mode: Option<NewMode>,
    open: OpenSections,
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

/// "CPU sustained (PL1 / SPL)" → "CPU sustained"; the rest goes into the
/// tooltip, the panel is narrow.
fn short_label(label: &str) -> &str {
    label.split(" (").next().unwrap_or(label).trim()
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

/// The readings of the sensor line, each with the colour of its value.
fn sensor_items(status: &Status, sensors: &Sensors) -> Vec<(String, String, Color32)> {
    let mut items = Vec::new();
    match sensors.cpu_temp {
        Some(t) => items.push(("CPU".to_string(), format!("{t:.0} °C"), temp_color(t))),
        None => items.push(("CPU".to_string(), "n/a".to_string(), theme::TEXT_WEAK)),
    }
    if status.gpu.supported() || status.gpu.dgpu.is_some() {
        let (text, color) = match (&status.gpu.dgpu, sensors.gpu_active, sensors.gpu_temp) {
            (None, _, _) => ("off".to_string(), theme::TEXT_WEAK),
            (_, false, _) => ("asleep".to_string(), theme::TEXT_WEAK),
            (_, true, Some(t)) => {
                let power = sensors
                    .gpu_power_w
                    .map(|w| format!(" {w:.0} W"))
                    .unwrap_or_default();
                (format!("{t:.0} °C{power}"), temp_color(t))
            }
            (_, true, None) => ("awake".to_string(), theme::TEXT),
        };
        items.push(("GPU".to_string(), text, color));
    }
    let rpm: Vec<String> = [
        sensors.cpu_fan_rpm,
        sensors.gpu_fan_rpm,
        sensors.mid_fan_rpm,
    ]
    .into_iter()
    .flatten()
    .map(|rpm| rpm.to_string())
    .collect();
    if !rpm.is_empty() {
        let caption = if rpm.len() == 1 { "Fan" } else { "Fans" };
        items.push((
            caption.to_string(),
            format!("{} rpm", rpm.join(" / ")),
            theme::TEXT,
        ));
    }
    if let Some(percent) = sensors
        .battery_percent
        .or(status.battery.as_ref().and_then(|b| b.percent))
    {
        let power = sensors
            .battery_power_w
            .filter(|w| w.abs() >= 0.5)
            .map(|w| format!(" {w:+.0} W"))
            .unwrap_or_default();
        items.push((
            "Battery".to_string(),
            format!("{percent}%{power}"),
            if percent <= 15 {
                theme::WARNING
            } else {
                theme::TEXT
            },
        ));
    }
    items
}

// ---------------------------------------------------------------------------
// Layout helpers
// ---------------------------------------------------------------------------

fn weak(text: impl Into<String>) -> RichText {
    RichText::new(text).color(theme::TEXT_WEAK)
}

fn card_frame() -> Frame {
    Frame::new()
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::CARD_STROKE))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(10, 6))
}

/// Small caption above a row of controls, with a detail on the right.
fn caption(ui: &mut Ui, title: &str, detail: &str) {
    ui.horizontal(|ui| {
        ui.label(weak(title).size(11.5));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add(Label::new(weak(detail).size(11.5)).truncate());
        });
    });
}

/// A foldable card. The whole header row is the handle.
fn section(
    ui: &mut Ui,
    title: &str,
    summary: &str,
    open: &mut bool,
    body: impl FnOnce(&mut Ui),
) -> bool {
    let mut toggled = false;
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::click());
        if response.clicked() {
            *open = !*open;
            toggled = true;
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::DisclosureTriangle, true, *open, title)
        });
        let painter = ui.painter();
        let color = if response.hovered() {
            Color32::WHITE
        } else {
            theme::TEXT
        };
        // Chevron: pointing right when folded, down when open.
        let c = egui::pos2(rect.left() + 5.0, rect.center().y);
        let points = if *open {
            vec![
                c + vec2(-4.5, -2.5),
                c + vec2(4.5, -2.5),
                c + vec2(0.0, 3.5),
            ]
        } else {
            vec![
                c + vec2(-2.5, -4.5),
                c + vec2(3.5, 0.0),
                c + vec2(-2.5, 4.5),
            ]
        };
        painter.add(egui::Shape::convex_polygon(
            points,
            theme::TEXT_WEAK,
            Stroke::NONE,
        ));
        let title_rect = painter.text(
            egui::pos2(rect.left() + 18.0, rect.center().y),
            Align2::LEFT_CENTER,
            title,
            FontId::proportional(13.5),
            color,
        );
        if !summary.is_empty() {
            let room = rect.right() - title_rect.right() - 12.0;
            let galley = painter.layout_no_wrap(
                summary.to_string(),
                FontId::proportional(11.5),
                theme::TEXT_WEAK,
            );
            if galley.size().x <= room {
                painter.galley(
                    egui::pos2(
                        rect.right() - galley.size().x,
                        rect.center().y - galley.size().y / 2.0,
                    ),
                    galley,
                    theme::TEXT_WEAK,
                );
            }
        }
        if *open {
            ui.add_space(2.0);
            body(ui);
        }
    });
    toggled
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

/// Buttons per row for `count` choices in a narrow panel.
fn per_row(count: usize) -> usize {
    match count {
        0..=4 => count.max(1),
        5 | 6 | 9 => 3,
        _ => 4,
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
    ui.add_enabled_ui(enabled, |ui| ui.add_sized(size, button.truncate()))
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
            // Selectable, so the text can be highlighted and copied with Ctrl+C.
            ui.add(Label::new(RichText::new(text).color(color)).selectable(true));
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                if ui
                    .small_button(RichText::new("Copy").size(11.0))
                    .on_hover_text("Copy this message to the clipboard")
                    .clicked()
                {
                    ui.ctx().copy_text(text.to_owned());
                }
            });
        });
}

/// A small square button whose glyph is drawn by `paint`.
fn icon_button(
    ui: &mut Ui,
    selected: bool,
    tooltip: &str,
    paint: impl FnOnce(&egui::Painter, egui::Rect, Color32),
) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tooltip));
    if response.hovered() || selected {
        ui.painter().rect_filled(
            rect,
            6.0,
            if response.hovered() {
                theme::WIDGET_HOVER
            } else {
                theme::WIDGET
            },
        );
    }
    let color = if response.hovered() {
        Color32::WHITE
    } else {
        theme::TEXT_WEAK
    };
    paint(ui.painter(), rect.shrink(7.0), color);
    response.on_hover_text(tooltip)
}

fn paint_close(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let stroke = Stroke::new(1.6, color);
    painter.line_segment([rect.left_top(), rect.right_bottom()], stroke);
    painter.line_segment([rect.right_top(), rect.left_bottom()], stroke);
}

/// Three sliders, the usual sign for settings.
fn paint_settings(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let stroke = Stroke::new(1.4, color);
    for (row, knob) in [(0.0, 0.7), (0.5, 0.25), (1.0, 0.6)] {
        let y = rect.top() + rect.height() * row;
        painter.hline(rect.x_range(), y, stroke);
        painter.circle_filled(egui::pos2(rect.left() + rect.width() * knob, y), 2.4, color);
    }
}

// ---------------------------------------------------------------------------
// The application
// ---------------------------------------------------------------------------

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, launch: Launch) -> Self {
        // At the end of each pass, after egui's own end-of-pass work: Ctrl+C
        // on selected label text is only issued then, after `ui` returned.
        cc.egui_ctx.on_end_pass(
            "wl-copy",
            std::sync::Arc::new(|ui: &mut egui::Ui| hand_copies_to_wl_copy(ui.ctx())),
        );
        theme::apply(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let link = Link::start(
            launch.socket.clone(),
            true,
            Arc::new(move || ctx.request_repaint()),
        );

        let close_requested = Arc::new(AtomicBool::new(false));
        if let Some(primary) = &launch.instance {
            let ctx = cc.egui_ctx.clone();
            let flag = close_requested.clone();
            // Without the listener the panel still works; it just cannot be
            // toggled from outside.
            let _ = primary.listen(move |message| {
                match message {
                    Message::Toggle => flag.store(true, Ordering::Relaxed),
                    Message::Show => ctx.send_viewport_cmd(ViewportCommand::Focus),
                }
                ctx.request_repaint();
            });
        }

        let mut open = OpenSections::load();
        if let Some(section) = launch.section {
            *open.get_mut(section) = true;
        }
        Self {
            link,
            socket: launch.socket,
            overlay: launch.overlay,
            autohide: AutoHide {
                enabled: launch.overlay && launch.autohide,
                ..AutoHide::default()
            },
            instance: launch.instance,
            close_requested,
            placed: false,
            confirming: false,
            limits: LimitsDraft::default(),
            clocks: ClocksDraft::default(),
            curves: Default::default(),
            fan_tab: Fan::Cpu,
            battery: Draft::default(),
            rgb: Draft::default(),
            brightness: Draft::default(),
            zones: Draft::default(),
            new_mode: None,
            open,
        }
    }

    fn sync(&mut self, status: &Status) {
        self.limits.sync(status);
        self.clocks.sync(status);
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
            // Before anything was set only the keyboard's own states are
            // known (WMI); the other zones start from the usual default.
            let zones = keyboard.zones.unwrap_or_else(|| LightingZones {
                keyboard: keyboard.rgb_state.unwrap_or_default(),
                ..LightingZones::default()
            });
            self.zones.sync(&zones, self.link.is_busy(KEY_ZONES));
        }
        if let Some((fan, curve)) = self.link.take_loaded_curve() {
            let draft = &mut self.curves[slot(fan)];
            draft.points = curve;
            draft.allow_unsafe = false;
        }
    }

    fn close(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    // -- window behaviour ---------------------------------------------------

    /// Requests to close that do not depend on what is on screen.
    fn early_window_events(&mut self, ctx: &egui::Context) {
        if !self.overlay {
            return;
        }
        if self.close_requested.swap(false, Ordering::Relaxed) {
            self.close(ctx);
        }
        // Escape first closes an open list or leaves a text field.
        let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if escape && !ctx.any_popup_open() && !ctx.text_edit_focused() {
            self.close(ctx);
        }
        // Wayland leaves the placement to the compositor (see the README
        // for window rules); on X11 the window goes to the corner itself.
        if !self.placed && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            if let Some(monitor) = ctx.input(|i| i.viewport().monitor_size) {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(corner_position(
                    monitor,
                    OVERLAY_SIZE,
                )));
                self.placed = true;
            }
        }
    }

    /// Close the overlay once the focus has gone elsewhere.
    fn autohide(&mut self, ctx: &egui::Context) {
        let (focused, engaged) = ctx.input(|i| {
            (
                i.focused,
                i.pointer.has_pointer() || !i.keys_down.is_empty(),
            )
        });
        let busy = self.confirming
            || ctx.dragged_id().is_some()
            || ctx.egui_is_using_pointer()
            || ctx.any_popup_open()
            || ctx.text_edit_focused();
        if self.autohide.update(Instant::now(), focused, engaged, busy) {
            if let Some(instance) = &self.instance {
                instance.paths().mark_dismissed();
            }
            self.close(ctx);
        } else if self.autohide.pending() {
            ctx.request_repaint_after(AUTOHIDE_GRACE / 2);
        }
    }

    // -- fixed parts ----------------------------------------------------------

    fn header(&mut self, ui: &mut Ui, status: Option<&Status>, snap: &Snapshot) {
        if self.overlay {
            // The header doubles as a handle to move the panel. It is laid
            // down first so that the buttons end up on top of it.
            let handle =
                egui::Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), 24.0));
            let drag = ui.interact(handle, ui.scope_id().with("move"), Sense::drag());
            if drag.drag_started() {
                ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
            }
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new("asus-helper").size(15.5).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                if self.overlay && icon_button(ui, false, "Close (Esc)", paint_close).clicked() {
                    self.close(ui.ctx());
                }
                // The settings are the daemon's; without it there are none.
                if status.is_some()
                    && icon_button(ui, self.open.settings, "Settings", paint_settings).clicked()
                {
                    self.open.settings = !self.open.settings;
                }
                ui.add_space(4.0);
                let (color, text) = if snap.connected {
                    (theme::OK, "Connected to the daemon")
                } else {
                    (theme::DANGER, "The daemon is not reachable")
                };
                let (rect, dot) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter().circle_filled(rect.center(), 3.5, color);
                dot.on_hover_text(text);
                ui.add_space(4.0);
                if let Some(model) = status.and_then(|s| s.model.as_deref()) {
                    // What is left of the row, model name cut short if needed.
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(Label::new(weak(short_model(model)).size(11.5)).truncate());
                    });
                }
            });
        });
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
                } else {
                    if ui.small_button("Dismiss").clicked() {
                        self.link.dismiss_notice();
                    }
                    if ui
                        .small_button("Copy")
                        .on_hover_text("Copy this message to the clipboard")
                        .clicked()
                    {
                        ui.ctx().copy_text(notice.text.clone());
                    }
                }
                ui.add(
                    Label::new(RichText::new(&notice.text).color(color).size(12.0))
                        .wrap()
                        .selectable(true),
                );
            }
            None => {
                let version = snap
                    .status
                    .as_ref()
                    .map(|s| format!("asus-helperd {}", s.version))
                    .unwrap_or_default();
                ui.label(weak(version).size(10.5));
            }
        });
    }

    fn unreachable(&self, ui: &mut Ui, snap: &Snapshot) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.2);
            ui.label(
                RichText::new("The asus-helper daemon is not reachable")
                    .size(15.0)
                    .color(theme::WARNING),
            );
            ui.add_space(6.0);
            match &snap.error {
                // The first line says what happened; the rest is advice
                // that is repeated below.
                Some(error) => ui.add(
                    Label::new(weak(error.lines().next().unwrap_or_default())).selectable(true),
                ),
                None => ui.label(weak(format!("Socket: {}", self.socket.display()))),
            };
            ui.add_space(12.0);
            ui.label("Start it with");
            ui.monospace("sudo systemctl enable --now asus-helperd");
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                // Centre the spinner row.
                ui.add_space((ui.available_width() - 110.0).max(0.0) / 2.0);
                ui.spinner();
                ui.label(weak("retrying…"));
            });
        });
    }

    // -- always visible rows ------------------------------------------------

    fn modes(&self, ui: &mut Ui, status: &Status) {
        if status.mode.profiles.is_empty() {
            ui.label(weak("Performance modes are not supported on this machine.").size(11.5));
            return;
        }
        let detail = match status.mode.profile {
            Some(profile) => format!("firmware profile: {profile}"),
            None => String::new(),
        };
        caption(ui, "Mode", &detail);
        let modes = &status.mode.modes;
        button_grid(
            ui,
            modes.len(),
            per_row(modes.len()),
            34.0,
            |ui, i, size| {
                let mode = &modes[i];
                let selected = mode.name == status.mode.active;
                let response = choice_button(
                    ui,
                    size,
                    &mode.name,
                    selected,
                    theme::mode_color(mode),
                    true,
                );
                if response.clicked() && !selected {
                    self.link.send(Request::SetMode {
                        name: mode.name.clone(),
                    });
                }
            },
        );
    }

    fn gpu(&mut self, ui: &mut Ui, status: &Status, sensors: &Sensors) {
        let gpu = &status.gpu;
        if !gpu.supported() {
            return;
        }
        let link = &self.link;
        let state = match (&gpu.dgpu, gpu.effective) {
            (_, Some(GpuMode::Eco)) | (None, _) => "dGPU powered off".to_string(),
            (Some(_), _) if sensors.gpu_active => {
                let mut parts = vec!["dGPU active".to_string()];
                if let Some(util) = sensors.gpu_util {
                    parts.push(format!("{util:.0}%"));
                }
                parts.join(" · ")
            }
            // The sensor stream is fresher than the status snapshot.
            (Some(_), _) => "dGPU asleep".to_string(),
        };
        caption(ui, "GPU", &state);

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
        // Only what this machine can do.
        let offered: Vec<(GpuMode, &str)> = HELP
            .into_iter()
            .filter(|(mode, _)| gpu.supports(*mode))
            .collect();
        button_grid(ui, offered.len(), offered.len(), 30.0, |ui, i, size| {
            let (mode, help) = offered[i];
            let selected = gpu.mode == Some(mode);
            let response = choice_button(ui, size, mode.label(), selected, theme::GPU, true)
                .on_hover_text(help);
            if response.clicked() {
                link.send(Request::SetGpuMode { mode, force: false });
            }
        });

        let effective = gpu.effective.map_or("unknown", |m| m.label());
        match gpu.mode {
            None => {
                ui.label(
                    weak(format!(
                        "Currently {effective}. The GPU is left alone until you pick a mode."
                    ))
                    .size(11.5),
                );
            }
            Some(mode)
                if Some(mode.resolve(status.sensors.ac_online)) != gpu.effective
                    && !gpu.pending_reboot =>
            {
                ui.label(weak(format!("Currently {effective}")).size(11.5));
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
        // Only programs can be closed: while the display server holds the
        // dGPU, forcing it off would hang the session, so there is nothing
        // to ask.
        let closable =
            !gpu.holders.is_empty() && !gpu.holders.iter().any(|h| h.is_display_server());
        if let (Some(mode), true) = (gpu.mode, closable) {
            // A question the user has to answer: keep the panel open.
            self.confirming = true;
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
    }

    fn sensors(&self, ui: &mut Ui, status: &Status, sensors: &Sensors) {
        let items = sensor_items(status, sensors);
        Frame::new()
            .fill(theme::CARD)
            .stroke(Stroke::new(1.0, theme::CARD_STROKE))
            .corner_radius(8)
            .inner_margin(Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(4.0, 2.0);
                    for (i, (title, value, color)) in items.iter().enumerate() {
                        if i > 0 {
                            ui.label(weak("·").size(12.0));
                        }
                        ui.label(weak(title).size(12.0));
                        ui.label(RichText::new(value).size(12.0).strong().color(*color));
                    }
                });
            });
    }

    fn battery(&mut self, ui: &mut Ui, status: &Status) {
        let Some(battery) = status.battery.as_ref().filter(|b| b.limit_supported) else {
            return;
        };
        let link = &self.link;
        let draft = &mut self.battery;
        let Some(value) = draft.value.as_mut() else {
            return;
        };
        ui.horizontal(|ui| {
            ui.label("Charge limit");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(Button::new("Full once").selected(battery.full_charge))
                    .on_hover_text(
                        "Charge to 100% this one time; the limit comes back when the \
                         charger is unplugged",
                    )
                    .clicked()
                {
                    link.send(Request::SetFullCharge {
                        enabled: !battery.full_charge,
                    });
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().slider_width = (ui.available_width() - 58.0).max(60.0);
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
            });
        });
    }

    // -- settings -------------------------------------------------------------

    fn settings(&mut self, ui: &mut Ui, status: &Status) {
        let link = &self.link;
        let new_mode = &mut self.new_mode;
        let autohide = &mut self.autohide;
        let overlay = self.overlay;
        let socket = &self.socket;
        let mut open_window = false;
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Settings").strong().size(13.5));

            let modes = &status.mode.modes;
            let auto = &status.mode.auto;
            if !status.mode.profiles.is_empty() {
                let mut enabled = auto.enabled;
                let toggled = ui
                    .checkbox(&mut enabled, "Switch mode with the power source")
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
                    ui.horizontal(|ui| {
                        for (label, id, current, on_ac) in [
                            ("On AC", "auto_ac", &auto.on_ac, true),
                            ("On battery", "auto_battery", &auto.on_battery, false),
                        ] {
                            ui.label(weak(label));
                            ComboBox::from_id_salt(id)
                                .width(84.0)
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
                    });
                }

                ui.horizontal(|ui| {
                    if new_mode.is_none() && ui.button("New custom mode").clicked() {
                        *new_mode = Some(NewMode {
                            name: String::new(),
                            base: status
                                .active_mode()
                                .map_or(Profile::Balanced, |mode| mode.base),
                        });
                    }
                    if let Some(active) = status.active_mode().filter(|m| !m.is_builtin()) {
                        if ui.button(format!("Delete \"{}\"", active.name)).clicked() {
                            link.send(Request::DeleteMode {
                                name: active.name.clone(),
                            });
                        }
                    }
                });
                let mut done = false;
                if let Some(new) = new_mode.as_mut() {
                    ui.horizontal(|ui| {
                        ui.add(
                            TextEdit::singleline(&mut new.name)
                                .hint_text("Name")
                                .desired_width(104.0),
                        );
                        ComboBox::from_id_salt("new_mode_base")
                            .width(80.0)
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
                            done = true;
                        }
                        if ui.button("Cancel").clicked() {
                            done = true;
                        }
                    });
                }
                if done {
                    *new_mode = None;
                }
            }

            if overlay {
                let mut keep = !autohide.enabled;
                if ui
                    .checkbox(&mut keep, "Keep this panel open")
                    .on_hover_text(
                        "Do not close the panel when another window gets the focus \
                         (until it is closed; --no-autohide does the same)",
                    )
                    .changed()
                {
                    autohide.enabled = !keep;
                }
                if ui
                    .button("Open as a regular window")
                    .on_hover_text("A resizable window with a title bar (asus-helper-gui --window)")
                    .clicked()
                {
                    open_window = true;
                }
            }
        });
        // A name being typed must not be lost to a stray focus change.
        self.confirming |= self.new_mode.is_some();
        if open_window {
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("asus-helper-gui"));
            let spawned = std::process::Command::new(exe)
                .arg("--window")
                .arg("--socket")
                .arg(socket)
                .stdin(std::process::Stdio::null())
                .spawn();
            if spawned.is_ok() {
                self.close(ui.ctx());
            }
        }
    }

    // -- foldable sections ------------------------------------------------------

    fn fans_and_power(&mut self, ui: &mut Ui, status: &Status, sensors: &Sensors) {
        let fans: Vec<Fan> = status
            .fans
            .iter()
            .filter(|f| f.curve_supported)
            .map(|f| f.fan)
            .collect();
        if fans.is_empty() && status.limits.is_empty() {
            return;
        }
        let mut summary = Vec::new();
        if let Some(mode) = status.active_mode() {
            match mode.limits.len() {
                0 => {}
                1 => summary.push("1 custom limit".to_string()),
                n => summary.push(format!("{n} custom limits")),
            }
            if Fan::ALL.into_iter().any(|fan| mode.curve(fan).is_some()) {
                summary.push("custom curve".to_string());
            }
        }
        let mut open = self.open.fans;
        let toggled = section(ui, "Fans & Power", &summary.join(" · "), &mut open, |ui| {
            self.power_limits(ui, status);
            if status.gpu.clocks.is_some() {
                ui.add_space(2.0);
                ui.separator();
                self.gpu_clocks(ui, status);
            }
            if !fans.is_empty() {
                if !status.limits.is_empty() {
                    ui.add_space(2.0);
                    ui.separator();
                }
                self.fan_curves(ui, status, sensors, &fans);
            }
        });
        if toggled {
            self.open.fans = open;
            self.open.save();
        }
    }

    fn power_limits(&mut self, ui: &mut Ui, status: &Status) {
        if status.limits.is_empty() {
            return;
        }
        let link = &self.link;
        let draft = &mut self.limits;
        let mode_name = status.mode.active.clone();
        caption(ui, "Power limits", &format!("for {mode_name}"));
        for limit in &status.limits {
            let Some(edit) = draft.edits.get_mut(&limit.name) else {
                continue;
            };
            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    vec2(LIMIT_LABEL_WIDTH, 24.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        // Same width for every row so the sliders line up.
                        ui.set_min_width(LIMIT_LABEL_WIDTH);
                        ui.checkbox(&mut edit.custom, short_label(&limit.label))
                            .on_hover_text(format!(
                                "{}\n{}: {} to {} {}",
                                limit.label, limit.name, limit.min, limit.max, limit.unit
                            ));
                    },
                );
                if !limit.adjustable {
                    ui.label(weak("fixed right now").size(11.5))
                        .on_hover_text("The firmware does not let this limit be changed in the current power state");
                } else if edit.custom {
                    edit.value = edit.value.clamp(limit.min, limit.max);
                    ui.spacing_mut().slider_width = (ui.available_width() - 62.0).max(60.0);
                    ui.add(
                        Slider::new(&mut edit.value, limit.min..=limit.max)
                            .step_by(limit.step.max(1) as f64)
                            .suffix(format!(" {}", limit.unit)),
                    );
                } else {
                    ui.add(Label::new(weak(limit_in_force(limit)).size(11.5)).truncate());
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
            let off_default = status
                .limits
                .iter()
                .any(|l| l.adjustable && l.default.is_some() && l.current != l.default);
            if ui
                .add_enabled(has_custom || off_default, Button::new("Reset to defaults"))
                .on_hover_text(
                    "Remove the custom limits of this mode and write the default values back",
                )
                .clicked()
            {
                link.send(Request::ResetLimits {
                    mode: Some(mode_name.clone()),
                    names: Vec::new(),
                });
            }
            if draft.dirty() {
                ui.label(weak("not applied yet").size(11.5));
            }
        });
    }

    fn gpu_clocks(&mut self, ui: &mut Ui, status: &Status) {
        let Some(clocks) = &status.gpu.clocks else {
            return;
        };
        let link = &self.link;
        let draft = &mut self.clocks;
        let mode_name = status.mode.active.clone();
        caption(ui, "GPU clocks", &format!("for {mode_name}"));
        let ranges = clocks.ranges.unwrap_or_else(ClockRanges::safe);
        let row = |ui: &mut Ui, label: &str, tip: &str, add: &mut dyn FnMut(&mut Ui)| {
            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    vec2(LIMIT_LABEL_WIDTH, 24.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.set_min_width(LIMIT_LABEL_WIDTH);
                        ui.label(label).on_hover_text(tip);
                    },
                );
                ui.spacing_mut().slider_width = (ui.available_width() - 70.0).max(60.0);
                add(ui);
            });
        };
        row(
            ui,
            "Core offset",
            "Added to every core clock step. Too much makes games or training crash; raise it in small steps.",
            &mut |ui| {
                draft.core = draft.core.clamp(ranges.core_offset.0, ranges.core_offset.1);
                ui.add(
                    Slider::new(&mut draft.core, ranges.core_offset.0..=ranges.core_offset.1)
                        .step_by(5.0)
                        .suffix(" MHz"),
                );
            },
        );
        row(
            ui,
            "Memory offset",
            "NVML units: the memory clock nvidia-smi reports rises by half of this. Helps memory-bound work such as LLM inference.",
            &mut |ui| {
                draft.mem = draft.mem.clamp(ranges.mem_offset.0, ranges.mem_offset.1);
                ui.add(
                    Slider::new(&mut draft.mem, ranges.mem_offset.0..=ranges.mem_offset.1)
                        .step_by(25.0)
                        .suffix(" MHz"),
                );
            },
        );
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                vec2(LIMIT_LABEL_WIDTH, 24.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_min_width(LIMIT_LABEL_WIDTH);
                    ui.checkbox(&mut draft.cap_on, "Max clock").on_hover_text(
                        "Cap the core clock: quieter, cooler and less power under load",
                    );
                },
            );
            if draft.cap_on {
                draft.cap = draft.cap.clamp(ranges.max_clock.0, ranges.max_clock.1);
                ui.spacing_mut().slider_width = (ui.available_width() - 70.0).max(60.0);
                ui.add(
                    Slider::new(&mut draft.cap, ranges.max_clock.0..=ranges.max_clock.1)
                        .step_by(15.0)
                        .suffix(" MHz"),
                );
            } else {
                ui.label(weak("no cap").size(11.5));
            }
        });
        ui.horizontal(|ui| {
            if ui
                .add_enabled(draft.dirty(), Button::new("Apply"))
                .clicked()
            {
                // One request with every offset spelled out (0 removes one),
                // so the clocks in force never drop to stock in between.
                // Only an unticked cap needs a reset of its own.
                link.send(Request::SetGpuClocks {
                    mode: Some(mode_name.clone()),
                    clocks: GpuClocks {
                        core_offset: Some(draft.core),
                        mem_offset: Some(draft.mem),
                        max_clock: draft.cap_on.then_some(draft.cap),
                    },
                });
                let had_cap = draft
                    .base
                    .as_ref()
                    .is_some_and(|(_, c)| c.max_clock.is_some());
                if !draft.cap_on && had_cap {
                    link.send(Request::ResetGpuClocks {
                        mode: Some(mode_name.clone()),
                        fields: vec![ClockField::MaxClock],
                    });
                }
            }
            let stored = draft.base.as_ref().is_some_and(|(_, c)| !c.is_default());
            if ui
                .add_enabled(stored, Button::new("Reset"))
                .on_hover_text("Back to the driver's default clocks")
                .clicked()
            {
                link.send(Request::ResetGpuClocks {
                    mode: Some(mode_name.clone()),
                    fields: Vec::new(),
                });
            }
            let note = if draft.dirty() {
                "not applied yet".to_string()
            } else if !clocks.dgpu_present {
                "dGPU off (Eco): applied when it is on".to_string()
            } else if !clocks.dgpu_awake {
                "applied when the dGPU wakes".to_string()
            } else {
                String::new()
            };
            if !note.is_empty() {
                ui.label(weak(note).size(11.5));
            }
        });
        if let Some(message) = &clocks.message {
            banner(ui, theme::DANGER, message);
        }
    }

    fn fan_curves(&mut self, ui: &mut Ui, status: &Status, sensors: &Sensors, fans: &[Fan]) {
        if !fans.contains(&self.fan_tab) {
            self.fan_tab = fans[0];
        }
        let link = &self.link;
        let fan_tab = &mut self.fan_tab;
        let Some(fan_status) = status.fan(*fan_tab) else {
            return;
        };
        let mode_name = status.mode.active.clone();
        let accent = status
            .active_mode()
            .map_or(theme::ACCENT, theme::mode_color);

        ui.horizontal(|ui| {
            ui.label(weak("Fan curve").size(11.5));
            for candidate in fans {
                let label = match candidate {
                    Fan::Cpu => "CPU",
                    Fan::Gpu => "GPU",
                    Fan::Mid => "Mid",
                };
                if ui.selectable_label(*fan_tab == *candidate, label).clicked() {
                    *fan_tab = *candidate;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(rpm) = fan_status.rpm {
                    ui.label(weak(format!("{rpm} rpm")).size(11.5));
                }
            });
        });
        // The tab may have changed just now; the next frame shows it.
        let fan = fan_status.fan;
        let draft = &mut self.curves[slot(fan)];
        let dirty = draft.dirty();

        let (text, color) = match (draft.is_custom(), fan_status.curve_enabled) {
            (true, true) => ("Custom curve active", accent),
            (true, false) => ("Custom curve is not active", theme::WARNING),
            (false, true) => ("Firmware curve", theme::TEXT_WEAK),
            (false, false) => ("Controlled by the firmware", theme::TEXT_WEAK),
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(text).color(color).size(12.0));
            if dirty {
                ui.label(weak("· edited, not applied").size(12.0));
            }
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
            ui.add(Label::new(RichText::new(e.to_string()).color(theme::DANGER)).selectable(true));
        } else if !safe {
            // The guard asks for a decision; do not vanish meanwhile.
            self.confirming |= dirty;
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
            let can_apply =
                valid.is_ok() && (safe || draft.allow_unsafe) && (dirty || !draft.is_custom());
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
                .button("Firmware default")
                .on_hover_text("Read the firmware's own curve for this profile into the editor")
                .clicked()
            {
                link.send(Request::DefaultFanCurve { fan });
            }
        });
    }

    fn keyboard_and_lighting(&mut self, ui: &mut Ui, status: &Status) {
        if status.keyboard.is_none() && status.accessories.is_empty() {
            return;
        }
        let summary = match (&status.keyboard, self.brightness.value) {
            (Some(keyboard), Some(level)) => {
                format!(
                    "backlight {}",
                    backlight_label(level, keyboard.max_brightness).to_lowercase()
                )
            }
            _ => String::new(),
        };
        let mut open = self.open.keyboard;
        let toggled = section(ui, "Keyboard & Lighting", &summary, &mut open, |ui| {
            if let Some(keyboard) = &status.keyboard {
                self.backlight(ui, keyboard);
                self.colour(ui, keyboard);
                self.zones(ui, keyboard);
            }
            for accessory in &status.accessories {
                ui.label(weak(accessory.to_string()).size(11.5));
            }
        });
        if toggled {
            self.open.keyboard = open;
            self.open.save();
        }
    }

    fn backlight(&mut self, ui: &mut Ui, keyboard: &KeyboardStatus) {
        let link = &self.link;
        let brightness = &mut self.brightness;
        ui.horizontal(|ui| {
            ui.label("Backlight");
            let max = keyboard.max_brightness;
            for level in 0..=max {
                let selected = brightness.value == Some(level);
                if ui
                    .add(Button::new(backlight_label(level, max)).selected(selected))
                    .clicked()
                    && !selected
                {
                    brightness.value = Some(level);
                    brightness.touch();
                    link.send_latest(KEY_BRIGHTNESS, Request::SetKbdBrightness { level });
                }
            }
        });
    }

    fn colour(&mut self, ui: &mut Ui, keyboard: &KeyboardStatus) {
        if !keyboard.rgb_supported {
            return;
        }
        let link = &self.link;
        let rgb_draft = &mut self.rgb;
        let Some(rgb) = rgb_draft.value.as_mut() else {
            return;
        };
        let before = *rgb;
        let mut save = false;
        ui.horizontal(|ui| {
            ui.label("Colour");
            let mut color = [rgb.color.r, rgb.color.g, rgb.color.b];
            ui.add_enabled_ui(rgb.mode != RgbMode::Cycle, |ui| {
                ui.color_edit_button_srgb(&mut color);
            });
            rgb.color = Color::new(color[0], color[1], color[2]);
            ComboBox::from_id_salt("rgb_mode")
                .width(84.0)
                .selected_text(rgb.mode.label())
                .show_ui(ui, |ui| {
                    for mode in RgbMode::ALL {
                        ui.selectable_value(&mut rgb.mode, mode, mode.label());
                    }
                });
            ui.add_enabled_ui(rgb.mode != RgbMode::Static, |ui| {
                ComboBox::from_id_salt("rgb_speed")
                    .width(66.0)
                    .selected_text(rgb.speed.label())
                    .show_ui(ui, |ui| {
                        for speed in RgbSpeed::ALL {
                            ui.selectable_value(&mut rgb.speed, speed, speed.label());
                        }
                    });
            });
            // Over USB the set and apply reports are always sent; only the
            // WMI route has a separate "save".
            if keyboard.rgb_backend != Some(RgbBackend::Usb) {
                save = ui
                    .button("Save")
                    .on_hover_text("Store this effect in the keyboard so it survives a reboot")
                    .clicked();
            }
        });
        let rgb = *rgb;
        if rgb != before || save {
            rgb_draft.touch();
            link.send_latest(KEY_RGB, Request::SetKbdRgb { rgb, save });
        }
    }

    /// Per zone and power state: is the light on?
    fn zones(&mut self, ui: &mut Ui, keyboard: &KeyboardStatus) {
        if !keyboard.rgb_state_supported && !keyboard.zones_supported {
            return;
        }
        let link = &self.link;
        let draft = &mut self.zones;
        let Some(zones) = draft.value.as_mut() else {
            return;
        };
        let before = *zones;
        // Without a USB controller only the keyboard can be switched.
        let shown: &[LightZone] = if keyboard.zones_supported {
            &LightZone::ALL
        } else {
            &[LightZone::Keyboard]
        };
        ui.add_space(2.0);
        ui.label(weak("Lights that stay on, by power state").size(11.5));
        egui::Grid::new("zones")
            .num_columns(5)
            .spacing(vec2(14.0, 3.0))
            .min_col_width(40.0)
            .show(ui, |ui| {
                ui.label("");
                for title in ["Boot", "Awake", "Sleep", "Shutdown"] {
                    ui.label(weak(title).size(11.5));
                }
                ui.end_row();
                for zone in shown {
                    ui.label(zone.label());
                    let states = zones.get_mut(*zone);
                    for (state, name) in [
                        (&mut states.boot, "boot"),
                        (&mut states.awake, "awake"),
                        (&mut states.sleep, "sleep"),
                        (&mut states.shutdown, "shutdown"),
                    ] {
                        let response = ui.checkbox(state, "");
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::Role::CheckBox,
                                true,
                                format!("{} during {name}", zone.label()),
                            )
                        });
                    }
                    ui.end_row();
                }
            });
        if keyboard.zones_supported {
            ui.label(weak("A zone this model does not have ignores its switches.").size(11.0));
        }
        let zones = *zones;
        if zones != before {
            draft.touch();
            let request = if keyboard.zones_supported {
                Request::SetLightingZones { zones }
            } else {
                Request::SetKbdPowerStates {
                    state: zones.keyboard,
                }
            };
            link.send_latest(KEY_ZONES, request);
        }
    }

    fn other(&mut self, ui: &mut Ui, status: &Status) {
        if status.toggles.iter().all(|t| t.value.is_none()) {
            return;
        }
        let link = &self.link;
        let set = |toggle: &ToggleInfo, value: i64| {
            link.send(Request::SetAttr {
                name: toggle.name.clone(),
                value,
            });
        };
        let on: Vec<&str> = status
            .toggles
            .iter()
            .filter(|t| t.values == [0, 1] && t.value == Some(1))
            .map(|t| t.label.as_str())
            .collect();
        let mut open = self.open.other;
        let toggled = section(
            ui,
            "Other",
            &on.join(", ").to_lowercase(),
            &mut open,
            |ui| {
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
                        ui.horizontal(|ui| {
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
                        });
                    }
                }
            },
        );
        if toggled {
            self.open.other = open;
            self.open.save();
        }
    }

    fn body(&mut self, ui: &mut Ui, status: &Status, snap: &Snapshot) {
        let sensors = snap
            .sensors
            .clone()
            .unwrap_or_else(|| status.sensors.clone());
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            // Room for the scroll bar.
            ui.set_width(ui.available_width() - 8.0);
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
            if self.open.settings {
                self.settings(ui, status);
            }
            self.modes(ui, status);
            self.gpu(ui, status, &sensors);
            self.sensors(ui, status, &sensors);
            self.battery(ui, status);
            self.fans_and_power(ui, status, &sensors);
            self.keyboard_and_lighting(ui, status);
            self.other(ui, status);
            ui.add_space(4.0);
        });
    }
}

fn backlight_label(level: u8, max: u8) -> String {
    match (level, max) {
        (0, _) => "Off".to_string(),
        (1, 3) => "Low".to_string(),
        (2, 3) => "Medium".to_string(),
        (3, 3) => "High".to_string(),
        (n, _) => n.to_string(),
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let snap = self.link.snapshot();
        if let Some(status) = &snap.status {
            self.sync(status);
        }
        self.confirming = false;
        self.early_window_events(&ctx);

        let shell = if self.overlay {
            Frame::new()
                .fill(theme::PANEL)
                .stroke(Stroke::new(1.0, theme::PANEL_STROKE))
                .corner_radius(12)
                .inner_margin(Margin {
                    left: 12,
                    right: 6,
                    top: 8,
                    bottom: 6,
                })
        } else {
            Frame::new().fill(theme::BG).inner_margin(Margin {
                left: 12,
                right: 6,
                top: 8,
                bottom: 6,
            })
        };
        egui::CentralPanel::default().frame(shell).show(ui, |ui| {
            let status = snap.status.clone();
            egui::Panel::top("header")
                .show_separator_line(false)
                .frame(Frame::new().inner_margin(Margin {
                    left: 0,
                    right: 6,
                    top: 0,
                    bottom: 4,
                }))
                .show(ui, |ui| self.header(ui, status.as_deref(), &snap));
            egui::Panel::bottom("footer")
                .show_separator_line(false)
                .frame(Frame::new().inner_margin(Margin {
                    left: 0,
                    right: 6,
                    top: 4,
                    bottom: 0,
                }))
                .show(ui, |ui| self.footer(ui, &snap));
            egui::CentralPanel::default()
                .frame(Frame::new())
                .show(ui, |ui| match &status {
                    Some(status) => self.body(ui, status, &snap),
                    None => self.unreachable(ui, &snap),
                });
        });

        if self.overlay {
            self.autohide(&ctx);
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.overlay {
            // The panel draws its own rounded background.
            [0.0; 4]
        } else {
            theme::BG.to_normalized_gamma_f32()
        }
    }
}

/// On Wayland the program that copied text must keep running to hand it
/// over, and the panel closes as soon as another window is clicked, which
/// took the copied text with it. Copies (the Copy buttons and Ctrl+C on
/// selected text) therefore go to `wl-copy`, which keeps serving the
/// clipboard after the panel is gone. Without Wayland or `wl-copy`, egui's
/// own clipboard handling is left alone.
fn hand_copies_to_wl_copy(ctx: &egui::Context) {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    let texts: Vec<String> = ctx.output(|o| {
        o.commands
            .iter()
            .filter_map(|c| match c {
                egui::OutputCommand::CopyText(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    });
    for text in texts {
        if wl_copy(&text) {
            ctx.output_mut(|o| {
                o.commands
                    .retain(|c| !matches!(c, egui::OutputCommand::CopyText(t) if *t == text));
            });
        }
    }
}

fn wl_copy(text: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new("wl-copy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    // wl-copy forks a server and its first process exits right away.
    let ok = child.wait().is_ok_and(|s| s.success());
    written && ok
}

/// Window icon in the active accent colour.
pub fn window_icon() -> egui::IconData {
    let size = 128;
    egui::IconData {
        rgba: icon::render_rgba(size, icon::accent(Some(Profile::Quiet), false), 0.35, true),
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
    fn limit_labels_are_shortened_for_the_panel() {
        assert_eq!(short_label("CPU sustained (PL1 / SPL)"), "CPU sustained");
        assert_eq!(short_label("GPU dynamic boost"), "GPU dynamic boost");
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

    #[test]
    fn the_overlay_hides_only_after_the_user_has_been_in_it() {
        let start = Instant::now();
        let later = |ms: u64| start + Duration::from_millis(ms);
        let mut hide = AutoHide {
            enabled: true,
            ..AutoHide::default()
        };
        // Opened with the focus, pointer elsewhere; the focus then follows
        // the pointer to another window. The panel stays.
        assert!(!hide.update(later(0), true, false, false));
        assert!(!hide.update(later(100), false, false, false));
        assert!(!hide.update(later(5_000), false, false, false));
        assert!(!hide.pending());

        // The pointer comes in, then the focus leaves for good.
        assert!(!hide.update(later(6_000), true, true, false));
        assert!(!hide.update(later(6_100), false, false, false));
        assert!(hide.pending());
        assert!(!hide.update(later(6_300), false, false, false));
        assert!(hide.update(later(6_100 + 350), false, false, false));
    }

    #[test]
    fn a_short_focus_loss_or_a_drag_keeps_the_overlay() {
        let start = Instant::now();
        let later = |ms: u64| start + Duration::from_millis(ms);
        let mut hide = AutoHide {
            enabled: true,
            ..AutoHide::default()
        };
        assert!(!hide.update(later(0), true, true, false));
        // The pointer slips off the edge and comes back.
        assert!(!hide.update(later(100), false, false, false));
        assert!(!hide.update(later(200), true, true, false));
        assert!(!hide.update(later(900), true, true, false));
        // A drag or an open question holds the panel however long it takes,
        // and the grace period starts again afterwards.
        assert!(!hide.update(later(1_000), false, false, true));
        assert!(!hide.update(later(9_000), false, false, true));
        assert!(!hide.update(later(9_100), false, false, false));
        assert!(hide.update(later(9_500), false, false, false));

        // Switched off (--no-autohide, a regular window): never.
        let mut off = AutoHide::default();
        assert!(!off.update(later(0), true, true, false));
        assert!(!off.update(later(10_000), false, false, false));
    }

    #[test]
    fn the_x11_overlay_goes_to_the_bottom_right_corner() {
        assert_eq!(
            corner_position(vec2(1920.0, 1080.0), OVERLAY_SIZE),
            egui::pos2(1920.0 - 400.0 - 16.0, 1080.0 - 680.0 - 56.0)
        );
        // A screen smaller than the panel: stay on it.
        assert_eq!(
            corner_position(vec2(360.0, 640.0), OVERLAY_SIZE),
            egui::pos2(0.0, 0.0)
        );
    }

    #[test]
    fn open_sections_are_remembered_as_text() {
        let mut open = OpenSections::default();
        assert_eq!(open.encode(), "open=\n");
        *open.get_mut(Section::Fans) = true;
        *open.get_mut(Section::Other) = true;
        assert_eq!(open.encode(), "open=fans,other\n");
        assert_eq!(OpenSections::parse(&open.encode()), open);
        // Unknown names and junk are ignored.
        assert_eq!(
            OpenSections::parse("# old\nopen=keyboard, matrix\n"),
            OpenSections {
                keyboard: true,
                ..OpenSections::default()
            }
        );
        assert_eq!(OpenSections::parse(""), OpenSections::default());
    }

    #[test]
    fn section_names_parse() {
        assert_eq!(Section::parse("fans"), Ok(Some(Section::Fans)));
        assert_eq!(Section::parse("Tuning"), Ok(Some(Section::Fans)));
        assert_eq!(Section::parse("lighting"), Ok(Some(Section::Keyboard)));
        assert_eq!(Section::parse("other"), Ok(Some(Section::Other)));
        assert_eq!(Section::parse("settings"), Ok(Some(Section::Settings)));
        assert_eq!(Section::parse("overview"), Ok(None));
        assert!(Section::parse("matrix").is_err());
    }

    #[test]
    fn button_rows_stay_readable_in_a_narrow_panel() {
        assert_eq!(per_row(3), 3);
        assert_eq!(per_row(4), 4);
        assert_eq!(per_row(5), 3);
        assert_eq!(per_row(6), 3);
        assert_eq!(per_row(7), 4);
        assert_eq!(per_row(8), 4);
    }
}
