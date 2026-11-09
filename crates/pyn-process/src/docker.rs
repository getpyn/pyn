use std::collections::HashMap;
use std::fs::OpenOptions;
use std::process::Stdio;
use std::time::SystemTime;
use tokio::process::Command;
use tracing::{debug, error, info};

use pyn_core::{load_env_file, ProjectConfig};

pub struct RunningContainer {
    pub name: String,
    pub container_id: String,
    pub internal_port: u16,
    _log_task: Option<tokio::task::JoinHandle<()>>,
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

        // Pre-pull / check image to ensure it is ready
        let pull_status = Command::new("docker")
            .args(["pull", "--quiet", image])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        if let Ok(st) = pull_status {
            if !st.success() {
                debug!("[{}] docker pull returned status {:?}; will attempt to use local cache", config.name, st.code());
            }
        }

        // Merge environment: config.env_file + config.env
        let mut final_env = HashMap::new();
        if let Some(env_file_path) = &config.env_file {
            let loaded = load_env_file(env_file_path);
            for (k, v) in loaded {
                final_env.insert(k, v);
            }
        }
        for (k, v) in &config.env {
            final_env.insert(k.clone(), v.clone());
        }

        // Try spawning via bollard if available, otherwise CLI
        let container_id = Self::spawn_with_cli(
            &container_name,
            image,
            internal_port,
            container_port,
            &final_env,
            config.cmd.as_deref(),
        ).await?;

        info!("[{}] Docker container started successfully (ID: {})", config.name, container_id);

        // Stream logs into log_file so `pyn logs` displays live container output
        let log_task = if let Some(log_path) = &config.log_file {
            if let Some(parent) = log_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(file) = OpenOptions::new().create(true).append(true).open(log_path) {
                let cid = container_id.clone();
                let handle = tokio::spawn(async move {
                    let mut log_cmd = Command::new("docker");
                    log_cmd.args(["logs", "-f", &cid]);
                    if let Ok(f_clone) = file.try_clone() {
                        log_cmd.stdout(Stdio::from(file));
                        log_cmd.stderr(Stdio::from(f_clone));
                    }
                    let _ = log_cmd.status().await;
                });
                Some(handle)
            } else {
                None
            }
        } else {
            None
        };

        Ok(Self {
            name: config.name.clone(),
            container_id,
            internal_port,
            _log_task: log_task,
        })
    }

    async fn spawn_with_cli(
        container_name: &str,
        image: &str,
        internal_port: u16,
        container_port: u16,
        env: &HashMap<String, String>,
        cmd_override: Option<&str>,
    ) -> Result<String, std::io::Error> {
        // Ensure no stale container with this name exists
        let _ = Command::new("docker")
            .args(["rm", "-f", container_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;

        let mut cmd = Command::new("docker");
        cmd.args([
            "run",
            "-d",
            "--name",
            container_name,
            "-p",
            &format!("127.0.0.1:{}:{}", internal_port, container_port),
        ]);

        for (k, v) in env {
            cmd.args(["-e", &format!("{}={}", k, v)]);
        }
        cmd.args(["-e", &format!("PORT={}", container_port)]);

        cmd.arg(image);

        if let Some(custom_cmd) = cmd_override {
            for part in custom_cmd.split_whitespace() {
                cmd.arg(part);
            }
        }

        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let output = cmd.output().await?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            error!("Failed to start Docker container '{}': {}", container_name, err);
            return Err(std::io::Error::other(format!("docker run failed: {}", err)));
        }

        let container_id = String::from_utf8_lossy(&output.stdout)
            .trim()
            .chars()
            .take(12)
            .collect::<String>();

        Ok(container_id)
    }

    pub async fn get_memory_mb(&self) -> Option<f64> {
        let out = Command::new("docker")
            .args(["stats", "--no-stream", "--format", "{{.MemUsage}}", &self.container_id])
            .output()
            .await
            .ok()?;

        let txt = String::from_utf8_lossy(&out.stdout);
        // format is e.g. "23.4MiB / 512MiB"
        if let Some((used, _)) = txt.split_once('/') {
            let trimmed = used.trim();
            if let Some(s) = trimmed.strip_suffix("MiB").or_else(|| trimmed.strip_suffix("MB")) {
                return s.trim().parse::<f64>().ok();
            } else if let Some(s) = trimmed.strip_suffix("GiB").or_else(|| trimmed.strip_suffix("GB")) {
                return s.trim().parse::<f64>().map(|g| g * 1024.0).ok();
            } else if let Some(s) = trimmed.strip_suffix("KiB").or_else(|| trimmed.strip_suffix("KB")) {
                return s.trim().parse::<f64>().map(|k| k / 1024.0).ok();
            }
        }
        None
    }

    pub async fn terminate(&self, drain_secs: u64) {
        info!(
            "[{}] Draining Docker container {} for {}s before stopping...",
            self.name, self.container_id, drain_secs
        );

        let mut cmd = Command::new("docker");
        cmd.args(["stop", "-t", &drain_secs.to_string(), &self.container_id]);
        let _ = cmd.output().await;

        // Clean up container once stopped
        let _ = Command::new("docker").args(["rm", "-f", &self.container_id]).output().await;
        debug!("[{}] Docker container {} stopped and removed", self.name, self.container_id);
    }
}