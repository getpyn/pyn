use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::config::{ConfigError, HealthCheckType, ProjectConfig};

#[derive(Debug, Deserialize)]
struct RawComposeFile {
    #[serde(default)]
    services: HashMap<String, RawComposeService>,
}

#[derive(Debug, Deserialize)]
struct RawComposeService {
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    ports: Vec<String>,
    #[serde(default)]
    environment: Option<serde_yaml::Value>,
    #[serde(default)]
    command: Option<serde_yaml::Value>,
    #[serde(default)]
    labels: Option<serde_yaml::Value>,
    #[serde(rename = "x-pyn")]
    pyn_extension: Option<PynExtensionConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PynExtensionConfig {
    pub port: u16,
    #[serde(default)]
    pub container_port: Option<u16>,
    #[serde(default = "default_health")]
    pub health_check: String,
    #[serde(default)]
    pub health_check_type: HealthCheckType,
    #[serde(default = "default_timeout")]
    pub startup_timeout: u64,
    #[serde(default = "default_drain")]
    pub drain_timeout: u64,
    #[serde(default)]
    pub graceful_restart: Option<bool>,
}

fn default_health() -> String { "/healthz".to_string() }
fn default_timeout() -> u64 { 45 }
fn default_drain() -> u64 { 15 }

pub fn parse_docker_compose<P: AsRef<Path>>(
    path: P,
    log_dir: &Path,
) -> Result<HashMap<String, ProjectConfig>, ConfigError> {
    let p = path.as_ref();
    let content = fs::read_to_string(p)
        .map_err(|e| ConfigError::Io(p.to_path_buf(), e))?;

    let compose: RawComposeFile = serde_yaml::from_str(&content)
        .map_err(|e| ConfigError::Yaml(p.to_path_buf(), e))?;

    let mut projects = HashMap::new();

    for (service_name, service) in compose.services {
        let mut pyn_cfg = None;

        // 1. Check for x-pyn extension block
        if let Some(ext) = service.pyn_extension {
            pyn_cfg = Some(ext);
        } else if let Some(labels_val) = &service.labels {
            // 2. Check for Docker labels (e.g. pyn.enable = true)
            pyn_cfg = parse_labels_extension(labels_val);
        } else if !service.ports.is_empty() || service.image.is_some() {
            // 3. Auto-infer from standard docker-compose service
            let (pub_p, cont_p) = if let Some(first_port) = service.ports.first() {
                if let Some((p1, p2)) = first_port.split_once(':') {
                    let pub_p = p1.trim().parse::<u16>().unwrap_or_else(|_| crate::config::find_free_public_port(3000));
                    let cont_p = p2.trim().parse::<u16>().unwrap_or(pub_p);
                    (pub_p, Some(cont_p))
                } else if let Ok(p) = first_port.trim().parse::<u16>() {
                    (p, Some(p))
                } else {
                    (crate::config::find_free_public_port(3000), Some(8000))
                }
            } else {
                (crate::config::find_free_public_port(3000), Some(8000))
            };

            pyn_cfg = Some(PynExtensionConfig {
                port: pub_p,
                container_port: cont_p,
                health_check: "/".to_string(),
                health_check_type: HealthCheckType::Tcp,
                startup_timeout: 45,
                drain_timeout: 10,
                graceful_restart: Some(true),
            });
        }

        if let Some(ext) = pyn_cfg {
            let mut env_map = HashMap::new();
            if let Some(env_val) = service.environment {
                extract_env_vars(&env_val, &mut env_map);
            }

            let cmd_str = service.command.and_then(|c| match c {
                serde_yaml::Value::String(s) => Some(s),
                serde_yaml::Value::Sequence(seq) => {
                    let parts: Vec<String> = seq.into_iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
                    if parts.is_empty() { None } else { Some(parts.join(" ")) }
                }
                _ => None,
            });

            let log_file = log_dir.join(format!("{}.log", service_name));

            let image_name = service.image.or_else(|| Some(format!("{}:latest", service_name)));

            let project = ProjectConfig {
                name: service_name.clone(),
                cwd: p.parent().unwrap_or(Path::new(".")).to_string_lossy().to_string(),
                cmd: cmd_str,
                port: Some(ext.port),
                runtime: Some("docker".to_string()),
                graceful_restart: ext.graceful_restart.unwrap_or(true),
                restart_on_crash: true,
                restart_backoff_seconds: 5,
                restart_backoff_factor: 2.0,
                max_restarts: 3,
                health_check: ext.health_check,
                health_check_type: ext.health_check_type,
                startup_timeout: ext.startup_timeout,
                drain_timeout: ext.drain_timeout,
                log_file: Some(log_file),
                env: env_map,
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
                image: image_name,
                container_port: ext.container_port,
            };

            projects.insert(service_name, project);
        }
    }

    Ok(projects)
}

fn parse_labels_extension(labels_val: &serde_yaml::Value) -> Option<PynExtensionConfig> {
    match labels_val {
        serde_yaml::Value::Mapping(map) => {
            let get_str = |key: &str| -> Option<String> {
                map.get(serde_yaml::Value::String(key.to_string()))
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
            };

            let enabled = get_str("pyn.enable").map(|v| v == "true" || v == "1").unwrap_or(false);
            let port_str = get_str("pyn.port")?;
            let port = port_str.parse::<u16>().ok()?;

            let container_port = get_str("pyn.container_port").and_then(|p| p.parse().ok());
            let health_check = get_str("pyn.health_check").unwrap_or_else(|| "/healthz".to_string());
            let startup_timeout = get_str("pyn.startup_timeout").and_then(|t| t.trim_end_matches('s').parse().ok()).unwrap_or(45);
            let drain_timeout = get_str("pyn.drain_timeout").and_then(|t| t.trim_end_matches('s').parse().ok()).unwrap_or(15);

            if enabled || !port_str.is_empty() {
                Some(PynExtensionConfig {
                    port,
                    container_port,
                    health_check,
                    health_check_type: HealthCheckType::Http,
                    startup_timeout,
                    drain_timeout,
                    graceful_restart: Some(true),
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn extract_env_vars(val: &serde_yaml::Value, map: &mut HashMap<String, String>) {
    match val {
        serde_yaml::Value::Mapping(m) => {
            for (k, v) in m {
                if let (Some(ks), Some(vs)) = (k.as_str(), v.as_str()) {
                    map.insert(ks.to_string(), vs.to_string());
                }
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                if let Some(s) = item.as_str() {
                    if let Some((k, v)) = s.split_once('=') {
                        map.insert(k.trim().to_string(), v.trim().to_string());
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_standard_compose_without_xpyn() {
        let temp_dir = std::env::temp_dir().join(format!("pyn_compose_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&temp_dir);
        let compose_file = temp_dir.join("docker-compose.yml");
        let yaml = r#"
version: '3.8'
services:
  web:
    image: nginx:alpine
    ports:
      - "8080:80"
    environment:
      - NODE_ENV=production
  worker:
    image: redis:alpine
    ports:
      - "6379"
"#;
        fs::write(&compose_file, yaml).unwrap();

        let log_dir = temp_dir.join("logs");
        let projects = parse_docker_compose(&compose_file, &log_dir).unwrap();
        assert_eq!(projects.len(), 2);

        let web = projects.get("web").unwrap();
        assert_eq!(web.name, "web");
        assert_eq!(web.port, Some(8080));
        assert_eq!(web.container_port, Some(80));
        assert_eq!(web.image.as_deref(), Some("nginx:alpine"));
        assert_eq!(web.env.get("NODE_ENV").map(|s| s.as_str()), Some("production"));

        let worker = projects.get("worker").unwrap();
        assert_eq!(worker.port, Some(6379));
        assert_eq!(worker.container_port, Some(6379));

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
