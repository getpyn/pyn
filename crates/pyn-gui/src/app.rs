//! PYN Manager: projects on the left, the selected project's details on the right.
//! All daemon and disk work goes through `worker`; this file only draws and reacts to events.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use egui::{pos2, Align, Align2, FontId, Layout, Rect, RichText, Rounding, Sense, Stroke, Ui, Vec2};
use pyn_core::{get_default_config_path, PynConfig};
use pyn_process::ProjectStatusDto;

use crate::icons::{self, Icon};
use crate::project_settings::{ProjectSettingsDialog, ProjectSettingsOutcome};
use crate::service::{ServiceInfo, ServiceOp, ServiceState};
use crate::settings::{SettingsDialog, SettingsOutcome};
use crate::theme;
use crate::wizard::{AddWizard, WizardOutcome};
use crate::worker::{Action, AddResult, DaemonLink, Event, Verb, Worker};

const POLL_INTERVAL: Duration = Duration::from_millis(1500);
/// The system service's state is checked this often (a cheap local query).
const SERVICE_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Extra time on top of the daemon's own shutdown deadline before a stop is reported as still running.
const STOP_GRACE: Duration = Duration::from_secs(30);
/// The selected project's output is re-read this often while it runs.
const LOG_REFRESH: Duration = Duration::from_secs(3);
const TOAST_LIFETIME: Duration = Duration::from_secs(6);
/// Memory samples kept per project for the graph: one per poll, about three minutes.
const MEMORY_HISTORY: usize = 120;
const LIST_WIDTH: f32 = 290.0;
/// Uptime and toasts change without new data, so redraw at least this often.
const IDLE_REPAINT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Level {
    Ok,
    /// Done, but with a catch the user should read (e.g. saved while the daemon was offline).
    Warning,
    Error,
}

struct Toast {
    text: String,
    level: Level,
    shown_at: Instant,
}

/// The last output read that was asked for: which project, when, and whether it was running then.
struct LogRequest {
    project: String,
    at: Instant,
    running: bool,
}

struct LogView {
    project: String,
    text: Result<String, String>,
}

pub struct PynGuiApp {
    worker: Worker,
    config: PynConfig,
    link: DaemonLink,
    projects: Vec<ProjectStatusDto>,
    last_poll: Instant,
    selected: Option<String>,
    search: String,
    memory: HashMap<String, VecDeque<f32>>,
    log: Option<LogView>,
    log_requested: Option<LogRequest>,
    /// Projects with a start/stop/restart/remove in flight.
    busy: HashSet<String>,
    toasts: Vec<Toast>,
    wizard: Option<AddWizard>,
    confirm_remove: Option<String>,
    logo: egui::TextureHandle,
    /// The daemon's system service (Windows service / systemd unit).
    service: ServiceInfo,
    /// A start/stop/restart of the service is in progress.
    service_busy: bool,
    last_service_query: Instant,
    /// Stop or restart of the daemon waiting for confirmation.
    confirm_daemon: Option<ServiceOp>,
    settings: Option<SettingsDialog>,
    project_settings: Option<ProjectSettingsDialog>,
}

impl PynGuiApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);
        let config = PynConfig::load_from_file(get_default_config_path()).unwrap_or_default();
        let worker = Worker::start(&config, cc.egui_ctx.clone());
        worker.poll();
        worker.query_service();
        Self {
            worker,
            config,
            link: DaemonLink::Connecting,
            projects: Vec::new(),
            last_poll: Instant::now(),
            selected: None,
            search: String::new(),
            memory: HashMap::new(),
            log: None,
            log_requested: None,
            busy: HashSet::new(),
            toasts: Vec::new(),
            wizard: None,
            confirm_remove: None,
            logo: load_logo(&cc.egui_ctx),
            service: ServiceInfo { state: ServiceState::Unknown, auto_start: None },
            service_busy: false,
            last_service_query: Instant::now(),
            confirm_daemon: None,
            settings: None,
            project_settings: None,
        }
    }

    /// Start, stop and restart are confirmed first; the start-with-the-system toggle applies directly.
    fn request_service(&mut self, op: ServiceOp) {
        match op {
            ServiceOp::Start | ServiceOp::Stop | ServiceOp::Restart => self.confirm_daemon = Some(op),
            ServiceOp::SetAutoStart(_) => self.run_service(op),
        }
    }

    fn run_service(&mut self, op: ServiceOp) {
        self.service_busy = true;
        let stop_timeout = Duration::from_secs(self.config.shutdown_timeout) + STOP_GRACE;
        self.worker.send(Action::Service { op, stop_timeout });
    }

    /// A project now exists: close the wizard, select it, and report how its start went.
    fn project_added(&mut self, project: String, text: String, level: Level) {
        self.wizard = None;
        self.selected = Some(project);
        self.notify(text, level);
        self.poll_now();
    }

    fn open_settings(&mut self) {
        // Starts from the startup copy; the worker reads config.yaml again and the dialog takes it if untouched.
        self.settings = Some(SettingsDialog::new(&self.config));
        self.worker.send(Action::LoadConfig);
    }

    fn open_project_settings(&mut self, project: &str) {
        self.project_settings = Some(ProjectSettingsDialog::new(project.to_string()));
        self.worker.send(Action::LoadProjectInfo { project: project.to_string() });
    }

    fn poll_now(&mut self) {
        self.last_poll = Instant::now();
        self.worker.poll();
    }

    fn toast(&mut self, result: Result<String, String>) {
        match result {
            Ok(text) => self.notify(text, Level::Ok),
            Err(text) => self.notify(text, Level::Error),
        }
    }

    fn notify(&mut self, text: String, level: Level) {
        self.toasts.push(Toast { text, level, shown_at: Instant::now() });
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    fn project(&self, name: &str) -> Option<&ProjectStatusDto> {
        self.projects.iter().find(|p| p.name == name)
    }

    fn run(&mut self, verb: Verb, project: &str) {
        self.busy.insert(project.to_string());
        self.worker.send(Action::Lifecycle { verb, project: project.to_string() });
    }

    fn handle_events(&mut self) {
        while let Ok(event) = self.worker.events.try_recv() {
            match event {
                Event::Status { link, projects } => {
                    self.link = link;
                    for project in &projects {
                        if let Some(mb) = project.memory_mb {
                            let history = self.memory.entry(project.name.clone()).or_default();
                            history.push_back(mb as f32);
                            if history.len() > MEMORY_HISTORY {
                                history.pop_front();
                            }
                        }
                    }
                    self.memory.retain(|name, _| projects.iter().any(|p| &p.name == name));
                    self.projects = projects;
                    let selection_exists = self.selected.as_ref().is_some_and(|s| self.projects.iter().any(|p| &p.name == s));
                    if !selection_exists {
                        self.selected = self.projects.first().map(|p| p.name.clone());
                    }
                }
                Event::Done { project, result } => {
                    self.busy.remove(&project);
                    self.toast(result);
                    self.poll_now();
                }
                Event::Log { project, text } => {
                    // A slow read for a project that is no longer selected must not replace the current output.
                    if self.selected.as_deref() == Some(project.as_str()) {
                        self.log = Some(LogView { project, text });
                    }
                }
                Event::Added { project, result } => match result {
                    // The project exists in these cases: close the wizard and show the project.
                    AddResult::Added(message) => self.project_added(project, message, Level::Ok),
                    AddResult::NotStarted(error) => self.project_added(project, error, Level::Error),
                    AddResult::SavedOffline(message) => self.project_added(project, message, Level::Warning),
                    AddResult::Failed(error) => match self.wizard.as_mut() {
                        Some(wizard) => {
                            wizard.busy = false;
                            wizard.error = Some(error);
                        }
                        None => self.toast(Err(error)),
                    },
                },
                Event::Service(info) => self.service = info,
                Event::ServiceDone(result) => {
                    self.service_busy = false;
                    self.toast(result);
                    self.poll_now();
                }
                Event::ProjectInfo { project, result } => {
                    if let Some(dialog) = self.project_settings.as_mut().filter(|d| d.project == project) {
                        dialog.loaded(*result);
                    }
                }
                Event::ProjectSaved { project, result } => {
                    let dialog = self.project_settings.as_mut().filter(|d| d.project == project);
                    match (result, dialog) {
                        (Ok(message), _) => {
                            self.project_settings = None;
                            self.toast(Ok(message));
                            self.poll_now();
                        }
                        (Err(error), Some(dialog)) => {
                            dialog.busy = false;
                            dialog.error = Some(error);
                        }
                        (Err(error), None) => self.toast(Err(error)),
                    }
                }
                Event::GlobalSaved { restart, saved, result, config } => {
                    // Only a save with restart owns the service flag; a plain save must not clear another operation's.
                    if restart {
                        self.service_busy = false;
                    }
                    if let Some(dialog) = self.settings.as_mut() {
                        if saved {
                            dialog.saved();
                        }
                        dialog.busy = false;
                        dialog.error = result.as_ref().err().cloned();
                    }
                    if let Some(config) = config {
                        // What was just written (reserved ports, shutdown deadline).
                        self.config = *config;
                    }
                    self.toast(result);
                    self.poll_now();
                }
                Event::ConfigLoaded(result) => match *result {
                    Ok(config) => {
                        if let Some(dialog) = self.settings.as_mut() {
                            dialog.reload(&config);
                        }
                        self.config = config;
                    }
                    Err(error) => {
                        if let Some(dialog) = self.settings.as_mut() {
                            dialog.error = Some(error);
                        }
                    }
                },
                Event::DaemonLog { file, text } => {
                    if let Some(dialog) = self.settings.as_mut() {
                        dialog.daemon_log = Some(text);
                        dialog.daemon_log_file = file;
                    }
                }
                Event::CompletionDone(result) => {
                    if let Some(dialog) = self.settings.as_mut() {
                        dialog.completion_busy = false;
                        dialog.completion_output = Some(result);
                    }
                }
            }
        }
    }

    /// Reads the selected project's output when the selection changes, every few seconds while it runs, once more
    /// after it stops (so a crash's last lines appear), and when Refresh clears the request.
    fn refresh_log_if_due(&mut self) {
        let Some(name) = self.selected.clone() else { return };
        let running = self.project(&name).is_some_and(|p| p.status == "RUNNING");
        if log_read_due(self.log_requested.as_ref(), &name, running) {
            self.log_requested = Some(LogRequest { project: name.clone(), at: Instant::now(), running });
            self.worker.send(Action::LoadLog { project: name });
        }
    }

    fn header(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header")
            .exact_height(58.0)
            .frame(egui::Frame::none().fill(theme::SURFACE).inner_margin(egui::Margin::symmetric(18.0, 0.0)))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.add(egui::Image::new(&self.logo).fit_to_exact_size(Vec2::splat(26.0)).rounding(Rounding::same(6.0)));
                    ui.add_space(4.0);
                    ui.label(RichText::new("PYN").size(19.0).strong());
                    ui.label(RichText::new("Process You Need").size(13.0).color(theme::MUTED));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let online = self.link == DaemonLink::Online;
                        if theme::primary_button(ui, "+  Add project", online)
                            .on_disabled_hover_text("The daemon must be running to add projects")
                            .clicked()
                        {
                            self.wizard = Some(AddWizard::new());
                        }
                    });
                });
            });
    }

    fn project_list(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("projects")
            .exact_width(LIST_WIDTH)
            .resizable(false)
            .frame(egui::Frame::none().fill(theme::SURFACE).inner_margin(egui::Margin::same(12.0)))
            .show(ctx, |ui| {
                const FOOTER_HEIGHT: f32 = 48.0;
                ui.add(theme::input(&mut self.search).hint_text("Search projects").desired_width(f32::INFINITY));
                ui.add_space(6.0);
                let filter = self.search.trim().to_lowercase();
                let mut clicked = None;
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height((ui.available_height() - FOOTER_HEIGHT).max(40.0))
                    .show(ui, |ui| {
                        if self.link != DaemonLink::Online {
                            ui.add_space(8.0);
                            ui.label(RichText::new("Projects appear here while the daemon runs.").size(12.0).color(theme::FAINT));
                        }
                        for project in self.projects.iter().filter(|p| filter.is_empty() || p.name.to_lowercase().contains(&filter)) {
                            let selected = self.selected.as_deref() == Some(project.name.as_str());
                            if project_row(ui, project, selected, self.busy.contains(&project.name)).clicked() {
                                clicked = Some(project.name.clone());
                            }
                        }
                    });
                if clicked.is_some() {
                    self.selected = clicked;
                }
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    self.sidebar_footer(ui);
                    ui.separator();
                });
            });
    }

    /// Bottom of the sidebar: daemon status dot and counts on the left; restart, stop/start and settings on the right.
    fn sidebar_footer(&mut self, ui: &mut Ui) {
        let (color, status, pulse) = daemon_indicator(self.link, self.service.state);
        let focused = ui.input(|i| i.focused);
        let installed = !matches!(self.service.state, ServiceState::NotInstalled | ServiceState::Unknown);
        let steady = !self.service_busy && matches!(self.service.state, ServiceState::Running | ServiceState::Stopped);
        let running = self.service.state == ServiceState::Running;
        let why_disabled = if !installed {
            "No PYN service is installed on this machine"
        } else if self.service_busy {
            "Working…"
        } else {
            "Wait until the daemon has started or stopped"
        };

        ui.horizontal(|ui| {
            icons::status_dot(ui, color, pulse && focused).on_hover_text(status);
            // Short text only: the footer shares its row with three icons. The full sentence is the dot's tooltip.
            let summary = if self.link == DaemonLink::Online {
                let up = self.projects.iter().filter(|p| p.status == "RUNNING").count();
                project_summary(self.projects.len(), up)
            } else {
                footer_label(self.link, self.service.state).to_string()
            };
            ui.label(RichText::new(summary).size(12.0).color(theme::FAINT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::icon_button(ui, Icon::Gear, "Settings", true).clicked() {
                    self.open_settings();
                }
                if running {
                    let tip = if steady { "Stop the daemon" } else { why_disabled };
                    if icons::icon_button(ui, Icon::Stop, tip, steady).clicked() {
                        self.request_service(ServiceOp::Stop);
                    }
                } else {
                    let tip = if steady { "Start the daemon" } else { why_disabled };
                    if icons::icon_button(ui, Icon::Play, tip, steady).clicked() {
                        self.request_service(ServiceOp::Start);
                    }
                }
                let tip = if steady && running { "Restart the daemon" } else { why_disabled };
                if icons::icon_button(ui, Icon::Restart, tip, steady && running).clicked() {
                    self.request_service(ServiceOp::Restart);
                }
                if self.service_busy {
                    ui.spinner();
                }
            });
        });
    }

    fn details(&mut self, ui: &mut Ui) {
        let Some(project) = self.selected.as_deref().and_then(|name| self.project(name)).cloned() else {
            centered_message(ui, "Select a project", "Choose a project on the left to see its details.");
            return;
        };
        let name = project.name.clone();
        let busy = self.busy.contains(&name);
        let running = project.status == "RUNNING";
        let (state_color, state) = theme::project_state(&project.status, &project.health_status);

        ui.horizontal(|ui| {
            ui.label(RichText::new(&name).size(22.0).strong());
            ui.add_space(4.0);
            theme::pill(ui, state, state_color);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button(RichText::new("More").color(theme::TEXT), |ui| {
                    // Not while a start/stop/restart/remove runs: its result would clear the busy mark of the other.
                    let why = "Wait until the current operation has finished";
                    if ui.add_enabled(!busy, egui::Button::new("Settings…")).on_disabled_hover_text(why).clicked() {
                        self.open_project_settings(&name);
                        ui.close_menu();
                    }
                    if ui.add_enabled(!busy, egui::Button::new(RichText::new("Remove project…").color(theme::RED))).on_disabled_hover_text(why).clicked() {
                        self.confirm_remove = Some(name.clone());
                        ui.close_menu();
                    }
                });
                if running {
                    if theme::danger_button(ui, "Stop", !busy).clicked() {
                        self.run(Verb::Stop, &name);
                    }
                    if theme::secondary_button(ui, "Restart", !busy).clicked() {
                        self.run(Verb::Restart, &name);
                    }
                } else if theme::primary_button(ui, "Start", !busy).clicked() {
                    self.run(Verb::Start, &name);
                }
                if busy {
                    ui.spinner();
                }
            });
        });
        // Containers: the image says what runs (their working folder is meaningless). Others: the folder, in plain
        // form even if an older daemon reports `\\?\D:\...`.
        let origin = match (&project.image, project.cwd.is_empty()) {
            (Some(image), _) => format!("{}  ·  {}", project.runtime, image),
            (None, true) => project.runtime.clone(),
            (None, false) => format!("{}  ·  {}", project.runtime, pyn_core::simplify_path(std::path::Path::new(&project.cwd)).display()),
        };
        ui.label(RichText::new(origin).size(12.5).color(theme::FAINT));
        ui.add_space(12.0);

        if let Some(alert) = &project.memory_alert {
            banner(ui, theme::AMBER, alert);
            ui.add_space(10.0);
        }

        let history = self.memory.get(&name).cloned().unwrap_or_default();
        ui.columns(3, |columns| {
            stat_card(&mut columns[0], "PUBLIC ADDRESS", |ui| match project.port {
                Some(port) => {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("localhost:{}", port)).size(17.0).strong());
                        if running && theme::small_button(ui, "Open").on_hover_text("Open in your browser").clicked() {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(format!("http://localhost:{}", port)));
                        }
                    });
                }
                None => {
                    ui.label(RichText::new("No public port").size(17.0).color(theme::MUTED));
                }
            });
            stat_card(&mut columns[1], "MEMORY", |ui| {
                let text = project.memory_mb.filter(|_| running).map(|mb| format!("{:.1} MB", mb)).unwrap_or_else(|| "—".into());
                ui.label(RichText::new(text).size(17.0).strong());
                sparkline(ui, &history, if project.memory_alert.is_some() { theme::AMBER } else { theme::ACCENT });
            });
            stat_card(&mut columns[2], "HEALTH", |ui| {
                ui.label(RichText::new(&project.health_status).size(17.0).strong().color(if running { state_color } else { theme::MUTED }));
                if let Some(latency) = project.health_latency_ms {
                    ui.label(RichText::new(format!("{:.1} ms · {}", latency, project.health_endpoint)).size(12.0).color(theme::FAINT));
                }
            });
        });
        ui.add_space(4.0);
        ui.columns(3, |columns| {
            stat_card(&mut columns[0], "UPTIME", |ui| {
                let text = project.uptime_secs.map(theme::format_uptime).unwrap_or_else(|| "—".into());
                ui.label(RichText::new(text).size(17.0).strong());
            });
            stat_card(&mut columns[1], "INTERNAL PORT", |ui| {
                let text = project.internal_port.map(|p| format!(":{}", p)).unwrap_or_else(|| "—".into());
                ui.label(RichText::new(text).size(17.0).strong().monospace());
            });
            stat_card(&mut columns[2], if project.container_id.is_some() { "CONTAINER" } else { "PROCESS ID" }, |ui| {
                let text = project.pid.map(|p| p.to_string()).or_else(|| project.container_id.clone()).unwrap_or_else(|| "—".into());
                ui.label(RichText::new(text).size(17.0).strong().monospace());
            });
        });
        ui.add_space(10.0);
        self.output_card(ui, &name);
    }

    fn output_card(&mut self, ui: &mut Ui, name: &str) {
        let mut refresh = false;
        theme::card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Output").strong());
                ui.label(RichText::new("last 300 lines").size(12.0).color(theme::FAINT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    refresh = theme::small_button(ui, "Refresh").clicked();
                });
            });
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .id_source(("output", name.to_string()))
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .max_height(ui.available_height().max(120.0))
                .show(ui, |ui| match self.log.as_ref().filter(|l| l.project == name).map(|l| &l.text) {
                    Some(Ok(text)) if !text.trim().is_empty() => {
                        ui.label(RichText::new(text).monospace().size(12.0).color(theme::MUTED));
                    }
                    Some(Ok(_)) => {
                        ui.label(RichText::new("No output yet.").color(theme::FAINT));
                    }
                    Some(Err(e)) => {
                        ui.label(RichText::new(e).color(theme::RED));
                    }
                    None => {
                        ui.spinner();
                    }
                });
        });
        if refresh {
            self.log_requested = None;
        }
    }

    fn empty_state(&mut self, ui: &mut Ui) {
        match self.link {
            DaemonLink::Connecting => {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() / 2.0 - 20.0);
                    ui.spinner();
                    ui.label(RichText::new("Connecting to the PYN daemon…").color(theme::MUTED));
                });
            }
            DaemonLink::Offline => match self.service.state {
                ServiceState::Stopped => {
                    let start = centered_action(ui, "The PYN daemon is stopped", "Your apps start again when it starts.", Some("Start daemon"));
                    if start && !self.service_busy {
                        self.run_service(ServiceOp::Start);
                    }
                }
                ServiceState::Starting | ServiceState::Running => {
                    ui.vertical_centered(|ui| {
                        ui.add_space(ui.available_height() / 2.0 - 20.0);
                        ui.spinner();
                        ui.label(RichText::new("The PYN daemon is starting…").color(theme::MUTED));
                    });
                }
                _ => {
                    if centered_action(
                        ui,
                        "The PYN daemon is not running",
                        "No PYN service is installed here. Run 'pyn daemon' in a terminal, or install PYN with its installer / systemd unit.",
                        Some("Try again"),
                    ) {
                        self.poll_now();
                    }
                }
            },
            DaemonLink::AccessDenied => {
                let hint = if cfg!(windows) {
                    "If PYN was just installed, sign out of Windows and sign in again once. Otherwise an administrator can add your account to the \"PYN Operators\" group, or you can open PYN Manager as administrator."
                } else {
                    "Run PYN Manager with sudo, or ask an administrator to add your user to the 'pyn' group."
                };
                let button = cfg!(windows).then_some("Open as administrator");
                if centered_action(ui, "Your account doesn't have access to PYN yet", hint, button) {
                    match crate::service::relaunch_elevated() {
                        Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                        Err(e) => self.toast(Err(e)),
                    }
                }
            }
            DaemonLink::Online => {
                if centered_action(ui, "No projects yet", "Add a project folder, a command or a Docker image, and PYN keeps it running.", Some("+  Add your first project")) {
                    self.wizard = Some(AddWizard::new());
                }
            }
        }
    }

    fn remove_dialog(&mut self, ctx: &egui::Context) {
        let Some(name) = self.confirm_remove.clone() else { return };
        let message = Confirmation {
            title: "Remove project".into(),
            body: format!("'{}' will be stopped and removed from PYN.", name),
            note: "Its PYN configuration is deleted. Your project files are not changed.".into(),
            action: "Remove project",
            danger: true,
        };
        match confirm_dialog(ctx, &message) {
            Some(true) => {
                self.busy.insert(name.clone());
                self.worker.send(Action::Remove { project: name });
                self.confirm_remove = None;
            }
            Some(false) => self.confirm_remove = None,
            None => {}
        }
    }

    fn add_dialog(&mut self, ctx: &egui::Context) {
        let Some(wizard) = self.wizard.as_mut() else { return };
        dim_background(ctx);
        let names_known = self.link == DaemonLink::Online;
        match wizard.show(ctx, &self.projects, self.config.reserved_ports(), names_known) {
            WizardOutcome::None => {}
            WizardOutcome::Cancel => self.wizard = None,
            WizardOutcome::Submit { config, start } => self.worker.send(Action::Add { config, start }),
        }
    }

    fn settings_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.settings.as_mut() else { return };
        dim_background(ctx);
        let projects_known = self.link == DaemonLink::Online;
        match dialog.show(ctx, self.service, self.service_busy, &self.projects, projects_known) {
            SettingsOutcome::None => {}
            SettingsOutcome::Close => self.settings = None,
            SettingsOutcome::Save { settings, original, restart } => {
                if restart {
                    self.service_busy = true;
                }
                let stop_timeout = Duration::from_secs(self.config.shutdown_timeout) + STOP_GRACE;
                self.worker.send(Action::SaveGlobal { settings, original, restart, stop_timeout });
            }
            SettingsOutcome::Service(op) => self.request_service(op),
            SettingsOutcome::LoadDaemonLog => self.worker.send(Action::LoadDaemonLog),
            SettingsOutcome::InstallCompletion => self.worker.send(Action::InstallCompletion),
        }
    }

    fn project_settings_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.project_settings.as_mut() else { return };
        dim_background(ctx);
        match dialog.show(ctx, &self.projects, self.config.reserved_ports()) {
            ProjectSettingsOutcome::None => {}
            ProjectSettingsOutcome::Close => self.project_settings = None,
            ProjectSettingsOutcome::Save { config, restart } => self.worker.send(Action::SaveProject { config, restart }),
        }
    }

    /// Confirmation before starting, stopping or restarting the daemon.
    fn daemon_confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(op) = self.confirm_daemon else { return };
        let Some(message) = daemon_confirmation(op) else {
            self.confirm_daemon = None;
            return;
        };
        match confirm_dialog(ctx, &message) {
            Some(true) => {
                self.run_service(op);
                self.confirm_daemon = None;
            }
            Some(false) => self.confirm_daemon = None,
            None => {}
        }
    }

    fn toasts(&self, ctx: &egui::Context) {
        if self.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::new("toasts"))
            .order(egui::Order::Foreground)
            .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-16.0, -16.0))
            .show(ctx, |ui| {
                for toast in &self.toasts {
                    let color = match toast.level {
                        Level::Ok => theme::GREEN,
                        Level::Warning => theme::AMBER,
                        Level::Error => theme::RED,
                    };
                    egui::Frame::none()
                        .fill(theme::SURFACE_RAISED)
                        .stroke(Stroke::new(1.0_f32, color.gamma_multiply(0.7)))
                        .rounding(Rounding::same(theme::RADIUS))
                        .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_max_width(380.0);
                            ui.horizontal(|ui| {
                                theme::dot(ui, color, 4.0);
                                ui.label(RichText::new(&toast.text).size(13.0));
                            });
                        });
                    ui.add_space(6.0);
                }
            });
    }
}

impl eframe::App for PynGuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events();
        if self.last_poll.elapsed() >= POLL_INTERVAL {
            self.poll_now();
        }
        self.refresh_log_if_due();
        self.toasts.retain(|t| t.shown_at.elapsed() < TOAST_LIFETIME);

        if self.last_service_query.elapsed() >= SERVICE_POLL_INTERVAL {
            self.last_service_query = Instant::now();
            self.worker.query_service();
        }

        self.header(ctx);
        // Always shown: its footer holds the daemon controls, which matter most when the daemon is stopped.
        self.project_list(ctx);
        let show_details = self.link == DaemonLink::Online && !self.projects.is_empty();
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(theme::BG).inner_margin(egui::Margin::same(20.0)))
            .show(ctx, |ui| {
                if show_details {
                    self.details(ui);
                } else {
                    self.empty_state(ui);
                }
            });

        self.add_dialog(ctx);
        self.remove_dialog(ctx);
        self.settings_dialog(ctx);
        self.project_settings_dialog(ctx);
        self.daemon_confirm_dialog(ctx);
        self.toasts(ctx);
        ctx.request_repaint_after(IDLE_REPAINT);
    }
}

/// Whether the selected project's output should be read now. `last` is the previous request (None after Refresh).
fn log_read_due(last: Option<&LogRequest>, selected: &str, running: bool) -> bool {
    match last {
        None => true,
        Some(last) if last.project != selected => true,
        // It stopped (or crashed) since the last read: read once more for its final lines.
        Some(last) if last.running && !running => true,
        Some(last) => running && last.at.elapsed() >= LOG_REFRESH,
    }
}

/// Short footer text while the daemon is not usable (the full explanation is the dot's tooltip).
fn footer_label(link: DaemonLink, service: ServiceState) -> &'static str {
    match (link, service) {
        (DaemonLink::AccessDenied, _) => "No access",
        (_, ServiceState::Starting) | (_, ServiceState::Running) => "Starting…",
        (_, ServiceState::Stopping) => "Stopping…",
        (DaemonLink::Connecting, _) => "Connecting…",
        _ => "Daemon stopped",
    }
}

/// "1 project · 1 running", "3 projects · 2 running".
fn project_summary(total: usize, running: usize) -> String {
    format!("{} {} · {} running", total, if total == 1 { "project" } else { "projects" }, running)
}

/// Text of a confirmation dialog.
struct Confirmation {
    title: String,
    /// What will happen.
    body: String,
    /// Consequences or advice, shown smaller.
    note: String,
    /// Label of the confirm button.
    action: &'static str,
    /// Red confirm button for actions that stop things.
    danger: bool,
}

/// Wording for start / stop / restart of the daemon: a short question, and a caution for what it affects.
fn daemon_confirmation(op: ServiceOp) -> Option<Confirmation> {
    let message = match op {
        ServiceOp::Start => Confirmation {
            title: "Start".into(),
            body: "Do you want to start the daemon?".into(),
            note: "Projects that were running before will start again.".into(),
            action: "Start",
            danger: false,
        },
        ServiceOp::Stop => Confirmation {
            title: "Stop".into(),
            body: "Do you want to stop the daemon?".into(),
            note: "This will stop all running projects.".into(),
            action: "Stop",
            danger: true,
        },
        ServiceOp::Restart => Confirmation {
            title: "Restart".into(),
            body: "Do you want to restart the daemon?".into(),
            note: "This will stop and start all running projects.".into(),
            action: "Restart",
            danger: true,
        },
        ServiceOp::SetAutoStart(_) => return None,
    };
    Some(message)
}

/// A confirmation dialog: title, explanation, Cancel and the confirm button. ✕ and Esc cancel.
/// Returns `Some(true)` when confirmed, `Some(false)` when cancelled, `None` while still open.
fn confirm_dialog(ctx: &egui::Context, message: &Confirmation) -> Option<bool> {
    dim_background(ctx);
    let mut choice = None;
    egui::Window::new(&message.title)
        .title_bar(false)
        .frame(theme::dialog_frame(ctx))
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(420.0);
            if theme::dialog_header(ui, &message.title, false) {
                choice = Some(false);
            }
            ui.label(RichText::new(&message.body).size(14.0));
            ui.add_space(4.0);
            if message.danger {
                // Painted dot rather than a warning glyph, which the built-in fonts may lack.
                ui.horizontal(|ui| {
                    theme::dot(ui, theme::AMBER, 4.0);
                    ui.label(RichText::new("Caution:").size(12.5).strong().color(theme::AMBER));
                    ui.label(RichText::new(&message.note).size(12.5).color(theme::AMBER));
                });
            } else {
                ui.label(RichText::new(&message.note).size(12.5).color(theme::MUTED));
            }
            ui.add_space(14.0);
            theme::button_row(ui, |ui| {
                let confirm = if message.danger {
                    theme::danger_button(ui, message.action, true)
                } else {
                    theme::primary_button(ui, message.action, true)
                };
                if confirm.clicked() {
                    choice = Some(true);
                }
                if theme::secondary_button(ui, "Cancel", true).clicked() {
                    choice = Some(false);
                }
            });
        });
    choice
}

/// Colour, tooltip and pulse of the daemon dot, from what the IPC link and the service manager report.
fn daemon_indicator(link: DaemonLink, service: ServiceState) -> (egui::Color32, &'static str, bool) {
    match (link, service) {
        (DaemonLink::Online, _) => (theme::GREEN, "Daemon running", true),
        (DaemonLink::AccessDenied, _) => (theme::AMBER, "Daemon running, but this account has no access to it", false),
        (_, ServiceState::Starting) => (theme::AMBER, "Daemon starting…", false),
        (_, ServiceState::Stopping) => (theme::AMBER, "Daemon stopping…", false),
        // The service runs but doesn't answer yet: it is still loading its projects.
        (_, ServiceState::Running) => (theme::AMBER, "Daemon starting…", false),
        (DaemonLink::Connecting, _) => (theme::MUTED, "Connecting…", false),
        (_, ServiceState::NotInstalled) => (theme::RED, "Daemon stopped (no PYN service installed)", false),
        _ => (theme::RED, "Daemon stopped", false),
    }
}

/// One project in the list: status dot, name, public port, and a second line with type and memory.
fn project_row(ui: &mut Ui, project: &ProjectStatusDto, selected: bool, busy: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 54.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if selected || response.hovered() {
            let fill = if selected { theme::SURFACE_RAISED } else { theme::SURFACE_RAISED.gamma_multiply(0.55) };
            painter.rect_filled(rect, Rounding::same(6.0), fill);
        }
        if selected {
            painter.rect_filled(Rect::from_min_size(rect.min, Vec2::new(3.0, rect.height())), Rounding::same(2.0), theme::ACCENT);
        }
        let (color, state) = theme::project_state(&project.status, &project.health_status);
        let top = rect.top() + 19.0;
        let bottom = rect.top() + 38.0;
        painter.circle_filled(pos2(rect.left() + 16.0, top), 4.5, color);
        painter.text(pos2(rect.left() + 28.0, top), Align2::LEFT_CENTER, truncate(&project.name, 24), FontId::proportional(14.5), theme::TEXT);
        if let Some(port) = project.port {
            painter.text(pos2(rect.right() - 12.0, top), Align2::RIGHT_CENTER, format!(":{}", port), FontId::monospace(12.5), theme::MUTED);
        }
        let detail = match project.memory_mb.filter(|_| project.status == "RUNNING") {
            Some(mb) => format!("{}  ·  {:.0} MB", project.runtime, mb),
            None => format!("{}  ·  {}", project.runtime, state.to_lowercase()),
        };
        painter.text(pos2(rect.left() + 28.0, bottom), Align2::LEFT_CENTER, detail, FontId::proportional(12.0), theme::FAINT);
        if busy {
            painter.text(pos2(rect.right() - 12.0, bottom), Align2::RIGHT_CENTER, "working…", FontId::proportional(11.5), theme::ACCENT);
        } else if project.memory_alert.is_some() {
            painter.circle_filled(pos2(rect.right() - 16.0, bottom), 3.5, theme::AMBER);
        }
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn stat_card(ui: &mut Ui, title: &str, add_value: impl FnOnce(&mut Ui)) {
    theme::card(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.set_min_height(62.0);
        ui.label(RichText::new(title).size(11.0).color(theme::FAINT).strong());
        ui.add_space(2.0);
        add_value(ui);
    });
}

/// Memory over the last few minutes as a small line.
fn sparkline(ui: &mut Ui, values: &VecDeque<f32>, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::hover());
    if values.len() < 2 {
        return;
    }
    let (min, max) = values.iter().fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
    let (low, span) = sparkline_range(min, max);
    let step = rect.width() / (MEMORY_HISTORY - 1) as f32;
    let start = rect.right() - step * (values.len() - 1) as f32;
    let points: Vec<egui::Pos2> = values
        .iter()
        .enumerate()
        .map(|(i, v)| pos2(start + step * i as f32, rect.bottom() - (v - low) / span * rect.height()))
        .collect();
    // Light area under the line: one thin quad per segment, so the shape never has to be convex.
    let fill = color.gamma_multiply(0.12);
    for pair in points.windows(2) {
        let quad = vec![pair[0], pair[1], pos2(pair[1].x, rect.bottom()), pos2(pair[0].x, rect.bottom())];
        ui.painter().add(egui::Shape::convex_polygon(quad, fill, Stroke::NONE));
    }
    ui.painter().add(egui::Shape::line(points, Stroke::new(1.5_f32, color)));
}

/// Vertical range of the memory graph: at least max(5 MB, 10 % of the value), centred on the data, so a few MB
/// of normal noise stay a nearly flat line instead of filling the whole height.
fn sparkline_range(min: f32, max: f32) -> (f32, f32) {
    let span = (max - min).max(5.0).max(max * 0.10);
    let low = (min + max) / 2.0 - span / 2.0;
    (low, span)
}

fn banner(ui: &mut Ui, color: egui::Color32, text: &str) {
    egui::Frame::none()
        .fill(color.gamma_multiply(0.12))
        .stroke(Stroke::new(1.0_f32, color.gamma_multiply(0.5)))
        .rounding(Rounding::same(theme::RADIUS))
        .inner_margin(egui::Margin::symmetric(12.0, 8.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::dot(ui, color, 4.0);
                ui.label(RichText::new(text).color(color));
            });
        });
}

fn centered_message(ui: &mut Ui, title: &str, hint: &str) {
    centered_action(ui, title, hint, None);
}

/// A centred title, explanation and optional button; returns whether the button was clicked.
fn centered_action(ui: &mut Ui, title: &str, hint: &str, button: Option<&str>) -> bool {
    let mut clicked = false;
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() / 2.0 - 70.0).max(20.0));
        ui.label(RichText::new(title).size(18.0).strong());
        ui.add_space(6.0);
        ui.set_max_width(460.0);
        ui.label(RichText::new(hint).color(theme::MUTED));
        if let Some(text) = button {
            ui.add_space(14.0);
            clicked = theme::primary_button(ui, text, true).clicked();
        }
    });
    clicked
}

/// Darkens and blocks the window behind a dialog.
fn dim_background(ctx: &egui::Context) {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new("modal_backdrop"))
        .order(egui::Order::PanelResizeLine)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            ui.allocate_rect(screen, Sense::click_and_drag());
            ui.painter().rect_filled(screen, Rounding::ZERO, egui::Color32::from_black_alpha(150));
        });
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max_chars - 1).collect::<String>())
    }
}

/// The logo on a white tile, so it stays visible on the dark header.
fn load_logo(ctx: &egui::Context) -> egui::TextureHandle {
    let image = image::load_from_memory(include_bytes!("../../../assets/logo.png"))
        .map(|img| {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            let pixels: Vec<u8> = rgba
                .pixels()
                .flat_map(|p| {
                    let a = p[3] as f32 / 255.0;
                    let over_white = |c: u8| (c as f32 * a + 255.0 * (1.0 - a)) as u8;
                    [over_white(p[0]), over_white(p[1]), over_white(p[2]), 255]
                })
                .collect();
            egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &pixels)
        })
        .unwrap_or_else(|_| egui::ColorImage::example());
    ctx.load_texture("pyn_logo", image, egui::TextureOptions::LINEAR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_dot_reflects_link_and_service() {
        assert_eq!(daemon_indicator(DaemonLink::Online, ServiceState::Running), (theme::GREEN, "Daemon running", true));
        assert_eq!(daemon_indicator(DaemonLink::Offline, ServiceState::Stopped).0, theme::RED);
        assert_eq!(daemon_indicator(DaemonLink::Offline, ServiceState::Stopping).1, "Daemon stopping…");
        assert_eq!(daemon_indicator(DaemonLink::Offline, ServiceState::Running).1, "Daemon starting…", "service up, IPC not yet");
        assert_eq!(daemon_indicator(DaemonLink::AccessDenied, ServiceState::Running).0, theme::AMBER);
        assert!(!daemon_indicator(DaemonLink::Offline, ServiceState::Stopped).2, "only a running daemon pulses");
    }

    #[test]
    fn daemon_messages_are_short_questions_with_a_caution() {
        let restart = daemon_confirmation(ServiceOp::Restart).unwrap();
        assert_eq!((restart.title.as_str(), restart.body.as_str()), ("Restart", "Do you want to restart the daemon?"));
        assert_eq!(restart.note, "This will stop and start all running projects.");
        let stop = daemon_confirmation(ServiceOp::Stop).unwrap();
        assert_eq!((stop.title.as_str(), stop.body.as_str()), ("Stop", "Do you want to stop the daemon?"));
        assert_eq!(stop.note, "This will stop all running projects.");
        assert!(stop.danger && restart.danger, "stop and restart show the caution");
        assert!(!daemon_confirmation(ServiceOp::Start).unwrap().danger, "starting is not destructive");
        assert!(daemon_confirmation(ServiceOp::SetAutoStart(true)).is_none());
    }

    #[test]
    fn footer_labels_stay_short() {
        assert_eq!(footer_label(DaemonLink::AccessDenied, ServiceState::Running), "No access");
        assert_eq!(footer_label(DaemonLink::Offline, ServiceState::Stopped), "Daemon stopped");
        assert_eq!(footer_label(DaemonLink::Offline, ServiceState::Starting), "Starting…");
        for link in [DaemonLink::Connecting, DaemonLink::Offline, DaemonLink::AccessDenied] {
            for state in [ServiceState::Unknown, ServiceState::NotInstalled, ServiceState::Stopped, ServiceState::Starting, ServiceState::Running, ServiceState::Stopping] {
                assert!(footer_label(link, state).chars().count() <= 16, "fits beside the footer icons");
            }
        }
    }

    #[test]
    fn project_count_uses_singular_for_one() {
        assert_eq!(project_summary(1, 1), "1 project · 1 running");
        assert_eq!(project_summary(3, 2), "3 projects · 2 running");
        assert_eq!(project_summary(0, 0), "0 projects · 0 running");
    }

    #[test]
    fn memory_graph_keeps_small_noise_flat() {
        let (low, span) = sparkline_range(176.0, 176.4);
        assert!(span >= 17.6, "at least 10 % of 176 MB");
        assert!(low < 176.0 && low + span > 176.4, "data sits inside the range");
        let (_, wide) = sparkline_range(100.0, 400.0);
        assert_eq!(wide, 300.0, "real growth uses the real range");
    }

    #[test]
    fn output_is_read_again_after_a_stop_and_on_refresh() {
        let request = |project: &str, running: bool, age: Duration| LogRequest {
            project: project.into(),
            at: Instant::now().checked_sub(age).unwrap_or_else(Instant::now),
            running,
        };
        assert!(log_read_due(None, "api", false), "Refresh clears the request");
        assert!(log_read_due(Some(&request("web", false, Duration::ZERO)), "api", false), "another project selected");
        assert!(log_read_due(Some(&request("api", true, Duration::ZERO)), "api", false), "it stopped since the last read");
        assert!(!log_read_due(Some(&request("api", false, Duration::from_secs(60))), "api", false), "stopped output doesn't change");
        assert!(!log_read_due(Some(&request("api", true, Duration::ZERO)), "api", true), "too soon");
        assert!(log_read_due(Some(&request("api", true, LOG_REFRESH)), "api", true), "running: every few seconds");
    }

    #[test]
    fn long_names_are_shortened_for_the_list() {
        assert_eq!(truncate("sms", 24), "sms");
        assert_eq!(truncate("a-very-long-project-name-that-overflows", 10).chars().count(), 10);
    }
}
