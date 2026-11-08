use egui::{Align, Color32, Layout, RichText, Vec2};
use pyn_core::{get_default_config_path, get_or_create_auth_token, ProjectConfig, PynConfig};
use pyn_ipc::ipc_call;
use pyn_process::ProjectStatusDto;
use serde_json::json;
use std::time::{Duration, Instant};

pub struct PynGuiApp {
    ipc_host: String,
    ipc_port: u16,
    auth_token: Option<String>,
    projects: Vec<ProjectStatusDto>,
    daemon_connected: bool,
    last_poll: Instant,
    active_health_modal: Option<ProjectStatusDto>,
    show_add_modal: bool,

    // Form fields
    form_name: String,
    form_port: String,
    form_cmd: String,
    form_cwd: String,
    form_health: String,
    form_is_docker: bool,
    form_error: Option<String>,
}

impl PynGuiApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let cfg_path = get_default_config_path();
        let cfg = PynConfig::load_from_file(cfg_path).unwrap_or_default();
        let token = get_or_create_auth_token().ok();

        let mut app = Self {
            ipc_host: cfg.ipc_host,
            ipc_port: cfg.ipc_port,
            auth_token: token,
            projects: Vec::new(),
            daemon_connected: false,
            last_poll: Instant::now() - Duration::from_secs(10), // poll immediately
            active_health_modal: None,
            show_add_modal: false,
            form_name: String::new(),
            form_port: "3000".to_string(),
            form_cmd: "node dist/index.js".to_string(),
            form_cwd: ".".to_string(),
            form_health: "/healthz".to_string(),
            form_is_docker: false,
            form_error: None,
        };

        app.poll_status();
        app
    }

    fn poll_status(&mut self) {
        match ipc_call(
            &self.ipc_host,
            self.ipc_port,
            "GET",
            "/status",
            self.auth_token.as_deref(),
            None,
            2,
        ) {
            Ok(val) => {
                self.daemon_connected = true;
                if let Some(arr) = val.get("projects").and_then(|p| p.as_array()) {
                    self.projects = arr
                        .iter()
                        .filter_map(|item| serde_json::from_value::<ProjectStatusDto>(item.clone()).ok())
                        .collect();
                }
            }
            Err(_) => {
                self.daemon_connected = false;
            }
        }
        self.last_poll = Instant::now();
    }

    fn trigger_action(&mut self, endpoint: &str, project_name: &str) {
        let body = json!({ "project": project_name });
        let _ = ipc_call(
            &self.ipc_host,
            self.ipc_port,
            "POST",
            endpoint,
            self.auth_token.as_deref(),
            Some(&body),
            15,
        );
        self.poll_status();
    }
}

impl eframe::App for PynGuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Auto-poll every 1.5s
        if self.last_poll.elapsed() > Duration::from_millis(1500) {
            self.poll_status();
        }

        // Apply dark theme aesthetics
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(13, 17, 23); // #0D1117 Obsidian
        visuals.window_fill = Color32::from_rgb(22, 27, 34); // #161B22
        visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(22, 27, 34);
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(33, 38, 45);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(48, 54, 61);
        ctx.set_visuals(visuals);

        // Header Panel
        egui::TopBottomPanel::top("top_panel")
            .frame(egui::Frame::none().fill(Color32::from_rgb(22, 27, 34)).inner_margin(12.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    // Logo symbol: Red dot accent + PYN
                    ui.label(RichText::new("●").color(Color32::from_rgb(230, 57, 70)).size(16.0));
                    ui.label(RichText::new("PYN").color(Color32::WHITE).size(18.0).strong());
                    ui.label(RichText::new("— Process You Need").color(Color32::from_rgb(139, 148, 158)).size(14.0));

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button(RichText::new("+ Add Project").color(Color32::WHITE).strong()).clicked() {
                            self.show_add_modal = true;
                        }

                        ui.add_space(16.0);

                        // Daemon Status Badge
                        if self.daemon_connected {
                            ui.label(RichText::new("● Daemon Active").color(Color32::from_rgb(46, 160, 67)).size(13.0));
                        } else {
                            ui.label(RichText::new("○ Daemon Offline").color(Color32::from_rgb(218, 54, 51)).size(13.0));
                        }
                    });
                });
            });

        // Main Table Area
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(Color32::from_rgb(13, 17, 23)).inner_margin(16.0))
            .show(ctx, |ui| {
                if self.projects.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(80.0);
                        ui.label(RichText::new("No projects configured").color(Color32::from_rgb(139, 148, 158)).size(16.0));
                        ui.add_space(8.0);
                        ui.label(RichText::new("Click '+ Add Project' or run 'pyn start' inside a project repository").color(Color32::from_rgb(110, 118, 129)).size(13.0));
                    });
                } else {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        render_project_table(ui, &mut self.projects, &mut self.active_health_modal, |endpoint, name| {
                            let body = json!({ "project": name });
                            let cfg_path = get_default_config_path();
                            let cfg = PynConfig::load_from_file(cfg_path).unwrap_or_default();
                            let token = get_or_create_auth_token().ok();
                            let _ = ipc_call(&cfg.ipc_host, cfg.ipc_port, "POST", endpoint, token.as_deref(), Some(&body), 15);
                        });
                    });
                }
            });

        // Health Modal
        if let Some(modal_proj) = self.active_health_modal.clone() {
            egui::Window::new(format!("Health Inspector: {}", modal_proj.name))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_width(360.0);
                    ui.add_space(8.0);

                    ui.label(RichText::new(format!("Target Endpoint: {}", modal_proj.health_endpoint)).strong());
                    ui.label(format!("Probe URL: http://127.0.0.1:{}{}", modal_proj.internal_port.unwrap_or(0), modal_proj.health_endpoint));
                    ui.label(format!("Status: {}", modal_proj.health_status));
                    if let Some(latency) = modal_proj.health_latency_ms {
                        ui.label(format!("Round-Trip Latency: {:.1} ms", latency));
                    }
                    ui.label(format!("Public Port: :{}", modal_proj.port.unwrap_or(0)));
                    ui.label(format!("Internal Port: :{}", modal_proj.internal_port.unwrap_or(0)));

                    ui.add_space(16.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            self.active_health_modal = None;
                        }
                    });
                });
        }

        // Add Project Modal
        if self.show_add_modal {
            egui::Window::new("Add New Project")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_width(400.0);

                    ui.label("Project Name:");
                    ui.text_edit_singleline(&mut self.form_name);

                    ui.add_space(6.0);
                    ui.label("Public Port:");
                    ui.text_edit_singleline(&mut self.form_port);

                    ui.add_space(6.0);
                    ui.checkbox(&mut self.form_is_docker, "Docker Container Stack");

                    ui.add_space(6.0);
                    if self.form_is_docker {
                        ui.label("Docker Image:");
                    } else {
                        ui.label("Execution Command:");
                    }
                    ui.text_edit_singleline(&mut self.form_cmd);

                    ui.add_space(6.0);
                    ui.label("Working Directory:");
                    ui.text_edit_singleline(&mut self.form_cwd);

                    ui.add_space(6.0);
                    ui.label("Health Check Path:");
                    ui.text_edit_singleline(&mut self.form_health);

                    if let Some(err) = &self.form_error {
                        ui.add_space(8.0);
                        ui.label(RichText::new(err).color(Color32::from_rgb(218, 54, 51)));
                    }

                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        if ui.button(RichText::new("Save & Start").strong()).clicked() {
                            let port_num = self.form_port.parse::<u16>().unwrap_or(3000);
                            let cfg = ProjectConfig {
                                name: self.form_name.clone(),
                                cwd: self.form_cwd.clone(),
                                cmd: if self.form_is_docker { None } else { Some(self.form_cmd.clone()) },
                                port: Some(port_num),
                                runtime: if self.form_is_docker { Some("docker".to_string()) } else { None },
                                graceful_restart: true,
                                restart_on_crash: true,
                                restart_backoff_seconds: 5,
                                restart_backoff_factor: 2.0,
                                max_restarts: 3,
                                health_check: self.form_health.clone(),
                                health_check_type: pyn_core::HealthCheckType::Http,
                                startup_timeout: 45,
                                drain_timeout: 10,
                                log_file: None,
                                env: std::collections::HashMap::new(),
                                env_file: None,
                                pre_start: None,
                                post_start: None,
                                max_log_mb: 20,
                                log_backups: 5,
                                kill_orphans_on_start: true,
                                max_memory_mb: None,
                                warning_threshold: 0.8,
                                restart_threshold: 0.9,
                                kill_threshold: 1.0,
                                image: if self.form_is_docker { Some(self.form_cmd.clone()) } else { None },
                                container_port: None,
                            };

                            let body = serde_json::to_value(&cfg).unwrap();
                            let res = ipc_call(
                                &self.ipc_host,
                                self.ipc_port,
                                "POST",
                                "/add_project",
                                self.auth_token.as_deref(),
                                Some(&body),
                                5,
                            );

                            match res {
                                Ok(_) => {
                                    let name = self.form_name.clone();
                                    self.trigger_action("/start", &name);
                                    self.show_add_modal = false;
                                    self.form_name.clear();
                                }
                                Err(e) => {
                                    self.form_error = Some(e);
                                }
                            }
                        }

                        if ui.button("Cancel").clicked() {
                            self.show_add_modal = false;
                            self.form_error = None;
                        }
                    });
                });
        }

        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

fn render_project_table<F>(
    ui: &mut egui::Ui,
    projects: &mut [ProjectStatusDto],
    active_health_modal: &mut Option<ProjectStatusDto>,
    mut action_caller: F,
) where
    F: FnMut(&str, &str),
{
    egui::Grid::new("project_table")
        .striped(true)
        .min_col_width(80.0)
        .spacing([14.0, 10.0])
        .show(ui, |ui| {
            // Table Header
            ui.label(RichText::new("PROJECT").strong().color(Color32::from_rgb(139, 148, 158)));
            ui.label(RichText::new("TYPE").strong().color(Color32::from_rgb(139, 148, 158)));
            ui.label(RichText::new("PUBLIC").strong().color(Color32::from_rgb(139, 148, 158)));
            ui.label(RichText::new("INTERNAL").strong().color(Color32::from_rgb(139, 148, 158)));
            ui.label(RichText::new("PID / CID").strong().color(Color32::from_rgb(139, 148, 158)));
            ui.label(RichText::new("STATUS").strong().color(Color32::from_rgb(139, 148, 158)));
            ui.label(RichText::new("HEALTH").strong().color(Color32::from_rgb(139, 148, 158)));
            ui.label(RichText::new("ACTIONS").strong().color(Color32::from_rgb(139, 148, 158)));
            ui.end_row();

            for proj in projects.iter() {
                let is_running = proj.status == "RUNNING";

                // Project name
                ui.label(RichText::new(&proj.name).strong().color(Color32::WHITE));

                // Type badge
                let type_color = if proj.runtime == "docker" {
                    Color32::from_rgb(56, 139, 253)
                } else {
                    Color32::from_rgb(139, 148, 158)
                };
                ui.label(RichText::new(&proj.runtime).color(type_color));

                // Public port
                ui.label(RichText::new(format!(":{}", proj.port.unwrap_or(0))).monospace());

                // Internal port
                if let Some(port) = proj.internal_port {
                    ui.label(RichText::new(format!(":{}", port)).monospace().color(Color32::from_rgb(88, 166, 255)));
                } else {
                    ui.label(RichText::new("—").color(Color32::from_rgb(72, 79, 88)));
                }

                // PID or Container ID
                if let Some(pid) = proj.pid {
                    ui.label(RichText::new(format!("{}", pid)).monospace());
                } else if let Some(cid) = &proj.container_id {
                    ui.label(RichText::new(cid).monospace());
                } else {
                    ui.label(RichText::new("—").color(Color32::from_rgb(72, 79, 88)));
                }

                // Status
                if is_running {
                    ui.label(RichText::new("RUNNING").color(Color32::from_rgb(46, 160, 67)).strong());
                } else {
                    ui.label(RichText::new("STOPPED").color(Color32::from_rgb(139, 148, 158)));
                }

                // Health Badge (Clickable)
                let health_btn = if is_running {
                    ui.button(RichText::new(&proj.health_status).color(Color32::from_rgb(46, 160, 67)).underline())
                } else {
                    ui.button(RichText::new("Offline").color(Color32::from_rgb(139, 148, 158)))
                };
                if health_btn.clicked() {
                    *active_health_modal = Some(proj.clone());
                }

                // Actions: Start (Disabled if running), Stop (Red, disabled if stopped), Restart (Blue, disabled if stopped)
                ui.horizontal(|ui| {
                    // Start Button (Green)
                    let start_enabled = !is_running;
                    let start_btn = egui::Button::new(RichText::new("▶ Start").color(if start_enabled { Color32::from_rgb(46, 160, 67) } else { Color32::from_rgb(72, 79, 88) }));
                    if ui.add_enabled(start_enabled, start_btn).clicked() {
                        action_caller("/start", &proj.name);
                    }

                    // Stop Button (Red)
                    let stop_enabled = is_running;
                    let stop_btn = egui::Button::new(RichText::new("■ Stop").color(if stop_enabled { Color32::from_rgb(218, 54, 51) } else { Color32::from_rgb(72, 79, 88) }));
                    if ui.add_enabled(stop_enabled, stop_btn).clicked() {
                        action_caller("/stop", &proj.name);
                    }

                    // Restart Button (Blue)
                    let restart_enabled = is_running;
                    let restart_btn = egui::Button::new(RichText::new("↻ Restart").color(if restart_enabled { Color32::from_rgb(88, 166, 255) } else { Color32::from_rgb(72, 79, 88) }));
                    if ui.add_enabled(restart_enabled, restart_btn).clicked() {
                        action_caller("/restart", &proj.name);
                    }
                });

                ui.end_row();
            }
        });
}
