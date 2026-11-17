use std::collections::{HashMap, HashSet};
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
    Process(Box<RunningProcess>),
    Container(RunningContainer),
}

pub struct ManagedProject {
    pub config: ProjectConfig,
    pub instance: Option<ProjectInstance>,
    pub internal_port: Option<u16>,
    pub started_at: Option<Instant>,
    pub restart_count: u32,
    pub last_memory_mb: Option<f64>,
    pub last_health_latency_ms: Option<f64>,
    pub last_health_status: Option<String>,
}

pub struct Supervisor {
    #[allow(dead_code)]
    config: PynConfig,
    projects: Arc<Mutex<HashMap<String, ManagedProject>>>,
    port_allocator: PortAllocator,
    proxy_manager: Arc<ProxyManager>,
    state_manager: Arc<StateManager>,
    restarting_projects: Arc<Mutex<HashSet<String>>>,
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
                    last_health_latency_ms: None,
                    last_health_status: None,
                },
            );
        }

        Self {
            config,
            projects: Arc::new(Mutex::new(map)),
            port_allocator,
            proxy_manager,
            state_manager,
            restarting_projects: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub async fn start_project(self: &Arc<Self>, name: &str) -> Result<(), String> {
        let mut projects = self.projects.lock().await;
        let proj = projects.get_mut(name).ok_or_else(|| format!("Project '{}' not found", name))?;

        if proj.instance.is_some() {
            info!("Project '{}' is already running", name);
            return Ok(());
        }

        let internal_port = self
            .port_allocator
            .allocate()
            .await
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
            let (healthy, latency_ms) = wait_for_health(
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
            self.state_manager.update_runtime_info(name, None, Some(internal_port), Some(container.container_id.clone())).await;
            self.state_manager.set_target_state(name, TargetState::Running).await;

            let cid = container.container_id.clone();
            proj.instance = Some(ProjectInstance::Container(container));
            proj.internal_port = Some(internal_port);
            proj.started_at = Some(Instant::now());
            proj.last_health_latency_ms = latency_ms;
            proj.last_health_status = Some("200 OK".to_string());
            Self::trigger_post_start(&proj.config);

            drop(projects);
            Self::spawn_crash_watcher(Arc::clone(self), name.to_string(), None, Some(cid));
        } else {
            let proc = RunningProcess::spawn(&proj.config, internal_port)
                .await
                .map_err(|e| format!("Failed to spawn process: {}", e))?;

            let (healthy, latency_ms) = wait_for_health(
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
            self.state_manager.update_runtime_info(name, Some(proc.pid), Some(internal_port), None).await;
            self.state_manager.set_target_state(name, TargetState::Running).await;

            let pid = proc.pid;
            proj.instance = Some(ProjectInstance::Process(Box::new(proc)));
            proj.internal_port = Some(internal_port);
            proj.started_at = Some(Instant::now());
            proj.last_health_latency_ms = latency_ms;
            proj.last_health_status = Some("200 OK".to_string());
            Self::trigger_post_start(&proj.config);

            drop(projects);
            Self::spawn_crash_watcher(Arc::clone(self), name.to_string(), Some(pid), None);
        }

        info!("Project '{}' started successfully on port {}", name, internal_port);
        Ok(())
    }

    /// Zero-downtime hot-swap restart with health-gated automatic rollback
    pub async fn restart_project(
        self: &Arc<Self>,
        name: &str,
        force: bool,
        image_override: Option<&str>,
    ) -> Result<(), String> {
        // Prevent concurrent duplicate restarts for the same project
        {
            let mut restarting = self.restarting_projects.lock().await;
            if !restarting.insert(name.to_string()) {
                warn!("Restart already in progress for project '{}', skipping duplicate request", name);
                return Ok(());
            }
        }

        let res = self.restart_project_inner(name, force, image_override).await;
        self.restarting_projects.lock().await.remove(name);
        res
    }

    async fn restart_project_inner(
        self: &Arc<Self>,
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
            .await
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
            let (healthy, latency_ms) = wait_for_health(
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
            self.state_manager.update_runtime_info(name, None, Some(candidate_port), Some(candidate.container_id.clone())).await;

            let cid = candidate.container_id.clone();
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
            if let Some(img) = image_override {
                proj.config.image = Some(img.to_string());
            }
            proj.started_at = Some(Instant::now());
            proj.restart_count += 1;
            proj.last_health_latency_ms = latency_ms;
            proj.last_health_status = Some("200 OK".to_string());
            Self::trigger_post_start(&proj.config);

            drop(projects);
            Self::spawn_crash_watcher(Arc::clone(self), name.to_string(), None, Some(cid));
        } else {
            let candidate_res = RunningProcess::spawn(&proj.config, candidate_port).await;
            let candidate = match candidate_res {
                Ok(p) => p,
                Err(e) => {
                    self.port_allocator.release(candidate_port);
                    return Err(format!("Failed to spawn candidate process: {}", e));
                }
            };

            let (healthy, latency_ms) = wait_for_health(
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
            self.state_manager.update_runtime_info(name, Some(candidate.pid), Some(candidate_port), None).await;

            let pid = candidate.pid;
            if let Some(old_inst) = proj.instance.replace(ProjectInstance::Process(Box::new(candidate))) {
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
            proj.last_health_latency_ms = latency_ms;
            proj.last_health_status = Some("200 OK".to_string());
            Self::trigger_post_start(&proj.config);

            drop(projects);
            Self::spawn_crash_watcher(Arc::clone(self), name.to_string(), Some(pid), None);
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

        proj.last_health_status = Some("Offline".to_string());
        proj.last_health_latency_ms = None;

        self.state_manager.set_target_state(name, TargetState::Stopped).await;
        self.state_manager.update_runtime_info(name, None, None, None).await;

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
                last_health_latency_ms: None,
                last_health_status: None,
            },
        );
        info!("Project '{}' registered into supervisor", name);
        Ok(())
    }

    pub async fn remove_project(&self, name: &str) -> Result<(), String> {
        let _ = self.stop_project(name).await;
        self.proxy_manager.remove_proxy(name).await;
        self.state_manager.remove_project(name).await;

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

            let health_str = if is_running {
                proj.last_health_status.clone().unwrap_or_else(|| "200 OK".to_string())
            } else {
                "Offline".to_string()
            };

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
                health_status: health_str,
                health_latency_ms: proj.last_health_latency_ms,
            });
        }

        list
    }

    /// Gracefully stop all active instances without changing persisted TargetState
    /// so apps marked TargetState::Running automatically recover when the daemon restarts.
    pub async fn stop_all(&self) {
        let mut to_terminate = Vec::new();
        {
            let mut projects = self.projects.lock().await;
            for (name, proj) in projects.iter_mut() {
                self.proxy_manager.swap_target(name, None).await;
                if let Some(inst) = proj.instance.take() {
                    to_terminate.push((name.clone(), inst, proj.config.drain_timeout));
                }
                if let Some(port) = proj.internal_port.take() {
                    self.port_allocator.release(port);
                }
                proj.last_health_status = Some("Offline".to_string());
                proj.last_health_latency_ms = None;
            }
        }

        let futures = to_terminate.into_iter().map(|(name, mut inst, drain)| {
            let state_manager = Arc::clone(&self.state_manager);
            async move {
                match &mut inst {
                    ProjectInstance::Process(p) => p.terminate(drain).await,
                    ProjectInstance::Container(c) => c.terminate(drain).await,
                }
                state_manager.update_runtime_info(&name, None, None, None).await;
                info!("Project '{}' stopped during daemon shutdown", name);
            }
        });
        futures_util::future::join_all(futures).await;
    }

    pub async fn get_project_info(&self, name: &str) -> Option<ProjectInfoDto> {
        let projects = self.projects.lock().await;
        let proj = projects.get(name)?;
        let is_running = proj.instance.is_some();
        let status = if is_running { "RUNNING".to_string() } else { "STOPPED".to_string() };
        let uptime_secs = proj.started_at.map(|t| t.elapsed().as_secs());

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

        let health_status = if is_running {
            proj.last_health_status.clone().unwrap_or_else(|| "200 OK".to_string())
        } else {
            "Offline".to_string()
        };

        Some(ProjectInfoDto {
            name: name.to_string(),
            runtime,
            status,
            pid,
            container_id,
            internal_port: proj.internal_port,
            uptime_secs,
            memory_mb: proj.last_memory_mb,
            restart_count: proj.restart_count,
            health_status,
            health_latency_ms: proj.last_health_latency_ms,
            config: proj.config.clone(),
            config_path: None,
        })
    }

    fn spawn_crash_watcher(
        supervisor: Arc<Self>,
        name: String,
        pid: Option<u32>,
        container_id: Option<String>,
    ) {
        tokio::spawn(async move {
            if let Some(cid) = container_id {
                crate::docker::wait_for_container_exit(&cid).await;
            } else if let Some(p) = pid {
                use sysinfo::{Pid, System};
                let mut sys = System::new();
                let pid_sys = Pid::from(p as usize);
                sys.refresh_process(pid_sys);
                let initial_start = sys.process(pid_sys).map(|pr| pr.start_time());

                loop {
                    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                    if !sys.refresh_process(pid_sys) {
                        break;
                    }
                    if let Some(init_start) = initial_start {
                        if let Some(pr) = sys.process(pid_sys) {
                            if pr.start_time() != init_start {
                                // Process was killed and PID was reused by another process
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
            }

            let target = supervisor.state_manager.get_target_state(&name).await;
            if target == TargetState::Running {
                let (should_restart, backoff) = {
                    let mut projects = supervisor.projects.lock().await;
                    if let Some(proj) = projects.get_mut(&name) {
                        proj.instance = None;
                        proj.last_health_status = Some("Crashed".to_string());
                        if proj.config.restart_on_crash && proj.restart_count < proj.config.max_restarts {
                            let count = proj.restart_count;
                            proj.restart_count += 1;
                            let b = (proj.config.restart_backoff_seconds as f64
                                * proj.config.restart_backoff_factor.powi(count as i32)) as u64;
                            (true, b.max(1))
                        } else {
                            (false, 0)
                        }
                    } else {
                        (false, 0)
                    }
                };

                if should_restart {
                    warn!("[{}] Project crashed unexpectedly! Backing off {}s before restarting...", name, backoff);
                    tokio::time::sleep(tokio::time::Duration::from_secs(backoff)).await;
                    let _ = supervisor.start_project(&name).await;
                } else {
                    error!("[{}] Project crashed and max restarts reached or crash recovery disabled", name);
                }
            }
        });
    }

    pub fn start_memory_guardian(supervisor: Arc<Self>) {
        tokio::spawn(async move {
            use sysinfo::{Pid, System};
            let mut sys = System::new();

            loop {
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

                let (proc_targets, container_targets) = {
                    let projects = supervisor.projects.lock().await;
                    let mut p_t = Vec::new();
                    let mut c_t = Vec::new();
                    for (name, proj) in projects.iter() {
                        let limit = proj.config.max_memory_mb.unwrap_or(512.0);
                        match &proj.instance {
                            Some(ProjectInstance::Process(proc)) => {
                                p_t.push((
                                    name.clone(),
                                    proc.pid,
                                    limit,
                                    proj.config.warning_threshold,
                                    proj.config.restart_threshold,
                                    proj.config.kill_threshold,
                                ));
                            }
                            Some(ProjectInstance::Container(c)) => {
                                c_t.push((
                                    name.clone(),
                                    c.container_id.clone(),
                                    limit,
                                    proj.config.warning_threshold,
                                    proj.config.restart_threshold,
                                    proj.config.kill_threshold,
                                ));
                            }
                            None => {}
                        }
                    }
                    (p_t, c_t)
                };

                if proc_targets.is_empty() && container_targets.is_empty() {
                    continue;
                }

                sys.refresh_processes();

                let mut to_restart = Vec::new();
                let mut to_kill = Vec::new();
                let mut mem_updates = Vec::new();

                for (name, pid, limit, warn_th, restart_th, kill_th) in proc_targets {
                    let pid_sys = Pid::from(pid as usize);
                    if let Some(proc) = sys.process(pid_sys) {
                        let mem_mb = proc.memory() as f64 / (1024.0 * 1024.0);
                        mem_updates.push((name.clone(), mem_mb));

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

                for (name, cid, limit, warn_th, restart_th, kill_th) in container_targets {
                    if let Some(mb) = crate::docker::get_container_memory_mb(&cid).await {
                        mem_updates.push((name.clone(), mb));
                        if limit > 0.0 {
                            if mb >= limit * kill_th {
                                error!("[{}] Container hard memory limit exceeded: {:.1} MB >= {:.1} MB. Terminating.", name, mb, limit);
                                to_kill.push(name);
                            } else if mb >= limit * restart_th {
                                warn!("[{}] Container memory threshold reached: {:.1} MB. Hot-swapping container.", name, mb);
                                to_restart.push(name);
                            } else if mb >= limit * warn_th {
                                warn!("[{}] Container high memory warning: {:.1} MB / {:.1} MB", name, mb, limit);
                            }
                        }
                    }
                }

                // Batch update memory readings in a single lock acquisition
                if !mem_updates.is_empty() {
                    let mut projects = supervisor.projects.lock().await;
                    for (name, mb) in mem_updates {
                        if let Some(proj) = projects.get_mut(&name) {
                            proj.last_memory_mb = Some(mb);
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

    pub fn start_liveness_checker(supervisor: Arc<Self>) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(tokio::time::Duration::from_secs(15)).await;

                let targets: Vec<(String, u16, pyn_core::HealthCheckType, String)> = {
                    let projects = supervisor.projects.lock().await;
                    projects.iter().filter_map(|(name, proj)| {
                        if proj.instance.is_some() {
                            proj.internal_port.map(|p| (
                                name.clone(),
                                p,
                                proj.config.health_check_type.clone(),
                                proj.config.health_check.clone(),
                            ))
                        } else {
                            None
                        }
                    }).collect()
                };

                for (name, port, h_type, path) in targets {
                    let (ok, latency) = pyn_core::probe_endpoint(port, &h_type, &path).await;
                    let mut projects = supervisor.projects.lock().await;
                    if let Some(proj) = projects.get_mut(&name) {
                        if proj.instance.is_some() {
                            proj.last_health_latency_ms = latency;
                            proj.last_health_status = if ok {
                                Some("200 OK".to_string())
                            } else {
                                Some("Degraded".to_string())
                            };
                        }
                    }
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

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProjectInfoDto {
    pub name: String,
    pub runtime: String,
    pub status: String,
    pub pid: Option<u32>,
    pub container_id: Option<String>,
    pub internal_port: Option<u16>,
    pub uptime_secs: Option<u64>,
    pub memory_mb: Option<f64>,
    pub restart_count: u32,
    pub health_status: String,
    pub health_latency_ms: Option<f64>,
    pub config: ProjectConfig,
    pub config_path: Option<String>,
}