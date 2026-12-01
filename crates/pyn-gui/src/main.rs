#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use pyn_gui::PynGuiApp;
use eframe::egui;

fn load_icon() -> egui::IconData {
    let raw = include_bytes!("../../../assets/logo.png");
    if let Ok(img) = image::load_from_memory(raw) {
        let rgba = img.to_rgba8();
        let (width, height) = rgba.dimensions();
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for p in rgba.pixels() {
            let a = p[3] as f32 / 255.0;
            // Composite over solid white as requested
            let r = ((p[0] as f32 * a) + (255.0 * (1.0 - a))) as u8;
            let g = ((p[1] as f32 * a) + (255.0 * (1.0 - a))) as u8;
            let b = ((p[2] as f32 * a) + (255.0 * (1.0 - a))) as u8;
            pixels.extend_from_slice(&[r, g, b, 255]);
        }
        egui::IconData {
            rgba: pixels,
            width,
            height,
        }
    } else {
        egui::IconData::default()
    }
}

fn main() -> Result<(), eframe::Error> {
    let icon = load_icon();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PYN — Process You Need")
            .with_icon(icon)
            .with_inner_size([1100.0, 700.0])
            .with_min_inner_size([920.0, 580.0]),
        // Open in the middle of the screen instead of wherever Windows places new windows.
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        "PYN — Process You Need",
        options,
        Box::new(|cc| Box::new(PynGuiApp::new(cc))),
    )
}
