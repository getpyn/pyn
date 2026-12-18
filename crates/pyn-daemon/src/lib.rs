use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

use pyn_core::{
    get_default_config_path, get_or_create_auth_token, parse_docker_compose, PortAllocator, ProjectConfig, PynConfig,
    StateManager, TargetState,
};
use pyn_ipc::IpcServer;
use pyn_process::Supervisor;
use pyn_proxy::{ProxyManager, ProxySettings};

#[cfg(windows)]
pub mod windows_service;

/// Logs for the daemon: stdout (journald / `docker logs` / foreground) plus a file in the log dir,
/// rotated daily and kept for 7 days. Keep the returned guard alive until the process exits.
pub fn init_daemon_logging() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{fmt, EnvFilter};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let file_appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("pyn-daemon")
        .filename_suffix("log")
        .max_log_files(7)
        .build(pyn_core::get_default_log_dir());

    match file_appender {
        Ok(appender) => {
            let (writer, guard) = tracing_appender::non_blocking(appender);
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(fmt::layer())
                .with(fmt::layer().with_ansi(false).with_writer(writer))
                .try_init();
            Some(guard)
        }
        Err(e) => {
            let _ = tracing_subscriber::registry().with(filter).with(fmt::layer()).try_init();
            warn!("Daemon file logging disabled: {}", e);
            None
        }
    }
}

/// Global config plus every registered project file. Invalid projects are skipped with an error;
/// they never take the valid ones down with them.
fn load_projects() -> PynConfig {
    let config_path = get_default_config_path();
    let mut config = if config_path.exists() {
        PynConfig::load_from_file(&config_path).unwrap_or_else(|e| {
            error!("Could not load {:?}: {}. Continuing with registered projects only.", config_path, e);
            PynConfig::default()
        })
    } else {
        let root = pyn_core::get_pyn_root();
        let compose = ["docker.yaml", "docker-compose.yml"].iter().map(|f| root.join(f)).find(|p| p.exists());
        let mut cfg = PynConfig::default();
        if let Some(path) = compose {
            match parse_docker_compose(&path, &cfg.log_dir) {
                Ok(projects) => cfg.projects = projects,
                Err(e) => error!("Could not load {:?}: {}", path, e),
            }
        }
        cfg
    };

    let registry = pyn_core::RegistryManager::new(None);
    for (name, path) in registry.list() {
        let is_compose = ["docker-compose.yml", "docker.yaml", "docker-compose.yaml"].iter().any(|f| path.ends_with(f));
        if path.is_file() && is_compose {
            match parse_docker_compose(&path, &config.log_dir) {
                Ok(projects) => config.projects.extend(projects),
                Err(e) => error!("Could not load {:?}: {}", path, e),
            }
        } else {
            match pyn_core::load_single_project_file(&path) {
                Ok(proj_cfg) => {
                    info!("Loaded registered project '{}' from {:?}", name, path);
                    config.projects.insert(name, proj_cfg);
                }
                Err(e) => error!("Skipping registered project '{}': {}", name, e),
            }
        }
    }

    for problem in config.validate_and_normalize() {
        error!("{}", problem);
    }
    config
}

/// Descriptors kept back from the proxy for IPC, logs, health probes, Docker and spawning apps.
#[cfg(unix)]
const FD_RESERVE: u64 = 1024;

/// Daemon-wide proxy connection budget. Called after `raise_nofile_limit`, so it sees the raised limit.
fn proxy_connection_budget() -> usize {
    #[cfg(unix)]
    {
        let limit = pyn_process::unix_proc::nofile_limit().unwrap_or(FD_RESERVE * 2);
        let budget = ProxySettings::budget_for_fd_limit(limit, FD_RESERVE);
        info!("Proxy connection budget: {} (open-file limit {})", budget, limit);
        budget
    }
    // Windows has no per-process descriptor limit of this kind; the per-port limit still applies.
    #[cfg(not(unix))]
    ProxySettings::default().connection_budget.available_permits()
}

pub async fn run_daemon_with_shutdown(shutdown_rx: tokio::sync::watch::Receiver<bool>) -> Result<(), anyhow::Error> {
    run_daemon_inner(shutdown_rx, None).await
}

/// Same as `run_daemon_with_shutdown`; `ready` fires once the daemon serves IPC (the Windows
/// service reports RUNNING only then).
pub async fn run_daemon_inner(
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ready: Option<tokio::sync::oneshot::Sender<()>>,
) -> Result<(), anyhow::Error> {
    info!("Starting PYN daemon (pid {})...", std::process::id());
    // Registered before any slow startup work: until then SIGTERM / SIGHUP would still have their default
    // action and kill the daemon in the middle of leftover cleanup or auto-start.
    let signals = ShutdownSignals::register();

    // A root folder controlled by an ordinary user decides what this (SYSTEM) daemon runs: refuse it before
    // reading any config from it.
    tokio::task::spawn_blocking(pyn_core::root_owner::check_system_root_owner)
        .await
        .map_err(|e| anyhow::anyhow!("Root folder check failed: {}", e))?
        .map_err(|e| anyhow::anyhow!("Refusing to start: {}", e))?;

    #[cfg(unix)]
    {
        pyn_process::unix_proc::raise_nofile_limit();
        if pyn_process::unix_proc::is_pid1() {
            // Orphans are re-parented to PID 1. Prefer `docker run --init`; this covers running without it.
            warn!("Running as PID 1: reaping orphaned processes (consider `docker run --init`)");
            tokio::spawn(async {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    // Reads every /proc/<pid>/stat: blocking file I/O, kept off the async workers.
                    if let Err(e) = tokio::task::spawn_blocking(pyn_process::unix_proc::reap_foreign_zombies).await {
                        warn!("Zombie reaper task failed: {}", e);
                    }
                }
            });
        }
    }

    let config = load_projects();
    let token = get_or_create_auth_token().map_err(|e| anyhow::anyhow!("Failed to read auth token: {}", e))?;

    let state_manager = Arc::new(StateManager::new(None));
    let proxy_manager = Arc::new(ProxyManager::new(ProxySettings {
        bind_host: config.proxy_bind_host.clone(),
        idle_timeout: Duration::from_secs(config.proxy_idle_timeout.max(1)),
        connection_budget: Arc::new(tokio::sync::Semaphore::new(proxy_connection_budget())),
    }));
    let port_allocator = PortAllocator::new(
        config.internal_port_range_start,
        config.internal_port_range_end,
        std::collections::HashSet::from([config.ipc_port]),
    );
    let shutdown_timeout = Duration::from_secs(config.shutdown_timeout.max(1));
    let project_configs: HashMap<String, ProjectConfig> = config.projects.clone();

    let supervisor = Arc::new(Supervisor::new(config.clone(), port_allocator, Arc::clone(&proxy_manager), Arc::clone(&state_manager)));

    // Bind IPC before anything else: a second daemon must fail here, before it touches any process.
    let ipc_server = IpcServer::bind(&config.ipc_host, config.ipc_port, token, Arc::clone(&supervisor))
        .await
        .map_err(|e| anyhow::anyhow!("Cannot listen on {}:{} ({}). Is another PYN daemon running?", config.ipc_host, config.ipc_port, e))?;

    supervisor.reconcile_leftovers().await;

    Supervisor::start_memory_guardian(Arc::clone(&supervisor));
    Supervisor::start_liveness_checker(Arc::clone(&supervisor));

    // Auto-start projects marked RUNNING. Each project has its own lock, so they start in parallel.
    for name in project_configs.keys() {
        if state_manager.get_target_state(name).await == TargetState::Running {
            let sup = Arc::clone(&supervisor);
            let name = name.clone();
            tokio::spawn(async move {
                if let Err(e) = sup.autostart_project(&name).await {
                    error!("Auto-start of '{}' failed: {} (retrying with backoff)", name, e);
                }
            });
        }
    }

    if let Some(ready) = ready {
        let _ = ready.send(());
    }

    let result = tokio::select! {
        res = ipc_server.run() => res.map_err(anyhow::Error::from),
        _ = wait_for_shutdown(shutdown_rx, signals) => Ok(()),
    };
    info!("Shutting down: stopping all managed instances (deadline {}s)...", shutdown_timeout.as_secs());
    supervisor.stop_all(shutdown_timeout).await;
    info!("PYN daemon stopped");
    result
}

pub async fn run_daemon() -> Result<(), anyhow::Error> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    run_daemon_with_shutdown(rx).await
}

async fn wait_for_watch(mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        if shutdown_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Signal streams owned by the daemon from the start of `run_daemon_inner`.
struct ShutdownSignals {
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sigint: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sighup: Option<tokio::signal::unix::Signal>,
}

impl ShutdownSignals {
    fn register() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let register = |kind: SignalKind, label: &str| match signal(kind) {
                Ok(s) => Some(s),
                Err(e) => {
                    warn!("Could not install the {} handler: {}", label, e);
                    None
                }
            };
            Self {
                sigterm: register(SignalKind::terminate(), "SIGTERM"),
                sigint: register(SignalKind::interrupt(), "SIGINT"),
                // SIGHUP (closed terminal / ssh session) must not kill the daemon and orphan its apps.
                sighup: register(SignalKind::hangup(), "SIGHUP"),
            }
        }
        #[cfg(not(unix))]
        Self {}
    }
}

#[cfg(unix)]
async fn recv_or_pending(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal.as_mut() {
        Some(s) => {
            s.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn wait_for_shutdown(shutdown_rx: tokio::sync::watch::Receiver<bool>, signals: ShutdownSignals) {
    #[cfg(unix)]
    {
        let ShutdownSignals { mut sigterm, mut sigint, mut sighup } = signals;
        loop {
            tokio::select! {
                _ = wait_for_watch(shutdown_rx.clone()) => return,
                _ = recv_or_pending(&mut sigint) => { info!("SIGINT received"); return; }
                _ = recv_or_pending(&mut sigterm) => {
                    info!("SIGTERM received");
                    return;
                }
                _ = recv_or_pending(&mut sighup) => {
                    info!("SIGHUP received; ignoring (the daemon keeps running)");
                }
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = signals;
        tokio::select! {
            _ = wait_for_watch(shutdown_rx) => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
}
