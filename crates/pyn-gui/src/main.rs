#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;

use app::PynGuiApp;
use eframe::egui;

fn main() -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PYN — Process You Need")
            .with_inner_size([980.0, 620.0])
            .with_min_inner_size([800.0, 480.0]),
        ..Default::default()
    };

    eframe::run_native(
        "PYN — Process You Need",
        options,
        Box::new(|cc| Box::new(PynGuiApp::new(cc))),
    )
}
