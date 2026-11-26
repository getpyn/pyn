//! PYN Manager, the desktop GUI. `main.rs` only opens the window; everything else lives here.

mod app;
mod icons;
mod project_settings;
mod service;
mod settings;
mod theme;
mod wizard;
mod worker;

pub use app::PynGuiApp;
