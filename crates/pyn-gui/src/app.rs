use egui::{Align, Color32, Layout, RichText, Vec2};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use pyn_core::{get_default_config_path, get_or_create_auth_token, ProjectConfig, PynConfig};
use pyn_ipc::ipc_call;
use pyn_process::ProjectStatusDto;
use serde_json::json;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

enum GuiAction {
    Trigger { endpoint: String, project: String },
    PollStatus,
    AddAndStart { config: Box<ProjectConfig> },
}

enum GuiEvent {
    StatusUpdate {
        connected: bool,
        projects: Vec<ProjectStatusDto>,
    },
    AddSuccess,
    AddError(String),
}

enum GuiAction {
    Trigger { endpoint: String, project: String },
    PollStatus,
    AddAndStart { config: Box<ProjectConfig> },
}

enum GuiEvent {
    StatusUpdate {
        connected: bool,
        projects: Vec<ProjectStatusDto>,
    },
    AddSuccess,
    AddError(String),
}

pub struct PynGuiApp {
    action_tx: Sender<GuiAction>,
    event_rx: Receiver<GuiEvent>,
    action_tx: Sender<GuiAction>,
    event_rx: Receiver<GuiEvent>,
    projects: Vec<ProjectStatusDto>,
    daemon_connected: bool,
    last_poll: Instant,
    /// Set while a status poll is queued or running, so polls never pile up when the daemon is slow.
    poll_in_flight: Arc<AtomicBool>,
    active_health_modal: Option<ProjectStatusDto>,
    active_logs_modal: Option<(String, String)>,
    show_add_modal: bool,
    logo_texture: egui::TextureHandle,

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
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let cfg_path = get_default_config_path();
        let cfg = PynConfig::load_from_file(cfg_path).unwrap_or_default();
        let token = get_or_create_auth_token().ok();

        // Load logo with white background for maximum contrast in header
        let logo_raw = include_bytes!("../../../assets/logo.png");
        let logo_texture = if let Ok(img) = image::load_from_memory(logo_raw) {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            let mut white_pixels = Vec::with_capacity((w * h * 4) as usize);
            for p in rgba.pixels() {
                let a = p[3] as f32 / 255.0;
                let r = ((p[0] as f32 * a) + (255.0 * (1.0 - a))) as u8;
                let g = ((p[1] as f32 * a) + (255.0 * (1.0 - a))) as u8;
                let b = ((p[2] as f32 * a) + (255.0 * (1.0 - a))) as u8;
                white_pixels.extend_from_slice(&[r, g, b, 255]);
            }
            let color_image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &white_pixels);
            cc.egui_ctx.load_texture("pyn_logo_white", color_image, Default::default())
        } else {
            cc.egui_ctx.load_texture("pyn_logo_white", egui::ColorImage::example(), Default::default())
        };

        let (action_tx, action_rx) = std::sync::mpsc::channel::<GuiAction>();
        let poll_in_flight = Arc::new(AtomicBool::new(false));
        let worker_in_flight = Arc::clone(&poll_in_flight);
        let (event_tx, event_rx) = std::sync::mpsc::channel::<GuiEvent>();

        let bg_host = cfg.ipc_host;
        let bg_port = cfg.ipc_port;
        let bg_token = token;

        // Dedicated background worker: prevents any network or IPC delays from stalling egui frame rendering
        std::thread::spawn(move || {
            while let Ok(action) = action_rx.recv() {
                match action {
                    GuiAction::PollStatus => {
                        let res = ipc_call(&bg_host, bg_port, "GET", "/status", bg_token.as_deref(), None, 2);
                        let (connected, projects) = match res {
                            Ok(val) => {
                                let projs = val
                                    .get("projects")
                                    .and_then(|p| p.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|item| serde_json::from_value::<ProjectStatusDto>(item.clone()).ok())
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                (true, projs)
                            }
                            Err(_) => (false, Vec::new()),
                        };
                        let _ = event_tx.send(GuiEvent::StatusUpdate { connected, projects });
                        worker_in_flight.store(false, Ordering::SeqCst);
                    }
                    GuiAction::Trigger { endpoint, project } => {
                        let body = json!({ "project": project });
                        let _ = ipc_call(&bg_host, bg_port, "POST", &endpoint, bg_token.as_deref(), Some(&body), 15);
                        // Refresh status immediately after action
                        if let Ok(val) = ipc_call(&bg_host, bg_port, "GET", "/status", bg_token.as_deref(), None, 2) {
                            let projs = val
                                .get("projects")
                                .and_then(|p| p.as_array())
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|item| serde_json::from_value::<ProjectStatusDto>(item.clone()).ok())
                                        .collect()
                                })
                                .unwrap_or_default();
                            let _ = event_tx.send(GuiEvent::StatusUpdate { connected: true, projects: projs });
                        }
                    }
                    GuiAction::AddAndStart { config } => {
                        let name = config.name.clone();
                        let body = serde_json::to_value(&config).unwrap_or(serde_json::Value::Null);
                        match ipc_call(&bg_host, bg_port, "POST", "/add_project", bg_token.as_deref(), Some(&body), 5) {
                            Ok(_) => {
                                let start_body = json!({ "project": name });
                                let _ = ipc_call(&bg_host, bg_port, "POST", "/start", bg_token.as_deref(), Some(&start_body), 15);
                                let _ = event_tx.send(GuiEvent::AddSuccess);
                                if let Ok(val) = ipc_call(&bg_host, bg_port, "GET", "/status", bg_token.as_deref(), None, 2) {
                                    let projs = val
                                        .get("projects")
                                        .and_then(|p| p.as_array())
                                        .map(|arr| {
                                            arr.iter()
                                                .filter_map(|item| serde_json::from_value::<ProjectStatusDto>(item.clone()).ok())
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let _ = event_tx.send(GuiEvent::StatusUpdate { connected: true, projects: projs });
                                }
                            }
                            Err(e) => {
                                let _ = event_tx.send(GuiEvent::AddError(e));
                            }
                        }
                    }
                }
            }
        });

        let mut app = Self {
            action_tx,
            event_rx,
            projects: Vec::new(),
            daemon_connected: false,
            last_poll: Instant::now() - Duration::from_secs(10), // poll immediately
            poll_in_flight,
            active_health_modal: None,
            active_logs_modal: None,
            show_add_modal: false,
            logo_texture,
            form_name: String::new(),
            form_port: "3000".to_string(),
            form_cmd: "node dist/index.js".to_string(),
            form_cwd: ".".to_string(),
            form_health: "/healthz".to_string(),
            form_is_docker: false,
            form_error: None,
        };

        let _ = app.action_tx.send(GuiAction::PollStatus);
        app
    }

    fn poll_status(&mut self) {
        self.last_poll = Instant::now();
        if self.poll_in_flight.swap(true, Ordering::SeqCst) {
            return; // previous poll still running
        }
        if self.action_tx.send(GuiAction::PollStatus).is_err() {
            self.poll_in_flight.store(false, Ordering::SeqCst);
        }
    }
}

fn paint_status_dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(radius * 2.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

impl eframe::App for PynGuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Drain incoming background events (non-blocking)
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                GuiEvent::StatusUpdate { connected, projects } => {
                    self.daemon_connected = connected;
                    self.projects = projects;
                }
                GuiEvent::AddSuccess => {
                    self.show_add_modal = false;
                    self.form_name.clear();
                    self.form_error = None;
                }
                GuiEvent::AddError(err) => {
                    self.form_error = Some(err);
                }
            }
        }

        // Drain incoming background events (non-blocking)
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                GuiEvent::StatusUpdate { connected, projects } => {
                    self.daemon_connected = connected;
                    self.projects = projects;
                }
                GuiEvent::AddSuccess => {
                    self.show_add_modal = false;
                    self.form_name.clear();
                    self.form_error = None;
                }
                GuiEvent::AddError(err) => {
                    self.form_error = Some(err);
                }
            }
        }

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
                    // Custom logo icon with white background (replaces the previous red dot)
                    ui.image((self.logo_texture.id(), Vec2::new(22.0, 20.0)));
                    ui.add_space(6.0);
                    ui.label(RichText::new("PYN").color(Color32::WHITE).size(18.0).strong());
                    ui.label(RichText::new("— Process You Need").color(Color32::from_rgb(139, 148, 158)).size(14.0));

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button(RichText::new("+ Add Project").color(Color32::WHITE).strong()).clicked() {
                            self.show_add_modal = true;
                        }

                        ui.add_space(16.0);

                        // Daemon Status Badge (clean vector dot, no tofu square)
                        ui.horizontal(|ui| {
                            let (dot_color, label_text, label_color) = if self.daemon_connected {
                                (Color32::from_rgb(46, 160, 67), "Daemon Active", Color32::from_rgb(46, 160, 67))
                            } else {
                                (Color32::from_rgb(218, 54, 51), "Daemon Offline", Color32::from_rgb(218, 54, 51))
                            };
                            paint_status_dot(ui, dot_color, 4.0);
                            ui.add_space(4.0);
                            ui.label(RichText::new(label_text).color(label_color).size(13.0));
                        });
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
                    let action_tx = self.action_tx.clone();
                    let action_tx = self.action_tx.clone();
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        render_project_table(
                            ui,
                            &mut self.projects,
                            &mut self.active_health_modal,
                            &mut self.active_logs_modal,
                            |endpoint, name| {
                                let _ = action_tx.send(GuiAction::Trigger {
                                    endpoint: endpoint.to_string(),
                                    project: name.to_string(),
                                });
                                let _ = action_tx.send(GuiAction::Trigger {
                                    endpoint: endpoint.to_string(),
                                    project: name.to_string(),
                                });
                            },
                        );
                    });
                }
            });

        // Health Modal
        // Health Modal
        if let Some(modal_proj) = self.active_health_modal.clone() {
            egui::Window::new("Health Inspector")
                .collapsible(false)
                .resizable(false)
                .frame(
                    egui::Frame::window(&ctx.style())
                        .fill(Color32::from_rgb(22, 27, 34))
                        .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(48, 54, 61)))
                        .rounding(8.0)
                        .inner_margin(16.0),
                )
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_width(380.0);

                    // Header row: Project Name + Status Pill
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&modal_proj.name).size(16.0).strong().color(Color32::WHITE));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let is_ok = modal_proj.health_status.contains("200") || modal_proj.health_status.contains("OK");
                            let (badge_bg, badge_fg, text) = if is_ok {
                                (Color32::from_rgb(26, 79, 42), Color32::from_rgb(63, 185, 80), format!("● {}", modal_proj.health_status))
                            } else {
                                (Color32::from_rgb(73, 23, 23), Color32::from_rgb(248, 81, 73), format!("● {}", modal_proj.health_status))
                            };
                            egui::Frame::none()
                                .fill(badge_bg)
                                .rounding(4.0)
                                .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(text).size(11.0).strong().color(badge_fg));
                                });
                        });
                    });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Metric key-value grid
                    egui::Grid::new("health_details_grid")
                        .spacing([12.0, 10.0])
                        .min_col_width(110.0)
                        .show(ui, |ui| {
                            ui.label(RichText::new("Probe URL").color(Color32::from_rgb(139, 148, 158)));
                            let probe_url = format!("http://127.0.0.1:{}{}", modal_proj.internal_port.unwrap_or(0), modal_proj.health_endpoint);
                            ui.label(RichText::new(probe_url).monospace().color(Color32::from_rgb(88, 166, 255)));
                            ui.end_row();

                            ui.label(RichText::new("Latency").color(Color32::from_rgb(139, 148, 158)));
                            if let Some(latency) = modal_proj.health_latency_ms {
                                ui.label(RichText::new(format!("{:.1} ms", latency)).monospace().color(Color32::from_rgb(46, 160, 67)).strong());
                            } else {
                                ui.label(RichText::new("—").color(Color32::from_rgb(110, 118, 129)));
                            }
                            ui.end_row();

                            ui.label(RichText::new("Public Port").color(Color32::from_rgb(139, 148, 158)));
                            ui.label(RichText::new(format!(":{}", modal_proj.port.unwrap_or(0))).monospace().color(Color32::WHITE));
                            ui.end_row();

                            ui.label(RichText::new("Internal Port").color(Color32::from_rgb(139, 148, 158)));
                            ui.label(RichText::new(format!(":{}", modal_proj.internal_port.unwrap_or(0))).monospace().color(Color32::from_rgb(88, 166, 255)));
                            ui.end_row();

                            ui.label(RichText::new("Memory").color(Color32::from_rgb(139, 148, 158)));
                            if let Some(mem) = modal_proj.memory_mb {
                                ui.label(RichText::new(format!("{:.1} MB", mem)).monospace().color(Color32::WHITE));
                            } else {
                                ui.label(RichText::new("—").color(Color32::from_rgb(110, 118, 129)));
                            }
                            ui.end_row();

                            ui.label(RichText::new("Process ID").color(Color32::from_rgb(139, 148, 158)));
                            let pid_str = modal_proj.pid.map(|p| p.to_string()).or(modal_proj.container_id).unwrap_or_else(|| "—".to_string());
                            ui.label(RichText::new(pid_str).monospace().color(Color32::WHITE));
                            ui.end_row();
                        });

                    ui.add_space(16.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button(RichText::new("Close").color(Color32::from_rgb(201, 209, 217))).clicked() {
                            self.active_health_modal = None;
                        }
                    });
                });
        }

        // Logs Modal
        if let Some((proj_name, content)) = self.active_logs_modal.as_ref() {
            let mut close = false;
            let mut refresh = false;
            egui::Window::new(format!("Logs: {}", proj_name))
                .collapsible(false)
                .resizable(true)
                .default_width(620.0)
                .default_height(400.0)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui.button("Refresh").clicked() {
                            refresh = true;
                        }
                        if ui.button("Close").clicked() {
                            close = true;
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                        let mut text = content.as_str();
                        ui.add(
                            egui::TextEdit::multiline(&mut text)
                                .font(egui::TextStyle::Monospace)
                                .interactive(false)
                                .desired_width(f32::INFINITY)
                        );
                    });
                });
            let refreshed = refresh.then(|| load_log_tail(proj_name));

            if close {
                self.active_logs_modal = None;
            } else if let Some(new_c) = refreshed {
                if let Some(modal) = self.active_logs_modal.as_mut() {
                    modal.1 = new_c;
                }
            }
        }

        // Add Project Modal
        if self.show_add_modal {
            egui::Window::new("Add Project")
                .collapsible(false)
                .resizable(false)
                .frame(
                    egui::Frame::window(&ctx.style())
                        .fill(Color32::from_rgb(22, 27, 34))
                        .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(48, 54, 61)))
                        .rounding(8.0)
                        .inner_margin(18.0),
                )
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_width(420.0);

                    ui.label(RichText::new("Register New Project").size(16.0).strong().color(Color32::WHITE));
                    ui.label(RichText::new("Add a process or container to PYN daemon").size(12.0).color(Color32::from_rgb(139, 148, 158)));
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Row 1: Project Name & Public Port
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new("Project Name").color(Color32::from_rgb(139, 148, 158)).size(12.0));
                            ui.add(egui::TextEdit::singleline(&mut self.form_name).hint_text("e.g. backend-api").desired_width(260.0));
                        });
                        ui.add_space(8.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new("Public Port").color(Color32::from_rgb(139, 148, 158)).size(12.0));
                            ui.add(egui::TextEdit::singleline(&mut self.form_port).hint_text("3000").desired_width(120.0));
                        });
                    });

                    ui.add_space(12.0);

                    // Row 2: Runtime Segmented Selector
                    ui.label(RichText::new("Runtime Environment").color(Color32::from_rgb(139, 148, 158)).size(12.0));
                    ui.horizontal(|ui| {
                        if ui.selectable_label(!self.form_is_docker, "Native Process").clicked() {
                            self.form_is_docker = false;
                        }
                        if ui.selectable_label(self.form_is_docker, "Docker Container").clicked() {
                            self.form_is_docker = true;
                        }
                    });

                    ui.add_space(12.0);

                    // Row 3: Command or Docker Image
                    if self.form_is_docker {
                        ui.label(RichText::new("Docker Image").color(Color32::from_rgb(139, 148, 158)).size(12.0));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.form_cmd)
                                .font(egui::TextStyle::Monospace)
                                .hint_text("e.g. nginx:alpine")
                                .desired_width(f32::INFINITY),
                        );
                    } else {
                        ui.label(RichText::new("Execution Command").color(Color32::from_rgb(139, 148, 158)).size(12.0));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.form_cmd)
                                .font(egui::TextStyle::Monospace)
                                .hint_text("e.g. node dist/index.js")
                                .desired_width(f32::INFINITY),
                        );
                        ui.add_space(8.0);
                        ui.label(RichText::new("Working Directory").color(Color32::from_rgb(139, 148, 158)).size(12.0));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.form_cwd)
                                .font(egui::TextStyle::Monospace)
                                .hint_text(".")
                                .desired_width(f32::INFINITY),
                        );
                    }

                    ui.add_space(12.0);

                    // Row 4: Health Check Path
                    ui.label(RichText::new("Health Check Endpoint").color(Color32::from_rgb(139, 148, 158)).size(12.0));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.form_health)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("/healthz")
                            .desired_width(f32::INFINITY),
                    );

                    if let Some(err) = &self.form_error {
                        ui.add_space(10.0);
                        egui::Frame::none()
                            .fill(Color32::from_rgb(73, 23, 23))
                            .rounding(4.0)
                            .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                            .show(ui, |ui| {
                                ui.label(RichText::new(format!("Error: {}", err)).color(Color32::from_rgb(248, 81, 73)).size(12.0));
                            });
                    }

                    ui.add_space(16.0);
                    ui.separator();
                    ui.add_space(12.0);

                    // Action buttons
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let save_btn = egui::Button::new(
                                RichText::new("Save & Start").strong().color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(46, 160, 67))
                            .min_size(Vec2::new(100.0, 28.0));

                            if ui.add(save_btn).clicked() {
                                let name = self.form_name.trim().to_string();
                                if !pyn_core::is_valid_project_name(&name) {
                                    self.form_error = Some("Project name must be alphanumeric, underscores, or hyphens (1-100 chars, no path characters)".to_string());
                                } else {
                                    let port_num = self.form_port.parse::<u16>().unwrap_or(3000);
                                    let cfg = ProjectConfig {
                                        name,
                                        cwd: self.form_cwd.clone(),
                                        cmd: if self.form_is_docker { None } else { Some(self.form_cmd.clone()) },
                                        port: Some(port_num),
                                        runtime: if self.form_is_docker { Some("docker".to_string()) } else { None },
                                        health_check: self.form_health.clone(),
                                        health_check_type: pyn_core::HealthCheckType::Http,
                                        startup_timeout: 45,
                                        drain_timeout: 10,
                                        image: if self.form_is_docker { Some(self.form_cmd.clone()) } else { None },
                                        ..ProjectConfig::default()
                                    };

                                    let _ = self.action_tx.send(GuiAction::AddAndStart { config: Box::new(cfg) });
                                }
                            }

                            if ui.button(RichText::new("Cancel").color(Color32::from_rgb(139, 148, 158))).clicked() {
                                self.show_add_modal = false;
                                self.form_error = None;
                            }
                        });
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
    active_logs_modal: &mut Option<(String, String)>,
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
            ui.label(RichText::new("MEM").strong().color(Color32::from_rgb(139, 148, 158)));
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

                // Memory
                if let Some(mem) = proj.memory_mb {
                    ui.label(RichText::new(format!("{:.1} MB", mem)).monospace());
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

                    // Logs Button (Inspect stdout/stderr)
                    let log_btn = egui::Button::new(RichText::new("Logs").color(Color32::from_rgb(201, 209, 217)));
                    if ui.add(log_btn).clicked() {
                        *active_logs_modal = Some((proj.name.clone(), load_log_tail(&proj.name)));
                    }
                });

                ui.end_row();
            }
        });
}

/// Last lines of a project's log (never the whole file, which can be large).
fn load_log_tail(project: &str) -> String {
    const LINES: usize = 2000;
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    match pyn_core::tail_lines(&pyn_core::get_project_log_path(project), LINES, MAX_BYTES) {
        Ok(text) if !text.is_empty() => text,
        Ok(_) => "No logs recorded yet.".to_string(),
        Err(_) => "No logs recorded yet.".to_string(),
    }
}
