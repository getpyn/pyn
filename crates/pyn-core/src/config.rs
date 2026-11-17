use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use thiserror::Error;

use crate::path::get_default_log_dir;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub cmd: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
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
    #[serde(default = "default_health_check")]
    pub health_check: String,
    #[serde(default)]
    pub health_check_type: HealthCheckType,
    #[serde(default = "default_startup_timeout")]
    pub startup_timeout: u64,
    #[serde(default = "default_drain_timeout")]
    pub drain_timeout: u64,
    #[serde(default)]
    pub log_file: Option<PathBuf>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub env_file: Option<PathBuf>,
    #[serde(default)]
    pub pre_start: Option<String>,
    #[serde(default)]
    pub post_start: Option<String>,
    #[serde(default = "default_max_log_mb")]
    pub max_log_mb: u64,
    #[serde(default = "default_log_backups")]
    pub log_backups: u32,
    #[serde(default = "default_true")]
    pub kill_orphans_on_start: bool,
    #[serde(default = "default_max_memory_mb")]
    pub max_memory_mb: Option<f64>,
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
}

fn default_true() -> bool { true }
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
fn default_max_memory_mb() -> Option<f64> { Some(512.0) }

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
}

fn default_log_dir() -> PathBuf { get_default_log_dir() }
fn default_ipc_host() -> String { "127.0.0.1".to_string() }
fn default_ipc_port() -> u16 { 46800 }
fn default_internal_start() -> u16 { 19000 }
fn default_internal_end() -> u16 { 19999 }

impl Default for PynConfig {
    fn default() -> Self {
        PynConfig {
            log_dir: default_log_dir(),
            ipc_host: default_ipc_host(),
            ipc_port: default_ipc_port(),
            projects: HashMap::new(),
            internal_port_range_start: default_internal_start(),
            internal_port_range_end: default_internal_end(),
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

        config.validate_and_normalize(p)?;
        Ok(config)
    }

    pub fn validate_and_normalize<P: AsRef<Path>>(&mut self, _config_path: P) -> Result<(), ConfigError> {
        let mut assigned_ports: HashMap<u16, String> = HashMap::new();

        for (name, p_cfg) in self.projects.iter_mut() {
            p_cfg.name = name.clone();

            let port = p_cfg.port.ok_or_else(|| {
                ConfigError::Validation(format!("Project '{}' must specify a 'port'", name))
            })?;

            if let Some(existing) = assigned_ports.get(&port) {
                return Err(ConfigError::Validation(format!(
                    "Port {} is already assigned to project '{}'",
                    port, existing
                )));
            }
            assigned_ports.insert(port, name.clone());

            if p_cfg.log_file.is_none() {
                p_cfg.log_file = Some(self.log_dir.join(format!("{}.log", name)));
            }
        }

        Ok(())
    }
}

/// Loads a project-local `pyn.yaml` from a specific path.
pub fn load_single_project_file<P: AsRef<Path>>(path: P) -> Result<ProjectConfig, ConfigError> {
    let p = path.as_ref();
    let content = fs::read_to_string(p).map_err(|e| ConfigError::Io(p.to_path_buf(), e))?;

    // Try parsing as raw ProjectConfig
    if let Ok(mut proj) = serde_yaml::from_str::<ProjectConfig>(&content) {
        if proj.name.is_empty() {
            proj.name = p.parent().and_then(|pr| pr.file_name()).map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| "app".to_string());
        }
        if proj.cwd.is_empty() {
            proj.cwd = p.parent().unwrap_or(Path::new(".")).to_string_lossy().to_string();
        }
        if proj.port.is_none() {
            proj.port = Some(find_free_public_port(3000));
        }
        if proj.log_file.is_none() {
            proj.log_file = Some(get_default_log_dir().join(format!("{}.log", proj.name)));
        }
        return Ok(proj);
    }

    // Try parsing as wrapped { "project": ProjectConfig } or { "projects": { "name": ProjectConfig } }
    #[derive(Deserialize)]
    struct WrappedConfig {
        project: Option<ProjectConfig>,
        projects: Option<HashMap<String, ProjectConfig>>,
    }

    if let Ok(wrapped) = serde_yaml::from_str::<WrappedConfig>(&content) {
        if let Some(mut proj) = wrapped.project {
            if proj.name.is_empty() {
                proj.name = p.parent().and_then(|pr| pr.file_name()).map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| "app".to_string());
            }
            if proj.cwd.is_empty() {
                proj.cwd = p.parent().unwrap_or(Path::new(".")).to_string_lossy().to_string();
            }
            if proj.port.is_none() {
                proj.port = Some(find_free_public_port(3000));
            }
            if proj.log_file.is_none() {
                proj.log_file = Some(get_default_log_dir().join(format!("{}.log", proj.name)));
            }
            return Ok(proj);
        }
        if let Some(projects) = wrapped.projects {
            if let Some((name, mut proj)) = projects.into_iter().next() {
                proj.name = name;
                if proj.cwd.is_empty() {
                    proj.cwd = p.parent().unwrap_or(Path::new(".")).to_string_lossy().to_string();
                }
                if proj.port.is_none() {
                    proj.port = Some(find_free_public_port(3000));
                }
                if proj.log_file.is_none() {
                    proj.log_file = Some(get_default_log_dir().join(format!("{}.log", proj.name)));
                }
                return Ok(proj);
            }
        }
    }

    Err(ConfigError::Validation(format!("Could not parse valid project configuration from {:?}", p)))
}

impl Default for ProjectConfig {
    fn default() -> Self {
        ProjectConfig {
            name: String::new(),
            cwd: String::new(),
            cmd: None,
            port: None,
            runtime: None,
            graceful_restart: true,
            restart_on_crash: true,
            restart_backoff_seconds: default_backoff(),
            restart_backoff_factor: default_backoff_factor(),
            max_restarts: default_max_restarts(),
            health_check: default_health_check(),
            health_check_type: HealthCheckType::Tcp,
            startup_timeout: default_startup_timeout(),
            drain_timeout: default_drain_timeout(),
            log_file: None,
            env: HashMap::new(),
            env_file: None,
            pre_start: None,
            post_start: None,
            max_log_mb: default_max_log_mb(),
            log_backups: default_log_backups(),
            kill_orphans_on_start: true,
            max_memory_mb: default_max_memory_mb(),
            warning_threshold: default_warning_threshold(),
            restart_threshold: default_restart_threshold(),
            kill_threshold: default_kill_threshold(),
            image: None,
            container_port: None,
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
            graceful_restart: true,
            restart_on_crash: true,
            restart_backoff_seconds: 5,
            restart_backoff_factor: 2.0,
            max_restarts: 3,
            health_check: "/".to_string(),
            health_check_type: health_type,
            startup_timeout,
            drain_timeout: 10,
            log_file: None,
            env: HashMap::new(),
            env_file: None,
            pre_start: None,
            post_start: None,
            max_log_mb: 20,
            log_backups: 5,
            kill_orphans_on_start: true,
            max_memory_mb: Some(512.0),
            warning_threshold: 0.8,
            restart_threshold: 0.9,
            kill_threshold: 1.0,
            image: None,
            container_port: None,
        }
    }
}

/// Auto-detects runtime, framework, and command in a given folder with zero prior configuration.
pub fn auto_detect_project_in_dir(dir: &Path) -> Result<ProjectConfig, ConfigError> {
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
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
            "python manage.py runserver 0.0.0.0:{port}".to_string()
        } else if canonical.join("main.py").exists() {
            "uvicorn main:app --host 0.0.0.0 --port {port}".to_string()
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
            None,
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

/// Finds the next free TCP port starting at `start_port` (e.g. 3000, 3001, etc.)
pub fn find_free_public_port(start_port: u16) -> u16 {
    for port in start_port..=start_port + 1000 {
        if let Ok(listener) = TcpListener::bind(format!("127.0.0.1:{}", port)) {
            drop(listener);
            return port;
        }
    }
    start_port
}

pub fn is_valid_project_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 100 {
        return false;
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
        return false;
    }
    trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn load_env_file<P: AsRef<Path>>(filepath: P) -> HashMap<String, String> {
    let mut env_vars = HashMap::new();
    let content = match fs::read_to_string(filepath) {
        Ok(c) => c,
        Err(_) => return env_vars,
    };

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
        assert_eq!(cfg.max_memory_mb, Some(512.0));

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
    }
}
