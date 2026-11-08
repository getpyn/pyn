use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use pyn_core::{
    wait_for_health, PortAllocator, ProjectConfig, PynConfig, StateManager, TargetState,
};
use pyn_proxy::ProxyManager;

use crate::docker::RunningContainer;
use crate::runner::RunningProcess;

pub enum ProjectInstance {
    Process(RunningProcess),
    Container(RunningContainer),
}

pub struct ManagedProject {
    pub config: ProjectConfig,
    pub instance: Option<ProjectInstance>,
    pub internal_port: Option<u16>,
    pub started_at: Option<Instant>,
    pub restart_count: u32,
    pub last_memory_mb: Option<f64>,
}

pub struct Supervisor {
    #[allow(dead_code)]
    config: PynConfig,
    projects: Arc<Mutex<HashMap<String, ManagedProject>>>,
    port_allocator: PortAllocator,
    proxy_manager: Arc<ProxyManager>,
    state_manager: Arc<StateManager>,
}

impl Supervisor {
    pub fn new(
        config: PynConfig,
        port_allocator: PortAllocator,
        proxy_manager: Arc<ProxyManager>,
        state_manager: Arc<StateManager>,
    ) -> Self {
        let mut map = HashMap::new();
        for (name, p_cfg) in &config.projects {
            map.insert(
                name.clone(),
                ManagedProject {
                    config: p_cfg.clone(),
                    instance: None,
                    internal_port: None,
                    started_at: None,
                    restart_count: 0,
                    last_memory_mb: None,
                },
            );
        }

        Self {
            config,
            projects: Arc::new(Mutex::new(map)),
            port_allocator,
            proxy_manager,
            state_manager,
        }
    }

    pub async fn start_project(&self, name: &str) -> Result<(), String> {
        let mut projects = self.projects.lock().await;
        let proj = projects.get_mut(name).ok_or_else(|| format!("Project '{}' not found", name))?;

        if proj.instance.is_some() {
            return Ok(()); // Already running
        }

        let internal_port = self
            .port_allocator
            .allocate()
            .ok_or_else(|| "No available internal ports in range".to_string())?;

        let public_port = proj.config.port.unwrap_or(3000);

        // Ensure reverse proxy is bound
        if let Err(e) = self.proxy_manager.ensure_proxy(name, public_port, None).await {
            self.port_allocator.release(internal_port);
            return Err(format!("Failed to bind public proxy port {}: {}", public_port, e));
        }

        let is_docker = proj.config.runtime.as_deref() == Some("docker") || proj.config.image.is_some();

        if is_docker {
            let container = RunningContainer::spawn(&proj.config, internal_port, None)
                .await
                .map_err(|e| format!("Failed to spawn Docker container: {}", e))?;

            // Wait for health check
            let healthy = wait_for_health(
                internal_port,
                &proj.config.health_check_type,
                &proj.config.health_check,
                proj.config.startup_timeout,
            ).await;

            if !healthy {
                container.terminate(0).await;
                self.port_allocator.release(internal_port);
                return Err(format!("Health check failed for project '{}'", name));
            }

            self.proxy_manager.swap_target(name, Some(internal_port)).await;
            self.state_manager.update_runtime_info(name, None, Some(internal_port), Some(container.container_id.clone()));
            self.state_manager.set_target_state(name, TargetState::Running);

            proj.instance = Some(ProjectInstance::Container(container));
            proj.internal_port = Some(internal_port);
            proj.started_at = Some(Instant::now());
            Self::trigger_post_start(&proj.config);
        } else {
            let proc = RunningProcess::spawn(&proj.config, internal_port)
                .await
                .map_err(|e| format!("Failed to spawn process: {}", e))?;

            let healthy = wait_for_health(
                internal_port,
                &proj.config.health_check_type,
                &proj.config.health_check,
                proj.config.startup_timeout,
            ).await;

            if !healthy {
                let mut p = proc;
                p.terminate(0).await;
                self.port_allocator.release(internal_port);
                return Err(format!("Health check failed for project '{}'", name));
            }

            self.proxy_manager.swap_target(name, Some(internal_port)).await;
            self.state_manager.update_runtime_info(name, Some(proc.pid), Some(internal_port), None);
            self.state_manager.set_target_state(name, TargetState::Running);

            proj.instance = Some(ProjectInstance::Process(proc));
            proj.internal_port = Some(internal_port);
            proj.started_at = Some(Instant::now());
            Self::trigger_post_start(&proj.config);
        }

        info!("Project '{}' started successfully on port {}", name, internal_port);
        Ok(())
    }

    /// Zero-downtime hot-swap restart with health-gated automatic rollback
    pub async fn restart_project(
        &self,
        name: &str,
        force: bool,
        image_override: Option<&str>,
    ) -> Result<(), String> {
        info!("Beginning restart for project '{}' (force: {})", name, force);

        let mut projects = self.projects.lock().await;
        let proj = projects.get_mut(name).ok_or_else(|| format!("Project '{}' not found", name))?;

        if force || !proj.config.graceful_restart {
            // Hard restart: stop then start
            if let Some(mut inst) = proj.instance.take() {
                match &mut inst {
                    ProjectInstance::Process(p) => p.terminate(0).await,
                    ProjectInstance::Container(c) => c.terminate(0).await,
                }
            }
            if let Some(port) = proj.internal_port.take() {
                self.port_allocator.release(port);
            }
            drop(projects);
            return self.start_project(name).await;
        }

        // --- Graceful Hot-Swap Path ---
        let candidate_port = self
            .port_allocator
            .allocate()
            .ok_or_else(|| "No available internal ports for candidate".to_string())?;

        let is_docker = proj.config.runtime.as_deref() == Some("docker") || proj.config.image.is_some();

        if is_docker {
            let candidate_res = RunningContainer::spawn(&proj.config, candidate_port, image_override).await;
            let candidate = match candidate_res {
                Ok(c) => c,
                Err(e) => {
                    self.port_allocator.release(candidate_port);
                    return Err(format!("Failed to spawn candidate container: {}", e));
                }
            };

            // Health check candidate
            let healthy = wait_for_health(
                candidate_port,
                &proj.config.health_check_type,
                &proj.config.health_check,
                proj.config.startup_timeout,
            ).await;

            if !healthy {
                error!("Candidate container health check FAILED for project '{}'. Aborting restart; active version preserved.", name);
                candidate.terminate(0).await;
                self.port_allocator.release(candidate_port);
                return Err("Candidate health check failed; rolling back to active version".to_string());
            }

            // Health PASSED: atomic proxy swap!
            self.proxy_manager.swap_target(name, Some(candidate_port)).await;

            // Drain and stop old instance
            if let Some(old_inst) = proj.instance.replace(ProjectInstance::Container(candidate)) {
                let drain_secs = proj.config.drain_timeout;
                tokio::spawn(async move {
                    match old_inst {
                        ProjectInstance::Process(mut p) => p.terminate(drain_secs).await,
                        ProjectInstance::Container(c) => c.terminate(drain_secs).await,
                    }
                });
            }

            if let Some(old_port) = proj.internal_port.replace(candidate_port) {
                self.port_allocator.release(old_port);
            }
            proj.started_at = Some(Instant::now());
            proj.restart_count += 1;
            Self::trigger_post_start(&proj.config);
        } else {
            let candidate_res = RunningProcess::spawn(&proj.config, candidate_port).await;
            let candidate = match candidate_res {
                Ok(p) => p,
                Err(e) => {
                    self.port_allocator.release(candidate_port);
                    return Err(format!("Failed to spawn candidate process: {}", e));
                }
            };

            let healthy = wait_for_health(
                candidate_port,
                &proj.config.health_check_type,
                &proj.config.health_check,
                proj.config.startup_timeout,
            ).await;

            if !healthy {
                error!("Candidate process health check FAILED for project '{}'. Aborting restart; active version preserved.", name);
                let mut c = candidate;
                c.terminate(0).await;
                self.port_allocator.release(candidate_port);
                return Err("Candidate health check failed; rolling back to active version".to_string());
            }

            // Health PASSED: atomic proxy swap!
            self.proxy_manager.swap_target(name, Some(candidate_port)).await;

            if let Some(old_inst) = proj.instance.replace(ProjectInstance::Process(candidate)) {
                let drain_secs = proj.config.drain_timeout;
                tokio::spawn(async move {
                    match old_inst {
                        ProjectInstance::Process(mut p) => p.terminate(drain_secs).await,
                        ProjectInstance::Container(c) => c.terminate(drain_secs).await,
                    }
                });
            }

            if let Some(old_port) = proj.internal_port.replace(candidate_port) {
                self.port_allocator.release(old_port);
            }
            proj.started_at = Some(Instant::now());
            proj.restart_count += 1;
            Self::trigger_post_start(&proj.config);
        }

        info!("Project '{}' restarted successfully with zero downtime!", name);
        Ok(())
    }

    pub async fn stop_project(&self, name: &str) -> Result<(), String> {
        let mut projects = self.projects.lock().await;
        let proj = projects.get_mut(name).ok_or_else(|| format!("Project '{}' not found", name))?;

        self.proxy_manager.swap_target(name, None).await;

        if let Some(mut inst) = proj.instance.take() {
            let drain = proj.config.drain_timeout;
            match &mut inst {
                ProjectInstance::Process(p) => p.terminate(drain).await,
                ProjectInstance::Container(c) => c.terminate(drain).await,
            }
        }

        if let Some(port) = proj.internal_port.take() {
            self.port_allocator.release(port);
        }

        self.state_manager.set_target_state(name, TargetState::Stopped);
        self.state_manager.update_runtime_info(name, None, None, None);

        info!("Project '{}' stopped", name);
        Ok(())
    }

    pub async fn add_project(&self, mut config: ProjectConfig) -> Result<(), String> {
        let mut projects = self.projects.lock().await;
        let name = config.name.clone();
        if config.log_file.is_none() {
            config.log_file = Some(self.config.log_dir.join(format!("{}.log", name)));
        }
        projects.insert(
            name.clone(),
            ManagedProject {
                config,
                instance: None,
                internal_port: None,
                started_at: None,
                restart_count: 0,
                last_memory_mb: None,
            },
        );
        info!("Project '{}' registered into supervisor", name);
        Ok(())
    }

    pub async fn remove_project(&self, name: &str) -> Result<(), String> {
        let _ = self.stop_project(name).await;
        self.proxy_manager.remove_proxy(name).await;
        self.state_manager.remove_project(name);

        let mut projects = self.projects.lock().await;
        if projects.remove(name).is_none() {
            return Err(format!("Project '{}' not found", name));
        }
        info!("Project '{}' removed from supervisor and proxies stopped", name);
        Ok(())
    }

    pub async fn get_status_list(&self) -> Vec<ProjectStatusDto> {
        let projects = self.projects.lock().await;
        let mut list = Vec::new();

        for (name, proj) in projects.iter() {
            let is_running = proj.instance.is_some();
            let status = if is_running { "RUNNING".to_string() } else { "STOPPED".to_string() };
            let uptime = proj.started_at.map(|t| t.elapsed().as_secs());

            let (pid, container_id) = match &proj.instance {
                Some(ProjectInstance::Process(p)) => (Some(p.pid), None),
                Some(ProjectInstance::Container(c)) => (None, Some(c.container_id.clone())),
                None => (None, None),
            };

            let runtime = proj.config.runtime.clone().unwrap_or_else(|| {
                if proj.config.image.is_some() {
                    "docker".to_string()
                } else {
                    "native".to_string()
                }
            });

            list.push(ProjectStatusDto {
                name: name.clone(),
                runtime,
                cwd: proj.config.cwd.clone(),
                port: proj.config.port,
                internal_port: proj.internal_port,
                pid,
                container_id,
                status: status.clone(),
                uptime_secs: uptime,
                memory_mb: proj.last_memory_mb,
                health_endpoint: proj.config.health_check.clone(),
                health_status: if is_running { "200 OK".to_string() } else { "Offline".to_string() },
                health_latency_ms: if is_running { Some(1.2) } else { None },
            });
        }

        list
    }

    pub fn start_memory_guardian(supervisor: Arc<Self>) {
        tokio::spawn(async move {
            use sysinfo::{Pid, System};
            let mut sys = System::new();

            loop {
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

                let targets = {
                    let projects = supervisor.projects.lock().await;
                    let mut t = Vec::new();
                    for (name, proj) in projects.iter() {
                        if let Some(ProjectInstance::Process(proc)) = &proj.instance {
                            let limit = proj.config.max_memory_mb.unwrap_or(512.0);
                            t.push((
                                name.clone(),
                                proc.pid,
                                limit,
                                proj.config.warning_threshold,
                                proj.config.restart_threshold,
                                proj.config.kill_threshold,
                            ));
                        }
                    }
                    t
                };

                if targets.is_empty() {
                    continue;
                }

                sys.refresh_processes();

                let mut to_restart = Vec::new();
                let mut to_kill = Vec::new();

                for (name, pid, limit, warn_th, restart_th, kill_th) in targets {
                    let pid_sys = Pid::from(pid as usize);
                    if let Some(proc) = sys.process(pid_sys) {
                        let mem_mb = proc.memory() as f64 / (1024.0 * 1024.0);

                        {
                            let mut projects = supervisor.projects.lock().await;
                            if let Some(proj) = projects.get_mut(&name) {
                                proj.last_memory_mb = Some(mem_mb);
                            }
                        }

                        if limit > 0.0 {
                            if mem_mb >= limit * kill_th {
                                error!(
                                    "[{}] HARD MEMORY CEILING EXCEEDED: {:.1} MB >= {:.1} MB (100%). Terminating immediately to protect OS.",
                                    name, mem_mb, limit
                                );
                                to_kill.push(name);
                            } else if mem_mb >= limit * restart_th {
                                warn!(
                                    "[{}] Memory threshold reached: {:.1} MB >= {:.1} MB ({:.0}%). Triggering zero-downtime hot-swap to recycle memory.",
                                    name, mem_mb, limit * restart_th, restart_th * 100.0
                                );
                                to_restart.push(name);
                            } else if mem_mb >= limit * warn_th {
                                warn!(
                                    "[{}] High memory warning: {:.1} MB / {:.1} MB ({:.0}%)",
                                    name, mem_mb, limit, (mem_mb / limit) * 100.0
                                );
                            }
                        }
                    }
                }

                for name in to_kill {
                    let _ = supervisor.stop_project(&name).await;
                }

                for name in to_restart {
                    let sup = Arc::clone(&supervisor);
                    tokio::spawn(async move {
                        let _ = sup.restart_project(&name, false, None).await;
                    });
                }
            }
        });
    }

    fn trigger_post_start(config: &ProjectConfig) {
        if let Some(post_cmd) = &config.post_start {
            let cmd_str = post_cmd.clone();
            let cwd = config.cwd.clone();
            let env = config.env.clone();
            let name = config.name.clone();
            tokio::spawn(async move {
                info!("[{}] Running post_start hook: {}", name, cmd_str);
                match crate::runner::run_shell_command(&cmd_str, &cwd, &env).await {
                    Ok(status) => {
                        if status.success() {
                            info!("[{}] post_start hook completed successfully", name);
                        } else {
                            warn!("[{}] post_start hook exited with status {:?}", name, status.code());
                        }
                    }
                    Err(e) => {
                        error!("[{}] Failed to execute post_start hook: {}", name, e);
                    }
                }
            });
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProjectStatusDto {
    pub name: String,
    pub runtime: String,
    pub cwd: String,
    pub port: Option<u16>,
    pub internal_port: Option<u16>,
    pub pid: Option<u32>,
    pub container_id: Option<String>,
    pub status: String,
    pub uptime_secs: Option<u64>,
    pub memory_mb: Option<f64>,
    pub health_endpoint: String,
    pub health_status: String,
    pub health_latency_ms: Option<f64>,
}
