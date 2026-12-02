//! Global settings (gear icon): daemon service, defaults from `config.yaml`, folders & logs, shell & about.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use egui::{Align, Layout, RichText, Ui, Vec2};
use pyn_core::{get_default_config_path, get_default_log_dir, get_pyn_data_dir, get_pyn_root, PynConfig};
use pyn_process::ProjectStatusDto;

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

    /// `projects` are the projects the daemon reports; their public ports may not fall inside the internal range,
    /// or the daemon would skip them at its next start.
    pub fn validate(&self, ipc_port: u16, projects: &[ProjectStatusDto]) -> Result<(), String> {
        if !(0.0..=100.0).contains(&self.memory_warn_percent) {
            return Err("Memory warning must be between 0 and 100 %".into());
        }
        if self.proxy_bind_host.trim().parse::<IpAddr>().is_err() {
            return Err(format!("'{}' is not an IP address", self.proxy_bind_host.trim()));
        }
        if self.internal_port_range_start == 0 || self.internal_port_range_start > self.internal_port_range_end {
            return Err("The internal port range must start above 0 and not end before it starts".into());
        }
        let range = self.internal_port_range_start..=self.internal_port_range_end;
        if range.contains(&ipc_port) {
            return Err(format!("The internal port range may not include the daemon's IPC port {}", ipc_port));
        }
        let clashes: Vec<String> = projects
            .iter()
            .filter_map(|p| p.port.filter(|port| range.contains(port)).map(|port| format!("'{}' (:{})", p.name, port)))
            .collect();
        if !clashes.is_empty() {
            return Err(format!(
                "The internal port range includes the public port of {}; the daemon would skip {} at its next start",
                clashes.join(", "),
                if clashes.len() == 1 { "it" } else { "them" }
            ));
        }
        if self.shutdown_timeout == 0 || self.proxy_idle_timeout == 0 {
            return Err("Timeouts must be at least 1 second".into());
        }
        Ok(())
    }
}

impl GlobalSettings {
    /// The `config.yaml` keys whose value differs from `original`, with their new YAML values.
    fn changed_keys(&self, original: &GlobalSettings) -> Vec<(&'static str, serde_yaml::Value)> {
        let all: [(&'static str, serde_yaml::Value, serde_yaml::Value); 7] = [
            ("default_memory_warn_percent", self.memory_warn_percent.into(), original.memory_warn_percent.into()),
            ("memory_leak_window_minutes", self.leak_window_minutes.into(), original.leak_window_minutes.into()),
            ("proxy_bind_host", self.proxy_bind_host.trim().into(), original.proxy_bind_host.trim().into()),
            ("proxy_idle_timeout", self.proxy_idle_timeout.into(), original.proxy_idle_timeout.into()),
            ("shutdown_timeout", self.shutdown_timeout.into(), original.shutdown_timeout.into()),
            (
                "internal_port_range_start",
                u64::from(self.internal_port_range_start).into(),
                u64::from(original.internal_port_range_start).into(),
            ),
            (
                "internal_port_range_end",
                u64::from(self.internal_port_range_end).into(),
                u64::from(original.internal_port_range_end).into(),
            ),
        ];
        all.into_iter().filter(|(_, new, old)| new != old).map(|(key, new, _)| (key, new)).collect()
    }
}

/// Sets top-level `keys` in the text of `config.yaml`, line by line, so comments, the order of keys and everything
/// else (in particular `projects:`) stay exactly as they were. A key that is missing is appended.
/// The result is checked: if anything other than these keys would read differently (an unusual layout such as a
/// multi-line flow mapping), nothing is written and the user is asked to edit the file by hand.
pub fn set_top_level_keys(existing: &str, keys: &[(&str, serde_yaml::Value)]) -> Result<String, String> {
    let before = parse_mapping(existing)?;
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    for (key, value) in keys {
        let rendered = render_scalar(value)?;
        match lines.iter().position(|line| top_level_key(line) == Some(*key)) {
            Some(index) => {
                let comment = trailing_comment(&lines[index]).map(|c| format!(" {}", c)).unwrap_or_default();
                lines[index] = format!("{}: {}{}", key, rendered, comment);
                // A value continued on indented lines belongs to the old value.
                while lines.get(index + 1).is_some_and(|next| is_continuation(next)) {
                    lines.remove(index + 1);
                }
            }
            None => lines.push(format!("{}: {}", key, rendered)),
        }
    }
    let mut merged = lines.join("\n");
    merged.push('\n');

    let after = parse_mapping(&merged)?;
    let edited = |k: &serde_yaml::Value| keys.iter().any(|(key, _)| k.as_str() == Some(*key));
    let others_kept = before.iter().filter(|(k, _)| !edited(k)).all(|(k, v)| after.get(k) == Some(v))
        && after.iter().filter(|(k, _)| !edited(k)).all(|(k, _)| before.contains_key(k));
    let values_set = keys.iter().all(|(key, value)| after.get(*key) == Some(value));
    if !others_kept || !values_set {
        return Err("config.yaml is laid out in a way these settings can't be changed safely; edit it by hand".into());
    }
    Ok(merged)
}

fn parse_mapping(text: &str) -> Result<serde_yaml::Mapping, String> {
    if text.trim().is_empty() {
        return Ok(serde_yaml::Mapping::new());
    }
    match serde_yaml::from_str::<serde_yaml::Value>(text).map_err(|e| format!("config.yaml is not valid YAML: {}", e))? {
        serde_yaml::Value::Mapping(map) => Ok(map),
        serde_yaml::Value::Null => Ok(serde_yaml::Mapping::new()),
        _ => Err("config.yaml must be a mapping of keys".into()),
    }
}

/// The key of a top-level `key: value` line (no indentation, not a comment).
fn top_level_key(line: &str) -> Option<&str> {
    if line.starts_with([' ', '\t', '#', '-']) {
        return None;
    }
    let (key, _) = line.split_once(':')?;
    let key = key.trim_end();
    (!key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then_some(key)
}

/// An indented, non-comment line: part of the value above it.
fn is_continuation(line: &str) -> bool {
    line.starts_with([' ', '\t']) && !line.trim().is_empty() && !line.trim_start().starts_with('#')
}

/// The `# ...` comment at the end of a `key: value` line, if any (a `#` inside quotes is part of the value).
fn trailing_comment(line: &str) -> Option<&str> {
    let (_, value) = line.split_once(':')?;
    let offset = line.len() - value.len();
    let mut quote = None;
    let mut previous = ' ';
    for (i, c) in value.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' && previous.is_whitespace() => return Some(line[offset + i..].trim_end()),
            None => {}
        }
        previous = c;
    }
    None
}

/// A scalar in YAML form, quoted when it needs to be (serde_yaml decides, e.g. for `::`).
fn render_scalar(value: &serde_yaml::Value) -> Result<String, String> {
    Ok(serde_yaml::to_string(value).map_err(|e| e.to_string())?.trim_end().to_string())
}

/// Saves the changed settings into `config.yaml`. The file is re-read right before saving so edits made meanwhile
/// (by hand or another PYN Manager) are kept, and only the keys changed in the dialog are written.
/// It is rewritten in place, not replaced: replacing it would drop the permission entry that lets PYN Operators
/// save, and operators can't create files in the PYN folder anyway.
pub fn save(path: &Path, settings: &GlobalSettings, original: &GlobalSettings) -> Result<(), String> {
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("could not read {:?}: {}", path, e)),
    };
    let keys = settings.changed_keys(original);
    if keys.is_empty() {
        return Ok(());
    }
    let merged = set_top_level_keys(&existing, &keys)?;
    // The daemon must still be able to read the result.
    serde_yaml::from_str::<PynConfig>(&merged).map_err(|e| format!("the new config.yaml would not load: {}", e))?;
    write_in_place(path, merged.as_bytes()).map_err(|e| format!("could not write {:?}: {}", path, e))
}

fn write_in_place(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// The newest daemon log file (`pyn-daemon.<date>.log`, rotated daily) in the logs folder. Reads the folder, so
/// it is only called from the worker.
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
    Save { settings: GlobalSettings, original: GlobalSettings, restart: bool },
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
    /// File name of the daemon log shown, found by the worker.
    pub daemon_log_file: Option<String>,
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
            daemon_log_file: None,
            completion_output: None,
            completion_busy: false,
        }
    }

    /// The settings as they are on disk now (read by the worker when the dialog opens). Applied unless the user
    /// already changed something or a save is running.
    pub fn reload(&mut self, config: &PynConfig) {
        if self.busy || self.edited != self.original {
            return;
        }
        self.original = GlobalSettings::from_config(config);
        self.edited = self.original.clone();
        self.ipc_port = config.ipc_port;
    }

    pub fn show(&mut self, ctx: &egui::Context, service: ServiceInfo, service_busy: bool, projects: &[ProjectStatusDto], projects_known: bool) -> SettingsOutcome {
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
                            Tab::Defaults => self.defaults_tab(ui, service_busy, projects, projects_known),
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

    fn defaults_tab(&mut self, ui: &mut Ui, service_busy: bool, projects: &[ProjectStatusDto], projects_known: bool) -> SettingsOutcome {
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

        let validation = self.edited.validate(self.ipc_port, projects);
        if let Err(e) = &validation {
            ui.colored_label(theme::RED, e);
        }
        let range_changed = (self.edited.internal_port_range_start, self.edited.internal_port_range_end)
            != (self.original.internal_port_range_start, self.original.internal_port_range_end);
        if range_changed && !projects_known {
            ui.colored_label(theme::AMBER, "The daemon is offline, so the new range can't be checked against your projects' public ports.");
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
            // Only one service operation at a time: a restart while a stop runs would fail half-way.
            let restart_hint = if service_busy { "Wait until the daemon has started or stopped" } else { "Apps stop briefly while the daemon restarts" };
            if theme::primary_button(ui, "Save & restart daemon", ready && !service_busy).on_hover_text(restart_hint).on_disabled_hover_text(restart_hint).clicked() {
                outcome = SettingsOutcome::Save { settings: self.edited.clone(), original: self.original.clone(), restart: true };
            }
            if theme::secondary_button(ui, "Save", ready).on_hover_text("Applied at the next daemon start").clicked() {
                outcome = SettingsOutcome::Save { settings: self.edited.clone(), original: self.original.clone(), restart: false };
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
            // No "Open" for the logs and data folders: both are private (Administrators and PYN Operators),
            // and Explorer would offer to add the current user to their permissions, undoing that protection.
            folder_row(ui, "Logs (private)", &get_default_log_dir(), false);
            folder_row(ui, "Data (private)", &get_pyn_data_dir(), false);
        });
        ui.add_space(10.0);
        let mut outcome = SettingsOutcome::None;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Daemon log").strong());
            if let Some(file) = &self.daemon_log_file {
                hint(ui, file);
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

    fn set(existing: &str, keys: &[(&str, serde_yaml::Value)]) -> Result<String, String> {
        set_top_level_keys(existing, keys)
    }

    #[test]
    fn only_the_given_keys_change_and_comments_stay() {
        let existing = "# PYN settings\nipc_port: 46800 # do not change\nshutdown_timeout: 90  # seconds\nprojects:\n  api:\n    cwd: C:\\apps\\api\n    port: 3000\n    cmd: node index.js\n";
        let merged = set(existing, &[("shutdown_timeout", 120u64.into())]).unwrap();
        assert_eq!(
            merged,
            "# PYN settings\nipc_port: 46800 # do not change\nshutdown_timeout: 120 # seconds\nprojects:\n  api:\n    cwd: C:\\apps\\api\n    port: 3000\n    cmd: node index.js\n"
        );
        let config: PynConfig = serde_yaml::from_str(&merged).unwrap();
        assert_eq!(config.projects["api"].cmd.as_deref(), Some("node index.js"), "projects kept");
    }

    #[test]
    fn missing_keys_are_appended() {
        let merged = set("projects: {}\n", &[("proxy_bind_host", "127.0.0.1".into()), ("proxy_idle_timeout", 60u64.into())]).unwrap();
        assert_eq!(merged, "projects: {}\nproxy_bind_host: 127.0.0.1\nproxy_idle_timeout: 60\n");
        assert!(serde_yaml::from_str::<PynConfig>(&set("", &[("shutdown_timeout", 5u64.into())]).unwrap()).is_ok(), "empty file");
    }

    #[test]
    fn values_are_quoted_when_yaml_needs_it() {
        let merged = set("proxy_bind_host: 0.0.0.0\n", &[("proxy_bind_host", "::".into())]).unwrap();
        let config: PynConfig = serde_yaml::from_str(&merged).unwrap();
        assert_eq!(config.proxy_bind_host, "::");
        let hash = set("proxy_bind_host: '#x' # note\n", &[("proxy_bind_host", "10.0.0.1".into())]).unwrap();
        assert_eq!(hash, "proxy_bind_host: 10.0.0.1 # note\n", "a # inside quotes is not a comment");
    }

    #[test]
    fn a_value_continued_on_the_next_line_is_replaced_whole() {
        let merged = set("shutdown_timeout:\n  90\nipc_port: 46800\n", &[("shutdown_timeout", 30u64.into())]).unwrap();
        assert_eq!(merged, "shutdown_timeout: 30\nipc_port: 46800\n");
    }

    #[test]
    fn unusual_layouts_are_refused_not_corrupted() {
        assert!(set("projects: [unclosed", &[("shutdown_timeout", 1u64.into())]).is_err(), "invalid YAML");
        // A flow mapping continued on an unindented line: replacing the key line would change other keys.
        let flow = "{shutdown_timeout: 90,\nipc_port: 46800}\n";
        assert!(set(flow, &[("shutdown_timeout", 30u64.into())]).is_err());
    }

    #[test]
    fn settings_are_validated() {
        assert!(settings().validate(46800, &[]).is_ok());
        let mut bad = settings();
        bad.proxy_bind_host = "localhost-ish".into();
        assert!(bad.validate(46800, &[]).is_err());
        let mut range = settings();
        range.internal_port_range_start = 46000;
        range.internal_port_range_end = 47000;
        assert!(range.validate(46800, &[]).unwrap_err().contains("IPC"));
    }

    #[test]
    fn the_internal_range_may_not_cover_a_public_port() {
        let mut range = settings();
        range.internal_port_range_start = 3000;
        range.internal_port_range_end = 3999;
        let api = ProjectStatusDto {
            name: "api".into(),
            runtime: "node".into(),
            cwd: String::new(),
            port: Some(3000),
            internal_port: None,
            pid: None,
            container_id: None,
            status: "RUNNING".into(),
            uptime_secs: None,
            memory_mb: None,
            health_endpoint: "/".into(),
            health_status: "Online".into(),
            health_latency_ms: None,
            memory_alert: None,
            image: None,
        };
        assert!(range.validate(46800, std::slice::from_ref(&api)).unwrap_err().contains("'api' (:3000)"));
        let worker = ProjectStatusDto { name: "worker".into(), port: None, ..api };
        assert!(range.validate(46800, &[worker]).is_ok(), "workers have no public port");
    }

    #[test]
    fn save_rewrites_the_file_in_place_with_only_the_changes() {
        let dir = std::env::temp_dir().join(format!("pyn_settings_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        std::fs::write(&path, "# mine\nprojects: {}\n").unwrap();
        let original = settings();
        let mut edited = original.clone();
        edited.shutdown_timeout = 45;
        save(&path, &edited, &original).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# mine\nprojects: {}\nshutdown_timeout: 45\n");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temp file next to it");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
