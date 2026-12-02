//! Everything that talks to the daemon or touches disk runs here, never on the UI thread.
//! One thread polls the status (one poll at a time); lifecycle calls, adds, removals and log reads each get
//! their own short-lived thread, because they can take minutes (hooks, health checks, drains, image pulls).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;

use std::time::Duration;

use pyn_core::{get_default_config_path, get_or_create_auth_token, ProjectConfig, PynConfig};
use pyn_ipc::{ipc_call, is_daemon_rejection, register_project, stored_project_path, unregister_project, update_project, RegisterError};
use pyn_process::{ProjectInfoDto, ProjectStatusDto};
use serde_json::json;

use crate::project_settings::LoadedProject;
use crate::service::{self, ServiceInfo, ServiceOp};
use crate::settings::{self, GlobalSettings};

/// start / stop / restart may wait for hooks (up to 600s), health checks and drains.
const LIFECYCLE_TIMEOUT_SECS: u64 = 900;
const LOG_LINES: usize = 300;
const LOG_MAX_BYTES: u64 = 512 * 1024;

/// What the GUI knows about the daemon. "Access denied" is kept apart from "offline": the daemon runs
/// fine, but this process may not read its token (not started as Administrator / root).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum DaemonLink {
    Connecting,
    Online,
    Offline,
    AccessDenied,
}

pub enum Action {
    PollStatus,
    QueryService,
    Lifecycle { verb: Verb, project: String },
    Remove { project: String },
    LoadLog { project: String },
    Add { config: Box<ProjectConfig>, start: bool },
    /// Start/stop/restart the daemon's system service; `stop_timeout` bounds the drain of a stop.
    Service { op: ServiceOp, stop_timeout: Duration },
    LoadProjectInfo { project: String },
    SaveProject { config: Box<ProjectConfig>, restart: bool },
    /// `original` is what the dialog started from: only keys that differ from it are written.
    SaveGlobal { settings: GlobalSettings, original: GlobalSettings, restart: bool, stop_timeout: Duration },
    /// Reads `config.yaml` again (the settings dialog starts from what is on disk now).
    LoadConfig,
    LoadDaemonLog,
    InstallCompletion,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Verb {
    Start,
    Stop,
    Restart,
}

impl Verb {
    fn endpoint(self) -> &'static str {
        match self {
            Self::Start => "/start",
            Self::Stop => "/stop",
            Self::Restart => "/restart",
        }
    }

    pub fn past_tense(self) -> &'static str {
        match self {
            Self::Start => "started",
            Self::Stop => "stopped",
            Self::Restart => "restarted",
        }
    }
}

/// Outcome of the add wizard's request. "Added but not started" is its own case: the project exists now, so the
/// wizard must close instead of offering to add it again.
pub enum AddResult {
    /// Added (and started, if that was asked for).
    Added(String),
    /// Added, but the start failed.
    NotStarted(String),
    /// Saved and registered, but the daemon could not be reached: it loads the project when it starts.
    SavedOffline(String),
    /// Nothing was added.
    Failed(String),
}

pub enum Event {
    Status { link: DaemonLink, projects: Vec<ProjectStatusDto> },
    /// A user action finished; `Err` carries the daemon's message.
    Done { project: String, result: Result<String, String> },
    Log { project: String, text: Result<String, String> },
    /// The add wizard's request finished.
    Added { project: String, result: AddResult },
    Service(ServiceInfo),
    ServiceDone(Result<String, String>),
    /// Boxed: a full project configuration is much larger than the other events.
    ProjectInfo { project: String, result: Box<Result<LoadedProject, String>> },
    ProjectSaved { project: String, result: Result<String, String> },
    /// `saved`: config.yaml was written (even if the restart that followed failed). `config` is the file as read
    /// back afterwards.
    GlobalSaved { restart: bool, saved: bool, result: Result<String, String>, config: Option<Box<PynConfig>> },
    ConfigLoaded(Box<Result<PynConfig, String>>),
    DaemonLog { file: Option<String>, text: Result<String, String> },
    CompletionDone(Result<String, String>),
}

#[derive(Clone)]
struct Daemon {
    host: String,
    port: u16,
    token: Option<String>,
    /// The token exists but this process may not read it.
    token_denied: bool,
}

pub struct Worker {
    actions: Sender<Action>,
    pub events: Receiver<Event>,
    poll_in_flight: Arc<AtomicBool>,
    service_in_flight: Arc<AtomicBool>,
}

impl Worker {
    pub fn start(config: &PynConfig, repaint: egui::Context) -> Self {
        let (token, token_denied) = match get_or_create_auth_token() {
            Ok(token) => (Some(token), false),
            Err(e) => (None, e.kind() == std::io::ErrorKind::PermissionDenied),
        };
        let daemon = Daemon { host: config.ipc_host.clone(), port: config.ipc_port, token, token_denied };
        let (actions, action_rx) = std::sync::mpsc::channel::<Action>();
        let (event_tx, events) = std::sync::mpsc::channel::<Event>();
        let poll_in_flight = Arc::new(AtomicBool::new(false));
        let service_in_flight = Arc::new(AtomicBool::new(false));
        let flags = InFlight { poll: Arc::clone(&poll_in_flight), service: Arc::clone(&service_in_flight) };

        std::thread::spawn(move || run(daemon, action_rx, event_tx, flags, repaint));
        Self { actions, events, poll_in_flight, service_in_flight }
    }

    /// Queues a service-state query unless one is already queued or running.
    pub fn query_service(&self) {
        if self.service_in_flight.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.actions.send(Action::QueryService).is_err() {
            self.service_in_flight.store(false, Ordering::SeqCst);
        }
    }

    /// Queues a status poll unless one is already queued or running.
    pub fn poll(&self) {
        if self.poll_in_flight.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.actions.send(Action::PollStatus).is_err() {
            self.poll_in_flight.store(false, Ordering::SeqCst);
        }
    }

    pub fn send(&self, action: Action) {
        // The worker thread only ends when the GUI is closing; a lost action then doesn't matter.
        let _ = self.actions.send(action);
    }
}

/// Guards that keep periodic queries from piling up.
struct InFlight {
    poll: Arc<AtomicBool>,
    service: Arc<AtomicBool>,
}

fn run(daemon: Daemon, actions: Receiver<Action>, events: Sender<Event>, in_flight: InFlight, repaint: egui::Context) {
    let emit = move |events: &Sender<Event>, repaint: &egui::Context, event: Event| {
        let _ = events.send(event);
        repaint.request_repaint();
    };

    while let Ok(action) = actions.recv() {
        match action {
            Action::PollStatus => {
                let event = match fetch_status(&daemon) {
                    Ok(projects) => Event::Status { link: DaemonLink::Online, projects },
                    Err(link) => Event::Status { link, projects: Vec::new() },
                };
                emit(&events, &repaint, event);
                in_flight.poll.store(false, Ordering::SeqCst);
            }
            Action::QueryService => {
                // A Service Control Manager / systemctl query is quick; it stays on this thread.
                emit(&events, &repaint, Event::Service(service::query()));
                in_flight.service.store(false, Ordering::SeqCst);
            }
            Action::Service { op, stop_timeout } => {
                let (events, repaint) = (events.clone(), repaint.clone());
                std::thread::spawn(move || {
                    let result = service::run(op, stop_timeout);
                    emit(&events, &repaint, Event::ServiceDone(result));
                    emit(&events, &repaint, Event::Service(service::query()));
                });
            }
            Action::LoadProjectInfo { project } => {
                let (daemon, events, repaint) = (daemon.clone(), events.clone(), repaint.clone());
                std::thread::spawn(move || {
                    let result = Box::new(load_project_info(&daemon, &project));
                    emit(&events, &repaint, Event::ProjectInfo { project, result });
                });
            }
            Action::SaveProject { config, restart } => {
                let (daemon, events, repaint) = (daemon.clone(), events.clone(), repaint.clone());
                std::thread::spawn(move || {
                    let project = config.name.clone();
                    let result = save_project(&daemon, &config, restart);
                    emit(&events, &repaint, Event::ProjectSaved { project, result });
                });
            }
            Action::SaveGlobal { settings, original, restart, stop_timeout } => {
                let (events, repaint) = (events.clone(), repaint.clone());
                std::thread::spawn(move || {
                    let path = get_default_config_path();
                    let (saved, result) = match settings::save(&path, &settings, &original) {
                        Err(e) => (false, Err(e)),
                        Ok(()) if !restart => (true, Ok("Settings saved; they apply when the daemon restarts".to_string())),
                        Ok(()) => match service::run(ServiceOp::Restart, stop_timeout) {
                            Ok(_) => (true, Ok("Settings saved and the daemon restarted".to_string())),
                            Err(e) => (true, Err(format!("Settings saved, but the daemon restart failed: {}", e))),
                        },
                    };
                    let config = saved.then(|| PynConfig::load_from_file(&path).ok()).flatten().map(Box::new);
                    emit(&events, &repaint, Event::GlobalSaved { restart, saved, result, config });
                    emit(&events, &repaint, Event::Service(service::query()));
                });
            }
            Action::LoadConfig => {
                let (events, repaint) = (events.clone(), repaint.clone());
                std::thread::spawn(move || {
                    let path = get_default_config_path();
                    let config = match PynConfig::load_from_file(&path) {
                        Ok(config) => Ok(config),
                        // No config.yaml yet: the daemon runs on the defaults.
                        Err(_) if !path.exists() => Ok(PynConfig::default()),
                        Err(e) => Err(format!("Could not read {:?}: {}", path, e)),
                    };
                    emit(&events, &repaint, Event::ConfigLoaded(Box::new(config)));
                });
            }
            Action::LoadDaemonLog => {
                let (events, repaint) = (events.clone(), repaint.clone());
                std::thread::spawn(move || {
                    let newest = settings::newest_daemon_log();
                    let file = newest.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string());
                    let text = match newest {
                        Some(path) => pyn_core::tail_lines(&path, LOG_LINES, LOG_MAX_BYTES).map_err(|e| format!("Could not read {:?}: {}", path, e)),
                        None => Ok(String::new()),
                    };
                    emit(&events, &repaint, Event::DaemonLog { file, text });
                });
            }
            Action::InstallCompletion => {
                let (events, repaint) = (events.clone(), repaint.clone());
                std::thread::spawn(move || emit(&events, &repaint, Event::CompletionDone(install_completion())));
            }
            Action::Lifecycle { verb, project } => {
                let (daemon, events, repaint) = (daemon.clone(), events.clone(), repaint.clone());
                std::thread::spawn(move || {
                    let body = json!({ "project": project });
                    let result = ipc_call(&daemon.host, daemon.port, "POST", verb.endpoint(), daemon.token.as_deref(), Some(&body), LIFECYCLE_TIMEOUT_SECS)
                        .map(|_| format!("'{}' {}", project, verb.past_tense()))
                        .map_err(|e| daemon_message(&e));
                    emit(&events, &repaint, Event::Done { project, result });
                });
            }
            Action::Remove { project } => {
                let (daemon, events, repaint) = (daemon.clone(), events.clone(), repaint.clone());
                std::thread::spawn(move || {
                    let result = unregister_project(&project, &daemon.host, daemon.port, daemon.token.as_deref())
                        .map(|()| format!("'{}' removed", project))
                        .map_err(|e| daemon_message(&e));
                    emit(&events, &repaint, Event::Done { project, result });
                });
            }
            Action::LoadLog { project } => {
                let (daemon, events, repaint) = (daemon.clone(), events.clone(), repaint.clone());
                std::thread::spawn(move || {
                    let path = project_log_path(&daemon, &project);
                    let text = match pyn_core::tail_lines(&path, LOG_LINES, LOG_MAX_BYTES) {
                        Ok(text) => Ok(text),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
                        Err(e) => Err(format!("Could not read {:?}: {}", path, e)),
                    };
                    emit(&events, &repaint, Event::Log { project, text });
                });
            }
            Action::Add { config, start } => {
                let (daemon, events, repaint) = (daemon.clone(), events.clone(), repaint.clone());
                std::thread::spawn(move || {
                    let project = config.name.clone();
                    let result = add_project(&daemon, *config, start);
                    emit(&events, &repaint, Event::Added { project, result });
                });
            }
        }
    }
}

fn fetch_status(daemon: &Daemon) -> Result<Vec<ProjectStatusDto>, DaemonLink> {
    if daemon.token_denied {
        return Err(DaemonLink::AccessDenied);
    }
    let value = match ipc_call(&daemon.host, daemon.port, "GET", "/status", daemon.token.as_deref(), None, 2) {
        Ok(value) => value,
        Err(e) if is_daemon_rejection(&e) && e.contains(" 401 ") => return Err(DaemonLink::AccessDenied),
        Err(_) => return Err(DaemonLink::Offline),
    };
    Ok(value
        .get("projects")
        .and_then(|p| p.as_array())
        .map(|items| items.iter().filter_map(|item| serde_json::from_value(item.clone()).ok()).collect())
        .unwrap_or_default())
}

/// Docker projects are checked first (engine running, image present or pullable, container port from the
/// image's EXPOSE), exactly like `pyn add --docker`. Then the project is saved, registered and optionally started.
fn add_project(daemon: &Daemon, mut config: ProjectConfig, start: bool) -> AddResult {
    if let Some(image) = config.image.clone() {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(e) => return AddResult::Failed(format!("Could not start the Docker check: {}", e)),
        };
        let exposed = match runtime.block_on(pyn_process::verify_docker_and_image(&image)) {
            Ok(exposed) => exposed,
            Err(e) => return AddResult::Failed(format!("Docker: {}", e)),
        };
        if config.container_port.is_none() {
            config.container_port = exposed.or(config.port);
        }
    }

    match register_project(&config, &daemon.host, daemon.port, daemon.token.as_deref()) {
        Ok(_) => {}
        Err(RegisterError::Rejected(e)) => return AddResult::Failed(daemon_message(&e)),
        // The file and registry entry were written; only the daemon was missing.
        Err(RegisterError::Unreachable(e)) => return AddResult::SavedOffline(offline_message(&config.name, &e)),
        Err(e) => return AddResult::Failed(e.to_string()),
    }
    if !start {
        return AddResult::Added(format!("'{}' added", config.name));
    }
    let body = json!({ "project": config.name });
    match ipc_call(&daemon.host, daemon.port, "POST", "/start", daemon.token.as_deref(), Some(&body), LIFECYCLE_TIMEOUT_SECS) {
        Ok(_) => AddResult::Added(format!("'{}' added and started", config.name)),
        Err(e) => AddResult::NotStarted(format!("'{}' was added but could not be started: {}", config.name, daemon_message(&e))),
    }
}

/// The project's configured log file as the daemon knows it (a custom `log_file` or global `log_dir`),
/// falling back to the default location when the daemon can't be asked.
fn project_log_path(daemon: &Daemon, project: &str) -> std::path::PathBuf {
    let body = json!({ "project": project });
    ipc_call(&daemon.host, daemon.port, "POST", "/info", daemon.token.as_deref(), Some(&body), 3)
        .ok()
        .and_then(|info| info["config"]["log_file"].as_str().map(std::path::PathBuf::from))
        .unwrap_or_else(|| pyn_core::get_project_log_path(project))
}

/// The full configuration from the daemon (`/info`), and whether PYN stores it (so the GUI may rewrite it).
fn load_project_info(daemon: &Daemon, project: &str) -> Result<LoadedProject, String> {
    let body = json!({ "project": project });
    let value = ipc_call(&daemon.host, daemon.port, "POST", "/info", daemon.token.as_deref(), Some(&body), 10).map_err(|e| daemon_message(&e))?;
    let info: ProjectInfoDto = serde_json::from_value(value).map_err(|e| format!("unexpected answer from the daemon: {}", e))?;
    Ok(LoadedProject { editable: stored_project_path(project).is_some(), config: info.config, config_path: info.config_path })
}

fn save_project(daemon: &Daemon, config: &ProjectConfig, restart: bool) -> Result<String, String> {
    match update_project(config, &daemon.host, daemon.port, daemon.token.as_deref()) {
        Ok(_) => {}
        Err(RegisterError::Rejected(e)) => return Err(daemon_message(&e)),
        Err(RegisterError::Unreachable(e)) => return Ok(offline_message(&config.name, &e)),
        Err(e) => return Err(e.to_string()),
    }
    if !restart {
        return Ok(format!("'{}' saved; the settings apply at the next start or restart", config.name));
    }
    let body = json!({ "project": config.name });
    ipc_call(&daemon.host, daemon.port, "POST", "/restart", daemon.token.as_deref(), Some(&body), LIFECYCLE_TIMEOUT_SECS)
        .map(|_| format!("'{}' saved and restarted", config.name))
        .map_err(|e| format!("'{}' was saved but did not restart: {}", config.name, daemon_message(&e)))
}

fn offline_message(project: &str, error: &str) -> String {
    format!("'{}' was saved, but the daemon could not be reached ({}); it applies when the daemon starts", project, daemon_message(error))
}

/// Runs `pyn completion --install` with the CLI that sits next to this executable.
fn install_completion() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let cli = exe.with_file_name(if cfg!(windows) { "pyn.exe" } else { "pyn" });
    if !cli.is_file() {
        return Err(format!("{:?} was not found (install the CLI component)", cli));
    }
    let mut command = std::process::Command::new(&cli);
    command.args(["completion", "--install"]).env("NO_COLOR", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command.output().map_err(|e| format!("could not run {:?}: {}", cli, e))?;
    let text = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    if output.status.success() {
        Ok(text.trim().to_string())
    } else {
        Err(format!("{}{}", text.trim(), strip_ansi(&String::from_utf8_lossy(&output.stderr))))
    }
}

/// Removes terminal colour codes (`ESC [ ... m`) from CLI output.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The daemon answers errors as `{"error": "..."}`; show that sentence instead of the raw HTTP exchange.
pub fn daemon_message(error: &str) -> String {
    error
        .split_once('\n')
        .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok())
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_else(|| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_codes_are_removed() {
        assert_eq!(strip_ansi("\u{1b}[32m\u{1b}[1mok\u{1b}[0m Installed"), "ok Installed");
    }

    #[test]
    fn offline_saves_say_they_were_kept() {
        let text = offline_message("api", "Failed to connect to PYN daemon on 127.0.0.1:46800");
        assert!(text.starts_with("'api' was saved"));
        assert!(text.contains("when the daemon starts"));
    }

    #[test]
    fn daemon_errors_are_reduced_to_their_message() {
        let raw = "Daemon returned error: HTTP/1.1 400 Bad Request\n{\"error\":\"Public port 8082 is already used by project 'v6'\"}";
        assert_eq!(daemon_message(raw), "Public port 8082 is already used by project 'v6'");
        assert_eq!(daemon_message("Failed to connect to PYN daemon"), "Failed to connect to PYN daemon");
    }
}
