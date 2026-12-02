// SPDX-License-Identifier: GPL-3.0-or-later

//! The asus-helper emblem, drawn in code: a gauge whose needle and colour follow
//! the performance mode. Used for the tray and the window icon.

use asus_helper_core::profile::Profile;

/// Accent colour of a mode, by its base profile: Silent is blue, Balanced
/// neutral, Turbo red; custom modes share a violet.
pub fn accent(profile: Option<Profile>, custom: bool) -> [u8; 3] {
    match (profile, custom) {
        (_, true) => [0xa7, 0x7b, 0xff],
        (Some(Profile::Quiet), _) => [0x4c, 0x9a, 0xff],
        (Some(Profile::Balanced), _) => [0xc6, 0xcc, 0xd6],
        (Some(Profile::Performance), _) => [0xff, 0x55, 0x5a],
        (None, _) => [0x8a, 0x90, 0x9a],
    }
}

/// Needle position (-1 = low, 0 = middle, 1 = high) for a profile.
pub fn needle(profile: Option<Profile>) -> f32 {
    match profile {
        Some(Profile::Quiet) => -1.0,
        Some(Profile::Performance) => 1.0,
        _ => 0.0,
    }
}

const SUPERSAMPLE: u32 = 4;
/// Half of the gauge's opening angle, in radians (the arc spans ±135°).
const SWEEP: f32 = 0.75 * std::f32::consts::PI;
const NEEDLE_SWING: f32 = 100.0 * std::f32::consts::PI / 180.0;

fn distance_to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (px, py) = (p.0 - a.0, p.1 - a.1);
    let (bx, by) = (b.0 - a.0, b.1 - a.1);
    let len2 = bx * bx + by * by;
    let t = if len2 > 0.0 {
        ((px * bx + py * by) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ((px - t * bx).powi(2) + (py - t * by).powi(2)).sqrt()
}

/// Colour (straight RGBA) of one sample point in unit coordinates.
fn sample(x: f32, y: f32, accent: [u8; 3], needle: f32, background: bool) -> [f32; 4] {
    const CENTER: (f32, f32) = (0.5, 0.56);
    const RADIUS: f32 = 0.33;
    const THICKNESS: f32 = 0.10;
    let rgb = |c: [u8; 3], a: f32| [f32::from(c[0]), f32::from(c[1]), f32::from(c[2]), a];

    let (dx, dy) = (x - CENTER.0, y - CENTER.1);
    let dist = (dx * dx + dy * dy).sqrt();
    // 0 = straight up, positive clockwise.
    let theta = dx.atan2(-dy);
    let needle_angle = needle.clamp(-1.0, 1.0) * NEEDLE_SWING;
    let tip = (
        CENTER.0 + 0.27 * needle_angle.sin(),
        CENTER.1 - 0.27 * needle_angle.cos(),
    );

    // Needle and hub on top.
    if dist < 0.085 || distance_to_segment((x, y), CENTER, tip) < 0.04 {
        return rgb([0xf2, 0xf2, 0xf2], 1.0);
    }
    // Gauge arc with round ends; the part behind the needle is lit.
    let on_ring = (dist - RADIUS).abs() < THICKNESS / 2.0;
    let cap = |angle: f32| {
        let c = (
            CENTER.0 + RADIUS * angle.sin(),
            CENTER.1 - RADIUS * angle.cos(),
        );
        ((x - c.0).powi(2) + (y - c.1).powi(2)).sqrt() < THICKNESS / 2.0
    };
    if (on_ring && theta.abs() <= SWEEP) || cap(-SWEEP) || cap(SWEEP) {
        let lit = theta <= needle_angle + 0.12;
        return rgb(accent, if lit { 1.0 } else { 0.38 });
    }
    if background {
        // Rounded square.
        const INSET: f32 = 0.03;
        const CORNER: f32 = 0.22;
        let qx = ((x - 0.5).abs() - (0.5 - INSET - CORNER)).max(0.0);
        let qy = ((y - 0.5).abs() - (0.5 - INSET - CORNER)).max(0.0);
        if (qx * qx + qy * qy).sqrt() < CORNER {
            return rgb([0x1b, 0x1e, 0x25], 1.0);
        }
    }
    [0.0; 4]
}

/// Render the emblem as straight (non-premultiplied) RGBA8.
pub fn render_rgba(size: u32, accent: [u8; 3], needle: f32, background: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    let n = (SUPERSAMPLE * SUPERSAMPLE) as f32;
    for py in 0..size {
        for px in 0..size {
            let mut acc = [0.0f32; 4];
            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let x = (px as f32 + (sx as f32 + 0.5) / SUPERSAMPLE as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / SUPERSAMPLE as f32) / size as f32;
                    let c = sample(x, y, accent, needle, background);
                    // Accumulate premultiplied so edges do not darken.
                    acc[0] += c[0] * c[3];
                    acc[1] += c[1] * c[3];
                    acc[2] += c[2] * c[3];
                    acc[3] += c[3];
                }
            }
            let alpha = acc[3] / n;
            let channel = |v: f32| {
                if acc[3] > 0.0 {
                    (v / acc[3]).round().clamp(0.0, 255.0) as u8
                } else {
                    0
                }
            };
            out.extend_from_slice(&[
                channel(acc[0]),
                channel(acc[1]),
                channel(acc[2]),
                (alpha * 255.0).round() as u8,
            ]);
        }
    }
    out
}

/// Render as ARGB32 in network byte order, the StatusNotifierItem format.
pub fn render_argb(size: u32, accent: [u8; 3], needle: f32) -> Vec<u8> {
    let mut data = render_rgba(size, accent, needle, false);
    for px in data.as_chunks_mut::<4>().0 {
        px.rotate_right(1);
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(data: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [data[i], data[i + 1], data[i + 2], data[i + 3]]
    }

    #[test]
    fn emblem_has_the_expected_shape() {
        let size = 64;
        let accent = [10, 200, 30];
        let img = render_rgba(size, accent, 0.0, false);
        assert_eq!(img.len(), (size * size * 4) as usize);
        // Corners are transparent without a background.
        assert_eq!(pixel(&img, size, 0, 0)[3], 0);
        assert_eq!(pixel(&img, size, 63, 63)[3], 0);
        // The hub is opaque and light.
        let hub = pixel(&img, size, 32, 36);
        assert_eq!(hub[3], 255);
        assert!(hub[0] > 200 && hub[1] > 200 && hub[2] > 200);
        // Top of the arc carries the accent colour.
        let top = pixel(&img, size, 16, 21);
        assert!(top[3] > 0);
        assert_eq!(&top[..3], &accent);

        // With a background the corners near the centre line are filled.
        let framed = render_rgba(size, accent, 0.0, true);
        assert_eq!(pixel(&framed, size, 32, 4)[3], 255);
        assert_eq!(pixel(&framed, size, 0, 0)[3], 0);
    }

    #[test]
    fn needle_position_changes_the_image() {
        let low = render_rgba(32, [255, 0, 0], -1.0, false);
        let high = render_rgba(32, [255, 0, 0], 1.0, false);
        assert_ne!(low, high);
    }

    #[test]
    fn argb_is_a_channel_rotation_of_rgba() {
        let rgba = render_rgba(16, [1, 2, 3], 0.0, false);
        let argb = render_argb(16, [1, 2, 3], 0.0);
        for (a, b) in rgba.as_chunks::<4>().0.iter().zip(argb.as_chunks::<4>().0) {
            assert_eq!([a[3], a[0], a[1], a[2]], *b);
        }
    }

    #[test]
    fn accents_distinguish_modes() {
        let colors = [
            accent(Some(Profile::Quiet), false),
            accent(Some(Profile::Balanced), false),
            accent(Some(Profile::Performance), false),
            accent(Some(Profile::Balanced), true),
            accent(None, false),
        ];
        for (i, a) in colors.iter().enumerate() {
            for b in &colors[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert!(needle(Some(Profile::Quiet)) < needle(Some(Profile::Balanced)));
        assert!(needle(Some(Profile::Balanced)) < needle(Some(Profile::Performance)));
    }
}
