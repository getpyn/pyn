use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{error, info, warn};

use pyn_core::{
    get_project_log_path, probe_endpoint, wait_for_health, HealthCheckType, HealthTarget, PortAllocator, ProjectConfig,
    PynConfig, ReservedPorts, RotatingLog, RuntimeRecord, SharedLog, StateManager, TargetState,
};
use pyn_proxy::ProxyManager;

use crate::docker::RunningContainer;
use crate::memory_alerts::{AlertSettings, MemoryAlerts, Sample};
use crate::proc_table::ProcTable;
use crate::runner::{run_hook, RunningProcess};

const GUARDIAN_INTERVAL: Duration = Duration::from_secs(5);
const LIVENESS_INTERVAL: Duration = Duration::from_secs(15);
/// After a memory-triggered hot-swap, the guardian waits this long before swapping again.
const MEMORY_SWAP_COOLDOWN: Duration = Duration::from_secs(300);
const MEMORY_WARNING_INTERVAL: Duration = Duration::from_secs(60);
/// A project without a port (worker) counts as started once its process has stayed up this long.
const WORKER_STARTUP_GRACE: Duration = Duration::from_secs(3);
/// A hot-swap runs two copies at once; only swap when free RAM covers the new copy with this margin.
const SWAP_MEMORY_MARGIN: f64 = 1.1;
const BYTES_PER_MB: f64 = 1024.0 * 1024.0;
/// Health shown for a container while the Docker engine doesn't answer.
const DOCKER_DOWN: &str = "Docker not running";
/// Shown for a stopped container project whose restart waits for the Docker engine.
const WAITING_FOR_DOCKER: &str = "Waiting for Docker";
/// How often crash recovery checks whether the Docker engine is back.
const DOCKER_WAIT_POLL: Duration = Duration::from_secs(10);
/// Bound for one container memory reading per guardian tick: a hung Docker engine must not hold up
/// the guardian for process projects (or the next tick).
const GUARDIAN_DOCKER_TIMEOUT: Duration = Duration::from_secs(4);

/// One running instance of a project: a process tree or a container.
pub enum ProjectInstance {
    Process(RunningProcess),
    Container(RunningContainer),
}

impl ProjectInstance {
    pub fn id(&self) -> u64 {
        match self {
            Self::Process(p) => p.id,
            Self::Container(c) => c.id,
        }
    }

    pub fn internal_port(&self) -> Option<u16> {
        match self {
            Self::Process(p) => p.internal_port(),
            Self::Container(c) => c.internal_port(),
        }
    }

    pub fn pid(&self) -> Option<u32> {
        match self {
            Self::Process(p) => Some(p.pid),
            Self::Container(_) => None,
        }
    }

    pub fn container_id(&self) -> Option<String> {
        match self {
            Self::Process(_) => None,
            Self::Container(c) => Some(c.container_id.clone()),
        }
    }

    fn record(&self) -> RuntimeRecord {
        match self {
            Self::Process(p) => RuntimeRecord {
                pid: Some(p.pid),
                pid_start_time: p.pid_start_time,
                internal_port: p.internal_port(),
                container_id: None,
            },
            Self::Container(c) => RuntimeRecord {
                pid: None,
                pid_start_time: None,
                internal_port: c.internal_port(),
                container_id: Some(c.container_id.clone()),
            },
        }
    }

    pub fn has_exited(&self) -> bool {
        match self {
            Self::Process(p) => p.has_exited(),
            Self::Container(c) => c.has_exited(),
        }
    }

    pub async fn wait_exit(&self) {
        match self {
            Self::Process(p) => p.wait_exit().await,
            Self::Container(c) => c.wait_exit().await,
        }
    }

    pub fn kill_tree(&self) {
        match self {
            Self::Process(p) => p.kill_tree(),
            Self::Container(c) => c.kill_tree(),
        }
    }

    pub async fn terminate(&self, stop_timeout: u64) {
        match self {
            Self::Process(p) => p.terminate(stop_timeout).await,
            Self::Container(c) => c.terminate(stop_timeout).await,
        }
    }
}

/// Live state of one project. Guarded by a std mutex that is never held across an `.await`
/// (the compiler enforces this for spawned tasks), so reads never wait for a slow operation.
struct Runtime {
    config: ProjectConfig,
    log: SharedLog,
    instance: Option<Arc<ProjectInstance>>,
    started_at: Option<Instant>,
    /// Successful restarts (hot-swaps and hard restarts), for display.
    restart_count: u32,
    /// Consecutive crash restarts; reset when an instance stays up for `min_uptime`.
    crash_count: u32,
    last_memory_mb: Option<f64>,
    last_health_latency_ms: Option<f64>,
    last_health_status: Option<String>,
    health_failures: u32,
    last_error: Option<String>,
    memory_swap_after: Option<Instant>,
    memory_warned_at: Option<Instant>,
    /// A crash-recovery loop is running for this project; a second one would double-count attempts.
    recovering: bool,
    /// Warn-only alerts: high share of RAM without a limit, steady growth (possible leak).
    memory_alerts: MemoryAlerts,
}

impl Runtime {
    fn new(config: ProjectConfig) -> Self {
        Self {
            log: open_log(&config),
            config,
            instance: None,
            started_at: None,
            restart_count: 0,
            crash_count: 0,
            recovering: false,
            memory_alerts: MemoryAlerts::default(),
            last_memory_mb: None,
            last_health_latency_ms: None,
            last_health_status: None,
            health_failures: 0,
            last_error: None,
            memory_swap_after: None,
            memory_warned_at: None,
        }
    }

    fn running(&self) -> Option<&Arc<ProjectInstance>> {
        self.instance.as_ref().filter(|i| !i.has_exited())
    }
}

fn open_log(config: &ProjectConfig) -> SharedLog {
    let path = config.log_file.clone().unwrap_or_else(|| get_project_log_path(&config.name));
    RotatingLog::shared(path, config.max_log_mb, config.log_backups)
}

struct Slot {
    /// Serialises start/stop/restart/remove of this project. Other projects are never blocked.
    ops: AsyncMutex<()>,
    rt: StdMutex<Runtime>,
}

/// How long a start/stop/restart/remove request waits for the project's current operation. Without a bound,
/// a script retrying `pyn restart` during a long `pre_start` queues requests that each hold an IPC slot, until
/// `pyn list` and the GUI can no longer connect.
const OPS_REQUEST_WAIT: Duration = Duration::from_secs(15);

impl Slot {
    /// The operation lock for a client request; waiting is cancel-safe, a running operation is never cut short.
    async fn lock_for_request(&self, name: &str) -> Result<tokio::sync::MutexGuard<'_, ()>, String> {
        tokio::time::timeout(OPS_REQUEST_WAIT, self.ops.lock()).await.map_err(|_| {
            format!(
                "project '{}' is busy with another start/stop/restart (waited {}s); try again when it has finished",
                name,
                OPS_REQUEST_WAIT.as_secs()
            )
        })
    }
}

impl Slot {
    fn rt(&self) -> MutexGuard<'_, Runtime> {
        self.rt.lock().unwrap_or_else(|p| p.into_inner())
    }
}

enum MemoryAction {
    None,
    Warn(String),
    Swap,
    Kill,
}

pub struct Supervisor {
    log_dir: PathBuf,
    /// Daemon-owned ports (IPC, internal range) that no project may claim as its public port.
    reserved_ports: ReservedPorts,
    alert_settings: AlertSettings,
    projects: RwLock<HashMap<String, Arc<Slot>>>,
    port_allocator: PortAllocator,
    proxy_manager: Arc<ProxyManager>,
    state_manager: Arc<StateManager>,
    /// Cancelled when the daemon shuts down: stops every background loop and pending restart.
    shutdown: CancellationToken,
    /// Background work (watchers, drains, hooks, recovery) awaited during shutdown.
    tasks: TaskTracker,
    /// Reused by the guardian for the free-RAM reading instead of building a new one every tick.
    system: Arc<StdMutex<sysinfo::System>>,
}

impl Supervisor {
    pub fn new(
        config: PynConfig,
        port_allocator: PortAllocator,
        proxy_manager: Arc<ProxyManager>,
        state_manager: Arc<StateManager>,
    ) -> Self {
        let reserved_ports = config.reserved_ports();
        let alert_settings = AlertSettings::new(config.default_memory_warn_percent, config.memory_leak_window_minutes);
        let mut map = HashMap::new();
        for (name, p_cfg) in config.projects {
            if let Some(port) = p_cfg.port.filter(|_| p_cfg.proxy) {
                port_allocator.exclude(port);
            }
            map.insert(name, Arc::new(Slot { ops: AsyncMutex::new(()), rt: StdMutex::new(Runtime::new(p_cfg)) }));
        }
        Self {
            log_dir: config.log_dir,
            reserved_ports,
            alert_settings,
            projects: RwLock::new(map),
            port_allocator,
            proxy_manager,
            state_manager,
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            system: Arc::new(StdMutex::new(sysinfo::System::new())),
        }
    }

    /// Releases the log file handle of every project that is not running (see `RotatingLog::close`).
    /// A log in use right now is skipped; a late write after this just reopens the file until the next tick.
    fn close_idle_logs(&self) {
        for (_, slot) in self.all_slots() {
            let log = {
                let rt = slot.rt();
                if rt.running().is_some() {
                    continue;
                }
                rt.log.clone()
            };
            let Ok(mut guard) = log.try_lock() else { continue };
            if guard.is_open() {
                guard.close();
            }
        }
    }

    fn slot_opt(&self, name: &str) -> Option<Arc<Slot>> {
        self.projects.read().unwrap_or_else(|p| p.into_inner()).get(name).cloned()
    }

    fn slot(&self, name: &str) -> Result<Arc<Slot>, String> {
        self.slot_opt(name).ok_or_else(|| format!("Project '{}' not found", name))
    }

    fn all_slots(&self) -> Vec<(String, Arc<Slot>)> {
        let map = self.projects.read().unwrap_or_else(|p| p.into_inner());
        let mut slots: Vec<_> = map.iter().map(|(n, s)| (n.clone(), Arc::clone(s))).collect();
        slots.sort_by(|a, b| a.0.cmp(&b.0));
        slots
    }

    fn running_instances(&self) -> Vec<(String, Arc<Slot>, Arc<ProjectInstance>)> {
        self.all_slots()
            .into_iter()
            .filter_map(|(name, slot)| {
                let instance = slot.rt().running().cloned();
                instance.map(|i| (name, slot, i))
            })
            .collect()
    }

    pub fn project_names(&self) -> Vec<String> {
        self.all_slots().into_iter().map(|(n, _)| n).collect()
    }


    /// User-initiated start: a fresh start gets the full `max_restarts` budget again.
    pub async fn start_project(self: &Arc<Self>, name: &str) -> Result<(), String> {
        let slot = self.slot(name)?;
        let _op = slot.lock_for_request(name).await?;
        slot.rt().crash_count = 0;
        self.start_locked(name, &slot, None, false).await
    }

    /// Start at daemon boot of a project persisted as RUNNING. A failure (e.g. its database is not up
    /// yet after a reboot) is retried with crash-recovery backoff instead of leaving the app down.
    pub async fn autostart_project(self: &Arc<Self>, name: &str) -> Result<(), String> {
        let slot = self.slot(name)?;
        let retry = self.state_manager.get_target_state(name).await == TargetState::Running;
        let result = {
            let _op = slot.ops.lock().await;
            slot.rt().crash_count = 0;
            self.start_locked(name, &slot, None, retry).await
        };
        if result.is_err() && retry {
            self.schedule_recovery(name, slot);
        }
        result
    }

    /// Zero-downtime hot-swap with health-gated automatic rollback (or stop + start when the project
    /// has no proxy, `graceful_restart: false`, or `force`).
    pub async fn restart_project(self: &Arc<Self>, name: &str, force: bool, image_override: Option<&str>) -> Result<(), String> {
        let slot = self.slot(name)?;
        let _op = slot.lock_for_request(name).await?;
        slot.rt().crash_count = 0;
        self.restart_locked(name, &slot, force, image_override).await
    }

    pub async fn stop_project(&self, name: &str) -> Result<(), String> {
        let slot = self.slot(name)?;
        let _op = slot.lock_for_request(name).await?;
        // Persist "stopped" before the process goes away, so nothing restarts it.
        self.state_manager.set_target_state(name, TargetState::Stopped).await;
        self.stop_locked(name, &slot, false).await;
        // A stopped project must not hold its public port: clients get "connection refused" instead
        // of accept-then-reset, and the port is free for other use.
        self.proxy_manager.remove_proxy(name).await;
        info!("Project '{}' stopped", name);
        Ok(())
    }

    /// Adds a project, or replaces the config of an existing one with the same name (it applies on the
    /// next start/restart).
    pub async fn add_project(&self, config: ProjectConfig) -> Result<(), String> {
        self.insert_project(config, true).await
    }

    /// Adds a new project; fails if a project with this name already exists, wherever it was defined.
    pub async fn create_project(&self, config: ProjectConfig) -> Result<(), String> {
        self.insert_project(config, false).await
    }

    async fn insert_project(&self, mut config: ProjectConfig, replace: bool) -> Result<(), String> {
        if config.log_file.is_none() {
            config.log_file = Some(self.log_dir.join(format!("{}.log", config.name)));
        }
        config.validate().map_err(|e| format!("Invalid config for '{}': {}", config.name, e))?;
        let name = config.name.clone();
        let public_port = config.port.filter(|_| config.proxy);
        if let Some(port) = public_port {
            self.reserved_ports.check_public_port(port)?;
        }

        // The clash checks and the insert happen under one write lock, so two concurrent adds
        // can't both claim the same public port or name.
        let mut map = self.projects.write().unwrap_or_else(|p| p.into_inner());
        // Names that differ only in case share one YAML and log file on Windows.
        if let Some(other) = map.keys().find(|k| **k != name && k.eq_ignore_ascii_case(&name)) {
            return Err(format!(
                "Project '{}' differs from the existing project '{}' only in letter case; project names must be unique ignoring case",
                name, other
            ));
        }
        if !replace && map.contains_key(&name) {
            return Err(format!("Project '{}' already exists", name));
        }
        if let Some(port) = public_port {
            let clash = map.iter().find(|(other, slot)| {
                let rt = slot.rt();
                **other != name && rt.config.proxy && rt.config.port == Some(port)
            });
            if let Some((other, _)) = clash {
                return Err(format!("Public port {} is already used by project '{}'", port, other));
            }
            self.port_allocator.exclude(port);
        }
        match map.get(&name) {
            Some(slot) => {
                // Takes effect on the next start/restart; the running instance keeps its config.
                let mut rt = slot.rt();
                let log_changed = rt.config.log_file != config.log_file
                    || rt.config.max_log_mb != config.max_log_mb
                    || rt.config.log_backups != config.log_backups;
                if log_changed {
                    rt.log = open_log(&config);
                }
                rt.config = config;
            }
            None => {
                map.insert(name.clone(), Arc::new(Slot { ops: AsyncMutex::new(()), rt: StdMutex::new(Runtime::new(config)) }));
            }
        }
        info!("Project '{}' registered into supervisor", name);
        Ok(())
    }

    pub async fn remove_project(&self, name: &str) -> Result<(), String> {
        let slot = self.slot(name)?;
        // Unbounded on purpose: `/remove` has already unregistered the project, so giving up here would leave
        // it running without a registry entry.
        let _op = slot.ops.lock().await;
        self.state_manager.set_target_state(name, TargetState::Stopped).await;
        self.stop_locked(name, &slot, false).await;
        self.proxy_manager.remove_proxy(name).await;
        self.state_manager.remove_project(name).await;
        self.projects.write().unwrap_or_else(|p| p.into_inner()).remove(name);
        info!("Project '{}' removed from supervisor and proxies stopped", name);
        Ok(())
    }

    /// Hooks, spawn and health gate for a new instance. On any failure the candidate is terminated
    /// and its port released; nothing about the current instance changes.
    async fn launch(
        &self,
        name: &str,
        config: &ProjectConfig,
        log: &SharedLog,
        image_override: Option<&str>,
    ) -> Result<(Arc<ProjectInstance>, Option<f64>), String> {
        if self.shutdown.is_cancelled() {
            return Err("daemon is shutting down".to_string());
        }

        if let Some(cmd) = &config.pre_start {
            tokio::select! {
                result = run_hook("pre_start", cmd, config, log) => result?,
                _ = self.shutdown.cancelled() => return Err("daemon is shutting down".to_string()),
            }
        }

        let lease = if config.proxy {
            let public_port = config.port.ok_or_else(|| format!("Project '{}' has no port", name))?;
            self.proxy_manager
                .ensure_proxy(name, public_port, config.proxy_protocol)
                .await
                .map_err(|e| format!("Failed to bind public proxy port {}: {}", public_port, e))?;
            Some(self.port_allocator.allocate().ok_or_else(|| "No available internal ports in range".to_string())?)
        } else {
            None
        };

        let instance = if config.is_docker() {
            ProjectInstance::Container(
                RunningContainer::spawn(config, lease, image_override, log.clone())
                    .await
                    .map_err(|e| format!("Failed to start container: {}", e))?,
            )
        } else {
            ProjectInstance::Process(
                RunningProcess::spawn(config, lease, log.clone())
                    .await
                    .map_err(|e| format!("Failed to spawn process: {}", e))?,
            )
        };
        let instance = Arc::new(instance);

        // A candidate that crashes fails immediately instead of after the full startup timeout.
        let outcome = tokio::select! {
            result = startup_check(config, &instance) => result,
            _ = instance.wait_exit() => Err(format!("process exited during startup (see `pyn logs {}`)", name)),
            _ = self.shutdown.cancelled() => Err("daemon is shutting down".to_string()),
        };
        // Whatever answered the health check, an instance whose process is already gone is not started: another
        // program may hold its internal port (see the internal port race in AGENTS.md).
        let outcome = match outcome {
            Ok(_) if instance.has_exited() => Err(format!("process exited during startup (see `pyn logs {}`)", name)),
            other => other,
        };
        match outcome {
            Ok(latency) => Ok((instance, latency)),
            Err(e) => {
                instance.terminate(0).await;
                Err(e)
            }
        }
    }

    /// Makes `instance` the current one and returns the previous instance (to be retired by the caller).
    fn activate(self: &Arc<Self>, name: &str, slot: &Arc<Slot>, instance: &Arc<ProjectInstance>, latency: Option<f64>) -> Option<Arc<ProjectInstance>> {
        let old = {
            let mut rt = slot.rt();
            let old = rt.instance.replace(Arc::clone(instance));
            rt.started_at = Some(Instant::now());
            rt.last_health_latency_ms = latency;
            rt.last_health_status = Some(if instance.internal_port().is_some() { "200 OK" } else { "Running" }.to_string());
            rt.last_memory_mb = None;
            rt.health_failures = 0;
            rt.last_error = None;
            rt.memory_alerts.clear();
            old
        };
        self.spawn_exit_watcher(name, Arc::clone(instance));
        old
    }

    /// `will_retry`: the caller retries a failed start (crash recovery, or it schedules recovery itself),
    /// so the public port stays bound for it. Otherwise a failed start releases the port.
    async fn start_locked(
        self: &Arc<Self>,
        name: &str,
        slot: &Arc<Slot>,
        image_override: Option<&str>,
        will_retry: bool,
    ) -> Result<(), String> {
        let (config, log) = {
            let rt = slot.rt();
            if rt.running().is_some() {
                info!("Project '{}' is already running", name);
                return Ok(());
            }
            (rt.config.clone(), rt.log.clone())
        };

        let (instance, latency) = match self.launch(name, &config, &log, image_override).await {
            Ok(v) => v,
            Err(e) => {
                let recovering = {
                    let mut rt = slot.rt();
                    rt.last_error = Some(e.clone());
                    rt.last_health_status = Some("Failed".to_string());
                    rt.recovering
                };
                // A target state of RUNNING alone is not enough: after recovery gave up nothing retries,
                // and a bound port without a backend accepts and then resets every client.
                let keep_port = config.proxy && (will_retry || recovering);
                if !keep_port {
                    self.proxy_manager.remove_proxy(name).await;
                }
                return Err(format!("Project '{}' failed to start: {}", name, e));
            }
        };
        if self.shutdown.is_cancelled() {
            instance.terminate(config.stop_timeout).await;
            return Err("daemon is shutting down".to_string());
        }

        if let Some(old) = self.activate(name, slot, &instance, latency) {
            self.retire(name, old, &config);
        }
        if config.proxy {
            self.proxy_manager.swap_target(name, instance.internal_port()).await;
        }
        self.state_manager.update_runtime_info(name, instance.record()).await;
        self.state_manager.set_target_state(name, TargetState::Running).await;
        if let Some(img) = image_override {
            slot.rt().config.image = Some(img.to_string());
        }
        self.spawn_post_start(&config, &log);
        info!("Project '{}' started (port {:?})", name, instance.internal_port());
        Ok(())
    }

    async fn restart_locked(self: &Arc<Self>, name: &str, slot: &Arc<Slot>, force: bool, image_override: Option<&str>) -> Result<(), String> {
        if self.shutdown.is_cancelled() {
            return Err("daemon is shutting down".to_string());
        }
        let (mut config, log, running) = {
            let rt = slot.rt();
            (rt.config.clone(), rt.log.clone(), rt.running().is_some())
        };
        if let Some(img) = image_override {
            config.image = Some(img.to_string());
        }
        info!("Restarting project '{}' (force: {})", name, force);

        if !running {
            return self.start_locked(name, slot, image_override, false).await;
        }

        if force || !config.graceful_restart || !config.proxy {
            let retry = self.state_manager.get_target_state(name).await == TargetState::Running;
            self.stop_locked(name, slot, force).await;
            if let Err(e) = self.start_locked(name, slot, image_override, retry).await {
                // The old instance is already gone; retry instead of leaving the project down.
                if retry {
                    self.schedule_recovery(name, Arc::clone(slot));
                }
                return Err(e);
            }
            slot.rt().restart_count += 1;
            return Ok(());
        }

        // Hot-swap: the current instance keeps serving until the candidate is healthy.
        let (instance, latency) = self.launch(name, &config, &log, image_override).await.map_err(|e| {
            error!("Candidate for '{}' failed: {}. The running version was kept.", name, e);
            format!("Candidate failed: {}. The running version was kept.", e)
        })?;
        if self.shutdown.is_cancelled() {
            instance.terminate(config.stop_timeout).await;
            return Err("daemon is shutting down".to_string());
        }

        let old = self.activate(name, slot, &instance, latency);
        self.proxy_manager.swap_target(name, instance.internal_port()).await;
        self.state_manager.update_runtime_info(name, instance.record()).await;
        {
            let mut rt = slot.rt();
            rt.restart_count += 1;
            if let Some(img) = image_override {
                rt.config.image = Some(img.to_string());
            }
        }
        if let Some(old) = old {
            self.retire(name, old, &config);
        }
        self.spawn_post_start(&config, &log);
        info!("Project '{}' restarted with zero downtime", name);
        Ok(())
    }

    /// Removes the current instance, drains its connections and stops it. `immediate` skips the drain
    /// and the graceful period (force restart).
    async fn stop_locked(&self, name: &str, slot: &Arc<Slot>, immediate: bool) {
        let (old, config) = {
            let mut rt = slot.rt();
            let old = rt.instance.take();
            rt.last_health_status = Some("Offline".to_string());
            rt.last_health_latency_ms = None;
            rt.last_memory_mb = None;
            (old, rt.config.clone())
        };
        // Decided by the listener that exists, not by `config.proxy`: the config may have switched to
        // `proxy: false` while an instance started with a public port was running.
        self.proxy_manager.swap_target(name, None).await;
        if let Some(old) = old {
            if immediate {
                old.terminate(0).await;
            } else {
                self.drain(name, &old, config.drain_timeout).await;
                old.terminate(config.stop_timeout).await;
            }
        }
        if !config.proxy {
            // Left over from before `proxy: false`: nothing will route through it again, and its old
            // internal port is about to be handed to another project.
            self.proxy_manager.remove_proxy(name).await;
        }
        self.state_manager.update_runtime_info(name, RuntimeRecord::default()).await;
    }

    /// Waits until the proxy has no open connection to `instance` (or `drain_secs` pass).
    async fn drain(&self, name: &str, instance: &ProjectInstance, drain_secs: u64) {
        if let Some(port) = instance.internal_port() {
            if !self.proxy_manager.wait_drained(name, port, Duration::from_secs(drain_secs)).await {
                info!(
                    "[{}] {} connection(s) still open after {}s drain; closing them",
                    name,
                    self.proxy_manager.active_connections(name, port),
                    drain_secs
                );
            }
        }
    }

    /// Drains and stops a replaced instance in the background. Its port is released only when the
    /// process is gone (the lease is dropped with the instance).
    fn retire(self: &Arc<Self>, name: &str, old: Arc<ProjectInstance>, config: &ProjectConfig) {
        let sup = Arc::clone(self);
        let name = name.to_string();
        let (drain, stop) = (config.drain_timeout, config.stop_timeout);
        self.tasks.spawn(async move {
            sup.drain(&name, &old, drain).await;
            old.terminate(stop).await;
        });
    }


    fn spawn_exit_watcher(self: &Arc<Self>, name: &str, instance: Arc<ProjectInstance>) {
        let sup = Arc::clone(self);
        let name = name.to_string();
        self.tasks.spawn(async move {
            tokio::select! {
                _ = instance.wait_exit() => {}
                _ = sup.shutdown.cancelled() => return,
            }
            sup.on_instance_exit(&name, instance.id()).await;
        });
    }

    async fn on_instance_exit(self: &Arc<Self>, name: &str, instance_id: u64) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let Some(slot) = self.slot_opt(name) else { return };
        let exited = {
            let mut rt = slot.rt();
            // Only the *current* instance can crash. An instance we replaced (hot-swap) or stopped
            // was already removed from the slot, so its exit is expected and ignored here.
            if rt.instance.as_ref().map(|i| i.id()) != Some(instance_id) {
                return;
            }
            let exited = rt.instance.take();
            let uptime = rt.started_at.map(|t| t.elapsed()).unwrap_or_default();
            if uptime >= Duration::from_secs(rt.config.min_uptime) {
                rt.crash_count = 0;
            }
            rt.last_health_status = Some("Crashed".to_string());
            rt.last_health_latency_ms = None;
            rt.last_memory_mb = None;
            exited
        };

        error!("[{}] Instance exited unexpectedly", name);
        if let Some(exited) = exited {
            // Processes: no-op. Containers: removes the exited container, which would otherwise
            // stay on disk after every crash or guardian kill. Done before taking the project lock,
            // so a slow Docker engine doesn't block the user's next start/stop.
            exited.terminate(0).await;
        }

        // The cleanup runs under the project lock: a start or hot-swap may have made a new instance
        // current meanwhile, and its backend and state record must not be wiped.
        let _op = tokio::select! {
            guard = slot.ops.lock() => guard,
            _ = self.shutdown.cancelled() => return,
        };
        let still_registered = self.slot_opt(name).is_some_and(|s| Arc::ptr_eq(&s, &slot));
        if self.shutdown.is_cancelled() || !still_registered {
            return;
        }
        let (proxied, replaced) = {
            let rt = slot.rt();
            (rt.config.proxy, rt.instance.is_some())
        };
        if replaced {
            return;
        }
        self.proxy_manager.swap_target(name, None).await;
        if !proxied {
            self.proxy_manager.remove_proxy(name).await;
        }
        self.state_manager.update_runtime_info_if_present(name, RuntimeRecord::default()).await;
        if self.state_manager.get_target_state(name).await == TargetState::Running {
            self.schedule_recovery(name, Arc::clone(&slot));
        }
    }

    /// Restarts a crashed project with capped exponential backoff, retrying failed starts,
    /// until `max_restarts` consecutive attempts have failed.
    fn schedule_recovery(self: &Arc<Self>, name: &str, slot: Arc<Slot>) {
        {
            let mut rt = slot.rt();
            if rt.recovering {
                return;
            }
            rt.recovering = true;
        }
        let sup = Arc::clone(self);
        let name = name.to_string();
        self.tasks.spawn(async move {
            if !sup.recovery_loop(&name, &slot).await {
                slot.rt().recovering = false;
            }
        });
    }

    /// Runs while `rt.recovering` is set. Returns `true` when it handed recovery over to a newly
    /// started instance (the flag was already cleared for it), `false` when the caller must clear it.
    async fn recovery_loop(self: &Arc<Self>, name: &str, slot: &Arc<Slot>) -> bool {
        loop {
            let (config, attempt) = {
                let rt = slot.rt();
                (rt.config.clone(), rt.crash_count)
            };
            if !config.restart_on_crash {
                error!("[{}] Crash recovery is disabled (restart_on_crash: false)", name);
                self.release_port_if_idle(name, slot).await;
                return false;
            }
            if attempt >= config.max_restarts {
                let message = format!("gave up after {} consecutive restart attempts", attempt);
                error!("[{}] {}", name, message);
                slot.rt().last_error = Some(message);
                self.release_port_if_idle(name, slot).await;
                return false;
            }
            // A container can't start while the Docker engine is down (Docker Desktop closed, or not yet up
            // after a reboot). Wait for it without using up restart attempts.
            if config.is_docker() && !crate::docker::engine_reachable().await {
                if !self.wait_for_docker(name, slot).await {
                    return false;
                }
                continue;
            }
            slot.rt().crash_count = attempt + 1;
            let delay = config.backoff_secs(attempt);
            warn!("[{}] Restarting in {}s (attempt {}/{})", name, delay, attempt + 1, config.max_restarts);
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
                _ = self.shutdown.cancelled() => return false,
            }

            let _op = slot.ops.lock().await;
            let still_registered = self.slot_opt(name).is_some_and(|s| Arc::ptr_eq(&s, slot));
            if self.shutdown.is_cancelled() || !still_registered {
                return false;
            }
            if self.state_manager.get_target_state(name).await != TargetState::Running || slot.rt().running().is_some() {
                return false; // stopped or started by someone else meanwhile
            }
            // Cleared before the start: if the new instance crashes right after becoming current,
            // its exit must be able to schedule a fresh recovery.
            slot.rt().recovering = false;
            match self.start_locked(name, slot, None, true).await {
                Ok(()) => return true,
                Err(e) => {
                    error!("[{}] Restart attempt failed: {}", name, e);
                    let mut rt = slot.rt();
                    if rt.recovering {
                        return true; // another recovery took over meanwhile
                    }
                    rt.recovering = true;
                }
            }
        }
    }

    /// Waits until the Docker engine answers. Returns false when the daemon shuts down or the project was stopped
    /// or removed meanwhile (recovery then ends).
    async fn wait_for_docker(&self, name: &str, slot: &Arc<Slot>) -> bool {
        warn!("[{}] Docker is not running; the container starts as soon as Docker is available", name);
        slot.rt().last_health_status = Some(WAITING_FOR_DOCKER.to_string());
        loop {
            tokio::select! {
                _ = tokio::time::sleep(DOCKER_WAIT_POLL) => {}
                _ = self.shutdown.cancelled() => return false,
            }
            let still_registered = self.slot_opt(name).is_some_and(|s| Arc::ptr_eq(&s, slot));
            if !still_registered || self.state_manager.get_target_state(name).await != TargetState::Running {
                return false;
            }
            if crate::docker::engine_reachable().await {
                info!("[{}] Docker is available again", name);
                return true;
            }
        }
    }

    /// Closes the public port of a project that is down and will not be restarted automatically.
    async fn release_port_if_idle(&self, name: &str, slot: &Arc<Slot>) {
        let _op = slot.ops.lock().await;
        // Not gated on `config.proxy`: a listener left from before `proxy: false` must go too.
        if slot.rt().running().is_none() {
            self.proxy_manager.remove_proxy(name).await;
        }
    }


    /// Stops every instance without changing the persisted target state (so they come back when the
    /// daemon restarts). Background loops stop first; whatever is still running after `deadline` is killed.
    pub async fn stop_all(&self, deadline: Duration) {
        self.shutdown.cancel();
        let slots = self.all_slots();

        let graceful = async {
            let stops = slots.iter().map(|(name, slot)| async move {
                let (instance, config) = {
                    let mut rt = slot.rt();
                    rt.last_health_status = Some("Offline".to_string());
                    (rt.instance.take(), rt.config.clone())
                };
                self.proxy_manager.swap_target(name, None).await;
                if let Some(instance) = instance {
                    self.drain(name, &instance, config.drain_timeout).await;
                    instance.terminate(config.stop_timeout).await;
                    info!("Project '{}' stopped during daemon shutdown", name);
                }
                self.state_manager.update_runtime_info(name, RuntimeRecord::default()).await;
            });
            futures_util::future::join_all(stops).await;
            // Hot-swap retirements, hooks and in-flight launches (which abort on the cancelled token).
            self.tasks.close();
            self.tasks.wait().await;
        };

        if tokio::time::timeout(deadline, graceful).await.is_err() {
            error!("Shutdown took longer than {}s; killing everything still running", deadline.as_secs());
            for (_, slot) in &slots {
                if let Some(instance) = slot.rt().instance.take() {
                    instance.kill_tree();
                }
            }
            // Instances still held by background tasks are killed when those tasks are dropped
            // (RunningProcess / RunningContainer kill their tree on drop).
        }
    }

    /// Kills app processes and containers left behind by a previous daemon run (crash, kill -9,
    /// power loss) before anything is started, so no second copy of an app ever runs.
    /// Honours `kill_orphans_on_start` per project, for processes and containers alike.
    pub async fn reconcile_leftovers(&self) {
        let configs: HashMap<String, ProjectConfig> =
            self.all_slots().into_iter().map(|(name, slot)| (name, slot.rt().config.clone())).collect();
        let mut container_projects: HashSet<String> =
            configs.iter().filter(|(_, c)| c.is_docker() && c.kill_orphans_on_start).map(|(name, _)| name.clone()).collect();

        for (name, state) in self.state_manager.snapshot().await {
            let allowed = configs.get(&name).map(|c| c.kill_orphans_on_start).unwrap_or(true);
            if allowed {
                if let Some(pid) = state.pid {
                    match state.pid_start_time {
                        Some(marker) if crate::proc_table::start_marker(pid) == Some(marker) => {
                            warn!("[{}] Killing leftover process tree {} from a previous daemon run", name, pid);
                            // Scans the process table: keep it off the async worker threads.
                            if let Err(e) = tokio::task::spawn_blocking(move || kill_leftover_tree(pid)).await {
                                error!("[{}] Killing leftover process tree {} failed: {}", name, pid, e);
                            }
                        }
                        Some(_) => {} // gone, or the PID now belongs to another process
                        None => warn!("[{}] Previous run recorded PID {} without a start time; not touching it", name, pid),
                    }
                }
                // Also covers a project removed from the configuration while the daemon was down.
                if state.container_id.is_some() {
                    container_projects.insert(name.clone());
                }
            }
            if state.pid.is_some() || state.container_id.is_some() || state.internal_port.is_some() {
                self.state_manager.update_runtime_info(&name, RuntimeRecord::default()).await;
            }
        }

        crate::docker::cleanup_orphan_containers(&container_projects).await;
    }


    /// Every 5s: measures each instance's whole process tree (or container), records it, and acts on
    /// the thresholds: warn, zero-downtime swap (only if there is RAM for a second copy), or kill
    /// (the instance is then restarted by crash recovery).
    pub fn start_memory_guardian(supervisor: Arc<Self>) {
        let sup = Arc::clone(&supervisor);
        supervisor.tasks.spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(GUARDIAN_INTERVAL) => {}
                    _ = sup.shutdown.cancelled() => return,
                }
                sup.guardian_tick().await;
            }
        });
    }

    async fn guardian_tick(self: &Arc<Self>) {
        self.close_idle_logs();
        let running = self.running_instances();
        if running.is_empty() {
            return;
        }
        let instances: Vec<Arc<ProjectInstance>> = running.iter().map(|(_, _, i)| Arc::clone(i)).collect();
        let system = Arc::clone(&self.system);
        let processes = tokio::task::spawn_blocking(move || {
            let (available_mb, total_mb) = {
                let mut sys = system.lock().unwrap_or_else(|p| p.into_inner());
                sys.refresh_memory();
                (sys.available_memory() as f64 / BYTES_PER_MB, sys.total_memory() as f64 / BYTES_PER_MB)
            };
            (measure_process_trees(&instances), available_mb, total_mb)
        });
        // All containers at once, each bounded: one slow engine costs at most GUARDIAN_DOCKER_TIMEOUT
        // per tick instead of up to a minute per container.
        let containers = futures_util::future::join_all(running.iter().map(|(_, _, instance)| async move {
            match &**instance {
                ProjectInstance::Container(c) => tokio::time::timeout(GUARDIAN_DOCKER_TIMEOUT, c.get_memory_mb()).await.ok().flatten(),
                ProjectInstance::Process(_) => None,
            }
        }));
        let (measured, container_mb) = tokio::join!(processes, containers);
        let Ok((process_mb, available_mb, total_mb)) = measured else { return };

        for (((name, slot, instance), process_mb), container_mb) in running.into_iter().zip(process_mb).zip(container_mb) {
            let memory_mb = match &*instance {
                ProjectInstance::Process(_) => process_mb,
                ProjectInstance::Container(_) => container_mb,
            };
            let Some(memory_mb) = memory_mb else {
                // Not measurable right now (Docker engine down, process just exited): show "—", not a stale value.
                let mut rt = slot.rt();
                if rt.instance.as_ref().map(|i| i.id()) == Some(instance.id()) {
                    rt.last_memory_mb = None;
                }
                continue;
            };

            let (action, alert) = {
                let mut rt = slot.rt();
                if rt.instance.as_ref().map(|i| i.id()) != Some(instance.id()) {
                    continue;
                }
                rt.last_memory_mb = Some(memory_mb);
                let (limit, warning_threshold) = (rt.config.max_memory_mb, rt.config.warning_threshold);
                let sample = Sample { instance_id: instance.id(), memory_mb, total_ram_mb: total_mb, now: Instant::now() };
                let alert = rt.memory_alerts.update(&self.alert_settings, sample, limit, warning_threshold);
                (memory_action(&mut rt, memory_mb, available_mb), alert)
            };
            if let Some(alert) = alert {
                warn!("[{}] {}", name, alert);
            }

            match action {
                MemoryAction::None => {}
                MemoryAction::Warn(message) => warn!("[{}] {}", name, message),
                MemoryAction::Kill => {
                    error!("[{}] Memory {:.1} MB reached the kill threshold; killing the instance (it will be restarted)", name, memory_mb);
                    instance.kill_tree();
                }
                MemoryAction::Swap => {
                    let sup = Arc::clone(self);
                    let instance_id = instance.id();
                    self.tasks.spawn(async move {
                        // Another operation is running (maybe this very swap): the next tick decides again.
                        let Ok(_op) = slot.ops.try_lock() else { return };
                        {
                            let mut rt = slot.rt();
                            if rt.instance.as_ref().map(|i| i.id()) != Some(instance_id) {
                                return; // already replaced meanwhile
                            }
                            // The cooldown starts only once the swap really starts; setting it earlier
                            // would block swaps for 5 minutes whenever the lock happened to be busy.
                            rt.memory_swap_after = Some(Instant::now() + MEMORY_SWAP_COOLDOWN);
                        }
                        warn!("[{}] Memory {:.1} MB reached the restart threshold; hot-swapping to reclaim it", name, memory_mb);
                        if let Err(e) = sup.restart_locked(&name, &slot, false, None).await {
                            warn!("[{}] Memory hot-swap failed: {}", name, e);
                        }
                    });
                }
            }
        }
    }

    /// Every 15s: probes each running instance. After `unhealthy_restart_after` consecutive failures
    /// the hung instance is replaced with a zero-downtime restart.
    pub fn start_liveness_checker(supervisor: Arc<Self>) {
        let sup = Arc::clone(&supervisor);
        supervisor.tasks.spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(LIVENESS_INTERVAL) => {}
                    _ = sup.shutdown.cancelled() => return,
                }
                sup.liveness_tick().await;
            }
        });
    }

    async fn liveness_tick(self: &Arc<Self>) {
        let targets: Vec<_> = self
            .running_instances()
            .into_iter()
            .filter_map(|(name, slot, instance)| {
                let port = instance.internal_port()?;
                let config = slot.rt().config.clone();
                (config.health_check_type != HealthCheckType::None).then_some((name, slot, instance, port, config))
            })
            .collect();

        let probes = targets.iter().map(|(_, _, _, port, config)| async move {
            let target = HealthTarget {
                port: *port,
                check_type: &config.health_check_type,
                path: &config.health_check,
                host_header: config.health_check_host.as_deref(),
            };
            probe_endpoint(&target).await
        });
        let results = futures_util::future::join_all(probes).await;
        // While the Docker engine is down (e.g. Docker Desktop closed) a container can't answer, and a
        // replacement can't start either: report that instead of counting failures toward a replacement.
        let has_containers = targets.iter().any(|(_, _, instance, _, _)| matches!(**instance, ProjectInstance::Container(_)));
        let docker_up = !has_containers || crate::docker::engine_reachable().await;

        for ((name, slot, instance, _, config), (ok, latency)) in targets.into_iter().zip(results) {
            let replace = {
                let mut rt = slot.rt();
                if rt.instance.as_ref().map(|i| i.id()) != Some(instance.id()) {
                    continue;
                }
                if !docker_up && matches!(*instance, ProjectInstance::Container(_)) {
                    rt.health_failures = 0;
                    rt.last_health_latency_ms = None;
                    rt.last_health_status = Some(DOCKER_DOWN.to_string());
                    continue;
                }
                rt.last_health_latency_ms = latency;
                if ok {
                    rt.health_failures = 0;
                    rt.last_health_status = Some("200 OK".to_string());
                    false
                } else {
                    rt.health_failures += 1;
                    rt.last_health_status = Some(format!("Degraded ({} failed checks)", rt.health_failures));
                    let limit = config.unhealthy_restart_after;
                    limit > 0 && rt.health_failures >= limit
                }
            };
            if replace {
                let sup = Arc::clone(self);
                let instance_id = instance.id();
                self.tasks.spawn(async move {
                    // Lock busy: the failure count stays at the limit, so the next tick tries again.
                    let Ok(_op) = slot.ops.try_lock() else { return };
                    {
                        let mut rt = slot.rt();
                        if rt.instance.as_ref().map(|i| i.id()) != Some(instance_id) {
                            return;
                        }
                        rt.health_failures = 0;
                    }
                    error!("[{}] Failed {} health checks in a row; replacing the instance", name, config.unhealthy_restart_after);
                    if let Err(e) = sup.restart_locked(&name, &slot, false, None).await {
                        warn!("[{}] Replacing the unhealthy instance failed: {}", name, e);
                    }
                });
            }
        }
    }

    fn spawn_post_start(&self, config: &ProjectConfig, log: &SharedLog) {
        if let Some(cmd) = config.post_start.clone() {
            let config = config.clone();
            let log = log.clone();
            let shutdown = self.shutdown.clone();
            self.tasks.spawn(async move {
                // `hook_timeout` (600 s by default) is longer than the shutdown deadline; shutdown must not
                // wait for it. Dropping the hook kills its whole tree (see `run_hook`).
                tokio::select! {
                    result = run_hook("post_start", &cmd, &config, &log) => {
                        if let Err(e) = result {
                            warn!("[{}] {}", config.name, e);
                        }
                    }
                    _ = shutdown.cancelled() => info!("[{}] post_start hook stopped: the daemon is shutting down", config.name),
                }
            });
        }
    }

    // Read-only views: these must never wait for a running lifecycle operation.

    pub async fn get_status_list(&self) -> Vec<ProjectStatusDto> {
        self.all_slots().iter().map(|(name, slot)| status_dto(name, &slot.rt())).collect()
    }

    pub async fn get_project_info(&self, name: &str) -> Option<ProjectInfoDto> {
        let slot = self.slot_opt(name)?;
        let rt = slot.rt();
        let status = status_dto(name, &rt);
        Some(ProjectInfoDto {
            name: name.to_string(),
            runtime: status.runtime,
            status: status.status,
            pid: status.pid,
            container_id: status.container_id,
            internal_port: status.internal_port,
            uptime_secs: status.uptime_secs,
            memory_mb: status.memory_mb,
            restart_count: rt.restart_count,
            health_status: status.health_status,
            health_latency_ms: status.health_latency_ms,
            last_error: rt.last_error.clone(),
            memory_alert: status.memory_alert,
            config: rt.config.clone(),
            config_path: None,
        })
    }
}

async fn startup_check(config: &ProjectConfig, instance: &ProjectInstance) -> Result<Option<f64>, String> {
    match instance.internal_port() {
        Some(port) => {
            let target = HealthTarget {
                port,
                check_type: &config.health_check_type,
                path: &config.health_check,
                host_header: config.health_check_host.as_deref(),
            };
            match wait_for_health(&target, config.startup_timeout).await {
                (true, latency) => Ok(latency),
                (false, _) => Err(format!("health check did not pass within {}s", config.startup_timeout)),
            }
        }
        None => {
            tokio::time::sleep(WORKER_STARTUP_GRACE).await;
            Ok(None)
        }
    }
}

/// Whole-tree memory (MB) of each process instance, in the same order; `None` for containers
/// (measured through the Docker API) and for trees that are already gone. Blocking: run off the runtime.
fn measure_process_trees(instances: &[Arc<ProjectInstance>]) -> Vec<Option<f64>> {
    // Windows: the Job Object lists exactly the instance's processes, so no system-wide scan is needed.
    #[cfg(windows)]
    {
        instances
            .iter()
            .map(|instance| match &**instance {
                ProjectInstance::Process(p) => p.tree_memory_bytes().map(|b| b as f64 / BYTES_PER_MB),
                ProjectInstance::Container(_) => None,
            })
            .collect()
    }
    #[cfg(not(windows))]
    {
        let has_processes = instances.iter().any(|i| matches!(**i, ProjectInstance::Process(_)));
        let table = has_processes.then(ProcTable::snapshot);
        instances
            .iter()
            .map(|instance| match (&**instance, &table) {
                (ProjectInstance::Process(p), Some(table)) => table.tree_rss_bytes(p.pid).map(|b| b as f64 / BYTES_PER_MB),
                _ => None,
            })
            .collect()
    }
}

fn memory_action(rt: &mut Runtime, memory_mb: f64, available_mb: f64) -> MemoryAction {
    let Some(limit) = rt.config.max_memory_mb else { return MemoryAction::None };
    let now = Instant::now();
    if memory_mb >= limit * rt.config.kill_threshold {
        return MemoryAction::Kill;
    }
    let warn_due = rt.memory_warned_at.is_none_or(|t| now.duration_since(t) >= MEMORY_WARNING_INTERVAL);
    if memory_mb >= limit * rt.config.restart_threshold {
        let cooling = rt.memory_swap_after.is_some_and(|t| now < t);
        if cooling {
            return MemoryAction::None;
        }
        if rt.config.proxy && rt.config.graceful_restart && available_mb >= memory_mb * SWAP_MEMORY_MARGIN {
            // The cooldown is set by the swap task once it holds the project lock.
            return MemoryAction::Swap;
        }
        if warn_due {
            rt.memory_warned_at = Some(now);
            return MemoryAction::Warn(format!(
                "Memory {:.1} MB is over the restart threshold, but only {:.0} MB RAM is free; not starting a second copy (kill threshold still applies)",
                memory_mb, available_mb
            ));
        }
        return MemoryAction::None;
    }
    if memory_mb >= limit * rt.config.warning_threshold && warn_due {
        rt.memory_warned_at = Some(now);
        return MemoryAction::Warn(format!("High memory: {:.1} MB / {:.1} MB", memory_mb, limit));
    }
    MemoryAction::None
}

fn kill_leftover_tree(pid: u32) {
    #[cfg(unix)]
    crate::unix_proc::signal_group(pid, nix::sys::signal::Signal::SIGKILL);
    #[cfg(windows)]
    {
        // Normally the Job Object already killed the tree when the old daemon died; this covers the rest.
        let table = ProcTable::snapshot();
        let mut sys = sysinfo::System::new();
        sys.refresh_processes_specifics(sysinfo::ProcessRefreshKind::new());
        for member in table.tree(pid) {
            if let Some(process) = sys.process(sysinfo::Pid::from(member as usize)) {
                process.kill();
            }
        }
    }
}

fn status_dto(name: &str, rt: &Runtime) -> ProjectStatusDto {
    let running = rt.running();
    let runtime = rt
        .config
        .runtime
        .clone()
        .unwrap_or_else(|| if rt.config.image.is_some() { "docker" } else { "native" }.to_string());
    ProjectStatusDto {
        name: name.to_string(),
        runtime,
        cwd: rt.config.cwd.clone(),
        port: rt.config.port.filter(|_| rt.config.proxy),
        internal_port: running.and_then(|i| i.internal_port()),
        pid: running.and_then(|i| i.pid()),
        container_id: running.and_then(|i| i.container_id()),
        status: if running.is_some() { "RUNNING" } else { "STOPPED" }.to_string(),
        uptime_secs: running.and(rt.started_at).map(|t| t.elapsed().as_secs()),
        memory_mb: running.and(rt.last_memory_mb),
        health_endpoint: rt.config.health_check.clone(),
        health_status: match running {
            Some(_) => rt.last_health_status.clone().unwrap_or_else(|| "Starting".to_string()),
            None => rt
                .last_health_status
                .clone()
                .filter(|s| s == "Crashed" || s == "Failed" || s == WAITING_FOR_DOCKER)
                .unwrap_or_else(|| "Offline".to_string()),
        },
        health_latency_ms: running.and(rt.last_health_latency_ms),
        memory_alert: running.and(rt.memory_alerts.current.clone()),
        image: rt.config.image.clone(),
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
    /// Warn-only memory alert (high share of RAM without a limit, or steady growth). `default` keeps
    /// a newer CLI/GUI working against an older daemon that doesn't send it.
    #[serde(default)]
    pub memory_alert: Option<String>,
    /// Docker image of a container project (its working folder means nothing there).
    #[serde(default)]
    pub image: Option<String>,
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
    /// Why the last start/restart failed, or why crash recovery gave up.
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub memory_alert: Option<String>,
    pub config: ProjectConfig,
    pub config_path: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_with_limit(limit: f64) -> Runtime {
        let config = ProjectConfig {
            name: "app".into(),
            port: Some(3000),
            cmd: Some("x".into()),
            max_memory_mb: Some(limit),
            log_file: Some(std::env::temp_dir().join("pyn_guardian_test.log")),
            ..ProjectConfig::default()
        };
        Runtime::new(config)
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_gives_up_on_a_busy_project_instead_of_queueing() {
        let slot = Slot { ops: AsyncMutex::new(()), rt: StdMutex::new(runtime_with_limit(100.0)) };
        let running_operation = slot.ops.lock().await;

        let err = slot.lock_for_request("app").await.unwrap_err();
        assert!(err.contains("busy"), "{}", err);

        drop(running_operation);
        assert!(slot.lock_for_request("app").await.is_ok());
    }

    #[test]
    fn guardian_is_off_without_a_limit() {
        let mut rt = runtime_with_limit(100.0);
        rt.config.max_memory_mb = None;
        assert!(matches!(memory_action(&mut rt, 10_000.0, 100_000.0), MemoryAction::None));
    }

    #[test]
    fn guardian_kills_at_the_hard_threshold() {
        let mut rt = runtime_with_limit(100.0);
        assert!(matches!(memory_action(&mut rt, 100.0, 100_000.0), MemoryAction::Kill));
    }

    #[test]
    fn guardian_keeps_asking_for_a_swap_until_one_actually_starts() {
        let mut rt = runtime_with_limit(100.0);
        assert!(matches!(memory_action(&mut rt, 95.0, 100_000.0), MemoryAction::Swap));
        // The swap task could not get the lock: no cooldown was set, so the next tick asks again.
        assert!(matches!(memory_action(&mut rt, 95.0, 100_000.0), MemoryAction::Swap));
        // Once a swap starts, its task sets the cooldown.
        rt.memory_swap_after = Some(Instant::now() + MEMORY_SWAP_COOLDOWN);
        assert!(matches!(memory_action(&mut rt, 95.0, 100_000.0), MemoryAction::None), "cooldown");
    }

    #[tokio::test]
    async fn logs_of_stopped_projects_are_closed() {
        let dir = temp_dir("idle_log");
        let sup = supervisor(&dir).await;
        sup.add_project(failing_web(&sup, &dir).await).await.unwrap();
        let log = sup.slot_opt("web").unwrap().rt().log.clone();
        log.lock().await.note("hello").await;
        assert!(log.lock().await.is_open());
        sup.close_idle_logs();
        assert!(!log.lock().await.is_open());
    }

    #[test]
    fn guardian_does_not_swap_without_ram_for_a_second_copy() {
        let mut rt = runtime_with_limit(100.0);
        assert!(matches!(memory_action(&mut rt, 95.0, 50.0), MemoryAction::Warn(_)));
        assert!(matches!(memory_action(&mut rt, 95.0, 50.0), MemoryAction::None), "warning is rate-limited");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pyn_sup_x_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A private block of 50 internal ports for one test supervisor, in 29000-32499: above the public test
    /// ports (`public_port`, 23000-28999) and below the Linux ephemeral range. A block taken after `bind(0)`
    /// depends on the OS's ephemeral range; where that range is low (seen on a Windows CI runner) it overlapped
    /// the public ports of parallel tests, and a dead app passed its health check on another test's proxy.
    pub(super) fn internal_block() -> (u16, u16) {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let start = 29_000 + (std::process::id().wrapping_mul(13).wrapping_add(n) % 70) as u16 * 50;
        (start, start + 49)
    }

    async fn supervisor(dir: &std::path::Path) -> Arc<Supervisor> {
        let state = Arc::new(StateManager::new(Some(dir.join("state.json"))));
        let (start, end) = internal_block();
        let allocator = PortAllocator::new(start, end, Default::default());
        let config = PynConfig {
            log_dir: dir.to_path_buf(),
            internal_port_range_start: start,
            internal_port_range_end: end,
            ..PynConfig::default()
        };
        let proxy = ProxyManager::new(pyn_proxy::ProxySettings { bind_host: "127.0.0.1".into(), ..Default::default() });
        Arc::new(Supervisor::new(config, allocator, Arc::new(proxy), state))
    }

    /// A public port for a test project, outside the OS ephemeral ranges (Linux 32768+, Windows 49152+):
    /// a port from `bind(0)` can be taken again by any parallel test's outgoing connection before the
    /// proxy binds it.
    ///
    /// On Unix, free means nothing accepts connections there; it is probed by connecting, never by binding:
    /// a child that a parallel test forks at that moment holds a copy of every open socket until its exec,
    /// so a probe listener could still occupy the port when the proxy binds it ("Address already in use").
    pub(super) fn public_port(sup: &Supervisor) -> u16 {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        loop {
            let offset = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let port = 23_000 + (std::process::id().wrapping_mul(7).wrapping_add(offset) % 6_000) as u16;
            if sup.reserved_ports.check_public_port(port).is_ok() && nothing_listens_on(port) {
                return port;
            }
        }
    }

    #[cfg(unix)]
    fn nothing_listens_on(port: u16) -> bool {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        matches!(
            std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused
        )
    }

    /// Windows has no fork and std's sockets are not inheritable, so a bind probe is safe there; a connect
    /// probe would not be (a refused localhost connect takes ~2 s because Windows retries the SYN).
    #[cfg(windows)]
    fn nothing_listens_on(port: u16) -> bool {
        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
    }

    /// A proxied project whose process exits at once: every start fails. `exit 1` works in sh and cmd.exe.
    async fn failing_web(sup: &Supervisor, dir: &std::path::Path) -> ProjectConfig {
        let port = public_port(sup);
        ProjectConfig {
            name: "web".into(),
            cwd: dir.to_string_lossy().to_string(),
            cmd: Some("exit 1".into()),
            port: Some(port),
            health_check_type: HealthCheckType::Tcp,
            startup_timeout: 10,
            restart_backoff_seconds: 30,
            log_file: Some(dir.join("web.log")),
            ..ProjectConfig::default()
        }
    }

    #[tokio::test]
    async fn daemon_owned_ports_cannot_be_public_ports() {
        let dir = temp_dir("reserved");
        let sup = supervisor(&dir).await;
        let mut cfg = failing_web(&sup, &dir).await;
        cfg.port = Some(sup.reserved_ports.ipc_port);
        assert!(sup.add_project(cfg.clone()).await.unwrap_err().contains("IPC"));
        cfg.port = Some(sup.reserved_ports.internal_start);
        assert!(sup.add_project(cfg).await.unwrap_err().contains("internal port range"));
    }

    #[tokio::test]
    async fn failed_manual_start_releases_the_public_port() {
        let dir = temp_dir("release");
        let sup = supervisor(&dir).await;
        sup.add_project(failing_web(&sup, &dir).await).await.unwrap();
        assert!(sup.start_project("web").await.is_err());
        assert!(!sup.proxy_manager.has_proxy("web"), "a stopped project must not hold its public port");
        assert!(!sup.slot_opt("web").unwrap().rt().recovering, "a manual start is not retried");
    }

    #[tokio::test]
    async fn failed_start_after_recovery_gave_up_releases_the_port() {
        let dir = temp_dir("gave_up");
        let sup = supervisor(&dir).await;
        sup.add_project(failing_web(&sup, &dir).await).await.unwrap();
        // Recovery gave up earlier: the target is still RUNNING, but nothing will retry.
        sup.state_manager.set_target_state("web", TargetState::Running).await;
        assert!(sup.start_project("web").await.is_err());
        assert!(!sup.proxy_manager.has_proxy("web"), "nothing retries, so the port must be closed");
        assert!(!sup.slot_opt("web").unwrap().rt().recovering);
    }

    #[tokio::test]
    async fn names_differing_only_in_case_are_rejected() {
        let dir = temp_dir("case");
        let sup = supervisor(&dir).await;
        sup.add_project(failing_web(&sup, &dir).await).await.unwrap();
        let other = ProjectConfig { name: "Web".into(), ..failing_web(&sup, &dir).await };
        assert!(sup.add_project(other).await.unwrap_err().contains("letter case"));
        // The same name is an update, not a clash.
        sup.add_project(failing_web(&sup, &dir).await).await.unwrap();
    }

    #[tokio::test]
    async fn create_never_replaces_an_existing_project() {
        let dir = temp_dir("create");
        let sup = supervisor(&dir).await;
        sup.create_project(failing_web(&sup, &dir).await).await.unwrap();
        assert!(sup.create_project(failing_web(&sup, &dir).await).await.unwrap_err().contains("already exists"));
        sup.add_project(failing_web(&sup, &dir).await).await.unwrap();
    }

    /// A proxied project whose process keeps running and needs no health check.
    async fn sleeping_web(sup: &Supervisor, dir: &std::path::Path) -> ProjectConfig {
        let cmd = if cfg!(windows) { "ping -n 60 127.0.0.1 >NUL" } else { "sleep 60" };
        ProjectConfig {
            cmd: Some(cmd.into()),
            health_check_type: HealthCheckType::None,
            stop_timeout: 2,
            drain_timeout: 0,
            ..failing_web(sup, dir).await
        }
    }

    #[tokio::test]
    async fn switching_to_proxy_false_closes_the_public_listener() {
        let dir = temp_dir("proxy_off");
        let sup = supervisor(&dir).await;
        let mut cfg = sleeping_web(&sup, &dir).await;
        sup.add_project(cfg.clone()).await.unwrap();
        sup.start_project("web").await.unwrap();
        assert!(sup.proxy_manager.has_proxy("web"));

        cfg.proxy = false;
        sup.add_project(cfg).await.unwrap();
        sup.restart_project("web", false, None).await.unwrap();
        assert!(!sup.proxy_manager.has_proxy("web"), "a worker must not keep the old public port");
        assert!(sup.slot_opt("web").unwrap().rt().running().is_some());
        sup.stop_all(Duration::from_secs(10)).await;
    }

    #[tokio::test]
    async fn crash_cleanup_does_not_clobber_a_newly_activated_instance() {
        let dir = temp_dir("crash_race");
        let sup = supervisor(&dir).await;
        sup.add_project(sleeping_web(&sup, &dir).await).await.unwrap();
        sup.start_project("web").await.unwrap();
        let slot = sup.slot_opt("web").unwrap();
        let first = slot.rt().instance.clone().unwrap();

        // A lifecycle operation (e.g. a hot-swap) holds the project lock while the current instance crashes.
        let op = slot.ops.lock().await;
        first.kill_tree();
        for _ in 0..100 {
            if slot.rt().instance.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(slot.rt().instance.is_none(), "the crash was noticed");

        // That operation then activates its new instance.
        let (config, log) = {
            let rt = slot.rt();
            (rt.config.clone(), rt.log.clone())
        };
        let (second, latency) = sup.launch("web", &config, &log, None).await.unwrap();
        assert!(sup.activate("web", &slot, &second, latency).is_none());
        sup.proxy_manager.swap_target("web", second.internal_port()).await;
        drop(op);

        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(sup.proxy_manager.current_backend("web"), second.internal_port(), "backend of the new instance kept");
        assert_eq!(slot.rt().instance.as_ref().map(|i| i.id()), Some(second.id()));
        assert!(!slot.rt().recovering, "no recovery for a project that is running");
        sup.stop_all(Duration::from_secs(10)).await;
    }

    #[tokio::test]
    async fn failed_autostart_is_retried_and_keeps_the_port() {
        let dir = temp_dir("autostart");
        let sup = supervisor(&dir).await;
        sup.add_project(failing_web(&sup, &dir).await).await.unwrap();
        sup.state_manager.set_target_state("web", TargetState::Running).await;

        assert!(sup.autostart_project("web").await.is_err());
        assert!(sup.slot_opt("web").unwrap().rt().recovering, "boot failure must schedule crash recovery");
        assert!(sup.proxy_manager.has_proxy("web"), "port stays reserved while recovery will retry");

        // A second failure path must not start a second recovery loop.
        assert!(sup.autostart_project("web").await.is_err());
        sup.stop_project("web").await.unwrap();
        assert!(!sup.proxy_manager.has_proxy("web"));
        sup.stop_all(Duration::from_secs(5)).await;
    }
}

#[cfg(all(test, unix))]
mod lifecycle_tests {
    //! End-to-end checks with real processes (Unix): no instance or child survives stop, restart or crash.
    use super::*;
    use std::collections::HashSet;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pyn_sup_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A worker that starts a child of its own, so we can check the whole tree is cleaned up.
    fn worker(name: &str, dir: &std::path::Path) -> ProjectConfig {
        ProjectConfig {
            name: name.into(),
            cwd: dir.to_string_lossy().to_string(),
            cmd: Some("sleep 300 & sleep 300; wait".into()),
            proxy: false,
            health_check_type: HealthCheckType::None,
            stop_timeout: 2,
            drain_timeout: 0,
            restart_backoff_seconds: 1,
            log_file: Some(dir.join(format!("{}.log", name))),
            ..ProjectConfig::default()
        }
    }

    async fn supervisor(dir: &std::path::Path) -> Arc<Supervisor> {
        let state = Arc::new(StateManager::new(Some(dir.join("state.json"))));
        let (start, end) = super::tests::internal_block();
        let allocator = PortAllocator::new(start, end, HashSet::new());
        let config = PynConfig {
            log_dir: dir.to_path_buf(),
            internal_port_range_start: start,
            internal_port_range_end: end,
            ..PynConfig::default()
        };
        Arc::new(Supervisor::new(config, allocator, Arc::new(ProxyManager::default()), state))
    }

    fn group_alive(pgid: u32) -> bool {
        nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid as i32), None).is_ok()
    }

    fn current_pid(sup: &Supervisor, name: &str) -> Option<u32> {
        sup.slot_opt(name)?.rt().running().and_then(|i| i.pid())
    }

    #[tokio::test]
    async fn stop_kills_the_whole_tree() {
        let dir = temp_dir("stop");
        let sup = supervisor(&dir).await;
        sup.add_project(worker("w", &dir)).await.unwrap();
        sup.start_project("w").await.unwrap();
        let pid = current_pid(&sup, "w").unwrap();
        assert!(group_alive(pid));

        sup.stop_project("w").await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!group_alive(pid), "no process of the group may survive a stop");
        assert_eq!(sup.state_manager.get_target_state("w").await, TargetState::Stopped);
    }

    #[tokio::test]
    async fn restart_is_not_mistaken_for_a_crash() {
        let dir = temp_dir("restart");
        let sup = supervisor(&dir).await;
        sup.add_project(worker("w", &dir)).await.unwrap();
        sup.start_project("w").await.unwrap();
        let first = current_pid(&sup, "w").unwrap();

        sup.restart_project("w", false, None).await.unwrap();
        let second = current_pid(&sup, "w").unwrap();
        assert_ne!(first, second);

        // Give the old exit watcher time to (wrongly) react.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(current_pid(&sup, "w"), Some(second), "the new instance must stay current");
        assert!(!group_alive(first));
        assert!(group_alive(second));
        assert_eq!(sup.slot_opt("w").unwrap().rt().crash_count, 0);
        sup.stop_all(Duration::from_secs(10)).await;
        assert!(!group_alive(second));
    }

    #[tokio::test]
    async fn crash_is_recovered_with_a_new_instance() {
        let dir = temp_dir("crash");
        let sup = supervisor(&dir).await;
        sup.add_project(worker("w", &dir)).await.unwrap();
        sup.start_project("w").await.unwrap();
        let first = current_pid(&sup, "w").unwrap();

        crate::unix_proc::signal_group(first, nix::sys::signal::Signal::SIGKILL);
        let mut recovered = None;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            recovered = current_pid(&sup, "w").filter(|p| *p != first);
            if recovered.is_some() {
                break;
            }
        }
        let second = recovered.expect("crash recovery should start a new instance");
        assert!(group_alive(second));
        sup.stop_all(Duration::from_secs(10)).await;
        assert!(!group_alive(second));
    }

    #[tokio::test]
    async fn failed_candidate_keeps_the_running_version() {
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            return; // needs a real HTTP server
        }
        let dir = temp_dir("rollback");
        let sup = supervisor(&dir).await;
        let port = super::tests::public_port(&sup);
        let web = ProjectConfig {
            proxy: true,
            port: Some(port),
            cmd: Some("exec python3 -m http.server $PORT --bind 127.0.0.1".into()),
            health_check_type: HealthCheckType::Tcp,
            startup_timeout: 20,
            ..worker("web", &dir)
        };
        sup.add_project(web).await.unwrap();
        sup.start_project("web").await.unwrap();
        let active = current_pid(&sup, "web").unwrap();

        // The next candidate fails its pre_start hook: the running instance must be untouched.
        sup.slot_opt("web").unwrap().rt().config.pre_start = Some("exit 3".into());
        assert!(sup.restart_project("web", false, None).await.is_err());
        assert_eq!(current_pid(&sup, "web"), Some(active), "rollback keeps the active instance");
        assert!(group_alive(active));
        sup.stop_all(Duration::from_secs(10)).await;
        assert!(!group_alive(active));
    }

    #[tokio::test]
    async fn cancelled_hook_kills_its_whole_group() {
        let dir = temp_dir("hook_cancel");
        let pid_file = dir.join("hook.pid");
        let config = worker("h", &dir);
        let log = open_log(&config);
        let cmd = format!("echo $$ > '{}'; sleep 300 & sleep 300; wait", pid_file.display());
        let result = tokio::time::timeout(Duration::from_secs(1), run_hook("post_start", &cmd, &config, &log)).await;
        assert!(result.is_err(), "the hook was still running when it was cancelled");
        let pgid: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!group_alive(pgid), "dropping the hook must kill its background children too");
    }

    #[tokio::test]
    async fn hook_timeout_kills_the_hook() {
        let dir = temp_dir("hook");
        let config = ProjectConfig { hook_timeout: 1, ..worker("h", &dir) };
        let log = open_log(&config);
        let started = Instant::now();
        let result = run_hook("pre_start", "sleep 30", &config, &log).await;
        assert!(result.unwrap_err().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
