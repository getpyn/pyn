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
    /// Short syntax (`"8080:80"`, `6379`, `"127.0.0.1:8080:80/tcp"`) or long syntax (`{target, published}`).
    #[serde(default)]
    ports: Vec<serde_yaml::Value>,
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
        // Precedence: the x-pyn block, then pyn.* labels, then whatever the service's ports and image imply.
        // Labels without pyn.port (Traefik, etc.) fall through to inference instead of hiding the service.
        let from_labels = service.labels.as_ref().and_then(parse_labels_extension);
        let pyn_cfg = if let Some(ext) = service.pyn_extension {
            Some(ext)
        } else if from_labels.is_some() {
            from_labels
        } else if !service.ports.is_empty() || service.image.is_some() {
            let (published, target) = match service.ports.first().and_then(parse_port_mapping) {
                Some((published, target)) => (published, Some(target)),
                None => (None, Some(8000)),
            };
            let pub_p = published.unwrap_or_else(|| crate::config::find_free_public_port(3000));

            Some(PynExtensionConfig {
                port: pub_p,
                container_port: target,
                health_check: "/".to_string(),
                health_check_type: HealthCheckType::Tcp,
                startup_timeout: 45,
                drain_timeout: 10,
                graceful_restart: Some(true),
            })
        } else {
            None
        };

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
                health_check: ext.health_check,
                health_check_type: ext.health_check_type,
                startup_timeout: ext.startup_timeout,
                drain_timeout: ext.drain_timeout,
                log_file: Some(log_file),
                env: env_map,
                image: image_name,
                container_port: ext.container_port,
                ..ProjectConfig::default()
            };

            projects.insert(service_name, project);
        }
    }

    Ok(projects)
}

/// A YAML scalar as text: compose files freely mix `PORT: 8000`, `DEBUG: true` and `NAME: "x"`.
fn scalar_text(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// `(published, target)` of one compose port entry; `published` is `None` when Docker picks the host port.
/// Short syntax: `"80"`, `"8080:80"`, `"127.0.0.1:8080:80"`, `"[::1]:8080:80"`, each optionally with `/tcp`.
/// Long syntax: `{ target: 80, published: 8080 }`.
fn parse_port_mapping(entry: &serde_yaml::Value) -> Option<(Option<u16>, u16)> {
    if let serde_yaml::Value::Mapping(map) = entry {
        let field = |key: &str| map.get(serde_yaml::Value::String(key.to_string())).and_then(scalar_text);
        let target = field("target")?.trim().parse::<u16>().ok().filter(|p| *p != 0)?;
        let published = field("published").and_then(|p| p.trim().parse::<u16>().ok()).filter(|p| *p != 0);
        return Some((published, target));
    }
    let text = scalar_text(entry)?;
    let without_proto = text.split('/').next().unwrap_or(&text).trim();
    let parse = |part: &str| part.trim().parse::<u16>().ok().filter(|p| *p != 0);
    match without_proto.rsplit_once(':') {
        None => parse(without_proto).map(|port| (Some(port), port)),
        Some((host_part, target)) => {
            let target = parse(target)?;
            // The host part may itself be `ip:port`; only the text after its last ':' is the published port.
            let published = host_part.rsplit_once(':').map_or(host_part, |(_, port)| port);
            Some((parse(published), target))
        }
    }
}

fn parse_labels_extension(labels_val: &serde_yaml::Value) -> Option<PynExtensionConfig> {
    let labels: HashMap<String, String> = match labels_val {
        serde_yaml::Value::Mapping(map) => map
            .iter()
            .filter_map(|(k, v)| Some((k.as_str()?.to_string(), scalar_text(v)?)))
            .collect(),
        serde_yaml::Value::Sequence(items) => items
            .iter()
            .filter_map(|item| item.as_str()?.split_once('=').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
            .collect(),
        _ => return None,
    };
    let get = |key: &str| labels.get(key).map(|v| v.trim().to_string());
    let port = get("pyn.port")?.parse::<u16>().ok().filter(|p| *p != 0)?;
    let container_port = get("pyn.container_port").and_then(|p| p.parse().ok());
    let health_check = get("pyn.health_check").unwrap_or_else(|| "/healthz".to_string());
    let startup_timeout = get("pyn.startup_timeout").and_then(|t| t.trim_end_matches('s').parse().ok()).unwrap_or(45);
    let drain_timeout = get("pyn.drain_timeout").and_then(|t| t.trim_end_matches('s').parse().ok()).unwrap_or(15);
    Some(PynExtensionConfig {
        port,
        container_port,
        health_check,
        health_check_type: HealthCheckType::Http,
        startup_timeout,
        drain_timeout,
        graceful_restart: Some(true),
    })
}

fn extract_env_vars(val: &serde_yaml::Value, map: &mut HashMap<String, String>) {
    match val {
        serde_yaml::Value::Mapping(m) => {
            for (k, v) in m {
                // A key without a value (`KEY:`) means "take it from the host"; there is no host env to copy here.
                if let (Some(ks), Some(vs)) = (k.as_str(), scalar_text(v)) {
                    map.insert(ks.to_string(), vs);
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

    fn port(yaml: &str) -> Option<(Option<u16>, u16)> {
        parse_port_mapping(&serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn port_mappings_in_every_compose_form() {
        assert_eq!(port("\"8080:80\""), Some((Some(8080), 80)));
        assert_eq!(port("\"127.0.0.1:8080:80\""), Some((Some(8080), 80)));
        assert_eq!(port("\"[::1]:8080:80\""), Some((Some(8080), 80)));
        assert_eq!(port("\"8080:80/tcp\""), Some((Some(8080), 80)));
        assert_eq!(port("\"127.0.0.1::80\""), Some((None, 80)), "Docker picks the host port");
        assert_eq!(port("6379"), Some((Some(6379), 6379)), "an unquoted integer");
        assert_eq!(port("{target: 80, published: 8080}"), Some((Some(8080), 80)));
        assert_eq!(port("{target: 80, published: \"8080\", protocol: tcp}"), Some((Some(8080), 80)));
        assert_eq!(port("{target: 80}"), Some((None, 80)));
        assert_eq!(port("\"8000-8010:8000-8010\""), None, "ranges are not supported");
    }

    #[test]
    fn unrelated_labels_and_typed_env_values_are_kept() {
        let temp_dir = std::env::temp_dir().join(format!("pyn_compose_labels_{}", std::process::id()));
        let _ = fs::create_dir_all(&temp_dir);
        let compose_file = temp_dir.join("docker-compose.yml");
        let yaml = r#"
services:
  web:
    image: nginx:alpine
    ports: [ { target: 80, published: 8081 } ]
    labels:
      traefik.enable: "true"
    environment:
      PORT: 8000
      DEBUG: true
      NAME: web
      FROM_HOST:
  api:
    image: api:1
    labels:
      - "pyn.port=4000"
      - "pyn.container_port=8000"
  typed:
    image: typed:1
    labels:
      pyn.port: 4100
"#;
        fs::write(&compose_file, yaml).unwrap();
        let projects = parse_docker_compose(&compose_file, &temp_dir.join("logs")).unwrap();

        let web = projects.get("web").expect("a service with unrelated labels is not skipped");
        assert_eq!((web.port, web.container_port), (Some(8081), Some(80)));
        assert_eq!(web.env.get("PORT").map(String::as_str), Some("8000"));
        assert_eq!(web.env.get("DEBUG").map(String::as_str), Some("true"));
        assert!(!web.env.contains_key("FROM_HOST"));

        let api = projects.get("api").unwrap();
        assert_eq!((api.port, api.container_port), (Some(4000), Some(8000)));
        assert_eq!(projects.get("typed").unwrap().port, Some(4100), "an integer label value");
        let _ = fs::remove_dir_all(&temp_dir);
    }
}
