use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tracing::{error, warn};

use crate::path::get_project_log_path;

#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("I/O error reading config from '{0}': {1}")]
    Io(PathBuf, std::io::Error),
    #[error("YAML parse error in '{0}': {1}")]
    Yaml(PathBuf, serde_yaml::Error),
    #[error("Validation error: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum HealthCheckType {
    #[default]
    Tcp,
    Http,
    Https,
    None,
}

/// When the Docker runner pulls an image.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PullPolicy {
    /// Pull only when the image is not present locally (crash restarts never change the version).
    #[default]
    Missing,
    /// Pull on every start (moving tags such as `:latest` may change the running version).
    Always,
    /// Never pull; the image must exist locally.
    Never,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub cmd: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    /// `false` for workers (Celery, queues, schedulers): no public port, no proxy, no internal port.
    #[serde(default = "default_true")]
    pub proxy: bool,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default = "default_true")]
    pub graceful_restart: bool,
    #[serde(default = "default_true")]
    pub restart_on_crash: bool,
    #[serde(default = "default_backoff")]
    pub restart_backoff_seconds: u64,
    #[serde(default = "default_backoff_factor")]
    pub restart_backoff_factor: f64,
    #[serde(default = "default_max_restarts")]
    pub max_restarts: u32,
    /// Upper bound for the crash-restart backoff, in seconds.
    #[serde(default = "default_max_backoff")]
    pub max_backoff_seconds: u64,
    /// An instance that ran at least this long before crashing resets the restart counter.
    #[serde(default = "default_min_uptime")]
    pub min_uptime: u64,
    #[serde(default = "default_health_check")]
    pub health_check: String,
    #[serde(default)]
    pub health_check_type: HealthCheckType,
    /// `Host` header for HTTP health checks (must be accepted by the app, e.g. Django ALLOWED_HOSTS).
    #[serde(default)]
    pub health_check_host: Option<String>,
    /// Consecutive failed liveness probes (every 15s) after which a hung instance is replaced
    /// with a zero-downtime restart. 0 = only report "Degraded".
    #[serde(default = "default_unhealthy_restart_after")]
    pub unhealthy_restart_after: u32,
    #[serde(default = "default_startup_timeout")]
    pub startup_timeout: u64,
    /// Seconds old connections may keep running after traffic moved away (hot-swap / stop).
    #[serde(default = "default_drain_timeout")]
    pub drain_timeout: u64,
    /// Seconds between the graceful stop signal (SIGTERM / docker stop) and a forced kill of the whole tree.
    #[serde(default = "default_stop_timeout")]
    pub stop_timeout: u64,
    #[serde(default)]
    pub log_file: Option<PathBuf>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub env_file: Option<PathBuf>,
    /// Unix account the app and its hooks run as (the daemon itself stays root). `None` = the daemon's account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default)]
    pub pre_start: Option<String>,
    #[serde(default)]
    pub post_start: Option<String>,
    /// Seconds a pre_start / post_start hook may run before it is killed.
    #[serde(default = "default_hook_timeout")]
    pub hook_timeout: u64,
    #[serde(default = "default_max_log_mb")]
    pub max_log_mb: u64,
    #[serde(default = "default_log_backups")]
    pub log_backups: u32,
    #[serde(default = "default_true")]
    pub kill_orphans_on_start: bool,
    /// Memory budget of the whole process tree / container in MB. `None` (default) disables the guardian.
    #[serde(default)]
    pub max_memory_mb: Option<f64>,
    /// Also enforce `max_memory_mb` in the OS (Windows Job Object commit limit, Docker memory limit).
    /// Off by default: allocations then fail inside the app instead of a clean guardian restart.
    #[serde(default)]
    pub hard_memory_limit: bool,
    #[serde(default = "default_warning_threshold")]
    pub warning_threshold: f64,
    #[serde(default = "default_restart_threshold")]
    pub restart_threshold: f64,
    #[serde(default = "default_kill_threshold")]
    pub kill_threshold: f64,

    // Docker-specific fields
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub container_port: Option<u16>,
    #[serde(default)]
    pub pull_policy: PullPolicy,
    /// Send a PROXY protocol v1 header to the backend so it sees the real client IP (e.g. gunicorn `--proxy-protocol`).
    #[serde(default)]
    pub proxy_protocol: bool,
}

fn default_true() -> bool { true }

/// Account names as `useradd` accepts them; numeric-only names are refused because they read as uids.
fn is_valid_unix_user_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && !name.starts_with('-')
        && !name.chars().all(|c| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}
fn default_max_backoff() -> u64 { 300 }
fn default_min_uptime() -> u64 { 60 }
fn default_stop_timeout() -> u64 { 10 }
fn default_hook_timeout() -> u64 { 600 }
fn default_unhealthy_restart_after() -> u32 { 4 }
fn default_backoff() -> u64 { 5 }
fn default_backoff_factor() -> f64 { 2.0 }
fn default_max_restarts() -> u32 { 3 }
fn default_health_check() -> String { "/".to_string() }
fn default_startup_timeout() -> u64 { 120 }
fn default_drain_timeout() -> u64 { 30 }
fn default_max_log_mb() -> u64 { 20 }
fn default_log_backups() -> u32 { 5 }
fn default_warning_threshold() -> f64 { 0.80 }
fn default_restart_threshold() -> f64 { 0.90 }
fn default_kill_threshold() -> f64 { 1.00 }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PynConfig {
    #[serde(default = "default_log_dir")]
    pub log_dir: PathBuf,
    #[serde(default = "default_ipc_host")]
    pub ipc_host: String,
    #[serde(default = "default_ipc_port")]
    pub ipc_port: u16,
    #[serde(default)]
    pub projects: HashMap<String, ProjectConfig>,
    #[serde(default = "default_internal_start")]
    pub internal_port_range_start: u16,
    #[serde(default = "default_internal_end")]
    pub internal_port_range_end: u16,
    /// Address the public proxy ports listen on. Use 127.0.0.1 when nginx/another proxy sits in front.
    #[serde(default = "default_proxy_bind_host")]
    pub proxy_bind_host: String,
    /// Connections with no traffic in either direction for this many seconds are closed.
    #[serde(default = "default_proxy_idle_timeout")]
    pub proxy_idle_timeout: u64,
    /// Upper bound for a full daemon shutdown; whatever is still running afterwards is force-killed.
    #[serde(default = "default_shutdown_timeout")]
    pub shutdown_timeout: u64,
    /// Projects without their own `max_memory_mb` get a warning (never a restart) when one app's whole
    /// process tree uses more than this percentage of the machine's RAM. 0 turns it off.
    #[serde(default = "default_memory_warn_percent")]
    pub default_memory_warn_percent: f64,
    /// Warn when an app's memory keeps rising over this many minutes (a likely leak). 0 turns it off.
    #[serde(default = "default_memory_leak_window_minutes")]
    pub memory_leak_window_minutes: u64,
}

fn default_log_dir() -> PathBuf { crate::path::get_default_log_dir() }
fn default_ipc_host() -> String { "127.0.0.1".to_string() }
fn default_ipc_port() -> u16 { 46800 }
fn default_internal_start() -> u16 { 19000 }
fn default_internal_end() -> u16 { 19999 }
fn default_proxy_bind_host() -> String { "0.0.0.0".to_string() }
fn default_proxy_idle_timeout() -> u64 { 300 }
fn default_shutdown_timeout() -> u64 { 90 }
fn default_memory_warn_percent() -> f64 { 25.0 }
fn default_memory_leak_window_minutes() -> u64 { 60 }

impl Default for PynConfig {
    fn default() -> Self {
        PynConfig {
            log_dir: default_log_dir(),
            ipc_host: default_ipc_host(),
            ipc_port: default_ipc_port(),
            projects: HashMap::new(),
            internal_port_range_start: default_internal_start(),
            internal_port_range_end: default_internal_end(),
            proxy_bind_host: default_proxy_bind_host(),
            proxy_idle_timeout: default_proxy_idle_timeout(),
            shutdown_timeout: default_shutdown_timeout(),
            default_memory_warn_percent: default_memory_warn_percent(),
            memory_leak_window_minutes: default_memory_leak_window_minutes(),
        }
    }
}

impl PynConfig {
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self, ConfigError> {
        let p = path.as_ref();
        let content = fs::read_to_string(p)
            .map_err(|e| ConfigError::Io(p.to_path_buf(), e))?;

        let mut config: PynConfig = serde_yaml::from_str(&content)
            .map_err(|e| ConfigError::Yaml(p.to_path_buf(), e))?;

        for problem in config.validate_and_normalize() {
            error!("{:?}: {}", p, problem);
        }
        Ok(config)
    }

    /// Normalises every project and drops the invalid ones, returning one message per dropped project.
    /// One broken project never takes the others down with it. Valid projects that claim the same public
    /// port are all dropped: there is no safe way to guess which one was meant.
    pub fn validate_and_normalize(&mut self) -> Vec<String> {
        let mut problems = self.normalize_globals();
        let warn = self.default_memory_warn_percent;
        if !(0.0..=100.0).contains(&warn) {
            problems.push(format!(
                "default_memory_warn_percent {} must be between 0 and 100; using {}",
                warn,
                default_memory_warn_percent()
            ));
            self.default_memory_warn_percent = default_memory_warn_percent();
        }
        let reserved = self.reserved_ports();

        let mut names: Vec<String> = self.projects.keys().cloned().collect();
        names.sort();
        let mut valid: Vec<ProjectConfig> = Vec::new();
        for name in names {
            let mut p_cfg = self.projects.remove(&name).expect("key from the map");
            p_cfg.name = name.clone();
            p_cfg.cwd = crate::path::simplify_path(Path::new(&p_cfg.cwd)).to_string_lossy().to_string();
            if p_cfg.log_file.is_none() {
                p_cfg.log_file = Some(self.log_dir.join(format!("{}.log", name)));
            }
            for clamped in p_cfg.clamp_limits() {
                problems.push(format!("project '{}': {}", name, clamped));
            }

            // Windows file names ignore case, so `App` and `app` would share one project file and one log.
            let result = match valid.iter().find(|v| v.name.eq_ignore_ascii_case(&name)) {
                Some(first) => Err(format!("its name differs only in case from project '{}'", first.name)),
                None => p_cfg.validate().and_then(|()| match p_cfg.public_port() {
                    Some(port) => reserved.check_public_port(port),
                    None => Ok(()),
                }),
            };
            match result {
                Ok(()) => valid.push(p_cfg),
                Err(e) => problems.push(format!("project '{}' skipped: {}", name, e)),
            }
        }

        // Counted only among valid projects: a broken project must not take a valid one on the same port down.
        let mut port_owners: HashMap<u16, Vec<String>> = HashMap::new();
        for p_cfg in &valid {
            if let Some(port) = p_cfg.public_port() {
                port_owners.entry(port).or_default().push(p_cfg.name.clone());
            }
        }
        for p_cfg in valid {
            match p_cfg.public_port().and_then(|port| port_owners.get(&port).filter(|o| o.len() > 1).map(|o| (port, o))) {
                Some((port, owners)) => problems.push(format!(
                    "project '{}' skipped: public port {} is claimed by several projects ({})",
                    p_cfg.name,
                    port,
                    owners.join(", ")
                )),
                None => {
                    self.projects.insert(p_cfg.name.clone(), p_cfg);
                }
            }
        }
        problems
    }

    /// Resets daemon-wide settings that can't work to their defaults, returning one message per change.
    fn normalize_globals(&mut self) -> Vec<String> {
        let mut problems = Vec::new();
        match self.ipc_host.trim().parse::<IpAddr>() {
            Ok(ip) if ip.is_loopback() => self.ipc_host = ip.to_string(),
            _ => {
                // The IPC token travels in plain text; it must never leave the machine.
                problems.push(format!("ipc_host '{}' must be a loopback address; using {}", self.ipc_host, default_ipc_host()));
                self.ipc_host = default_ipc_host();
            }
        }
        match self.proxy_bind_host.trim().parse::<IpAddr>() {
            Ok(ip) => self.proxy_bind_host = ip.to_string(),
            Err(_) => {
                problems.push(format!(
                    "proxy_bind_host '{}' must be an IP address; using {}",
                    self.proxy_bind_host,
                    default_proxy_bind_host()
                ));
                self.proxy_bind_host = default_proxy_bind_host();
            }
        }
        if self.ipc_port == 0 {
            problems.push(format!("ipc_port 0 is invalid; using {}", default_ipc_port()));
            self.ipc_port = default_ipc_port();
        }
        if self.internal_port_range_start == 0 || self.internal_port_range_start > self.internal_port_range_end {
            problems.push(format!(
                "internal port range {}-{} is invalid; using {}-{}",
                self.internal_port_range_start,
                self.internal_port_range_end,
                default_internal_start(),
                default_internal_end()
            ));
            self.internal_port_range_start = default_internal_start();
            self.internal_port_range_end = default_internal_end();
        }
        if self.reserved_ports().in_internal_range(self.ipc_port) {
            problems.push(format!(
                "ipc_port {} lies inside the internal port range {}-{}; using ipc_port {} and the range {}-{}",
                self.ipc_port,
                self.internal_port_range_start,
                self.internal_port_range_end,
                default_ipc_port(),
                default_internal_start(),
                default_internal_end()
            ));
            self.ipc_port = default_ipc_port();
            self.internal_port_range_start = default_internal_start();
            self.internal_port_range_end = default_internal_end();
        }
        clamp_setting(&mut problems, "proxy_idle_timeout", &mut self.proxy_idle_timeout, 1, MAX_TIMEOUT_SECS);
        clamp_setting(&mut problems, "shutdown_timeout", &mut self.shutdown_timeout, 0, MAX_TIMEOUT_SECS);
        clamp_setting(&mut problems, "memory_leak_window_minutes", &mut self.memory_leak_window_minutes, 0, MAX_LEAK_WINDOW_MINUTES);
        problems
    }

    pub fn reserved_ports(&self) -> ReservedPorts {
        ReservedPorts {
            ipc_port: self.ipc_port,
            internal_start: self.internal_port_range_start,
            internal_end: self.internal_port_range_end,
        }
    }
}

/// Ports owned by the daemon itself, which no project may use as its public port.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReservedPorts {
    pub ipc_port: u16,
    pub internal_start: u16,
    pub internal_end: u16,
}

impl ReservedPorts {
    pub fn in_internal_range(&self, port: u16) -> bool {
        (self.internal_start..=self.internal_end).contains(&port)
    }

    pub fn check_public_port(&self, port: u16) -> Result<(), String> {
        if port == self.ipc_port {
            return Err(format!("public port {} is the PYN daemon's IPC port", port));
        }
        if self.in_internal_range(port) {
            return Err(format!(
                "public port {} lies inside the internal port range {}-{} (used for app instances)",
                port, self.internal_start, self.internal_end
            ));
        }
        Ok(())
    }
}

/// Upper bound for every timeout and delay setting: far above any real need, and small enough that
/// `Instant::now() + Duration::from_secs(value)` can never overflow.
pub const MAX_TIMEOUT_SECS: u64 = 86_400;
/// Shortest `min_uptime`: an instance must stay up this long before its crash counter resets.
pub const MIN_UPTIME_FLOOR_SECS: u64 = 5;
/// Rotation walks every backup while it holds the log, so a huge count would stall the app's output.
pub const MAX_LOG_BACKUPS: u32 = 100;
const MAX_LOG_MB: u64 = 1_048_576;
const MAX_LEAK_WINDOW_MINUTES: u64 = 7 * 24 * 60;

fn clamp_setting(problems: &mut Vec<String>, name: &str, value: &mut u64, min: u64, max: u64) {
    let clamped = (*value).clamp(min, max);
    if clamped != *value {
        problems.push(format!("{} {} is out of range ({}-{}); using {}", name, value, min, max, clamped));
        *value = clamped;
    }
}

/// Control characters (CR/LF in particular) would let a value inject lines into the health-check request.
fn has_control_chars(text: &str) -> bool {
    text.chars().any(char::is_control)
}

impl ProjectConfig {
    /// Public port the proxy listens on, if the project is proxied.
    pub fn public_port(&self) -> Option<u16> {
        self.port.filter(|_| self.proxy)
    }

    /// Brings numeric settings into their allowed range, returning one message per change. Used when loading
    /// files from disk, so an old file with an extreme value still loads; `validate` rejects such values instead.
    pub fn clamp_limits(&mut self) -> Vec<String> {
        let mut problems = Vec::new();
        for (name, value, min, max) in [
            ("startup_timeout", &mut self.startup_timeout, 1, MAX_TIMEOUT_SECS),
            ("drain_timeout", &mut self.drain_timeout, 0, MAX_TIMEOUT_SECS),
            ("stop_timeout", &mut self.stop_timeout, 0, MAX_TIMEOUT_SECS),
            ("hook_timeout", &mut self.hook_timeout, 1, MAX_TIMEOUT_SECS),
            ("restart_backoff_seconds", &mut self.restart_backoff_seconds, 0, MAX_TIMEOUT_SECS),
            ("max_backoff_seconds", &mut self.max_backoff_seconds, 1, MAX_TIMEOUT_SECS),
            // 0 would reset the crash counter on every exit, so a crashing app would be restarted forever.
            ("min_uptime", &mut self.min_uptime, MIN_UPTIME_FLOOR_SECS, MAX_TIMEOUT_SECS),
            ("max_log_mb", &mut self.max_log_mb, 1, MAX_LOG_MB),
        ] {
            clamp_setting(&mut problems, name, value, min, max);
        }
        if self.log_backups > MAX_LOG_BACKUPS {
            problems.push(format!("log_backups {} is more than {}; using {}", self.log_backups, MAX_LOG_BACKUPS, MAX_LOG_BACKUPS));
            self.log_backups = MAX_LOG_BACKUPS;
        }
        problems
    }

    /// Checks one project's settings. The error explains what to change.
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_project_name(&self.name) {
            return Err(format!(
                "name '{}' is invalid: use 1-100 letters, digits, '_' or '-', and not a reserved Windows name (con, nul, com1, ...)",
                self.name
            ));
        }
        if self.proxy && self.port.is_none_or(|p| p == 0) {
            return Err("'port' is required (set 'proxy: false' for workers without a port)".to_string());
        }
        if self.container_port == Some(0) {
            return Err("'container_port' must be between 1 and 65535".to_string());
        }
        if let Some(problem) = self.clone().clamp_limits().into_iter().next() {
            return Err(problem);
        }
        if has_control_chars(&self.health_check) || self.health_check.contains(' ') {
            return Err("'health_check' must be a URL path without spaces or control characters".to_string());
        }
        if self.health_check_host.as_deref().is_some_and(|h| has_control_chars(h) || h.contains(' ')) {
            return Err("'health_check_host' must not contain spaces or control characters".to_string());
        }
        let is_docker = self.runtime.as_deref() == Some("docker") || self.image.is_some();
        if is_docker && self.image.as_deref().is_none_or(str::is_empty) {
            return Err("docker projects need an 'image'".to_string());
        }
        if !is_docker && self.cmd.as_deref().is_none_or(|c| c.trim().is_empty()) {
            return Err("'cmd' is required".to_string());
        }
        #[cfg(windows)]
        if !is_docker {
            if let Some(problem) = windows_folder_problem(&self.cwd) {
                return Err(problem);
            }
        }
        if let Some(mb) = self.max_memory_mb {
            if mb.is_nan() || mb <= 0.0 {
                return Err("'max_memory_mb' must be greater than 0 (or omitted to disable)".to_string());
            }
            let (w, r, k) = (self.warning_threshold, self.restart_threshold, self.kill_threshold);
            if !(w > 0.0 && w <= r && r <= k) {
                return Err("memory thresholds must satisfy 0 < warning <= restart <= kill".to_string());
            }
        }
        if self.restart_backoff_factor.is_nan() || self.restart_backoff_factor < 1.0 {
            return Err("'restart_backoff_factor' must be >= 1.0".to_string());
        }
        if let Some(user) = &self.user {
            if is_docker {
                return Err("'user' does not apply to docker projects (set the user in the image)".to_string());
            }
            if cfg!(windows) {
                return Err("'user' is only supported on Linux / Unix".to_string());
            }
            if !is_valid_unix_user_name(user) {
                return Err(format!(
                    "user '{}' is invalid: use a Unix account name (letters, digits, '_', '-', '.', at most 32 characters)",
                    user
                ));
            }
        }
        Ok(())
    }

    /// Delay before crash restart number `attempt` (0-based), capped at `max_backoff_seconds`.
    pub fn backoff_secs(&self, attempt: u32) -> u64 {
        let raw = self.restart_backoff_seconds as f64 * self.restart_backoff_factor.powi(attempt.min(64) as i32);
        let capped = raw.min(self.max_backoff_seconds.max(1) as f64);
        (capped as u64).max(1)
    }

    pub fn is_docker(&self) -> bool {
        self.runtime.as_deref() == Some("docker") || self.image.is_some()
    }

    /// Environment for the app: `env_file` (relative to `cwd`) first, then `env` overrides.
    pub fn resolved_env(&self) -> HashMap<String, String> {
        let mut env = HashMap::new();
        if let Some(file) = &self.env_file {
            let path = if file.is_relative() && !self.cwd.is_empty() { Path::new(&self.cwd).join(file) } else { file.clone() };
            match read_env_file(&path) {
                Ok(vars) => env.extend(vars),
                // The app would otherwise start silently without its secrets (database URL, keys).
                Err(e) => error!("[{}] env_file {:?} could not be loaded: {}", self.name, path, e),
            }
        }
        env.extend(self.env.clone());
        env
    }

    /// Fills defaults that depend on where the project file lives.
    fn normalize_loaded(mut self, file: &Path, name_hint: Option<String>) -> Self {
        if let Some(name) = name_hint {
            self.name = name;
        }
        if self.name.is_empty() {
            self.name = file.parent().and_then(|pr| pr.file_name()).map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| "app".to_string());
        }
        if self.cwd.is_empty() {
            self.cwd = file.parent().unwrap_or(Path::new(".")).to_string_lossy().to_string();
        }
        // Files written by older versions may carry the `\\?\` prefix.
        self.cwd = crate::path::simplify_path(Path::new(&self.cwd)).to_string_lossy().to_string();
        if self.proxy && self.port.is_none() {
            self.port = Some(find_free_public_port(3000));
        }
        // Left unset (older versions stored the default path) so the daemon applies the global `log_dir`.
        if self.log_file.as_deref() == Some(get_project_log_path(&self.name).as_path()) {
            self.log_file = None;
        }
        self
    }
}

/// Loads a project-local `pyn.yaml` from a specific path.
pub fn load_single_project_file<P: AsRef<Path>>(path: P) -> Result<ProjectConfig, ConfigError> {
    let p = path.as_ref();
    let content = fs::read_to_string(p).map_err(|e| ConfigError::Io(p.to_path_buf(), e))?;

    // Plain project, or wrapped as { project: ... } / { projects: { name: ... } }.
    let project = if let Ok(proj) = serde_yaml::from_str::<ProjectConfig>(&content) {
        Some(proj.normalize_loaded(p, None))
    } else {
        #[derive(Deserialize)]
        struct WrappedConfig {
            project: Option<ProjectConfig>,
            projects: Option<HashMap<String, ProjectConfig>>,
        }
        match serde_yaml::from_str::<WrappedConfig>(&content) {
            Ok(WrappedConfig { project: Some(proj), .. }) => Some(proj.normalize_loaded(p, None)),
            Ok(WrappedConfig { projects: Some(projects), .. }) => {
                projects.into_iter().next().map(|(name, proj)| proj.normalize_loaded(p, Some(name)))
            }
            _ => None,
        }
    };

    let mut project = project.ok_or_else(|| ConfigError::Validation(format!("Could not parse valid project configuration from {:?}", p)))?;
    for problem in project.clamp_limits() {
        warn!("{:?}: {}", p, problem);
    }
    project.validate().map_err(|e| ConfigError::Validation(format!("{:?}: {}", p, e)))?;
    Ok(project)
}

impl Default for ProjectConfig {
    fn default() -> Self {
        ProjectConfig {
            name: String::new(),
            cwd: String::new(),
            cmd: None,
            port: None,
            proxy: true,
            runtime: None,
            graceful_restart: true,
            restart_on_crash: true,
            restart_backoff_seconds: default_backoff(),
            restart_backoff_factor: default_backoff_factor(),
            max_restarts: default_max_restarts(),
            max_backoff_seconds: default_max_backoff(),
            min_uptime: default_min_uptime(),
            health_check: default_health_check(),
            health_check_type: HealthCheckType::Tcp,
            health_check_host: None,
            unhealthy_restart_after: default_unhealthy_restart_after(),
            startup_timeout: default_startup_timeout(),
            drain_timeout: default_drain_timeout(),
            stop_timeout: default_stop_timeout(),
            log_file: None,
            env: HashMap::new(),
            env_file: None,
            user: None,
            pre_start: None,
            post_start: None,
            hook_timeout: default_hook_timeout(),
            max_log_mb: default_max_log_mb(),
            log_backups: default_log_backups(),
            kill_orphans_on_start: true,
            max_memory_mb: None,
            hard_memory_limit: false,
            warning_threshold: default_warning_threshold(),
            restart_threshold: default_restart_threshold(),
            kill_threshold: default_kill_threshold(),
            image: None,
            container_port: None,
            pull_policy: PullPolicy::default(),
            proxy_protocol: false,
        }
    }
}

impl ProjectConfig {
    pub fn for_runtime(name: String, cwd: String, port: u16, runtime: &str, cmd: Option<String>) -> Self {
        let (health_type, startup_timeout) = match runtime {
            "node" | "python" | "static" => (HealthCheckType::Http, 45),
            "rust" | "go" => (HealthCheckType::Tcp, 45),
            "java" | "dotnet" => (HealthCheckType::Http, 90),
            "docker" => (HealthCheckType::Http, 60),
            _ => (HealthCheckType::Tcp, 45),
        };

        ProjectConfig {
            name,
            cwd,
            cmd,
            port: Some(port),
            runtime: Some(runtime.to_string()),
            health_check_type: health_type,
            startup_timeout,
            drain_timeout: 10,
            ..ProjectConfig::default()
        }
    }
}

/// Auto-detects runtime, framework, and command in a given folder with zero prior configuration.
pub fn auto_detect_project_in_dir(dir: &Path) -> Result<ProjectConfig, ConfigError> {
    let canonical = crate::path::simplify_path(&fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()));
    let folder_name = canonical
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_else(|| "app".to_string());

    // 1. Check for existing pyn.yaml / pyn.yml
    let pyn_yaml = canonical.join("pyn.yaml");
    if pyn_yaml.exists() {
        return load_single_project_file(&pyn_yaml);
    }
    let pyn_yml = canonical.join("pyn.yml");
    if pyn_yml.exists() {
        return load_single_project_file(&pyn_yml);
    }

    let free_port = find_free_public_port(3000);
    let cwd_str = canonical.to_string_lossy().to_string();

    // 2. Node.js
    let pkg_json = canonical.join("package.json");
    if pkg_json.exists() {
        return Ok(ProjectConfig::for_runtime(
            folder_name,
            cwd_str,
            free_port,
            "node",
            Some("npm start".to_string()),
        ));
    }

    // 4. Python (FastAPI / Django / Flask)
    if canonical.join("manage.py").exists() || canonical.join("requirements.txt").exists() || canonical.join("pyproject.toml").exists() {
        let cmd = if canonical.join("manage.py").exists() {
            "python manage.py runserver 127.0.0.1:{port}".to_string()
        } else if canonical.join("main.py").exists() {
            "uvicorn main:app --host 127.0.0.1 --port {port}".to_string()
        } else {
            "python app.py".to_string()
        };

        return Ok(ProjectConfig::for_runtime(
            folder_name,
            cwd_str,
            free_port,
            "python",
            Some(cmd),
        ));
    }

    // 5. Rust
    if canonical.join("Cargo.toml").exists() {
        return Ok(ProjectConfig::for_runtime(
            folder_name,
            cwd_str,
            free_port,
            "rust",
            Some("cargo run".to_string()),
        ));
    }

    // 6. Go
    if canonical.join("go.mod").exists() {
        return Ok(ProjectConfig::for_runtime(
            folder_name,
            cwd_str,
            free_port,
            "go",
            Some("go run .".to_string()),
        ));
    }

    // 7. Static Site
    if canonical.join("index.html").exists() {
        return Ok(ProjectConfig::for_runtime(
            folder_name,
            cwd_str,
            free_port,
            "static",
            Some(static_site_cmd()),
        ));
    }

    Err(ConfigError::Validation(format!(
        "No supported project runtime or pyn.yaml detected in {:?}",
        canonical
    )))
}

/// Derives a clean project name from a Docker image reference.
/// e.g. `myuser/api:v2` -> `api`, `localhost:5000/sms-plugin:latest` -> `sms-plugin`.
pub fn derive_name_from_image(image: &str) -> String {
    let without_digest = image.split('@').next().unwrap_or(image);
    let last_segment = without_digest.rsplit('/').next().unwrap_or(without_digest);
    let repo_name = last_segment.split(':').next().unwrap_or(last_segment).trim();
    if repo_name.is_empty() {
        "app".to_string()
    } else {
        repo_name.to_string()
    }
}

/// Finds the next free TCP port starting at `start_port` (e.g. 3000, 3001, etc.).
/// Uses the same probe as the internal allocator (127.0.0.1, 0.0.0.0 and [::1]): the proxy binds
/// 0.0.0.0 by default, and on Windows a 127.0.0.1-only probe misses a 0.0.0.0 listener.
pub fn find_free_public_port(start_port: u16) -> u16 {
    let last = start_port.saturating_add(1000);
    (start_port..=last).find(|&port| port != 0 && crate::port::PortAllocator::is_port_free(port)).unwrap_or(start_port)
}

/// Command that serves a static site with PYN's built-in file server (`pyn serve-static`).
/// Uses the `pyn` binary next to the running executable, so no Python/Node install is needed.
pub fn static_site_cmd() -> String {
    let exe_name = if cfg!(windows) { "pyn.exe" } else { "pyn" };
    let exe = std::env::current_exe()
        .ok()
        .map(|current| current.with_file_name(exe_name))
        .filter(|candidate| candidate.is_file());
    let program = match exe {
        Some(path) => quote_program(&path.to_string_lossy()),
        None => "pyn".to_string(),
    };
    format!("{} serve-static --port {{port}} --dir .", program)
}

fn quote_program(path: &str) -> String {
    if cfg!(windows) {
        // Windows paths cannot contain '"'.
        format!("\"{}\"", path)
    } else {
        format!("'{}'", path.replace('\'', r"'\''"))
    }
}

/// Why a folder can't be a project's working folder on Windows, if it can't: WSL folders and network shares
/// (`\\wsl.localhost\...`, `\\server\share\...`). The PYN service runs as SYSTEM, which can't reach the user's
/// WSL distributions or network sessions, and `cmd.exe` refuses a `\\...` path as its working directory.
/// The check is plain text, so it is testable on any OS; it is applied on Windows only.
pub fn windows_folder_problem(cwd: &str) -> Option<String> {
    let lower = cwd.trim().to_ascii_lowercase();
    let unc = if let Some(rest) = lower.strip_prefix(r"\\?\unc\") {
        rest.to_string()
    } else if lower.starts_with(r"\\?\") || lower.starts_with(r"\\.\") {
        return None; // a local drive in long form, or a device path
    } else {
        lower.strip_prefix(r"\\")?.to_string()
    };
    if unc.starts_with("wsl.localhost\\") || unc.starts_with("wsl$\\") {
        Some(
            "the folder is inside WSL, where the PYN Windows service can't run programs. \
             Run PYN inside WSL (the Linux build) for this project, or move it to a Windows drive"
                .to_string(),
        )
    } else {
        Some(
            "the folder is on a network share (\\\\server\\...), where the PYN Windows service can't run programs. \
             Use a folder on a local drive"
                .to_string(),
        )
    }
}

/// Device names Windows reserves in every folder: `logs\nul.log` would silently go nowhere.
const WINDOWS_RESERVED_NAMES: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2",
    "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// A name that is safe as a file name on every OS: 1-100 ASCII letters, digits, `_` or `-` (no surrounding
/// whitespace, no path characters) and not a reserved Windows device name. Rejected on every OS, so a config
/// written on Linux also works on Windows.
pub fn is_valid_project_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 100 {
        return false;
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return false;
    }
    !WINDOWS_RESERVED_NAMES.iter().any(|reserved| reserved.eq_ignore_ascii_case(name))
}

/// Reads a `.env` file; missing or unreadable files are logged and yield no variables.
pub fn load_env_file<P: AsRef<Path>>(filepath: P) -> HashMap<String, String> {
    let path = filepath.as_ref();
    read_env_file(path).unwrap_or_else(|e| {
        warn!("env file {:?} could not be loaded: {}", path, e);
        HashMap::new()
    })
}

/// Text of an env file: UTF-8 (a BOM is dropped) or UTF-16 with a BOM, which Notepad writes as "Unicode".
fn decode_env_text(bytes: &[u8]) -> Result<String, String> {
    let utf16 = |bytes: &[u8], from_bytes: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|pair| from_bytes(*pair)).collect();
        String::from_utf16(&units).map_err(|_| "invalid UTF-16 text".to_string())
    };
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8(rest.to_vec()).map_err(|_| "invalid UTF-8 text".to_string()),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8(bytes.to_vec()).map_err(|_| "the file is not UTF-8 text; save it as UTF-8".to_string()),
    }
}

fn read_env_file(path: &Path) -> Result<HashMap<String, String>, String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    Ok(parse_env_text(&decode_env_text(&bytes)?))
}

fn parse_env_text(content: &str) -> HashMap<String, String> {
    let mut env_vars = HashMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line_content = if let Some(stripped) = trimmed.strip_prefix("export ") {
            stripped.trim()
        } else {
            trimmed
        };

        if let Some((key, val)) = line_content.split_once('=') {
            let k = key.trim().to_string();
            let mut v = val.trim();

            if (v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')) {
                if v.len() >= 2 {
                    v = &v[1..v.len() - 1];
                }
            } else if let Some((clean_val, _)) = v.split_once(" #") {
                v = clean_val.trim_end();
            }

            if !k.is_empty() {
                env_vars.insert(k, v.to_string());
            }
        }
    }

    env_vars
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lifecycle_hooks_and_custom_logs() {
        let yaml = r#"
name: my-service
port: 8080
cmd: python app.py --port {port}
cwd: /var/www/service
pre_start: python migrate.py
post_start: curl http://localhost:8080/warmup
log_file: /var/log/service.log
max_log_mb: 50
log_backups: 10
health_check: /health
health_check_type: http
"#;
        let cfg: ProjectConfig = serde_yaml::from_str(yaml).expect("Failed to parse YAML");
        assert_eq!(cfg.name, "my-service");
        assert_eq!(cfg.port, Some(8080));
        assert_eq!(cfg.pre_start.as_deref(), Some("python migrate.py"));
        assert_eq!(cfg.post_start.as_deref(), Some("curl http://localhost:8080/warmup"));
        assert_eq!(cfg.log_file, Some(PathBuf::from("/var/log/service.log")));
        assert_eq!(cfg.max_log_mb, 50);
        assert_eq!(cfg.log_backups, 10);
        assert_eq!(cfg.health_check, "/health");
        assert_eq!(cfg.health_check_type, HealthCheckType::Http);
        assert_eq!(cfg.max_memory_mb, None, "the memory guardian is opt-in");

        let yaml_custom_mem = r#"
name: custom-mem-service
cmd: python app.py
max_memory_mb: 1024.0
"#;
        let cfg_custom: ProjectConfig = serde_yaml::from_str(yaml_custom_mem).expect("Failed to parse custom mem YAML");
        assert_eq!(cfg_custom.max_memory_mb, Some(1024.0));
    }

    #[test]
    fn test_project_config_for_runtime() {
        let node_cfg = ProjectConfig::for_runtime(
            "my-node".to_string(),
            "/app".to_string(),
            3000,
            "node",
            Some("npm start".to_string()),
        );
        assert_eq!(node_cfg.name, "my-node");
        assert_eq!(node_cfg.port, Some(3000));
        assert_eq!(node_cfg.runtime.as_deref(), Some("node"));
        assert_eq!(node_cfg.health_check_type, HealthCheckType::Http);

        let go_cfg = ProjectConfig::for_runtime(
            "my-go".to_string(),
            "/app".to_string(),
            8080,
            "go",
            Some("go run .".to_string()),
        );
        assert_eq!(go_cfg.health_check_type, HealthCheckType::Tcp);
    }

    #[test]
    fn test_load_env_file() {
        let temp_dir = std::env::temp_dir().join(format!("pyn_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&temp_dir);
        let env_file = temp_dir.join(".env");
        let env_content = "PORT=4000\n# Comment\nAPP_NAME=\"my-test-app\"\nexport DEBUG=true # debug mode\n";
        fs::write(&env_file, env_content).unwrap();

        let env_vars = load_env_file(&env_file);
        assert_eq!(env_vars.get("PORT").map(|s| s.as_str()), Some("4000"));
        assert_eq!(env_vars.get("APP_NAME").map(|s| s.as_str()), Some("my-test-app"));
        assert_eq!(env_vars.get("DEBUG").map(|s| s.as_str()), Some("true"));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_derive_name_from_image() {
        assert_eq!(derive_name_from_image("myuser/api:v2"), "api");
        assert_eq!(derive_name_from_image("localhost:5000/org/sms-plugin:latest"), "sms-plugin");
        assert_eq!(derive_name_from_image("project_backend"), "project_backend");
        assert_eq!(derive_name_from_image("nginx@sha256:abcdef"), "nginx");
    }

    #[test]
    fn test_auto_detect_ignores_dockerfile_for_bare_metal() {
        let temp_dir = std::env::temp_dir().join(format!("pyn_detect_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&temp_dir);
        fs::write(temp_dir.join("Dockerfile"), "FROM python:3.12\nEXPOSE 8000\n").unwrap();
        fs::write(temp_dir.join("manage.py"), "# django").unwrap();

        let cfg = auto_detect_project_in_dir(&temp_dir).unwrap();
        assert_eq!(cfg.runtime.as_deref(), Some("python"));
        assert!(cfg.image.is_none());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn wsl_and_network_folders_are_explained() {
        assert!(windows_folder_problem(r"\\wsl.localhost\Ubuntu\home\asus\app").unwrap().contains("WSL"));
        assert!(windows_folder_problem(r"\\wsl$\Ubuntu\home\app").unwrap().contains("WSL"));
        assert!(windows_folder_problem(r"\\fileserver\share\app").unwrap().contains("network share"));
        assert!(windows_folder_problem(r"\\?\UNC\fileserver\share\app").unwrap().contains("network share"));
        assert_eq!(windows_folder_problem(r"D:\projects\app"), None);
        assert_eq!(windows_folder_problem(r"\\?\D:\projects\app"), None, "long form of a local drive");
        assert_eq!(windows_folder_problem("/home/asus/app"), None);
    }

    #[test]
    fn static_site_detection_produces_a_valid_project() {
        let temp_dir = std::env::temp_dir().join(format!("pyn_static_detect_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("index.html"), "<h1>hi</h1>").unwrap();

        let cfg = auto_detect_project_in_dir(&temp_dir).unwrap();
        assert_eq!(cfg.runtime.as_deref(), Some("static"));
        let cmd = cfg.cmd.as_deref().unwrap();
        assert!(cmd.contains("serve-static") && cmd.contains("{port}"), "unexpected cmd: {}", cmd);
        cfg.validate().unwrap();

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn invalid_projects_are_skipped_not_fatal() {
        let yaml = r#"
projects:
  web:
    cwd: /srv/web
    port: 3000
    cmd: node server.js
  broken:
    cwd: /srv/broken
    cmd: node server.js
  worker:
    cwd: /srv/worker
    proxy: false
    cmd: celery -A erp worker
  api:
    cwd: /srv/api
    port: 8000
    cmd: node api.js
  dup:
    cwd: /srv/dup
    port: 3000
    cmd: node other.js
"#;
        let mut cfg: PynConfig = serde_yaml::from_str(yaml).unwrap();
        let problems = cfg.validate_and_normalize();
        assert!(cfg.projects.contains_key("api"), "valid projects survive");
        assert!(cfg.projects.contains_key("worker"), "workers need no port");
        assert!(!cfg.projects.contains_key("broken"), "proxied project without a port is rejected");
        assert!(!cfg.projects.contains_key("web") && !cfg.projects.contains_key("dup"), "both owners of a duplicate port are rejected");
        assert_eq!(problems.len(), 3);
    }

    #[test]
    fn public_ports_owned_by_the_daemon_are_rejected() {
        let yaml = r#"
ipc_port: 46800
internal_port_range_start: 19000
internal_port_range_end: 19999
projects:
  on_ipc:
    cwd: /srv/a
    port: 46800
    cmd: node a.js
  in_range:
    cwd: /srv/b
    port: 19005
    cmd: node b.js
  fine:
    cwd: /srv/c
    port: 8080
    cmd: node c.js
"#;
        let mut cfg: PynConfig = serde_yaml::from_str(yaml).unwrap();
        let problems = cfg.validate_and_normalize();
        assert_eq!(cfg.projects.keys().collect::<Vec<_>>(), vec!["fine"]);
        assert_eq!(problems.len(), 2);
    }

    #[test]
    fn memory_alerts_default_on_and_bad_values_are_reset() {
        let mut cfg: PynConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(cfg.default_memory_warn_percent, 25.0);
        assert_eq!(cfg.memory_leak_window_minutes, 60);
        assert!(cfg.validate_and_normalize().is_empty());

        let mut off: PynConfig = serde_yaml::from_str("default_memory_warn_percent: 0\nmemory_leak_window_minutes: 0\n").unwrap();
        assert!(off.validate_and_normalize().is_empty(), "0 turns both off");

        cfg.default_memory_warn_percent = 250.0;
        assert_eq!(cfg.validate_and_normalize().len(), 1);
        assert_eq!(cfg.default_memory_warn_percent, 25.0);
    }

    #[test]
    fn invalid_internal_range_falls_back_to_defaults() {
        let mut cfg: PynConfig = serde_yaml::from_str("internal_port_range_start: 20000\ninternal_port_range_end: 100\n").unwrap();
        let problems = cfg.validate_and_normalize();
        assert_eq!((cfg.internal_port_range_start, cfg.internal_port_range_end), (19000, 19999));
        assert_eq!(problems.len(), 1);
    }

    #[test]
    fn backoff_is_capped() {
        let cfg = ProjectConfig { max_backoff_seconds: 60, ..ProjectConfig::default() };
        assert_eq!(cfg.backoff_secs(0), 5);
        assert_eq!(cfg.backoff_secs(1), 10);
        assert_eq!(cfg.backoff_secs(1000), 60);
    }

    #[test]
    fn rejects_bad_memory_thresholds() {
        let cfg = ProjectConfig {
            name: "a".into(),
            port: Some(1),
            cmd: Some("x".into()),
            max_memory_mb: Some(256.0),
            restart_threshold: 1.2,
            kill_threshold: 1.0,
            ..ProjectConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn env_file_is_resolved_relative_to_cwd() {
        let dir = std::env::temp_dir().join(format!("pyn_envfile_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join(".env"), "SECRET=one\nKEEP=yes\n").unwrap();
        let cfg = ProjectConfig {
            cwd: dir.to_string_lossy().to_string(),
            env_file: Some(PathBuf::from(".env")),
            env: HashMap::from([("SECRET".to_string(), "override".to_string())]),
            ..ProjectConfig::default()
        };
        let env = cfg.resolved_env();
        assert_eq!(env.get("SECRET").map(String::as_str), Some("override"));
        assert_eq!(env.get("KEEP").map(String::as_str), Some("yes"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_valid_project_name() {
        assert!(is_valid_project_name("my-app"));
        assert!(is_valid_project_name("backend_api_v2"));
        assert!(is_valid_project_name("app123"));

        assert!(!is_valid_project_name(""));
        assert!(!is_valid_project_name("   "));
        assert!(!is_valid_project_name("../evil"));
        assert!(!is_valid_project_name("..\\evil"));
        assert!(!is_valid_project_name("app/sub"));
        assert!(!is_valid_project_name("app\\sub"));
        assert!(!is_valid_project_name("app name"));
        assert!(!is_valid_project_name("app$name"));
        assert!(!is_valid_project_name(&"a".repeat(101)));
        assert!(!is_valid_project_name(" app"), "surrounding whitespace is not trimmed away");
        assert!(!is_valid_project_name("app\n"));
        for reserved in ["con", "NUL", "Aux", "com1", "LPT9", "prn"] {
            assert!(!is_valid_project_name(reserved), "{}", reserved);
        }
        assert!(is_valid_project_name("console"));
        assert!(is_valid_project_name("com10"));
    }

    fn project_yaml(entries: &str) -> PynConfig {
        serde_yaml::from_str(&format!("projects:\n{}", entries)).unwrap()
    }

    #[test]
    fn a_broken_project_does_not_drop_a_valid_one_on_the_same_port() {
        let mut cfg = project_yaml(
            "  web:\n    cwd: /srv/web\n    port: 3000\n    cmd: node web.js\n  broken:\n    cwd: /srv/b\n    port: 3000\n",
        );
        let problems = cfg.validate_and_normalize();
        assert!(cfg.projects.contains_key("web"), "{:?}", problems);
        assert_eq!(problems.len(), 1, "{:?}", problems);
        assert!(problems[0].contains("broken"));
    }

    #[test]
    fn names_that_differ_only_in_case_keep_the_first() {
        let mut cfg = project_yaml(
            "  app:\n    cwd: /srv/a\n    port: 3000\n    cmd: a\n  App:\n    cwd: /srv/b\n    port: 3001\n    cmd: b\n",
        );
        let problems = cfg.validate_and_normalize();
        assert_eq!(cfg.projects.keys().collect::<Vec<_>>(), vec!["App"], "sorted order: 'App' < 'app'");
        assert!(problems[0].contains("differs only in case"), "{:?}", problems);
    }

    #[test]
    fn extreme_values_are_clamped_on_load_and_rejected_on_validate() {
        let mut cfg = project_yaml(
            "  app:\n    cwd: /srv/a\n    port: 3000\n    cmd: a\n    startup_timeout: 0\n    drain_timeout: 18446744073709551615\n    max_log_mb: 0\n    log_backups: 100000\n",
        );
        let problems = cfg.validate_and_normalize();
        let app = &cfg.projects["app"];
        assert_eq!(app.startup_timeout, 1);
        assert_eq!(app.drain_timeout, MAX_TIMEOUT_SECS);
        assert_eq!(app.max_log_mb, 1);
        assert_eq!(app.log_backups, MAX_LOG_BACKUPS);
        assert_eq!(problems.len(), 4, "{:?}", problems);

        let raw = ProjectConfig { name: "a".into(), port: Some(1), cmd: Some("x".into()), stop_timeout: u64::MAX, ..ProjectConfig::default() };
        assert!(raw.validate().unwrap_err().contains("stop_timeout"));
    }

    #[test]
    fn run_as_user_is_validated() {
        let base = ProjectConfig { name: "a".into(), port: Some(1), cmd: Some("x".into()), ..ProjectConfig::default() };
        for bad in ["", "-rf", "1000", "a b", "a;b", "x".repeat(33).as_str()] {
            let cfg = ProjectConfig { user: Some(bad.to_string()), ..base.clone() };
            assert!(cfg.validate().is_err(), "accepted user {:?}", bad);
        }
        let docker = ProjectConfig { image: Some("nginx".into()), user: Some("www-data".into()), ..base.clone() };
        assert!(docker.validate().unwrap_err().contains("docker"));
        let good = ProjectConfig { user: Some("www-data".into()), ..base.clone() };
        if cfg!(windows) {
            assert!(good.validate().unwrap_err().contains("Linux"));
        } else {
            assert!(good.validate().is_ok());
        }
    }

    #[test]
    fn min_uptime_zero_is_raised_to_the_floor() {
        let mut cfg = project_yaml("  app:
    cwd: /srv/a
    port: 3000
    cmd: a
    min_uptime: 0
");
        cfg.validate_and_normalize();
        assert_eq!(cfg.projects["app"].min_uptime, MIN_UPTIME_FLOOR_SECS);
    }

    #[test]
    fn health_check_values_cannot_inject_request_lines() {
        let base = ProjectConfig { name: "a".into(), port: Some(1), cmd: Some("x".into()), ..ProjectConfig::default() };
        let bad_path = ProjectConfig { health_check: "/\r\nX-Evil: 1".into(), ..base.clone() };
        assert!(bad_path.validate().is_err());
        let bad_host = ProjectConfig { health_check_host: Some("example.com\r\nX: y".into()), ..base.clone() };
        assert!(bad_host.validate().is_err());
        let zero_container = ProjectConfig { container_port: Some(0), ..base.clone() };
        assert!(zero_container.validate().is_err());
        assert!(base.validate().is_ok());
    }

    #[test]
    fn unsafe_global_settings_fall_back_to_defaults() {
        let mut cfg: PynConfig =
            serde_yaml::from_str("ipc_host: 0.0.0.0\nproxy_bind_host: localhost\nipc_port: 19500\n").unwrap();
        let problems = cfg.validate_and_normalize();
        assert_eq!(cfg.ipc_host, "127.0.0.1");
        assert_eq!(cfg.proxy_bind_host, "0.0.0.0");
        assert_eq!(cfg.ipc_port, 46800);
        assert_eq!(problems.len(), 3, "{:?}", problems);

        let mut v6: PynConfig = serde_yaml::from_str("ipc_host: '::1'\nproxy_bind_host: '::'\n").unwrap();
        assert!(v6.validate_and_normalize().is_empty());
        assert_eq!((v6.ipc_host.as_str(), v6.proxy_bind_host.as_str()), ("::1", "::"));

        let mut zero: PynConfig = serde_yaml::from_str("ipc_port: 0\n").unwrap();
        assert_eq!(zero.validate_and_normalize().len(), 1);
        assert_eq!(zero.ipc_port, 46800);
    }

    #[test]
    fn env_files_with_a_bom_or_utf16_are_read() {
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(b"FIRST=1\nSECOND=2\n");
        let vars = parse_env_text(&decode_env_text(&utf8_bom).unwrap());
        assert_eq!(vars.get("FIRST").map(String::as_str), Some("1"), "the BOM must not become part of the key");

        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("KEY=value\r\n".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(parse_env_text(&decode_env_text(&utf16).unwrap()).get("KEY").map(String::as_str), Some("value"));

        assert!(decode_env_text(&[0x41, 0xFF, 0x42]).is_err(), "not UTF-8 is an error, not an empty file");
    }

    #[test]
    fn unreadable_env_file_is_an_error() {
        let missing = std::env::temp_dir().join(format!("pyn_no_such_env_{}", std::process::id()));
        assert!(read_env_file(&missing).is_err());
        assert!(load_env_file(&missing).is_empty());
    }
}
