use std::collections::HashMap;
use std::time::SystemTime;
use bollard::models::{ContainerCreateBody, HostConfig, PortBinding};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, StartContainerOptions, StatsOptionsBuilder,
    StopContainerOptionsBuilder, WaitContainerOptionsBuilder,
};
use bollard::Docker;
use futures_util::{StreamExt, TryStreamExt};
use tokio::io::AsyncWriteExt;
use tracing::{debug, error, info, warn};

use pyn_core::{load_env_file, ProjectConfig};

pub struct RunningContainer {
    pub name: String,
    pub container_id: String,
    pub internal_port: u16,
    log_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for RunningContainer {
    fn drop(&mut self) {
        if let Some(handle) = self.log_task.take() {
            handle.abort();
        }
    }
}

/// Connects to the local Docker Engine via named pipe (Windows) or Unix socket (Linux/macOS),
/// honoring `DOCKER_HOST` if set. Does not depend on the `docker` CLI binary or `PATH`.
pub(crate) async fn connect_docker() -> Result<Docker, std::io::Error> {
    if let Ok(client) = Docker::connect_with_defaults() {
        if client.ping().await.is_ok() {
            return Ok(client);
        }
    }

    #[cfg(windows)]
    if std::env::var_os("DOCKER_HOST").is_none() {
        if let Ok(client) = Docker::connect_with_named_pipe(
            r"\\.\pipe\dockerDesktopLinuxEngine",
            120,
            bollard::API_DEFAULT_VERSION,
        ) {
            if client.ping().await.is_ok() {
                return Ok(client);
            }
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::NotConnected,
        "Cannot connect to Docker Engine (is Docker Desktop / dockerd running?)",
    ))
}

fn memory_mb_from_stats(mem: &bollard::models::ContainerMemoryStats) -> Option<f64> {
    let usage = mem.usage?;
    let cache = mem
        .stats
        .as_ref()
        .and_then(|s| s.get("inactive_file").or_else(|| s.get("cache")))
        .copied()
        .unwrap_or(0);
    let used_bytes = usage.saturating_sub(cache);
    Some(used_bytes as f64 / (1024.0 * 1024.0))
}

fn has_explicit_tag_or_digest(image: &str) -> bool {
    image.contains('@')
        || image.rsplit('/').next().is_some_and(|last| last.contains(':'))
}

/// Queries one-shot memory usage (in MB) for a running container via the Docker Engine API.
pub(crate) async fn get_container_memory_mb(container_id: &str) -> Option<f64> {
    let docker = connect_docker().await.ok()?;
    let opts = StatsOptionsBuilder::new()
        .stream(false)
        .one_shot(true)
        .build();
    let mut stream = docker.stats(container_id, Some(opts));
    if let Some(Ok(stats)) = stream.next().await {
        return stats.memory_stats.as_ref().and_then(memory_mb_from_stats);
    }
    None
}

/// Waits until a container stops running via the Docker Engine API.
pub(crate) async fn wait_for_container_exit(container_id: &str) {
    let Ok(docker) = connect_docker().await else {
        return;
    };
    let opts = WaitContainerOptionsBuilder::new()
        .condition("not-running")
        .build();
    let mut stream = docker.wait_container(container_id, Some(opts));
    let _ = stream.next().await;
}

fn extract_first_exposed_port(exposed_ports: Option<&[String]>) -> Option<u16> {
    exposed_ports?.iter().find_map(|entry| {
        let port_str = entry.split('/').next().unwrap_or(entry).trim();
        port_str.parse::<u16>().ok()
    })
}

async fn pull_image(docker: &Docker, image: &str) -> Result<(), bollard::errors::Error> {
    let mut pull_builder = CreateImageOptionsBuilder::new().from_image(image);
    if !has_explicit_tag_or_digest(image) {
        pull_builder = pull_builder.tag("latest");
    }
    let pull_opts = pull_builder.build();
    docker
        .create_image(Some(pull_opts), None, None)
        .try_collect::<Vec<_>>()
        .await
        .map(|_| ())
}

/// Verifies Docker Engine is running and `image` exists locally (or can be pulled).
/// Returns the first `ExposedPorts` port if declared in the image manifest.
pub async fn verify_docker_and_image(image: &str) -> Result<Option<u16>, std::io::Error> {
    let docker = connect_docker().await?;

    let inspect = match docker.inspect_image(image).await {
        Ok(info) => info,
        Err(_) => {
            if let Err(pull_err) = pull_image(&docker, image).await {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "Docker image '{}' not found locally and could not be pulled: {}",
                        image, pull_err
                    ),
                ));
            }
            docker.inspect_image(image).await.map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("Docker image '{}' not found after pull: {}", image, e),
                )
            })?
        }
    };

    let exposed = extract_first_exposed_port(
        inspect
            .config
            .as_ref()
            .and_then(|c| c.exposed_ports.as_deref()),
    );
    Ok(exposed)
}

impl RunningContainer {
    pub async fn spawn(
        config: &ProjectConfig,
        internal_port: u16,
        image_override: Option<&str>,
    ) -> Result<Self, std::io::Error> {
        let image = image_override
            .or(config.image.as_deref())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("Project '{}' has type docker but no image specified", config.name),
                )
            })?;

        let docker = connect_docker().await?;

        let container_port = config.container_port.unwrap_or(config.port.unwrap_or(8000));
        let ts = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let container_name = format!("pyn-{}-{}-{}", config.name, internal_port, ts);

        info!(
            "[{}] Preparing Docker container '{}' (Image: {}, Port: {}->{})",
            config.name, container_name, image, internal_port, container_port
        );

        // Attempt to pull latest image; if pull fails (e.g. local-only image or offline),
        // verify whether the image exists in the local Docker cache.
        if let Err(pull_err) = pull_image(&docker, image).await {
            debug!(
                "[{}] Image pull for '{}' failed ({}); checking local Docker image cache",
                config.name, image, pull_err
            );
            if let Err(inspect_err) = docker.inspect_image(image).await {
                return Err(std::io::Error::other(format!(
                    "Image '{}' could not be pulled ({}) and was not found locally ({})",
                    image, pull_err, inspect_err
                )));
            }
        }

        // Merge environment: config.env_file + config.env + PORT
        let mut final_env = HashMap::new();
        if let Some(env_file_path) = &config.env_file {
            for (k, v) in load_env_file(env_file_path) {
                final_env.insert(k, v);
            }
        }
        for (k, v) in &config.env {
            final_env.insert(k.clone(), v.clone());
        }
        final_env.insert("PORT".to_string(), container_port.to_string());

        let container_id = Self::spawn_with_bollard(
            &docker,
            &container_name,
            image,
            internal_port,
            container_port,
            &final_env,
            config.cmd.as_deref(),
        )
        .await?;

        info!(
            "[{}] Docker container started successfully (ID: {})",
            config.name, container_id
        );

        // Stream container logs asynchronously into log_file so `pyn logs` works live
        let log_task = if let Some(log_path) = config.log_file.clone() {
            let cid = container_id.clone();
            let proj_name = config.name.clone();
            Some(tokio::spawn(async move {
                if let Some(parent) = log_path.parent() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                let mut file = match tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path)
                    .await
                {
                    Ok(f) => f,
                    Err(e) => {
                        warn!("[{}] Failed to open log file {:?}: {}", proj_name, log_path, e);
                        return;
                    }
                };

                let opts = LogsOptionsBuilder::new()
                    .follow(true)
                    .stdout(true)
                    .stderr(true)
                    .build();
                let mut stream = docker.logs(&cid, Some(opts));
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(output) => {
                            if file.write_all(output.as_ref()).await.is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            debug!("[{}] Container log stream ended: {}", proj_name, e);
                            break;
                        }
                    }
                }
            }))
        } else {
            None
        };

        Ok(Self {
            name: config.name.clone(),
            container_id,
            internal_port,
            log_task,
        })
    }

    async fn spawn_with_bollard(
        docker: &Docker,
        container_name: &str,
        image: &str,
        internal_port: u16,
        container_port: u16,
        env: &HashMap<String, String>,
        cmd_override: Option<&str>,
    ) -> Result<String, std::io::Error> {
        // Ensure no stale container with this name exists
        let rm_opts = RemoveContainerOptionsBuilder::new().force(true).build();
        let _ = docker.remove_container(container_name, Some(rm_opts)).await;

        let port_key = format!("{}/tcp", container_port);
        let mut port_bindings = HashMap::new();
        port_bindings.insert(
            port_key.clone(),
            Some(vec![PortBinding {
                host_ip: Some("127.0.0.1".to_string()),
                host_port: Some(internal_port.to_string()),
            }]),
        );

        let env_vec: Vec<String> = env.iter().map(|(k, v)| format!("{}={}", k, v)).collect();

        let cmd_vec: Option<Vec<String>> = cmd_override
            .map(split_shell_args)
            .filter(|v| !v.is_empty());

        let body = ContainerCreateBody {
            image: Some(image.to_string()),
            env: Some(env_vec),
            cmd: cmd_vec,
            exposed_ports: Some(vec![port_key]),
            host_config: Some(HostConfig {
                port_bindings: Some(port_bindings),
                ..Default::default()
            }),
            ..Default::default()
        };

        let create_opts = CreateContainerOptionsBuilder::new()
            .name(container_name)
            .build();
        let created = docker
            .create_container(Some(create_opts), body)
            .await
            .map_err(|e| {
                error!("Failed to create Docker container '{}': {}", container_name, e);
                std::io::Error::other(format!("docker create_container failed: {}", e))
            })?;

        if let Err(e) = docker
            .start_container(&created.id, None::<StartContainerOptions>)
            .await
        {
            error!("Failed to start Docker container '{}': {}", container_name, e);
            let cleanup_opts = RemoveContainerOptionsBuilder::new().force(true).build();
            let _ = docker.remove_container(&created.id, Some(cleanup_opts)).await;
            return Err(std::io::Error::other(format!("docker start_container failed: {}", e)));
        }

        let short_id = created.id.chars().take(12).collect::<String>();
        Ok(short_id)
    }

    pub async fn get_memory_mb(&self) -> Option<f64> {
        get_container_memory_mb(&self.container_id).await
    }

    pub async fn terminate(&self, drain_secs: u64) {
        info!(
            "[{}] Draining Docker container {} for {}s before stopping...",
            self.name, self.container_id, drain_secs
        );

        if let Some(handle) = &self.log_task {
            handle.abort();
        }

        match connect_docker().await {
            Ok(docker) => {
                let stop_opts = StopContainerOptionsBuilder::new()
                    .t(drain_secs.min(i32::MAX as u64) as i32)
                    .build();
                let _ = docker.stop_container(&self.container_id, Some(stop_opts)).await;

                let rm_opts = RemoveContainerOptionsBuilder::new().force(true).build();
                let _ = docker.remove_container(&self.container_id, Some(rm_opts)).await;
                debug!("[{}] Docker container {} stopped and removed", self.name, self.container_id);
            }
            Err(e) => {
                warn!(
                    "[{}] Could not connect to Docker to terminate container {}: {}",
                    self.name, self.container_id, e
                );
            }
        }
    }
}

pub(crate) fn split_shell_args(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;

    for c in s.chars() {
        if escaped {
            current.push(c);
            escaped = false;
        } else if c == '\\' && !in_single_quote {
            escaped = true;
        } else if c == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
        } else if c == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
        } else if c.is_whitespace() && !in_single_quote && !in_double_quote {
            if !current.is_empty() {
                args.push(current.clone());
                current.clear();
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::ContainerMemoryStats;

    #[test]
    fn test_split_shell_args() {
        let args = split_shell_args("python -c \"import sys; print('hello')\" --port 8080");
        assert_eq!(args, vec!["python", "-c", "import sys; print('hello')", "--port", "8080"]);

        let single = split_shell_args("app --msg 'hello world'");
        assert_eq!(single, vec!["app", "--msg", "hello world"]);
    }

    #[test]
    fn test_has_explicit_tag_or_digest() {
        assert!(!has_explicit_tag_or_digest("nginx"));
        assert!(!has_explicit_tag_or_digest("localhost:5000/myuser/api"));
        assert!(has_explicit_tag_or_digest("sms-plugin:latest"));
        assert!(has_explicit_tag_or_digest("localhost:5000/myuser/api:v2"));
        assert!(has_explicit_tag_or_digest("nginx@sha256:abcdef"));
    }

    #[test]
    fn test_memory_mb_from_stats() {
        let mut stats_v2 = HashMap::new();
        stats_v2.insert("inactive_file".to_string(), 10 * 1024 * 1024);
        let mem = ContainerMemoryStats {
            usage: Some(50 * 1024 * 1024),
            stats: Some(stats_v2),
            ..Default::default()
        };
        assert_eq!(memory_mb_from_stats(&mem), Some(40.0));

        let mem_empty = ContainerMemoryStats::default();
        assert_eq!(memory_mb_from_stats(&mem_empty), None);
    }

    #[test]
    fn test_extract_first_exposed_port() {
        let ports = vec!["8000/tcp".to_string(), "8443/tcp".to_string()];
        assert_eq!(extract_first_exposed_port(Some(&ports)), Some(8000));
        assert_eq!(extract_first_exposed_port(None), None);
        let invalid = vec!["abc/tcp".to_string()];
        assert_eq!(extract_first_exposed_port(Some(&invalid)), None);
    }
}
