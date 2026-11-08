use std::collections::HashMap;
use std::fs::OpenOptions;
use std::path::Path;
use std::process::Stdio;
use tokio::process::{Child, Command};
use tracing::info;

use pyn_core::ProjectConfig;

#[cfg(windows)]
use crate::windows_job::job::JobObject;

pub struct RunningProcess {
    pub name: String,
    pub pid: u32,
    pub internal_port: u16,
    pub child: Child,
    #[cfg(windows)]
    _job: Option<JobObject>,
}

impl RunningProcess {
    pub async fn spawn(
        config: &ProjectConfig,
        internal_port: u16,
    ) -> Result<Self, std::io::Error> {
        // 1. Run pre_start hook if configured
        if let Some(pre_cmd) = &config.pre_start {
            info!("[{}] Running pre_start hook: {}", config.name, pre_cmd);
            let status = run_shell_command(pre_cmd, &config.cwd, &config.env).await?;
            if !status.success() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    format!("pre_start hook failed with exit status {:?}", status.code()),
                ));
            }
        }

        // 2. Prepare log file
        let stdout_stdio = if let Some(log_path) = &config.log_file {
            if let Some(parent) = log_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)?;
            Stdio::from(file)
        } else {
            Stdio::null()
        };

        let stderr_stdio = if let Some(log_path) = &config.log_file {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)?;
            Stdio::from(file)
        } else {
            Stdio::null()
        };

        // 3. Command enrichment
        let cmd_str = config.cmd.clone().unwrap_or_else(|| "echo No command specified".to_string());
        let enriched_cmd = cmd_str.replace("{port}", &internal_port.to_string());

        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd.exe");
            c.args(["/C", &enriched_cmd]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", &enriched_cmd]);
            #[cfg(unix)]
            c.process_group(0); // Dedicated process group
            c
        };

        cmd.current_dir(&config.cwd);
        cmd.stdout(stdout_stdio);
        cmd.stderr(stderr_stdio);

        // Environment variables
        for (k, v) in &config.env {
            cmd.env(k, v);
        }
        cmd.env("PORT", internal_port.to_string());

        // 4. Spawn child process
        let child = cmd.spawn()?;
        let pid = child.id().unwrap_or(0);
        info!("[{}] Spawned process (PID: {}, Port: {})", config.name, pid, internal_port);

        // 5. Windows Job Object containment
        #[cfg(windows)]
        let job = {
            let max_bytes = config.max_memory_mb
                .filter(|&m| m > 0.0)
                .map(|m| (m * 1024.0 * 1024.0) as usize);
            if let Some(job) = JobObject::new(max_bytes) {
                if let Some(handle) = child.raw_handle() {
                    job.assign_process(handle);
                }
                Some(job)
            } else {
                None
            }
        };

        Ok(Self {
            name: config.name.clone(),
            pid,
            internal_port,
            child,
            #[cfg(windows)]
            _job: job,
        })
    }

    pub async fn terminate(&mut self, _drain_secs: u64) {
        info!("[{}] Terminating process (PID: {})...", self.name, self.pid);

        #[cfg(windows)]
        {
            // On Windows, the Job Object automatically terminates on close.
            // Also invoke child.kill() to notify immediately.
            let _ = self.child.kill().await;
        }

        #[cfg(unix)]
        {
            use crate::unix_subreaper::subreaper::kill_process_group;
            kill_process_group(self.pid, false); // SIGTERM

            let drain = tokio::time::sleep(Duration::from_secs(drain_secs));
            tokio::select! {
                _ = self.child.wait() => {
                    info!("[{}] Process exited gracefully", self.name);
                    return;
                }
                _ = drain => {
                    warn!("[{}] Drain timeout expired, sending SIGKILL", self.name);
                    kill_process_group(self.pid, true);
                    let _ = self.child.wait().await;
                }
            }
        }
    }
}

pub(crate) async fn run_shell_command(
    cmd_str: &str,
    cwd: &str,
    env: &HashMap<String, String>,
) -> std::io::Result<std::process::ExitStatus> {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd.exe");
        c.args(["/C", cmd_str]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", cmd_str]);
        c
    };

    if !cwd.is_empty() && Path::new(cwd).exists() {
        cmd.current_dir(cwd);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }

    cmd.status().await
}
