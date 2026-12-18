//! Per-project settings (More → Settings…). Edits PYN's stored copy of a project. Projects defined in the
//! user's own files (a linked `pyn.yaml`, a compose file) are shown read-only with a link to that file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use egui::{CollapsingHeader, RichText, Ui, Vec2};
use pyn_core::{HealthCheckType, PortAllocator, ProjectConfig, PullPolicy, ReservedPorts};
use pyn_process::ProjectStatusDto;

use crate::settings::open_in_file_manager;
use crate::theme;
use crate::wizard::{check_port, parse_port};

/// What the daemon reported for a project.
pub struct LoadedProject {
    pub config: ProjectConfig,
    pub config_path: Option<String>,
    /// Stored by PYN in its projects folder, so the GUI may rewrite it.
    pub editable: bool,
}

pub enum ProjectSettingsOutcome {
    None,
    Close,
    Save { config: Box<ProjectConfig>, restart: bool },
}

struct Form {
    original: ProjectConfig,
    edited: ProjectConfig,
    port: String,
    env: Vec<(String, String)>,
    editable: bool,
    config_path: Option<String>,
}

pub struct ProjectSettingsDialog {
    pub project: String,
    form: Option<Result<Form, String>>,
    port_probe: HashMap<u16, bool>,
    pub busy: bool,
    pub error: Option<String>,
}

impl ProjectSettingsDialog {
    pub fn new(project: String) -> Self {
        Self { project, form: None, port_probe: HashMap::new(), busy: false, error: None }
    }

    pub fn loaded(&mut self, result: Result<LoadedProject, String>) {
        self.form = Some(result.map(|loaded| {
            let mut env: Vec<(String, String)> = loaded.config.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            env.sort();
            Form {
                port: loaded.config.port.map(|p| p.to_string()).unwrap_or_default(),
                original: loaded.config.clone(),
                edited: loaded.config,
                env,
                editable: loaded.editable,
                // An older daemon may still report `\\?\D:\...`.
                config_path: loaded.config_path.map(|p| pyn_core::simplify_path(Path::new(&p)).display().to_string()),
            }
        }));
    }

    pub fn show(&mut self, ctx: &egui::Context, projects: &[ProjectStatusDto], reserved: ReservedPorts) -> ProjectSettingsOutcome {
        let mut outcome = ProjectSettingsOutcome::None;
        let mut close = false;
        let title = format!("{} · settings", self.project);
        egui::Window::new(&title)
            .title_bar(false)
            .frame(theme::dialog_frame(ctx))
            .collapsible(false)
            .resizable(false)
            .default_width(640.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(640.0);
                close = theme::dialog_header(ui, &title, self.busy);
                outcome = match self.form.take() {
                    None => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new("Loading settings…").color(theme::MUTED));
                        });
                        ProjectSettingsOutcome::None
                    }
                    Some(Err(e)) => {
                        ui.colored_label(theme::RED, &e);
                        self.form = Some(Err(e));
                        ProjectSettingsOutcome::None
                    }
                    Some(Ok(mut form)) => {
                        let outcome = self.form_ui(ui, &mut form, projects, reserved);
                        self.form = Some(Ok(form));
                        outcome
                    }
                };
            });
        if close {
            return ProjectSettingsOutcome::Close;
        }
        outcome
    }

    fn form_ui(&mut self, ui: &mut Ui, form: &mut Form, projects: &[ProjectStatusDto], reserved: ReservedPorts) -> ProjectSettingsOutcome {
        if !form.editable {
            ui.label("This project is defined in its own file, so PYN shows it read-only here.");
            if let Some(path) = &form.config_path {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(path).monospace().size(12.0));
                    if theme::small_button(ui, "Show file").clicked() {
                        open_in_file_manager(Path::new(path));
                    }
                });
            }
            ui.label(RichText::new("Edit that file, then restart the project (or the daemon for compose files).").size(12.0).color(theme::FAINT));
            return ProjectSettingsOutcome::None;
        }

        let original_port = form.original.port;
        egui::ScrollArea::vertical().max_height(470.0).auto_shrink([false, true]).show(ui, |ui| {
            let c = &mut form.edited;
            section(ui, "Basics", true, |ui| {
                egui::Grid::new("basics").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                    if c.proxy {
                        theme::caption(ui, "Public port");
                        ui.add(theme::input(&mut form.port).desired_width(120.0));
                        ui.end_row();
                    }
                    if c.image.is_some() {
                        theme::caption(ui, "Image");
                        optional_text(ui, &mut c.image, "myuser/api:v2");
                        ui.end_row();
                        theme::caption(ui, "Container port");
                        let mut text = c.container_port.map(|p| p.to_string()).unwrap_or_default();
                        if ui.add(theme::input(&mut text).hint_text("from the image").desired_width(120.0)).changed() {
                            c.container_port = parse_port(&text);
                        }
                        ui.end_row();
                        theme::caption(ui, "Pull image");
                        egui::ComboBox::from_id_source("pull").selected_text(format!("{:?}", c.pull_policy)).show_ui(ui, |ui| {
                            ui.selectable_value(&mut c.pull_policy, PullPolicy::Missing, "Missing (only if not on this machine)");
                            ui.selectable_value(&mut c.pull_policy, PullPolicy::Always, "Always (on every start)");
                            ui.selectable_value(&mut c.pull_policy, PullPolicy::Never, "Never");
                        });
                        ui.end_row();
                    } else {
                        theme::caption(ui, "Command");
                        optional_text(ui, &mut c.cmd, "node server.js --port {port}");
                        ui.end_row();
                        theme::caption(ui, "Working folder");
                        ui.add(theme::input(&mut c.cwd).desired_width(f32::INFINITY));
                        ui.end_row();
                    }
                    theme::caption(ui, "Zero-downtime restart");
                    ui.checkbox(&mut c.graceful_restart, "Start the new copy before stopping the old one");
                    ui.end_row();
                });
            });
            if c.proxy {
                section(ui, "Health check", false, |ui| {
                    egui::Grid::new("health").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                        theme::caption(ui, "Type");
                        egui::ComboBox::from_id_source("health_type").selected_text(health_label(&c.health_check_type)).show_ui(ui, |ui| {
                            for kind in [HealthCheckType::Http, HealthCheckType::Tcp, HealthCheckType::None] {
                                let label = health_label(&kind);
                                ui.selectable_value(&mut c.health_check_type, kind, label);
                            }
                        });
                        ui.end_row();
                        if c.health_check_type == HealthCheckType::Http {
                            theme::caption(ui, "Path");
                            ui.add(theme::input(&mut c.health_check).desired_width(220.0));
                            ui.end_row();
                            theme::caption(ui, "Host header");
                            optional_text(ui, &mut c.health_check_host, "e.g. a name in Django ALLOWED_HOSTS");
                            ui.end_row();
                        }
                        number(ui, "Startup timeout", &mut c.startup_timeout, 1..=3600, " s");
                        number(ui, "Replace after failed checks", &mut c.unhealthy_restart_after, 0..=100, "");
                        number(ui, "Drain old connections for", &mut c.drain_timeout, 0..=3600, " s");
                    });
                });
            }
            section(ui, "Restart policy", false, |ui| {
                egui::Grid::new("restart").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                    theme::caption(ui, "Restart on crash");
                    ui.checkbox(&mut c.restart_on_crash, "");
                    ui.end_row();
                    number(ui, "Give up after", &mut c.max_restarts, 0..=100, " failed restarts");
                    number(ui, "First retry after", &mut c.restart_backoff_seconds, 1..=3600, " s");
                    theme::caption(ui, "Backoff factor");
                    ui.add(egui::DragValue::new(&mut c.restart_backoff_factor).speed(0.1).clamp_range(1.0..=10.0));
                    ui.end_row();
                    number(ui, "Longest wait", &mut c.max_backoff_seconds, 1..=86_400, " s");
                    number(ui, "Stable after", &mut c.min_uptime, pyn_core::config::MIN_UPTIME_FLOOR_SECS..=86_400, " s up");
                    number(ui, "Stop grace period", &mut c.stop_timeout, 0..=3600, " s");
                });
            });
            section(ui, "Memory", false, |ui| {
                let mut limited = c.max_memory_mb.is_some();
                if ui.checkbox(&mut limited, "Limit memory (warn, swap, then kill and restart)").changed() {
                    c.max_memory_mb = limited.then_some(c.max_memory_mb.unwrap_or(1024.0));
                }
                if let Some(limit) = c.max_memory_mb.as_mut() {
                    egui::Grid::new("memory").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                        theme::caption(ui, "Limit");
                        ui.add(egui::DragValue::new(limit).speed(16.0).clamp_range(16.0..=1_048_576.0).suffix(" MB"));
                        ui.end_row();
                        percent(ui, "Warn at", &mut c.warning_threshold);
                        percent(ui, "Swap to a fresh copy at", &mut c.restart_threshold);
                        percent(ui, "Kill at", &mut c.kill_threshold);
                        theme::caption(ui, "Enforce in the OS");
                        ui.checkbox(&mut c.hard_memory_limit, "Job Object / Docker limit");
                        ui.end_row();
                    });
                }
            });
            section(ui, "Environment", false, |ui| {
                let mut remove = None;
                for (index, (key, value)) in form.env.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add(theme::input(key).hint_text("NAME").desired_width(190.0));
                        ui.add(theme::input(value).password(is_sensitive(key)).desired_width(290.0));
                        if theme::small_button(ui, "Remove").clicked() {
                            remove = Some(index);
                        }
                    });
                }
                if let Some(index) = remove {
                    form.env.remove(index);
                }
                if theme::small_button(ui, "+ Add variable").clicked() {
                    form.env.push((String::new(), String::new()));
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    theme::caption(ui, ".env file");
                    let mut text = c.env_file.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
                    if ui.add(theme::input(&mut text).hint_text(".env (relative to the working folder)").desired_width(320.0)).changed() {
                        c.env_file = (!text.trim().is_empty()).then(|| PathBuf::from(text.trim()));
                    }
                });
            });
            section(ui, "Hooks", false, |ui| {
                egui::Grid::new("hooks").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                    theme::caption(ui, "Before start");
                    optional_text(ui, &mut c.pre_start, "e.g. python manage.py migrate");
                    ui.end_row();
                    theme::caption(ui, "After healthy");
                    optional_text(ui, &mut c.post_start, "e.g. curl -s http://127.0.0.1:8000/warmup");
                    ui.end_row();
                    number(ui, "Hook time limit", &mut c.hook_timeout, 1..=86_400, " s");
                });
            });
            section(ui, "Logs", false, |ui| {
                egui::Grid::new("logs").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                    number(ui, "Rotate at", &mut c.max_log_mb, 1..=10_240, " MB");
                    number(ui, "Keep", &mut c.log_backups, 0..=100, " old files");
                });
            });
        });

        // Build and check the result.
        let mut candidate = form.edited.clone();
        candidate.env = form.env.iter().filter(|(k, _)| !k.trim().is_empty()).map(|(k, v)| (k.trim().to_string(), v.clone())).collect();
        let mut problems = Vec::new();
        if candidate.proxy {
            let probe = &mut self.port_probe;
            let mut is_free = |port: u16| Some(port) == original_port || *probe.entry(port).or_insert_with(|| PortAllocator::is_port_free(port));
            match check_port(&form.port, projects, reserved, Some(&self.project), &mut is_free) {
                Ok(port) => candidate.port = Some(port),
                Err(e) => problems.push(e),
            }
        }
        if let Err(e) = candidate.validate() {
            problems.push(e);
        }
        ui.add_space(6.0);
        for problem in &problems {
            ui.colored_label(theme::RED, problem);
        }
        if let Some(error) = &self.error {
            ui.colored_label(theme::RED, error);
        }
        let changed = candidate != form.original;
        let ready = changed && problems.is_empty() && !self.busy;
        ui.separator();
        let mut outcome = ProjectSettingsOutcome::None;
        theme::button_row(ui, |ui| {
            if self.busy {
                ui.spinner();
                return;
            }
            if theme::primary_button(ui, "Save & restart", ready).on_hover_text("Zero-downtime restart with the new settings").clicked() {
                outcome = ProjectSettingsOutcome::Save { config: Box::new(candidate.clone()), restart: true };
            }
            if theme::secondary_button(ui, "Save", ready).on_hover_text("Applied at the next start or restart").clicked() {
                outcome = ProjectSettingsOutcome::Save { config: Box::new(candidate.clone()), restart: false };
            }
        });
        if matches!(outcome, ProjectSettingsOutcome::Save { .. }) {
            self.busy = true;
            self.error = None;
        }
        outcome
    }
}

fn section(ui: &mut Ui, title: &str, open: bool, add_contents: impl FnOnce(&mut Ui)) {
    CollapsingHeader::new(RichText::new(title).strong()).default_open(open).show(ui, add_contents);
}

fn number<N: egui::emath::Numeric>(ui: &mut Ui, label: &str, value: &mut N, range: std::ops::RangeInclusive<N>, suffix: &str) {
    theme::caption(ui, label);
    ui.add(egui::DragValue::new(value).clamp_range(range).suffix(suffix));
    ui.end_row();
}

fn percent(ui: &mut Ui, label: &str, fraction: &mut f64) {
    theme::caption(ui, label);
    let mut value = *fraction * 100.0;
    if ui.add(egui::DragValue::new(&mut value).clamp_range(1.0..=100.0).suffix(" %")).changed() {
        *fraction = value / 100.0;
    }
    ui.end_row();
}

/// A text field for an optional value: empty means "not set".
fn optional_text(ui: &mut Ui, value: &mut Option<String>, hint: &str) {
    let mut text = value.clone().unwrap_or_default();
    if ui.add(theme::input(&mut text).hint_text(hint).desired_width(f32::INFINITY)).changed() {
        *value = (!text.trim().is_empty()).then_some(text);
    }
}

fn health_label(kind: &HealthCheckType) -> &'static str {
    match kind {
        HealthCheckType::Http => "HTTP request",
        HealthCheckType::Tcp | HealthCheckType::Https => "Port accepts connections",
        HealthCheckType::None => "None",
    }
}

/// Same rule as `pyn info`: values of these keys are hidden.
fn is_sensitive(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    ["SECRET", "TOKEN", "PASSWORD", "PASS", "KEY", "AUTH"].iter().any(|marker| key.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_masked() {
        assert!(is_sensitive("DB_PASSWORD"));
        assert!(is_sensitive("api_key"));
        assert!(!is_sensitive("NODE_ENV"));
    }
}
