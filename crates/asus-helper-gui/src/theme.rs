//! Colours and widget styling (dark only).

use asus_helper_core::config::ModeConfig;
use eframe::egui::{self, vec2, Color32, CornerRadius, Stroke};

use crate::icon;

pub const BG: Color32 = Color32::from_rgb(0x12, 0x14, 0x18);
pub const CARD: Color32 = Color32::from_rgb(0x1b, 0x1e, 0x25);
pub const CARD_STROKE: Color32 = Color32::from_rgb(0x2b, 0x2f, 0x39);
pub const PLOT_BG: Color32 = Color32::from_rgb(0x14, 0x16, 0x1b);
pub const GRID: Color32 = Color32::from_rgb(0x27, 0x2b, 0x34);
pub const WIDGET: Color32 = Color32::from_rgb(0x27, 0x2b, 0x35);
pub const WIDGET_HOVER: Color32 = Color32::from_rgb(0x32, 0x37, 0x43);
pub const TAB_SELECTED: Color32 = Color32::from_rgb(0x43, 0x4a, 0x5c);
pub const TEXT: Color32 = Color32::from_rgb(0xe4, 0xe6, 0xea);
pub const TEXT_WEAK: Color32 = Color32::from_rgb(0x94, 0x9a, 0xa6);
pub const ACCENT: Color32 = Color32::from_rgb(0x4c, 0x8d, 0xff);
pub const DANGER: Color32 = Color32::from_rgb(0xff, 0x6b, 0x6b);
pub const WARNING: Color32 = Color32::from_rgb(0xf2, 0xc1, 0x4e);
pub const OK: Color32 = Color32::from_rgb(0x5f, 0xd3, 0x8d);
pub const MARKER: Color32 = Color32::from_rgb(0xf2, 0xc1, 0x4e);

/// Accent colour of a performance mode.
pub fn mode_color(mode: &ModeConfig) -> Color32 {
    let [r, g, b] = icon::accent(Some(mode.base), !mode.is_builtin());
    Color32::from_rgb(r, g, b)
}

/// Text colour that stays readable on top of `fill`.
pub fn text_on(fill: Color32) -> Color32 {
    let luma =
        0.299 * f32::from(fill.r()) + 0.587 * f32::from(fill.g()) + 0.114 * f32::from(fill.b());
    if luma > 150.0 {
        Color32::from_rgb(0x10, 0x12, 0x16)
    } else {
        Color32::WHITE
    }
}

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        style.spacing.item_spacing = vec2(8.0, 7.0);
        style.spacing.button_padding = vec2(10.0, 5.0);
        style.spacing.interact_size.y = 26.0;

        let v = &mut style.visuals;
        v.panel_fill = BG;
        v.window_fill = CARD;
        v.extreme_bg_color = PLOT_BG;
        v.faint_bg_color = CARD;
        v.override_text_color = Some(TEXT);
        v.weak_text_color = Some(TEXT_WEAK);
        v.warn_fg_color = WARNING;
        v.error_fg_color = DANGER;
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.slider_trailing_fill = true;

        let radius = CornerRadius::same(6);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, CARD_STROKE);
        v.widgets.noninteractive.corner_radius = radius;
        for (widget, fill) in [
            (&mut v.widgets.inactive, WIDGET),
            (&mut v.widgets.hovered, WIDGET_HOVER),
            (&mut v.widgets.active, WIDGET_HOVER),
            (&mut v.widgets.open, WIDGET_HOVER),
        ] {
            widget.bg_fill = fill;
            widget.weak_bg_fill = fill;
            widget.corner_radius = radius;
            widget.bg_stroke = Stroke::NONE;
        }
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x4a, 0x50, 0x5e));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_contrast_follows_the_fill() {
        assert_eq!(
            text_on(Color32::from_rgb(250, 240, 120)),
            Color32::from_rgb(0x10, 0x12, 0x16)
        );
        assert_eq!(text_on(Color32::from_rgb(40, 60, 200)), Color32::WHITE);
    }
}
