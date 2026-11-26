//! Global settings (gear icon): daemon service, defaults from `config.yaml`, folders & logs, shell & about.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use egui::{Align, Layout, RichText, Ui, Vec2};
use pyn_core::{get_default_config_path, get_default_log_dir, get_pyn_data_dir, get_pyn_root, PynConfig};

use crate::icons;
use crate::service::{ServiceInfo, ServiceOp, ServiceState};
use crate::theme;

const ALL_INTERFACES: &str = "0.0.0.0";
const LOCAL_ONLY: &str = "127.0.0.1";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Tab {
    Daemon,
    Defaults,
    Folders,
    About,
}

/// The `config.yaml` keys the dialog edits. Everything else in the file is left as it is.
#[derive(Clone, PartialEq, Debug)]
pub struct GlobalSettings {
    pub memory_warn_percent: f64,
    pub leak_window_minutes: u64,
    pub proxy_bind_host: String,
    pub proxy_idle_timeout: u64,
    pub shutdown_timeout: u64,
    pub internal_port_range_start: u16,
    pub internal_port_range_end: u16,
}

impl GlobalSettings {
    pub fn from_config(config: &PynConfig) -> Self {
        Self {
            memory_warn_percent: config.default_memory_warn_percent,
            leak_window_minutes: config.memory_leak_window_minutes,
            proxy_bind_host: config.proxy_bind_host.clone(),
            proxy_idle_timeout: config.proxy_idle_timeout,
            shutdown_timeout: config.shutdown_timeout,
            internal_port_range_start: config.internal_port_range_start,
            internal_port_range_end: config.internal_port_range_end,
        }
    }

    pub fn validate(&self, ipc_port: u16) -> Result<(), String> {
        if !(0.0..=100.0).contains(&self.memory_warn_percent) {
            return Err("Memory warning must be between 0 and 100 %".into());
        }
        if self.proxy_bind_host.trim().parse::<IpAddr>().is_err() {
            return Err(format!("'{}' is not an IP address", self.proxy_bind_host.trim()));
        }
        if self.internal_port_range_start == 0 || self.internal_port_range_start > self.internal_port_range_end {
            return Err("The internal port range must start above 0 and not end before it starts".into());
        }
        if (self.internal_port_range_start..=self.internal_port_range_end).contains(&ipc_port) {
            return Err(format!("The internal port range may not include the daemon's IPC port {}", ipc_port));
        }
        if self.shutdown_timeout == 0 || self.proxy_idle_timeout == 0 {
            return Err("Timeouts must be at least 1 second".into());
        }
        Ok(())
    }
}

/// Writes `settings` into the YAML text of `config.yaml`, keeping every other key (in particular `projects:`).
pub fn merge_into_yaml(existing: &str, settings: &GlobalSettings) -> Result<String, String> {
    let mut document: serde_yaml::Value = if existing.trim().is_empty() {
        serde_yaml::Value::Mapping(Default::default())
    } else {
        serde_yaml::from_str(existing).map_err(|e| format!("config.yaml is not valid YAML: {}", e))?
    };
    let map = document.as_mapping_mut().ok_or("config.yaml must be a mapping of keys")?;
    let mut set = |key: &str, value: serde_yaml::Value| {
        map.insert(serde_yaml::Value::String(key.to_string()), value);
    };
    set("default_memory_warn_percent", settings.memory_warn_percent.into());
    set("memory_leak_window_minutes", settings.leak_window_minutes.into());
    set("proxy_bind_host", settings.proxy_bind_host.trim().into());
    set("proxy_idle_timeout", settings.proxy_idle_timeout.into());
    set("shutdown_timeout", settings.shutdown_timeout.into());
    set("internal_port_range_start", u64::from(settings.internal_port_range_start).into());
    set("internal_port_range_end", u64::from(settings.internal_port_range_end).into());
    serde_yaml::to_string(&document).map_err(|e| e.to_string())
}

/// Saves the settings into `config.yaml` (temp file + rename, so a crash never leaves half a file).
pub fn save(path: &Path, settings: &GlobalSettings) -> Result<(), String> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("could not read {:?}: {}", path, e)),
    };
    let merged = merge_into_yaml(&existing, settings)?;
    // The daemon must still be able to read the result.
    serde_yaml::from_str::<PynConfig>(&merged).map_err(|e| format!("the new config.yaml would not load: {}", e))?;
    let tmp = path.with_extension("yaml.tmp");
    std::fs::write(&tmp, merged).map_err(|e| format!("could not write {:?}: {}", tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("could not replace {:?}: {}", path, e))
}

/// The newest daemon log file (`pyn-daemon.<date>.log`, rotated daily) in the logs folder.
pub fn newest_daemon_log() -> Option<PathBuf> {
    std::fs::read_dir(get_default_log_dir())
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("pyn-daemon"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, path)| path)
}

pub enum SettingsOutcome {
    None,
    Close,
    Save { settings: GlobalSettings, restart: bool },
    Service(ServiceOp),
    LoadDaemonLog,
    InstallCompletion,
}

pub struct SettingsDialog {
    tab: Tab,
    original: GlobalSettings,
    edited: GlobalSettings,
    ipc_port: u16,
    pub busy: bool,
    pub error: Option<String>,
    pub daemon_log: Option<Result<String, String>>,
    pub completion_output: Option<Result<String, String>>,
    pub completion_busy: bool,
}

impl SettingsDialog {
    pub fn new(config: &PynConfig) -> Self {
        let settings = GlobalSettings::from_config(config);
        Self {
            tab: Tab::Daemon,
            original: settings.clone(),
            edited: settings,
            ipc_port: config.ipc_port,
            busy: false,
            error: None,
            daemon_log: None,
            completion_output: None,
            completion_busy: false,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, service: ServiceInfo, service_busy: bool) -> SettingsOutcome {
        let mut outcome = SettingsOutcome::None;
        let mut close = false;
        egui::Window::new("Settings")
            .title_bar(false)
            .frame(theme::dialog_frame(ctx))
            .collapsible(false)
            .resizable(false)
            .default_width(720.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(720.0);
                // A save in progress keeps the dialog open so its result can be shown.
                close = theme::dialog_header(ui, "Settings", self.busy);
                ui.set_min_height(420.0);
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(150.0);
                        for (tab, label) in [(Tab::Daemon, "Daemon"), (Tab::Defaults, "Defaults"), (Tab::Folders, "Folders & logs"), (Tab::About, "Shell & about")] {
                            if ui.add_sized([150.0, 30.0], egui::SelectableLabel::new(self.tab == tab, label)).clicked() {
                                self.tab = tab;
                                if tab == Tab::Folders && self.daemon_log.is_none() {
                                    outcome = SettingsOutcome::LoadDaemonLog;
                                }
                            }
                        }
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        let content = match self.tab {
                            Tab::Daemon => self.daemon_tab(ui, service, service_busy),
                            Tab::Defaults => self.defaults_tab(ui),
                            Tab::Folders => self.folders_tab(ui),
                            Tab::About => self.about_tab(ui),
                        };
                        if !matches!(content, SettingsOutcome::None) {
                            outcome = content;
                        }
                    });
                });
            });
        if close {
            return SettingsOutcome::Close;
        }
        outcome
    }

    fn daemon_tab(&mut self, ui: &mut Ui, service: ServiceInfo, busy: bool) -> SettingsOutcome {
        let mut outcome = SettingsOutcome::None;
        heading(ui, "Daemon", "The background service that runs and watches your apps.");
        theme::card(ui, |ui| {
            ui.set_width(ui.available_width());
            let (color, text) = match service.state {
                ServiceState::Running => (theme::GREEN, "Running"),
                ServiceState::Starting => (theme::AMBER, "Starting…"),
                ServiceState::Stopping => (theme::AMBER, "Stopping…"),
                ServiceState::Stopped => (theme::RED, "Stopped"),
                ServiceState::NotInstalled => (theme::RED, "Not installed as a service"),
                ServiceState::Unknown => (theme::MUTED, "Unknown"),
            };
            ui.horizontal(|ui| {
                icons::status_dot(ui, color, false);
                ui.label(RichText::new(text).strong());
                if busy {
                    ui.spinner();
                }
            });
            ui.add_space(6.0);
            let installed = !matches!(service.state, ServiceState::NotInstalled | ServiceState::Unknown);
            let steady = matches!(service.state, ServiceState::Running | ServiceState::Stopped) && !busy;
            ui.horizontal(|ui| {
                if service.state == ServiceState::Running {
                    if theme::secondary_button(ui, "Restart", steady).clicked() {
                        outcome = SettingsOutcome::Service(ServiceOp::Restart);
                    }
                    if theme::danger_button(ui, "Stop", steady).clicked() {
                        outcome = SettingsOutcome::Service(ServiceOp::Stop);
                    }
                } else if theme::primary_button(ui, "Start", installed && steady).clicked() {
                    outcome = SettingsOutcome::Service(ServiceOp::Start);
                }
            });
            if let Some(mut auto) = service.auto_start {
                ui.add_space(6.0);
                if ui.add_enabled(!busy, egui::Checkbox::new(&mut auto, "Start PYN with the system")).changed() {
                    outcome = SettingsOutcome::Service(ServiceOp::SetAutoStart(auto));
                }
            }
            if !installed {
                ui.label(RichText::new("Start/stop needs the PYN service (installed by the Windows installer or the systemd unit).").size(12.0).color(theme::FAINT));
            }
        });
        ui.add_space(8.0);
        ui.label(RichText::new("Stopping the daemon stops every app. Apps that were running start again with the daemon.").size(12.0).color(theme::FAINT));
        outcome
    }

    fn defaults_tab(&mut self, ui: &mut Ui) -> SettingsOutcome {
        heading(ui, "Defaults", "Saved in config.yaml. The daemon reads them when it starts.");
        let s = &mut self.edited;
        egui::Grid::new("defaults").num_columns(2).spacing([18.0, 10.0]).show(ui, |ui| {
            theme::caption(ui, "Memory warning without a limit");
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut s.memory_warn_percent).clamp_range(0.0..=100.0).suffix(" % of RAM"));
                hint(ui, "0 = off");
            });
            ui.end_row();
            theme::caption(ui, "Leak warning after growing for");
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut s.leak_window_minutes).clamp_range(0..=1440).suffix(" min"));
                hint(ui, "0 = off");
            });
            ui.end_row();
            theme::caption(ui, "Public ports listen on");
            ui.vertical(|ui| {
                let mut choice = match s.proxy_bind_host.trim() {
                    ALL_INTERFACES => 0,
                    LOCAL_ONLY => 1,
                    _ => 2,
                };
                ui.radio_value(&mut choice, 0, "All networks (reachable from other machines)");
                ui.radio_value(&mut choice, 1, "This computer only (behind nginx / IIS)");
                ui.radio_value(&mut choice, 2, "A specific address");
                match choice {
                    0 => s.proxy_bind_host = ALL_INTERFACES.into(),
                    1 => s.proxy_bind_host = LOCAL_ONLY.into(),
                    _ => {
                        if matches!(s.proxy_bind_host.trim(), ALL_INTERFACES | LOCAL_ONLY) {
                            s.proxy_bind_host.clear();
                        }
                        ui.add(theme::input(&mut s.proxy_bind_host).hint_text("192.168.1.10").desired_width(180.0));
                    }
                }
            });
            ui.end_row();
            theme::caption(ui, "Close idle connections after");
            ui.add(egui::DragValue::new(&mut s.proxy_idle_timeout).clamp_range(1..=86_400).suffix(" s"));
            ui.end_row();
            theme::caption(ui, "Shutdown deadline");
            ui.add(egui::DragValue::new(&mut s.shutdown_timeout).clamp_range(1..=3600).suffix(" s"));
            ui.end_row();
            theme::caption(ui, "Internal port range");
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut s.internal_port_range_start).clamp_range(1..=65535));
                ui.label("–");
                ui.add(egui::DragValue::new(&mut s.internal_port_range_end).clamp_range(1..=65535));
            });
            ui.end_row();
        });

        let validation = self.edited.validate(self.ipc_port);
        if let Err(e) = &validation {
            ui.colored_label(theme::RED, e);
        }
        if let Some(e) = &self.error {
            ui.colored_label(theme::RED, e);
        }
        ui.add_space(10.0);
        let changed = self.edited != self.original;
        let ready = changed && validation.is_ok() && !self.busy;
        let mut outcome = SettingsOutcome::None;
        theme::button_row(ui, |ui| {
            if self.busy {
                ui.spinner();
                return;
            }
            if theme::primary_button(ui, "Save & restart daemon", ready).on_hover_text("Apps stop briefly while the daemon restarts").clicked() {
                outcome = SettingsOutcome::Save { settings: self.edited.clone(), restart: true };
            }
            if theme::secondary_button(ui, "Save", ready).on_hover_text("Applied at the next daemon start").clicked() {
                outcome = SettingsOutcome::Save { settings: self.edited.clone(), restart: false };
            }
            if theme::secondary_button(ui, "Reset", changed).clicked() {
                self.edited = self.original.clone();
            }
        });
        if matches!(outcome, SettingsOutcome::Save { .. }) {
            self.busy = true;
            self.error = None;
        }
        outcome
    }

    /// The saved values become the new baseline.
    pub fn saved(&mut self) {
        self.busy = false;
        self.original = self.edited.clone();
    }

    fn folders_tab(&mut self, ui: &mut Ui) -> SettingsOutcome {
        heading(ui, "Folders & logs", "Where PYN keeps its files.");
        egui::Grid::new("folders").num_columns(3).spacing([12.0, 8.0]).show(ui, |ui| {
            folder_row(ui, "PYN folder", &get_pyn_root(), true);
            folder_row(ui, "Settings file", &get_default_config_path(), false);
            folder_row(ui, "Logs", &get_default_log_dir(), true);
            // No "Open" for the data folder: it is Administrators-only, and Explorer would offer to add the
            // current user to its permissions, undoing that protection.
            folder_row(ui, "Data (private)", &get_pyn_data_dir(), false);
        });
        ui.add_space(10.0);
        let mut outcome = SettingsOutcome::None;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Daemon log").strong());
            if let Some(path) = newest_daemon_log() {
                hint(ui, &path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::small_button(ui, "Refresh").clicked() {
                    outcome = SettingsOutcome::LoadDaemonLog;
                }
            });
        });
        theme::card(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::vertical().id_source("daemon_log").stick_to_bottom(true).auto_shrink([false, false]).max_height(190.0).show(ui, |ui| match &self.daemon_log {
                Some(Ok(text)) if !text.trim().is_empty() => {
                    ui.label(RichText::new(text).monospace().size(11.5).color(theme::MUTED));
                }
                Some(Ok(_)) => {
                    hint(ui, "The daemon log is empty.");
                }
                Some(Err(e)) => {
                    ui.colored_label(theme::RED, e);
                }
                None => {
                    ui.spinner();
                }
            });
        });
        outcome
    }

    fn about_tab(&mut self, ui: &mut Ui) -> SettingsOutcome {
        heading(ui, "Shell & about", "");
        let mut outcome = SettingsOutcome::None;
        theme::card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("PowerShell tab completion").strong());
            hint(ui, "Adds completion for pyn commands to your PowerShell profile. Safe to run again to repair it.");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if theme::secondary_button(ui, "Install / repair", !self.completion_busy).clicked() {
                    self.completion_busy = true;
                    outcome = SettingsOutcome::InstallCompletion;
                }
                if self.completion_busy {
                    ui.spinner();
                }
            });
            match &self.completion_output {
                Some(Ok(text)) => {
                    ui.label(RichText::new(text).monospace().size(11.5).color(theme::MUTED));
                }
                Some(Err(e)) => {
                    ui.colored_label(theme::RED, e);
                }
                None => {}
            }
        });
        ui.add_space(8.0);
        theme::card(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new("about").num_columns(2).spacing([18.0, 6.0]).show(ui, |ui| {
                theme::caption(ui, "PYN Manager");
                ui.label(env!("CARGO_PKG_VERSION"));
                ui.end_row();
                theme::caption(ui, "Daemon address");
                ui.label(format!("127.0.0.1:{}", self.ipc_port));
                ui.end_row();
            });
        });
        outcome
    }
}

fn heading(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.label(RichText::new(title).size(17.0).strong());
    if !subtitle.is_empty() {
        hint(ui, subtitle);
    }
    ui.add_space(8.0);
}

fn hint(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).color(theme::FAINT));
}

fn folder_row(ui: &mut Ui, label: &str, path: &Path, can_open: bool) {
    theme::caption(ui, label);
    ui.label(RichText::new(path.display().to_string()).monospace().size(12.0));
    ui.horizontal(|ui| {
        if theme::small_button(ui, "Copy").clicked() {
            ui.ctx().copy_text(path.display().to_string());
        }
        if can_open && theme::small_button(ui, "Open").clicked() {
            open_in_file_manager(path);
        }
    });
    ui.end_row();
}

/// Shows a folder (or a file, selected in its folder) in the system file manager.
pub fn open_in_file_manager(path: &Path) {
    #[cfg(windows)]
    let result = if path.is_file() {
        std::process::Command::new("explorer.exe").arg(format!("/select,{}", path.display())).spawn()
    } else {
        std::process::Command::new("explorer.exe").arg(path).spawn()
    };
    #[cfg(not(windows))]
    let result = std::process::Command::new("xdg-open").arg(if path.is_file() { path.parent().unwrap_or(path) } else { path }).spawn();
    if let Err(e) = result {
        tracing::warn!("Could not open {:?}: {}", path, e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> GlobalSettings {
        GlobalSettings::from_config(&PynConfig::default())
    }

    #[test]
    fn merge_keeps_projects_and_unknown_keys() {
        let existing = "ipc_port: 46800\nprojects:\n  api:\n    cwd: C:\\apps\\api\n    port: 3000\n    cmd: node index.js\n";
        let mut s = settings();
        s.memory_warn_percent = 40.0;
        s.proxy_bind_host = LOCAL_ONLY.into();
        let merged = merge_into_yaml(existing, &s).unwrap();
        let config: PynConfig = serde_yaml::from_str(&merged).unwrap();
        assert_eq!(config.default_memory_warn_percent, 40.0);
        assert_eq!(config.proxy_bind_host, LOCAL_ONLY);
        assert_eq!(config.ipc_port, 46800, "untouched key kept");
        assert_eq!(config.projects["api"].cmd.as_deref(), Some("node index.js"), "projects kept");
    }

    #[test]
    fn merge_into_an_empty_file() {
        let merged = merge_into_yaml("", &settings()).unwrap();
        assert!(serde_yaml::from_str::<PynConfig>(&merged).is_ok());
    }

    #[test]
    fn invalid_yaml_is_not_overwritten() {
        assert!(merge_into_yaml("projects: [unclosed", &settings()).is_err());
    }

    #[test]
    fn settings_are_validated() {
        assert!(settings().validate(46800).is_ok());
        let mut bad = settings();
        bad.proxy_bind_host = "localhost-ish".into();
        assert!(bad.validate(46800).is_err());
        let mut range = settings();
        range.internal_port_range_start = 46000;
        range.internal_port_range_end = 47000;
        assert!(range.validate(46800).unwrap_err().contains("IPC"));
    }

    #[test]
    fn save_writes_atomically() {
        let dir = std::env::temp_dir().join(format!("pyn_settings_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        std::fs::write(&path, "projects: {}\n").unwrap();
        save(&path, &settings()).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("shutdown_timeout"));
        assert!(!dir.join("config.yaml.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
