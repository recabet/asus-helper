// SPDX-License-Identifier: GPL-3.0-or-later

//! Interactive 8-point fan curve editor.

use asus_helper_core::fan::{
    FanCurve, CURVE_POINTS, MAX_TEMP_C, SAFETY_MIN_PERCENT, SAFETY_TEMP_C,
};
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Ui,
};

use crate::theme;

/// Curve offered as a starting point when nothing better is known.
pub const TEMPLATE: [(u8, u8); CURVE_POINTS] = [
    (30, 0),
    (40, 5),
    (50, 10),
    (60, 20),
    (70, 35),
    (80, 55),
    (90, 70),
    (100, 100),
];

pub fn template() -> FanCurve {
    FanCurve::from_pairs(&TEMPLATE).expect("the template is a valid curve")
}

/// Lowest temperature on the axis. Firmware curves often start at 0 °C;
/// otherwise the cold end is cut off to give the useful range more room.
pub fn axis_min(curve: &FanCurve) -> u8 {
    if curve.0[0].temp < 20 {
        0
    } else {
        20
    }
}

/// Move point `index` to the given position while keeping the curve valid.
///
/// The temperature is confined between the neighbouring points (they must
/// stay strictly increasing). The duty pushes neighbours along instead, so
/// that it never decreases with temperature: raising a point lifts the ones
/// to its right, lowering it drags down the ones to its left.
pub fn move_point(curve: &mut FanCurve, index: usize, temp: i32, percent: i32) {
    let points = &mut curve.0;
    if index >= CURVE_POINTS {
        return;
    }
    let low = if index == 0 {
        0
    } else {
        i32::from(points[index - 1].temp) + 1
    };
    let high = if index + 1 == CURVE_POINTS {
        i32::from(MAX_TEMP_C)
    } else {
        i32::from(points[index + 1].temp) - 1
    };
    // `low <= high` holds for any valid curve; stay put otherwise.
    if low <= high {
        points[index].temp = temp.clamp(low, high) as u8;
    }
    let percent = percent.clamp(0, 100) as u8;
    points[index].percent = percent;
    for point in &mut points[index + 1..] {
        point.percent = point.percent.max(percent);
    }
    for point in &mut points[..index] {
        point.percent = point.percent.min(percent);
    }
}

/// What the editor shows besides the curve itself.
pub struct CurveView {
    /// Current temperature of the component this fan cools.
    pub marker_temp: Option<f32>,
    pub accent: Color32,
    /// Whether this curve is what the hardware is running right now.
    pub live: bool,
}

/// Editor state that lives across frames.
#[derive(Default)]
pub struct CurveEditor {
    dragging: Option<usize>,
    /// Lower end of the temperature axis in the previous frame.
    axis: Option<f32>,
}

const HEIGHT: f32 = 200.0;
const GRAB_RADIUS: f32 = 22.0;

/// Conversion between curve values and positions inside the widget.
#[derive(Clone, Copy)]
struct Mapping {
    plot: Rect,
    t_min: f32,
    t_max: f32,
}

impl Mapping {
    /// `rect` is the whole widget; the plot leaves room for axis labels.
    fn new(rect: Rect, curve: &FanCurve) -> Self {
        Self {
            plot: Rect::from_min_max(rect.min + vec2(38.0, 10.0), rect.max - vec2(12.0, 22.0)),
            t_min: f32::from(axis_min(curve)),
            t_max: f32::from(MAX_TEMP_C),
        }
    }

    fn to_screen(self, temp: f32, percent: f32) -> Pos2 {
        pos2(
            self.plot.left() + (temp - self.t_min) / (self.t_max - self.t_min) * self.plot.width(),
            self.plot.bottom() - percent / 100.0 * self.plot.height(),
        )
    }

    fn to_curve(self, pos: Pos2) -> (f32, f32) {
        (
            (pos.x - self.plot.left()) / self.plot.width() * (self.t_max - self.t_min) + self.t_min,
            (self.plot.bottom() - pos.y) / self.plot.height() * 100.0,
        )
    }

    /// The curve point within grabbing distance of `pos`, if any.
    fn nearest(self, pos: Pos2, curve: &FanCurve) -> Option<usize> {
        curve
            .0
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let at = self.to_screen(f32::from(p.temp), f32::from(p.percent));
                (i, at.distance(pos))
            })
            .filter(|(_, d)| *d <= GRAB_RADIUS)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }
}

impl CurveEditor {
    /// Draw the editor. Returns true when the curve was changed.
    pub fn show(&mut self, ui: &mut Ui, curve: &mut FanCurve, view: &CurveView) -> bool {
        let width = ui.available_width().max(240.0);
        let (response, painter) = ui.allocate_painter(vec2(width, HEIGHT), Sense::click_and_drag());
        let rect = response.rect;
        // The axis must not jump while a point is being dragged across 20 °C.
        let map = match self.axis {
            Some(axis) if self.dragging.is_some() => Mapping {
                t_min: axis,
                ..Mapping::new(rect, curve)
            },
            _ => Mapping::new(rect, curve),
        };
        self.axis = Some(map.t_min);
        let plot = map.plot;
        let (t_min, t_max) = (map.t_min, map.t_max);
        let to_screen = |temp: f32, percent: f32| map.to_screen(temp, percent);
        let from_screen = |pos: Pos2| map.to_curve(pos);

        // --- interaction -------------------------------------------------
        let mut changed = false;
        let nearest = |pos: Pos2, curve: &FanCurve| map.nearest(pos, curve);
        if response.drag_started() {
            // Pick by where the button went down, not where the drag was
            // recognised a few pixels later.
            let origin = ui
                .input(|i| i.pointer.press_origin())
                .or(response.interact_pointer_pos());
            self.dragging = origin.and_then(|pos| nearest(pos, curve));
        }
        if response.dragged() {
            if let (Some(index), Some(pos)) = (self.dragging, response.interact_pointer_pos()) {
                let (temp, percent) = from_screen(pos);
                let before = *curve;
                move_point(curve, index, temp.round() as i32, percent.round() as i32);
                changed = *curve != before;
            }
        }
        if response.drag_stopped() {
            self.dragging = None;
        }
        let hovered = self
            .dragging
            .or_else(|| response.hover_pos().and_then(|pos| nearest(pos, curve)));
        if hovered.is_some() {
            ui.ctx().set_cursor_icon(if self.dragging.is_some() {
                egui::CursorIcon::Grabbing
            } else {
                egui::CursorIcon::Grab
            });
        }

        // --- drawing -----------------------------------------------------
        painter.rect_filled(rect, 6.0, theme::PLOT_BG);
        let font = FontId::proportional(10.5);

        // Zone the overheating guard keeps curves out of.
        let guard = Rect::from_two_pos(
            to_screen(f32::from(SAFETY_TEMP_C), f32::from(SAFETY_MIN_PERCENT)),
            to_screen(t_max, 0.0),
        );
        painter.rect_filled(guard, 0.0, theme::DANGER.gamma_multiply(0.13));

        for percent in (0..=100).step_by(20) {
            let y = to_screen(t_min, percent as f32).y;
            painter.hline(plot.x_range(), y, Stroke::new(1.0, theme::GRID));
            painter.text(
                pos2(plot.left() - 6.0, y),
                Align2::RIGHT_CENTER,
                format!("{percent}%"),
                font.clone(),
                theme::TEXT_WEAK,
            );
        }
        let first_tick = (t_min as u32).div_ceil(10) * 10;
        for temp in (first_tick..=u32::from(MAX_TEMP_C)).step_by(10) {
            let x = to_screen(temp as f32, 0.0).x;
            painter.vline(x, plot.y_range(), Stroke::new(1.0, theme::GRID));
            painter.text(
                pos2(x, plot.bottom() + 5.0),
                Align2::CENTER_TOP,
                format!("{temp}°"),
                font.clone(),
                theme::TEXT_WEAK,
            );
        }

        let line_color = if view.live {
            view.accent
        } else {
            view.accent.gamma_multiply(0.55)
        };
        let mut path: Vec<Pos2> = curve
            .0
            .iter()
            .map(|p| to_screen(f32::from(p.temp), f32::from(p.percent)))
            .collect();
        // The last duty holds up to the end of the axis.
        let last = curve.0[CURVE_POINTS - 1];
        path.push(to_screen(t_max, f32::from(last.percent)));
        // Soft fill under the curve.
        for pair in path.windows(2) {
            let quad = vec![
                pair[0],
                pair[1],
                pos2(pair[1].x, plot.bottom()),
                pos2(pair[0].x, plot.bottom()),
            ];
            painter.add(egui::Shape::convex_polygon(
                quad,
                line_color.gamma_multiply(0.12),
                Stroke::NONE,
            ));
        }
        painter.line(path, Stroke::new(2.0, line_color));

        for (i, point) in curve.0.iter().enumerate() {
            let at = to_screen(f32::from(point.temp), f32::from(point.percent));
            let active = hovered == Some(i);
            painter.circle(
                at,
                if active { 6.5 } else { 4.5 },
                if active { Color32::WHITE } else { line_color },
                Stroke::new(1.5, theme::PLOT_BG),
            );
        }

        if let Some(temp) = view.marker_temp.filter(|t| t.is_finite()) {
            let shown = temp.clamp(t_min, t_max);
            let x = to_screen(shown, 0.0).x;
            painter.vline(x, plot.y_range(), Stroke::new(1.0, theme::MARKER));
            let duty = curve.duty_at(temp);
            painter.circle_filled(to_screen(shown, duty), 3.5, theme::MARKER);
            let right_side = x < plot.center().x;
            painter.text(
                pos2(x + if right_side { 5.0 } else { -5.0 }, plot.top() + 2.0),
                if right_side {
                    Align2::LEFT_TOP
                } else {
                    Align2::RIGHT_TOP
                },
                format!("{temp:.0} °C: {duty:.0}%"),
                font.clone(),
                theme::MARKER,
            );
        }

        if let Some(index) = hovered {
            let point = curve.0[index];
            let at = to_screen(f32::from(point.temp), f32::from(point.percent));
            let text = format!("{} °C · {}%", point.temp, point.percent);
            let galley = painter.layout_no_wrap(text, FontId::proportional(12.0), Color32::WHITE);
            let mut label = Rect::from_min_size(
                at + vec2(10.0, -galley.size().y - 10.0),
                galley.size() + vec2(10.0, 6.0),
            );
            // Keep the label inside the widget.
            if label.right() > rect.right() - 2.0 {
                label = label.translate(vec2(-label.width() - 20.0, 0.0));
            }
            if label.top() < rect.top() + 2.0 {
                label = label.translate(vec2(0.0, label.height() + 20.0));
            }
            painter.rect(
                label,
                4.0,
                theme::CARD,
                Stroke::new(1.0, theme::CARD_STROKE),
                StrokeKind::Inside,
            );
            painter.galley(label.min + vec2(5.0, 3.0), galley, Color32::WHITE);
        }

        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(curve: &FanCurve) -> Vec<(u8, u8)> {
        curve.0.iter().map(|p| (p.temp, p.percent)).collect()
    }

    #[test]
    fn template_is_valid_and_safe() {
        let curve = template();
        assert!(curve.validate().is_ok());
        assert!(curve.is_safe());
        assert_eq!(axis_min(&curve), 20);
        let firmware: FanCurve = "0:2,50:10,55:16,60:24,65:34,70:45,75:56,80:68"
            .parse()
            .unwrap();
        assert_eq!(axis_min(&firmware), 0);
    }

    #[test]
    fn temperature_is_confined_between_neighbours() {
        let mut curve = template();
        move_point(&mut curve, 3, 95, 20);
        assert_eq!(curve.0[3].temp, 69, "stops just below the next point");
        move_point(&mut curve, 3, 10, 20);
        assert_eq!(curve.0[3].temp, 51, "stops just above the previous point");
        move_point(&mut curve, 0, -40, 0);
        assert_eq!(curve.0[0].temp, 0);
        move_point(&mut curve, 7, 400, 100);
        assert_eq!(curve.0[7].temp, MAX_TEMP_C);
        assert!(curve.validate().is_ok());
    }

    #[test]
    fn duty_pushes_neighbours_to_stay_monotonic() {
        let mut curve = template();
        // Raising a point lifts everything to its right.
        move_point(&mut curve, 2, 50, 60);
        assert_eq!(
            pairs(&curve),
            vec![
                (30, 0),
                (40, 5),
                (50, 60),
                (60, 60),
                (70, 60),
                (80, 60),
                (90, 70),
                (100, 100)
            ]
        );
        // Lowering one drags down everything to its left.
        move_point(&mut curve, 5, 80, 3);
        assert_eq!(
            pairs(&curve),
            vec![
                (30, 0),
                (40, 3),
                (50, 3),
                (60, 3),
                (70, 3),
                (80, 3),
                (90, 70),
                (100, 100)
            ]
        );
        move_point(&mut curve, 7, 100, 250);
        assert_eq!(curve.0[7].percent, 100);
        move_point(&mut curve, 0, 30, -5);
        assert_eq!(curve.0[0].percent, 0);
        assert!(curve.validate().is_ok());
    }

    /// Drives the editor through a real egui pass with synthetic pointer
    /// input, the same way a mouse would.
    struct Harness {
        ctx: egui::Context,
        editor: CurveEditor,
        curve: FanCurve,
        time: f64,
    }

    impl Harness {
        const SCREEN: Rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(480.0, 320.0));

        fn new(curve: FanCurve) -> Self {
            let mut harness = Self {
                ctx: egui::Context::default(),
                editor: CurveEditor::default(),
                curve,
                time: 0.0,
            };
            harness.frame(vec![]);
            harness
        }

        /// The editor is the only widget, so it sits at the top left.
        fn map(&self) -> Mapping {
            let rect = Rect::from_min_size(Pos2::ZERO, vec2(Self::SCREEN.width(), HEIGHT));
            Mapping::new(rect, &self.curve)
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> bool {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(Self::SCREEN),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let view = CurveView {
                marker_temp: Some(64.0),
                accent: Color32::RED,
                live: true,
            };
            let mut changed = false;
            let (editor, curve) = (&mut self.editor, &mut self.curve);
            self.ctx
                .run_ui(input, |ui| {
                    changed |= editor.show(ui, curve, &view);
                })
                .drop_without_applying_deltas();
            changed
        }

        fn button(pos: Pos2, pressed: bool) -> egui::Event {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }
        }

        /// Press at `from`, move to `to` in a few steps, release.
        fn drag(&mut self, from: Pos2, to: Pos2) -> bool {
            let mut changed = false;
            self.frame(vec![egui::Event::PointerMoved(from)]);
            self.frame(vec![Self::button(from, true)]);
            for step in 1..=4 {
                let at = from + (to - from) * (step as f32 / 4.0);
                changed |= self.frame(vec![egui::Event::PointerMoved(at)]);
            }
            self.frame(vec![Self::button(to, false)]);
            self.frame(vec![]);
            changed
        }
    }

    #[test]
    fn screen_mapping_round_trips() {
        let curve = template();
        let map = Mapping::new(Rect::from_min_size(Pos2::ZERO, vec2(480.0, HEIGHT)), &curve);
        for (temp, percent) in [(20.0, 0.0), (65.0, 40.0), (110.0, 100.0)] {
            let (t, p) = map.to_curve(map.to_screen(temp, percent));
            assert!((t - temp).abs() < 0.01 && (p - percent).abs() < 0.01);
        }
        // Hotter is further right, faster is further up.
        assert!(map.to_screen(80.0, 50.0).x > map.to_screen(40.0, 50.0).x);
        assert!(map.to_screen(60.0, 90.0).y < map.to_screen(60.0, 10.0).y);
        assert_eq!(map.nearest(map.to_screen(70.0, 35.0), &curve), Some(4));
        assert_eq!(map.nearest(map.to_screen(25.0, 90.0), &curve), None);
    }

    #[test]
    fn dragging_a_point_with_the_mouse_edits_the_curve() {
        let mut harness = Harness::new(template());
        let map = harness.map();
        // Grab the fifth point (70 °C, 35 %) slightly off-centre and pull it
        // to 73 °C, 60 %.
        let from = map.to_screen(70.0, 35.0) + vec2(3.0, -2.0);
        let to = map.to_screen(73.0, 60.0);
        assert!(harness.drag(from, to));
        assert_eq!(
            pairs(&harness.curve),
            vec![
                (30, 0),
                (40, 5),
                (50, 10),
                (60, 20),
                (73, 60),
                (80, 60),
                (90, 70),
                (100, 100)
            ]
        );
        assert!(harness.curve.validate().is_ok());
        assert_eq!(harness.editor.dragging, None, "released");

        // Moving the mouse afterwards without a button does nothing.
        let before = harness.curve;
        assert!(!harness.frame(vec![egui::Event::PointerMoved(map.to_screen(40.0, 90.0))]));
        assert_eq!(harness.curve, before);
    }

    #[test]
    fn dragging_empty_space_changes_nothing() {
        let mut harness = Harness::new(template());
        let map = harness.map();
        let before = harness.curve;
        assert!(!harness.drag(map.to_screen(35.0, 80.0), map.to_screen(60.0, 90.0)));
        assert_eq!(harness.curve, before);
    }

    #[test]
    fn a_drag_cannot_leave_the_valid_range() {
        let mut harness = Harness::new(template());
        let map = harness.map();
        // Fling the last point far outside the widget.
        harness.drag(map.to_screen(100.0, 100.0), pos2(2000.0, 900.0));
        let last = harness.curve.0[CURVE_POINTS - 1];
        assert_eq!((last.temp, last.percent), (MAX_TEMP_C, 0));
        assert!(harness.curve.0.iter().all(|p| p.percent == 0));
        assert!(harness.curve.validate().is_ok());
        // And the first one far to the upper left.
        let map = harness.map();
        harness.drag(map.to_screen(30.0, 0.0), pos2(-500.0, -500.0));
        let first = harness.curve.0[0];
        assert_eq!((first.temp, first.percent), (0, 100));
        assert!(harness.curve.validate().is_ok());
    }

    #[test]
    fn any_sequence_of_moves_keeps_the_curve_valid() {
        let mut curve = template();
        // Deterministic pseudo-random walk.
        let mut seed = 0x2545_f491_u32;
        let mut next = |modulus: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % modulus
        };
        for _ in 0..5000 {
            let index = next(CURVE_POINTS as u32) as usize;
            let temp = next(160) as i32 - 20;
            let percent = next(140) as i32 - 20;
            move_point(&mut curve, index, temp, percent);
            assert!(curve.validate().is_ok(), "{curve}");
        }
        // Out of range indices are ignored.
        let before = curve;
        move_point(&mut curve, CURVE_POINTS, 50, 50);
        assert_eq!(curve, before);
    }
}
