//! Colours and small styled widgets shared by every view (GitHub-dark palette).

use egui::{Color32, Response, RichText, Rounding, Stroke, Ui, Vec2};

pub const BG: Color32 = Color32::from_rgb(13, 17, 23);
pub const SURFACE: Color32 = Color32::from_rgb(22, 27, 34);
pub const SURFACE_RAISED: Color32 = Color32::from_rgb(33, 38, 45);
pub const BORDER: Color32 = Color32::from_rgb(48, 54, 61);
pub const TEXT: Color32 = Color32::from_rgb(230, 237, 243);
pub const MUTED: Color32 = Color32::from_rgb(139, 148, 158);
pub const FAINT: Color32 = Color32::from_rgb(110, 118, 129);
pub const ACCENT: Color32 = Color32::from_rgb(47, 129, 247);
pub const GREEN: Color32 = Color32::from_rgb(63, 185, 80);
pub const RED: Color32 = Color32::from_rgb(248, 81, 73);
pub const AMBER: Color32 = Color32::from_rgb(210, 153, 34);

pub const RADIUS: f32 = 8.0;

pub fn apply(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = SURFACE;
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.window_rounding = Rounding::same(10.0);
    visuals.extreme_bg_color = BG; // text inputs
    visuals.override_text_color = Some(TEXT);
    visuals.selection.bg_fill = ACCENT.gamma_multiply(0.35);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.rounding = Rounding::same(6.0);
    }
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.weak_bg_fill = SURFACE_RAISED;
    visuals.widgets.inactive.bg_fill = SURFACE_RAISED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(48, 54, 61);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(110, 118, 129));
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.interact_size.y = 30.0;
    ctx.set_style(style);
}

/// Panel-like container with a border.
pub fn card<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::none()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .rounding(Rounding::same(RADIUS))
        .inner_margin(egui::Margin::same(14.0))
        .show(ui, add_contents)
        .inner
}

/// Small rounded label on a tinted background (status, type).
pub fn pill(ui: &mut Ui, text: &str, color: Color32) {
    egui::Frame::none()
        .fill(color.gamma_multiply(0.16))
        .rounding(Rounding::same(10.0))
        .inner_margin(egui::Margin::symmetric(8.0, 2.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).size(12.0).strong());
        });
}

pub fn dot(ui: &mut Ui, color: Color32, radius: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(radius * 2.0 + 2.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

pub fn primary_button(ui: &mut Ui, text: &str, enabled: bool) -> Response {
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).color(Color32::WHITE).strong())
            .fill(ACCENT)
            .rounding(Rounding::same(6.0)),
    )
}

pub fn secondary_button(ui: &mut Ui, text: &str, enabled: bool) -> Response {
    ui.add_enabled(enabled, egui::Button::new(RichText::new(text).color(TEXT)).rounding(Rounding::same(6.0)))
}

pub fn danger_button(ui: &mut Ui, text: &str, enabled: bool) -> Response {
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).color(RED))
            .fill(RED.gamma_multiply(0.12))
            .stroke(Stroke::new(1.0_f32, RED.gamma_multiply(0.5)))
            .rounding(Rounding::same(6.0)),
    )
}

/// Inner padding of every text box (egui's default is only 2 px top and bottom).
pub const INPUT_PADDING: egui::Margin = egui::Margin { left: 10.0, right: 10.0, top: 7.0, bottom: 7.0 };

/// Single-line text box with comfortable padding. Use this instead of `egui::TextEdit::singleline`.
pub fn input(text: &mut dyn egui::TextBuffer) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text).margin(INPUT_PADDING)
}

/// Compact button (Copy, Open, Refresh…). Unlike egui's `small_button`, it keeps some padding above and below
/// the text.
pub fn small_button(ui: &mut Ui, text: &str) -> Response {
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = Vec2::new(10.0, 4.0);
        ui.add(egui::Button::new(RichText::new(text).size(12.5)).rounding(Rounding::same(6.0)))
    })
    .inner
}

/// Buttons right-aligned in one row of fixed height. Use it for the buttons at the bottom of a dialog: a bare
/// right-to-left layout there takes all remaining height and stretches the dialog to the size of the screen.
pub fn button_row<R>(ui: &mut Ui, add_buttons: impl FnOnce(&mut Ui) -> R) -> R {
    let size = Vec2::new(ui.available_width(), ui.spacing().interact_size.y + 4.0);
    ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(egui::Align::Center), add_buttons).inner
}

/// Window frame shared by all dialogs: more inner space than egui's default.
pub fn dialog_frame(ctx: &egui::Context) -> egui::Frame {
    egui::Frame::window(&ctx.style()).inner_margin(egui::Margin::same(18.0))
}

/// Title row of a dialog (used with `.title_bar(false)`): title on the left, a padded close button on the right.
/// Returns true when the dialog should close: the button was clicked or Esc pressed (unless `busy`).
pub fn dialog_header(ui: &mut Ui, title: &str, busy: bool) -> bool {
    let mut close = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).size(16.0).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let tip = if busy { "Wait until the current step has finished" } else { "Close (Esc)" };
            close = crate::icons::icon_button(ui, crate::icons::Icon::Close, tip, !busy).clicked();
        });
    });
    ui.add_space(2.0);
    ui.separator();
    ui.add_space(6.0);
    close || (!busy && ui.input(|i| i.key_pressed(egui::Key::Escape)))
}

/// Small grey caption above a value or field.
pub fn caption(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).color(MUTED).size(12.0));
}

/// Colour and short label for a project's state, from the daemon's status strings.
pub fn project_state(status: &str, health: &str) -> (Color32, &'static str) {
    let running = status == "RUNNING";
    if running && (health == "200 OK" || health == "Running") {
        (GREEN, "Running")
    } else if running && health.starts_with("Degraded") {
        (AMBER, "Degraded")
    } else if running && health == "Docker not running" {
        (RED, "Docker stopped")
    } else if running {
        (AMBER, "Starting")
    } else if health == "Waiting for Docker" {
        (AMBER, "Waiting for Docker")
    } else if health == "Crashed" {
        (RED, "Crashed")
    } else if health == "Failed" {
        (RED, "Failed")
    } else {
        (FAINT, "Stopped")
    }
}

pub fn format_uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, (secs % 86_400) / 3600, (secs % 3600) / 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{}s", secs),
        (0, 0, m) => format!("{}m", m),
        (0, h, m) => format!("{}h {}m", h, m),
        (d, h, _) => format!("{}d {}h", d, h),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_map_daemon_strings() {
        assert_eq!(project_state("RUNNING", "200 OK").1, "Running");
        assert_eq!(project_state("RUNNING", "Running").1, "Running");
        assert_eq!(project_state("RUNNING", "Degraded (2 failed checks)").1, "Degraded");
        assert_eq!(project_state("RUNNING", "Starting").1, "Starting");
        assert_eq!(project_state("STOPPED", "Crashed").1, "Crashed");
        assert_eq!(project_state("STOPPED", "Offline").1, "Stopped");
        assert_eq!(project_state("RUNNING", "Docker not running"), (RED, "Docker stopped"));
        assert_eq!(project_state("STOPPED", "Waiting for Docker").1, "Waiting for Docker");
    }

    #[test]
    fn uptime_is_compact() {
        assert_eq!(format_uptime(42), "42s");
        assert_eq!(format_uptime(125), "2m");
        assert_eq!(format_uptime(3 * 3600 + 5 * 60), "3h 5m");
        assert_eq!(format_uptime(2 * 86_400 + 4 * 3600), "2d 4h");
    }
}
