//! "Add project" wizard: 1 · choose what to run, 2 · details (with checks as you type), 3 · review.

use std::collections::HashMap;
use std::path::Path;

use egui::{Color32, RichText, Rounding, Sense, Stroke, Ui, Vec2};
use pyn_core::{auto_detect_project_in_dir, is_valid_project_name, HealthCheckType, PortAllocator, ProjectConfig, ReservedPorts};
use pyn_process::ProjectStatusDto;

use crate::background::{FolderPicker, Probe};
use crate::theme;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Source {
    Folder,
    Command,
    Docker,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    Source,
    Details,
    Review,
}

/// What the wizard asks the app to do after drawing a frame.
pub enum WizardOutcome {
    None,
    Cancel,
    Submit { config: Box<ProjectConfig>, start: bool },
}

pub struct AddWizard {
    step: Step,
    source: Source,
    name: String,
    /// The user typed a name: stop deriving it from the image.
    name_touched: bool,
    port: String,
    health_path: String,
    folder: String,
    /// Result of auto-detecting a folder (`Err` = nothing recognisable there), with the folder it is for. It only
    /// counts while that is still the folder in the field.
    detected: Option<(String, Result<ProjectConfig, String>)>,
    detector: Probe<Result<ProjectConfig, String>>,
    /// Whether the working folder exists, checked off the UI thread (a network path can block for seconds).
    cwd_exists: Probe<bool>,
    picker: FolderPicker,
    /// Which field the open folder dialog fills.
    picker_target: Source,
    command: String,
    cwd: String,
    /// A background worker (Celery, a queue consumer): no public port, no proxy.
    no_port: bool,
    image: String,
    container_port: String,
    /// Whether a port is free on this machine, cached so sockets aren't probed every frame.
    port_probe: HashMap<u16, bool>,
    /// The request is with the daemon (Docker checks and image pulls can take a while).
    pub busy: bool,
    pub error: Option<String>,
}

/// One line in the checks list.
struct Check {
    ok: bool,
    text: String,
}

impl AddWizard {
    pub fn new() -> Self {
        Self {
            step: Step::Source,
            source: Source::Folder,
            name: String::new(),
            name_touched: false,
            port: String::new(),
            health_path: String::new(),
            folder: String::new(),
            detected: None,
            detector: Probe::new(detect_project),
            cwd_exists: Probe::new(|path: &str| Path::new(path).is_dir()),
            picker: FolderPicker::new(),
            picker_target: Source::Folder,
            command: String::new(),
            cwd: String::new(),
            no_port: false,
            image: String::new(),
            container_port: String::new(),
            port_probe: HashMap::new(),
            busy: false,
            error: None,
        }
    }

    /// `names_known`: `projects` is the daemon's current list. While the daemon is unreachable it is empty, so
    /// a name can't be checked against the existing projects and adding is held back.
    pub fn show(&mut self, ctx: &egui::Context, projects: &[ProjectStatusDto], reserved: ReservedPorts, names_known: bool) -> WizardOutcome {
        self.take_picked_folder(ctx);
        let mut outcome = WizardOutcome::None;
        let mut close = false;
        egui::Window::new("Add project")
            .title_bar(false)
            .frame(theme::dialog_frame(ctx))
            .collapsible(false)
            .resizable(false)
            .default_width(560.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(560.0);
                close = theme::dialog_header(ui, "Add project", self.busy);
                self.step_indicator(ui);
                ui.add_space(12.0);
                outcome = match self.step {
                    Step::Source => self.source_step(ui),
                    Step::Details => self.details_step(ui, projects, reserved, names_known),
                    Step::Review => self.review_step(ui, projects, reserved, names_known),
                };
            });
        if close {
            return WizardOutcome::Cancel;
        }
        outcome
    }

    fn step_indicator(&self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            for (index, (step, label)) in [(Step::Source, "Source"), (Step::Details, "Details"), (Step::Review, "Review")].into_iter().enumerate() {
                let current = self.step == step;
                let done = (step as u8) < (self.step as u8);
                let color = if current { theme::ACCENT } else if done { theme::GREEN } else { theme::FAINT };
                ui.label(RichText::new(format!("{}  {}", index + 1, label)).color(color).strong());
                if index < 2 {
                    ui.label(RichText::new("—").color(theme::BORDER));
                }
            }
        });
    }

    fn source_step(&mut self, ui: &mut Ui) -> WizardOutcome {
        ui.label(RichText::new("What do you want to run?").size(15.0).strong());
        ui.add_space(8.0);
        ui.columns(3, |columns| {
            let options = [
                (Source::Folder, "Project folder", "Detect Node, Python, Go, Rust, Java, .NET or a static site"),
                (Source::Command, "Command", "Any program, e.g. a server or a background worker"),
                (Source::Docker, "Docker image", "Run a container with zero-downtime image swaps"),
            ];
            for (column, (source, title, description)) in columns.iter_mut().zip(options) {
                if choice_card(column, self.source == source, title, description) {
                    self.source = source;
                }
            }
        });
        ui.add_space(14.0);
        footer(ui, |ui| {
            if theme::primary_button(ui, "Next", true).clicked() {
                self.step = Step::Details;
            }
            if theme::secondary_button(ui, "Cancel", true).clicked() {
                return WizardOutcome::Cancel;
            }
            WizardOutcome::None
        })
    }

    fn details_step(&mut self, ui: &mut Ui, projects: &[ProjectStatusDto], reserved: ReservedPorts, names_known: bool) -> WizardOutcome {
        match self.source {
            Source::Folder => self.folder_fields(ui),
            Source::Command => self.command_fields(ui),
            Source::Docker => self.docker_fields(ui),
        }
        ui.add_space(10.0);
        let checks = self.checks(projects, reserved, names_known, ui.ctx());
        checks_list(ui, &checks);
        let ready = checks.iter().all(|c| c.ok);
        ui.add_space(14.0);
        footer(ui, |ui| {
            if theme::primary_button(ui, "Next", ready).clicked() {
                self.step = Step::Review;
            }
            if theme::secondary_button(ui, "Back", true).clicked() {
                self.step = Step::Source;
            }
            WizardOutcome::None
        })
    }

    fn review_step(&mut self, ui: &mut Ui, projects: &[ProjectStatusDto], reserved: ReservedPorts, names_known: bool) -> WizardOutcome {
        let config = match self.build_config() {
            Ok(config) => config,
            Err(e) => {
                ui.colored_label(theme::RED, e);
                return WizardOutcome::None;
            }
        };
        ui.label(RichText::new("Review").size(15.0).strong());
        ui.add_space(6.0);
        theme::card(ui, |ui| {
            egui::Grid::new("review").num_columns(2).spacing([24.0, 8.0]).show(ui, |ui| {
                row(ui, "Name", &config.name);
                match &config.image {
                    Some(image) => {
                        row(ui, "Image", image);
                        let inner = config.container_port.map(|p| format!(":{}", p)).unwrap_or_else(|| "from the image (EXPOSE)".into());
                        row(ui, "Container port", &inner);
                    }
                    None => {
                        row(ui, "Command", config.cmd.as_deref().unwrap_or("—"));
                        row(ui, "Folder", &config.cwd);
                    }
                }
                let public = match config.port.filter(|_| config.proxy) {
                    Some(port) => format!("http://localhost:{}", port),
                    None => "none (background worker)".into(),
                };
                row(ui, "Public address", &public);
                let health = match config.health_check_type {
                    HealthCheckType::Http => format!("HTTP {}", config.health_check),
                    HealthCheckType::Tcp | HealthCheckType::Https => "port accepts connections".into(),
                    HealthCheckType::None => "none".into(),
                };
                row(ui, "Health check", &health);
            });
        });
        // Re-check: another project may have taken the port while the wizard was open.
        let stale: Vec<Check> = self.checks(projects, reserved, names_known, ui.ctx()).into_iter().filter(|c| !c.ok).collect();
        if !stale.is_empty() {
            ui.add_space(8.0);
            checks_list(ui, &stale);
        }
        if let Some(error) = &self.error {
            ui.add_space(8.0);
            error_box(ui, error);
        }
        ui.add_space(14.0);
        let ready = stale.is_empty() && !self.busy;
        footer(ui, |ui| {
            if self.busy {
                ui.spinner();
                ui.label(RichText::new(if config.image.is_some() { "Checking Docker and the image…" } else { "Adding…" }).color(theme::MUTED));
                return WizardOutcome::None;
            }
            if theme::primary_button(ui, "Add & start", ready).clicked() {
                return self.submit(config.clone(), true);
            }
            if theme::secondary_button(ui, "Add only", ready).clicked() {
                return self.submit(config.clone(), false);
            }
            if theme::secondary_button(ui, "Back", true).clicked() {
                self.error = None;
                self.step = Step::Details;
            }
            WizardOutcome::None
        })
    }

    fn submit(&mut self, config: ProjectConfig, start: bool) -> WizardOutcome {
        self.busy = true;
        self.error = None;
        WizardOutcome::Submit { config: Box::new(config), start }
    }

    fn folder_fields(&mut self, ui: &mut Ui) {
        theme::caption(ui, "Project folder");
        ui.horizontal(|ui| {
            ui.add(theme::input(&mut self.folder).hint_text(r"D:\projects\my-app").desired_width(400.0));
            if theme::secondary_button(ui, "Browse…", !self.picker.is_open()).clicked() {
                self.picker_target = Source::Folder;
                self.picker.open("Choose the project folder", self.folder.clone(), ui.ctx());
            }
        });
        self.refresh_detection(ui.ctx());
        if self.folder.trim().is_empty() {
            return;
        }
        if self.current_detection().is_none() {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Looking at the folder…").color(theme::MUTED).size(12.5));
            });
            return;
        }
        // Copied out so the fields below can be edited while the result is shown.
        let detected = self.current_detection().map(|result| match result {
            Ok(config) => Ok(config.runtime.clone().unwrap_or_else(|| "app".into())),
            Err(e) => Err(e.clone()),
        });
        match detected {
            Some(Ok(runtime)) => {
                ui.add_space(4.0);
                status_line(ui, true, &format!("Detected a {} project", runtime));
                ui.add_space(6.0);
                theme::caption(ui, "Start command");
                ui.add(theme::input(&mut self.command).desired_width(f32::INFINITY));
                ui.label(RichText::new("{port} is replaced by the internal port PYN assigns (also set as $PORT).").color(theme::FAINT).size(11.5));
                ui.add_space(4.0);
                self.name_and_port(ui);
                self.health_field(ui);
            }
            Some(Err(e)) => {
                ui.add_space(4.0);
                status_line(ui, false, &e);
                ui.label(RichText::new("Choose another folder, or go back and pick \"Command\".").color(theme::FAINT).size(12.0));
            }
            None => {}
        }
    }

    fn command_fields(&mut self, ui: &mut Ui) {
        theme::caption(ui, "Command");
        ui.add(theme::input(&mut self.command).hint_text("node server.js --port {port}").desired_width(f32::INFINITY));
        ui.label(RichText::new("{port} is replaced by the internal port PYN assigns (also set as $PORT).").color(theme::FAINT).size(11.5));
        ui.add_space(4.0);
        theme::caption(ui, "Working folder");
        ui.horizontal(|ui| {
            ui.add(theme::input(&mut self.cwd).hint_text(r"D:\projects\my-app").desired_width(400.0));
            if theme::secondary_button(ui, "Browse…", !self.picker.is_open()).clicked() {
                self.picker_target = Source::Command;
                self.picker.open("Choose the working folder", self.cwd.clone(), ui.ctx());
            }
        });
        ui.checkbox(&mut self.no_port, "Background worker (no public port, e.g. Celery or a queue consumer)");
        self.name_and_port(ui);
        if !self.no_port {
            self.health_field(ui);
        }
    }

    fn docker_fields(&mut self, ui: &mut Ui) {
        theme::caption(ui, "Image");
        let edit = ui.add(theme::input(&mut self.image).hint_text("myuser/api:v1").desired_width(f32::INFINITY));
        if edit.changed() && !self.name_touched {
            self.name = pyn_core::derive_name_from_image(self.image.trim());
        }
        ui.label(RichText::new("Pulled automatically if it isn't on this machine yet.").color(theme::FAINT).size(11.5));
        self.name_and_port(ui);
        theme::caption(ui, "Container port (optional)");
        ui.add(theme::input(&mut self.container_port).hint_text("read from the image's EXPOSE").desired_width(160.0));
        self.health_field(ui);
    }

    fn name_and_port(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                theme::caption(ui, "Name");
                if ui.add(theme::input(&mut self.name).hint_text("my-app").desired_width(250.0)).changed() {
                    self.name_touched = true;
                }
            });
            if !(self.source == Source::Command && self.no_port) {
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    theme::caption(ui, "Public port");
                    ui.add(theme::input(&mut self.port).hint_text("8080").desired_width(120.0));
                });
            }
        });
    }

    fn health_field(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        theme::caption(ui, "Health check path (optional)");
        ui.add(theme::input(&mut self.health_path).hint_text("/healthz — empty = the port only has to accept connections").desired_width(f32::INFINITY));
    }

    /// Applies a folder chosen in the dialog to the field it was opened for.
    fn take_picked_folder(&mut self, ctx: &egui::Context) {
        let Some(folder) = self.picker.take() else { return };
        let text = folder.display().to_string();
        match self.picker_target {
            Source::Command => {
                self.cwd = text;
                if self.name.is_empty() {
                    self.name = folder_name(&folder);
                }
            }
            _ => {
                self.folder = text;
                self.detector.start_now(self.folder.trim(), ctx);
            }
        }
    }

    /// Detects the project in the folder field once typing pauses, and fills the fields from a new result.
    fn refresh_detection(&mut self, ctx: &egui::Context) {
        let folder = self.folder.trim().to_string();
        if folder.is_empty() {
            self.detected = None;
            return;
        }
        if self.current_detection().is_some() {
            return;
        }
        let Some(result) = self.detector.get(&folder, ctx) else { return };
        if let Ok(config) = &result {
            self.name = config.name.clone();
            self.command = config.cmd.clone().unwrap_or_default();
            if let Some(port) = config.port {
                self.port = port.to_string();
            }
            if config.health_check_type == HealthCheckType::Http {
                self.health_path = config.health_check.clone();
            }
        }
        self.detected = Some((folder, result));
    }

    /// The detection result, only while it belongs to the folder currently in the field.
    fn current_detection(&self) -> Option<&Result<ProjectConfig, String>> {
        self.detected.as_ref().filter(|(folder, _)| folder == self.folder.trim()).map(|(_, result)| result)
    }

    fn checks(&mut self, projects: &[ProjectStatusDto], reserved: ReservedPorts, names_known: bool, ctx: &egui::Context) -> Vec<Check> {
        let mut checks = Vec::new();
        let name = self.name.trim().to_string();
        checks.push(match check_name(&name, projects, names_known) {
            Ok(()) => Check { ok: true, text: format!("Name '{}' is available", name) },
            Err(e) => Check { ok: false, text: e },
        });

        let needs_port = !(self.source == Source::Command && self.no_port);
        if needs_port {
            let probe = &mut self.port_probe;
            let mut is_free = |port: u16| *probe.entry(port).or_insert_with(|| PortAllocator::is_port_free(port));
            checks.push(match check_port(&self.port, projects, reserved, None, &mut is_free) {
                Ok(port) => Check { ok: true, text: format!("Port {} is free", port) },
                Err(e) => Check { ok: false, text: e },
            });
        }

        // WSL and network folders can't be run by the PYN Windows service: say so before anything is added.
        let folder = match self.source {
            Source::Folder => Some(self.folder.trim()),
            Source::Command => Some(self.cwd.trim()),
            Source::Docker => None,
        };
        let folder_problem = folder.filter(|_| cfg!(windows)).and_then(pyn_core::windows_folder_problem);
        if let Some(problem) = &folder_problem {
            checks.push(Check { ok: false, text: capitalize(problem) });
        }

        match self.source {
            Source::Folder => {
                if !matches!(self.current_detection(), Some(Ok(_))) {
                    checks.push(Check { ok: false, text: "Choose a folder PYN can run".into() });
                }
                if self.command.trim().is_empty() {
                    checks.push(Check { ok: false, text: "A start command is required".into() });
                }
            }
            Source::Command => {
                if self.command.trim().is_empty() {
                    checks.push(Check { ok: false, text: "Enter the command to run".into() });
                }
                let cwd = self.cwd.trim().to_string();
                // A WSL or network folder is already refused above; don't block on probing it.
                if folder_problem.is_none() {
                    let exists = if cwd.is_empty() { Some(false) } else { self.cwd_exists.get(&cwd, ctx) };
                    match exists {
                        Some(true) => {}
                        Some(false) => checks.push(Check { ok: false, text: "Choose an existing working folder".into() }),
                        None => checks.push(Check { ok: false, text: "Checking the working folder…".into() }),
                    }
                }
            }
            Source::Docker => {
                if self.image.trim().is_empty() {
                    checks.push(Check { ok: false, text: "Enter an image".into() });
                }
                if !self.container_port.trim().is_empty() && parse_port(&self.container_port).is_none() {
                    checks.push(Check { ok: false, text: "Container port must be a number from 1 to 65535".into() });
                }
            }
        }
        if !self.health_path.trim().is_empty() && !self.health_path.trim().starts_with('/') {
            checks.push(Check { ok: false, text: "The health check path must start with /".into() });
        }
        checks
    }

    /// The project as it will be saved. Only called once the checks pass.
    fn build_config(&self) -> Result<ProjectConfig, String> {
        let name = self.name.trim().to_string();
        let port = parse_port(&self.port);
        let mut config = match self.source {
            Source::Folder => {
                let Some(Ok(detected)) = self.current_detection() else { return Err("No folder detected".into()) };
                let mut config = detected.clone();
                config.name = name;
                config.cmd = Some(self.command.trim().to_string());
                config.port = port;
                config
            }
            Source::Command => {
                let mut config = ProjectConfig::for_runtime(name, self.cwd.trim().to_string(), port.unwrap_or(0), "native", Some(self.command.trim().to_string()));
                if self.no_port {
                    config.proxy = false;
                    config.port = None;
                    config.health_check_type = HealthCheckType::None;
                }
                config
            }
            Source::Docker => {
                let mut config = ProjectConfig::for_runtime(name, String::new(), port.unwrap_or(0), "docker", None);
                config.image = Some(self.image.trim().to_string());
                config.container_port = parse_port(&self.container_port);
                config
            }
        };
        if config.proxy {
            let path = self.health_path.trim();
            if path.is_empty() {
                config.health_check_type = HealthCheckType::Tcp;
            } else {
                config.health_check_type = HealthCheckType::Http;
                config.health_check = path.to_string();
            }
        }
        config.validate()?;
        Ok(config)
    }
}

pub(crate) fn parse_port(text: &str) -> Option<u16> {
    text.trim().parse::<u16>().ok().filter(|p| *p > 0)
}

/// Runs on a background thread: detection reads the folder.
fn detect_project(folder: &str) -> Result<ProjectConfig, String> {
    auto_detect_project_in_dir(Path::new(folder)).map_err(|e| format!("Nothing to run was detected in this folder ({})", e))
}

fn check_name(name: &str, projects: &[ProjectStatusDto], names_known: bool) -> Result<(), String> {
    if name.is_empty() {
        return Err("Enter a name".into());
    }
    if !is_valid_project_name(name) {
        return Err("Use only letters, digits, '_' and '-' (max 100)".into());
    }
    if !names_known {
        return Err("The daemon can't be reached, so the name can't be checked against existing projects".into());
    }
    // Names that differ only in case share one file on Windows.
    if let Some(existing) = projects.iter().find(|p| p.name.eq_ignore_ascii_case(name)) {
        return Err(format!("A project named '{}' already exists", existing.name));
    }
    Ok(())
}

/// The public port must be a number, not owned by the daemon, not used by another project (`own` is the
/// project being edited, whose current port is fine), and free on this machine.
pub(crate) fn check_port(
    text: &str,
    projects: &[ProjectStatusDto],
    reserved: ReservedPorts,
    own: Option<&str>,
    is_free: &mut impl FnMut(u16) -> bool,
) -> Result<u16, String> {
    let port = parse_port(text).ok_or("Enter a public port from 1 to 65535")?;
    reserved.check_public_port(port).map_err(|e| capitalize(&e))?;
    if let Some(owner) = projects.iter().find(|p| p.port == Some(port) && Some(p.name.as_str()) != own) {
        return Err(format!("Port {} is already used by project '{}'", port, owner.name));
    }
    if !is_free(port) {
        return Err(format!("Port {} is in use by another program on this machine", port));
    }
    Ok(port)
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn folder_name(path: &Path) -> String {
    let raw = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    raw.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect()
}

/// A large clickable option with a title and a description.
fn choice_card(ui: &mut Ui, selected: bool, title: &str, description: &str) -> bool {
    let (fill, stroke) = if selected {
        (theme::ACCENT.gamma_multiply(0.14), Stroke::new(1.5_f32, theme::ACCENT))
    } else {
        (theme::SURFACE_RAISED, Stroke::new(1.0_f32, theme::BORDER))
    };
    let response = egui::Frame::none()
        .fill(fill)
        .stroke(stroke)
        .rounding(Rounding::same(theme::RADIUS))
        .inner_margin(egui::Margin::same(12.0))
        .show(ui, |ui| {
            ui.set_min_height(92.0);
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().size(14.0).color(if selected { theme::TEXT } else { theme::MUTED }));
            ui.add_space(2.0);
            ui.label(RichText::new(description).size(12.0).color(theme::FAINT));
        })
        .response
        .interact(Sense::click());
    response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn checks_list(ui: &mut Ui, checks: &[Check]) {
    for check in checks {
        status_line(ui, check.ok, &check.text);
    }
}

fn status_line(ui: &mut Ui, ok: bool, text: &str) {
    ui.horizontal(|ui| {
        theme::dot(ui, if ok { theme::GREEN } else { theme::RED }, 4.0);
        ui.label(RichText::new(text).size(12.5).color(if ok { theme::MUTED } else { theme::TEXT }));
    });
}

fn error_box(ui: &mut Ui, text: &str) {
    egui::Frame::none()
        .fill(theme::RED.gamma_multiply(0.12))
        .stroke(Stroke::new(1.0_f32, theme::RED.gamma_multiply(0.5)))
        .rounding(Rounding::same(6.0))
        .inner_margin(egui::Margin::same(10.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(text).color(Color32::from_rgb(255, 180, 175)));
        });
}

fn row(ui: &mut Ui, label: &str, value: &str) {
    ui.label(RichText::new(label).color(theme::MUTED));
    ui.label(RichText::new(value).color(theme::TEXT));
    ui.end_row();
}

/// Buttons right-aligned at the bottom of a step; the first one added ends up rightmost.
fn footer(ui: &mut Ui, add_buttons: impl FnOnce(&mut Ui) -> WizardOutcome) -> WizardOutcome {
    ui.separator();
    theme::button_row(ui, add_buttons)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str, port: u16) -> ProjectStatusDto {
        ProjectStatusDto {
            name: name.into(),
            runtime: "native".into(),
            cwd: String::new(),
            port: Some(port),
            internal_port: None,
            pid: None,
            container_id: None,
            status: "STOPPED".into(),
            uptime_secs: None,
            memory_mb: None,
            health_endpoint: "/".into(),
            health_status: "Offline".into(),
            health_latency_ms: None,
            memory_alert: None,
            image: None,
        }
    }

    fn reserved() -> ReservedPorts {
        ReservedPorts { ipc_port: 46800, internal_start: 19000, internal_end: 19999 }
    }

    #[test]
    fn names_must_be_valid_and_unique() {
        let projects = [project("sms", 8001)];
        assert!(check_name("new-app", &projects, true).is_ok());
        assert!(check_name("", &projects, true).is_err());
        assert!(check_name("bad name", &projects, true).is_err());
        assert!(check_name("sms", &projects, true).unwrap_err().contains("already exists"));
        assert!(check_name("SMS", &projects, true).unwrap_err().contains("'sms'"), "case-insensitive");
    }

    #[test]
    fn names_are_not_accepted_while_the_project_list_is_unknown() {
        assert!(check_name("new-app", &[], false).unwrap_err().contains("can't be reached"));
    }

    #[test]
    fn ports_are_checked_in_order() {
        let projects = [project("sms", 8001)];
        let mut free = |_| true;
        assert_eq!(check_port("8080", &projects, reserved(), None, &mut free), Ok(8080));
        assert!(check_port("abc", &projects, reserved(), None, &mut free).is_err());
        assert!(check_port("0", &projects, reserved(), None, &mut free).is_err());
        assert!(check_port("46800", &projects, reserved(), None, &mut free).unwrap_err().contains("IPC"));
        assert!(check_port("19005", &projects, reserved(), None, &mut free).unwrap_err().contains("internal port range"));
        assert!(check_port("8001", &projects, reserved(), None, &mut free).unwrap_err().contains("'sms'"));
        assert_eq!(check_port("8001", &projects, reserved(), Some("sms"), &mut free), Ok(8001), "a project keeps its own port");
        let mut taken = |_| false;
        assert!(check_port("8080", &projects, reserved(), None, &mut taken).unwrap_err().contains("another program"));
    }

    #[test]
    fn worker_command_has_no_port_or_proxy() {
        let mut wizard = AddWizard::new();
        wizard.source = Source::Command;
        wizard.name = "worker".into();
        wizard.command = "celery -A app worker".into();
        wizard.cwd = std::env::temp_dir().display().to_string();
        wizard.no_port = true;
        let config = wizard.build_config().unwrap();
        assert!(!config.proxy);
        assert_eq!(config.port, None);
        assert_eq!(config.health_check_type, HealthCheckType::None);
    }

    #[test]
    fn docker_project_uses_http_health_when_a_path_is_given() {
        let mut wizard = AddWizard::new();
        wizard.source = Source::Docker;
        wizard.name = "api".into();
        wizard.port = "8090".into();
        wizard.image = "myuser/api:v1".into();
        wizard.health_path = "/healthz".into();
        let config = wizard.build_config().unwrap();
        assert_eq!(config.image.as_deref(), Some("myuser/api:v1"));
        assert_eq!(config.container_port, None, "read from the image later");
        assert_eq!(config.health_check_type, HealthCheckType::Http);
        assert_eq!(config.health_check, "/healthz");
    }

    #[test]
    fn a_cleared_or_changed_folder_drops_the_old_detection() {
        let mut wizard = AddWizard::new();
        wizard.folder = r"D:\a".into();
        let detected = ProjectConfig::for_runtime("a".into(), r"D:\a".into(), 3000, "node", Some("node .".into()));
        wizard.detected = Some((r"D:\a".into(), Ok(detected)));
        assert!(wizard.current_detection().is_some());
        wizard.folder = r"D:\b".into();
        assert!(wizard.current_detection().is_none(), "another folder");
        wizard.folder.clear();
        assert!(wizard.current_detection().is_none(), "empty field");
        wizard.name = "a".into();
        wizard.command = "node .".into();
        wizard.port = "3000".into();
        assert!(wizard.build_config().is_err(), "a stale detection can't be submitted");
    }

    #[test]
    fn folder_names_become_valid_project_names() {
        assert_eq!(folder_name(Path::new(r"D:\sms plugin")), "sms-plugin");
    }
}
