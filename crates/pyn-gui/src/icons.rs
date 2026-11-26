//! Small painted icons and the pulsing status dot. Painted rather than emoji glyphs, which the default fonts
//! may not contain (they would show as empty boxes).

use std::f32::consts::{PI, TAU};
use std::time::Duration;

use egui::{pos2, vec2, Color32, Painter, Pos2, Rect, Response, Rounding, Sense, Shape, Stroke, Ui, Vec2};

use crate::theme;

/// The ring around a pulsing dot grows and fades over this period.
const PULSE_PERIOD: f64 = 2.0;
/// Repaint rate while a dot pulses (only while the window is focused, so an idle GUI stays at ~0% CPU).
const PULSE_FRAME: Duration = Duration::from_millis(33);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Icon {
    Gear,
    Restart,
    Stop,
    Play,
    Close,
}

/// A square icon button with a hover background and a tooltip (also shown while disabled).
pub fn icon_button(ui: &mut Ui, icon: Icon, tooltip: &str, enabled: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(28.0), if enabled { Sense::click() } else { Sense::hover() });
    let hovered = enabled && response.hovered();
    if hovered {
        ui.painter().rect_filled(rect, Rounding::same(6.0), theme::SURFACE_RAISED);
    }
    let color = match (enabled, hovered) {
        (false, _) => theme::FAINT.gamma_multiply(0.5),
        (true, true) => theme::TEXT,
        (true, false) => theme::MUTED,
    };
    paint(ui.painter(), icon, rect.shrink(7.0), color);
    let response = response.on_hover_text(tooltip);
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn paint(painter: &Painter, icon: Icon, rect: Rect, color: Color32) {
    let center = rect.center();
    let r = rect.width() / 2.0;
    match icon {
        Icon::Gear => {
            for i in 0..8 {
                let angle = i as f32 * TAU / 8.0;
                let dir = vec2(angle.cos(), angle.sin());
                painter.line_segment([center + dir * (r * 0.55), center + dir * (r * 1.02)], Stroke::new(2.6_f32, color));
            }
            painter.circle_filled(center, r * 0.68, color);
            painter.circle_filled(center, r * 0.28, theme::SURFACE);
        }
        Icon::Restart => {
            // An almost-closed circle with an arrow head at its end.
            let start = -PI * 0.35;
            let sweep = PI * 1.6;
            let points: Vec<Pos2> = (0..=24)
                .map(|i| {
                    let a = start + sweep * i as f32 / 24.0;
                    center + vec2(a.cos(), a.sin()) * (r * 0.82)
                })
                .collect();
            let tip = *points.last().expect("24 points");
            painter.add(Shape::line(points, Stroke::new(1.8_f32, color)));
            let end_angle = start + sweep;
            let tangent = vec2(-end_angle.sin(), end_angle.cos());
            let outward = vec2(end_angle.cos(), end_angle.sin());
            let head = vec![tip + tangent * 4.0, tip - outward * 3.2 - tangent * 1.0, tip + outward * 3.2 - tangent * 1.0];
            painter.add(Shape::convex_polygon(head, color, Stroke::NONE));
        }
        Icon::Stop => {
            painter.rect_filled(Rect::from_center_size(center, Vec2::splat(r * 1.5)), Rounding::same(2.0), color);
        }
        Icon::Close => {
            let d = r * 0.75;
            let stroke = Stroke::new(1.8_f32, color);
            painter.line_segment([center + vec2(-d, -d), center + vec2(d, d)], stroke);
            painter.line_segment([center + vec2(-d, d), center + vec2(d, -d)], stroke);
        }
        Icon::Play => {
            let points = vec![pos2(center.x - r * 0.6, center.y - r * 0.85), pos2(center.x + r * 0.85, center.y), pos2(center.x - r * 0.6, center.y + r * 0.85)];
            painter.add(Shape::convex_polygon(points, color, Stroke::NONE));
        }
    }
}

/// A status dot. With `pulse`, a soft ring keeps growing from it and fading out.
pub fn status_dot(ui: &mut Ui, color: Color32, pulse: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
    let center = rect.center();
    if pulse {
        let phase = ((ui.input(|i| i.time) % PULSE_PERIOD) / PULSE_PERIOD) as f32;
        ui.painter().circle_filled(center, 4.0 + 5.5 * phase, color.gamma_multiply(0.45 * (1.0 - phase)));
        ui.ctx().request_repaint_after(PULSE_FRAME);
    }
    ui.painter().circle_filled(center, 4.0, color);
    response
}
