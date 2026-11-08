use std::process::Stdio;
use tokio::process::Command;
use tracing::{debug, error, info};

use pyn_core::ProjectConfig;

pub struct RunningContainer {
    pub name: String,
    pub container_id: String,
    pub internal_port: u16,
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
        let container_name = format!("pyn-{}-{}", config.name, internal_port);

        info!(
            "[{}] Spawning Docker container '{}' (Image: {}, Port: {}->{})",
            config.name, container_name, image, internal_port, container_port
        );

        let mut cmd = Command::new("docker");
        cmd.args([
            "run",
            "-d",
            "--rm",
            "--name",
            &container_name,
            "-p",
            &format!("127.0.0.1:{}:{}", internal_port, container_port),
        ]);

        for (k, v) in &config.env {
            cmd.args(["-e", &format!("{}={}", k, v)]);
        }
        cmd.args(["-e", &format!("PORT={}", container_port)]);

        cmd.arg(image);

        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let output = cmd.output().await?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            error!("[{}] Failed to start Docker container: {}", config.name, err);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("docker run failed: {}", err),
            ));
        }

        let container_id = String::from_utf8_lossy(&output.stdout)
            .trim()
            .chars()
            .take(12)
            .collect::<String>();

        info!("[{}] Docker container started (ID: {})", config.name, container_id);

        Ok(Self {
            name: config.name.clone(),
            container_id,
            internal_port,
        })
    }

    pub async fn terminate(&self, drain_secs: u64) {
        info!(
            "[{}] Draining Docker container {} for {}s before stopping...",
            self.name, self.container_id, drain_secs
        );
        tokio::time::sleep(std::time::Duration::from_secs(drain_secs)).await;

        let mut cmd = Command::new("docker");
        cmd.args(["stop", "-t", "5", &self.container_id]);
        let _ = cmd.output().await;
        debug!("[{}] Docker container {} stopped", self.name, self.container_id);
    }
}
