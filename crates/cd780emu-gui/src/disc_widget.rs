//! Custom-painted spinning holographic CD-DA widget inspired by Redumper-GUI.
//! Renders iridescent rainbow sheen, track rings, clamping hub, and laser pickup position.

use egui::{Color32, Pos2, Rect, Stroke, Vec2};
use std::f32::consts::TAU;

/// Paints an iridescent spinning Compact Disc centered inside `rect`.
pub fn paint_spinning_disc(
    ui: &mut egui::Ui,
    rect: Rect,
    angle_rad: f32,
    has_disc: bool,
    progress_01: f32,
    hotswapped: bool,
) {
    let painter = ui.painter_at(rect);
    let center = rect.center();
    let radius = (rect.width().min(rect.height()) * 0.40).clamp(60.0, 175.0);

    if !has_disc {
        // Empty spindle outline when no disc is loaded.
        painter.circle_stroke(center, radius, Stroke::new(1.0_f32, Color32::from_rgb(56, 60, 74)));
        painter.circle_stroke(
            center,
            radius * 0.30,
            Stroke::new(1.0_f32, Color32::from_rgb(56, 60, 74)),
        );
        painter.circle_stroke(
            center,
            radius * 0.12,
            Stroke::new(1.0_f32, Color32::from_rgb(72, 76, 92)),
        );
        return;
    }

    // Base silver polycarbonate disc surface.
    painter.circle_filled(center, radius, Color32::from_rgb(174, 178, 190));

    // Iridescent rainbow diffraction wedges rotating with `angle_rad`.
    let num_wedges = 36;
    for i in 0..num_wedges {
        let a0 = angle_rad + (i as f32 / num_wedges as f32) * TAU;
        let a1 = angle_rad + ((i + 1) as f32 / num_wedges as f32) * TAU;
        let hue = ((i as f32 / num_wedges as f32) * 2.0).fract();
        let sheen = hsv_to_rgba(hue, 0.28, 0.88, 72);

        let p1 = center + Vec2::new(a0.cos(), a0.sin()) * radius;
        let p2 = center + Vec2::new(a1.cos(), a1.sin()) * radius;
        painter.add(egui::Shape::convex_polygon(
            vec![center, p1, p2],
            sheen,
            Stroke::NONE,
        ));
    }

    // Subtle track grooves & outer rim.
    for ring in [0.42, 0.58, 0.74, 0.90, 0.98] {
        painter.circle_stroke(
            center,
            radius * ring,
            Stroke::new(0.8_f32, Color32::from_rgba_unmultiplied(40, 44, 56, 55)),
        );
    }

    // Laser pickup radial indicator (sweeps from inner 0.34r to outer 0.95r).
    let laser_r = radius * (0.34 + progress_01.clamp(0.0, 1.0) * 0.61);
    let laser_pos = Pos2::new(center.x, center.y + laser_r);
    let laser_color = if hotswapped {
        Color32::from_rgb(245, 185, 70)
    } else {
        Color32::from_rgb(235, 85, 95)
    };
    painter.circle_filled(laser_pos, 3.5, laser_color);

    // Inner clear polycarbonate clamping hub & spindle hole.
    painter.circle_filled(center, radius * 0.32, Color32::from_rgb(42, 44, 54));
    painter.circle_stroke(
        center,
        radius * 0.32,
        Stroke::new(1.5_f32, Color32::from_rgb(130, 136, 152)),
    );
    painter.circle_filled(center, radius * 0.13, Color32::from_rgb(22, 23, 30));
    painter.circle_stroke(
        center,
        radius * 0.13,
        Stroke::new(1.2_f32, Color32::from_rgb(90, 96, 112)),
    );

    // Rotating hub text marker so rotation is visually unmistakable.
    let marker_a = angle_rad;
    let m0 = center + Vec2::new(marker_a.cos(), marker_a.sin()) * (radius * 0.17);
    let m1 = center + Vec2::new(marker_a.cos(), marker_a.sin()) * (radius * 0.28);
    painter.line_segment([m0, m1], Stroke::new(2.0_f32, Color32::from_rgb(175, 180, 196)));
}

fn hsv_to_rgba(h: f32, s: f32, v: f32, a: u8) -> Color32 {
    let i = (h * 6.0).floor() as i32;
    let f = h * 6.0 - i as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - f * s);
    let t = v * (1.0 - (1.0 - f) * s);
    let (r, g, b) = match i.rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    Color32::from_rgba_unmultiplied((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8, a)
}
