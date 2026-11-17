use std::collections::HashSet;
use std::sync::Arc;
use tracing::{error, info};

use pyn_core::{
    get_default_config_path, get_or_create_auth_token, parse_docker_compose, PortAllocator,
    PynConfig, StateManager, TargetState,
};
use pyn_ipc::IpcServer;
use pyn_process::Supervisor;
use pyn_proxy::ProxyManager;

#[cfg(windows)]
pub mod windows_service;

pub async fn run_daemon_with_shutdown(
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<(), anyhow::Error> {
    info!("Starting PYN background daemon...");

    #[cfg(unix)]
    {
        pyn_process::unix_subreaper::subreaper::set_subreaper();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                pyn_process::unix_subreaper::subreaper::reap_zombies();
            }
        });
    }

    let config_path = get_default_config_path();
    let mut config = if config_path.exists() {
        PynConfig::load_from_file(&config_path).unwrap_or_else(|e| {
            error!("Failed to load config from {:?}: {}. Using default.", config_path, e);
            PynConfig::default()
        })
    } else {
        // Check for docker-compose.yml or docker.yaml in root
        let root = pyn_core::get_pyn_root();
        let docker_path = root.join("docker.yaml");
        let compose_path = root.join("docker-compose.yml");

        if docker_path.exists() {
            let mut cfg = PynConfig::default();
            if let Ok(projects) = parse_docker_compose(&docker_path, &cfg.log_dir) {
                cfg.projects = projects;
            }
            cfg
        } else if compose_path.exists() {
            let mut cfg = PynConfig::default();
            if let Ok(projects) = parse_docker_compose(&compose_path, &cfg.log_dir) {
                cfg.projects = projects;
            }
            cfg
        } else {
            PynConfig::default()
        }
    };

    // Load registered project-local configs
    let registry = pyn_core::RegistryManager::new(None);
    for (name, path) in registry.list() {
        if path.is_file() && (path.ends_with("docker-compose.yml") || path.ends_with("docker.yaml") || path.ends_with("docker-compose.yaml")) {
            if let Ok(compose_projects) = parse_docker_compose(&path, &config.log_dir) {
                for (c_name, c_cfg) in compose_projects {
                    config.projects.insert(c_name, c_cfg);
                }
            }
        } else if let Ok(proj_cfg) = pyn_core::load_single_project_file(&path) {
            info!("Loaded registered project '{}' from {:?}", name, path);
            config.projects.insert(name, proj_cfg);
        }
    }

    let token = get_or_create_auth_token()
        .map_err(|e| anyhow::anyhow!("Failed to read auth token: {}", e))?;

    let state_manager = Arc::new(StateManager::new(None));
    let proxy_manager = Arc::new(ProxyManager::new());

    let mut exclude_ports = HashSet::new();
    for p in config.projects.values() {
        if let Some(port) = p.port {
            exclude_ports.insert(port);
        }
    }

    let port_allocator = PortAllocator::new(
        config.internal_port_range_start,
        config.internal_port_range_end,
        exclude_ports,
    );

    let supervisor = Arc::new(Supervisor::new(
        config.clone(),
        port_allocator,
        Arc::clone(&proxy_manager),
        Arc::clone(&state_manager),
    ));

    // Start automated memory guardian loop (enforces RAM ceiling and auto-recycles memory leaks)
    Supervisor::start_memory_guardian(Arc::clone(&supervisor));
    // Start automated liveness check and latency probe loop
    Supervisor::start_liveness_checker(Arc::clone(&supervisor));

    // Auto-start projects that were marked RUNNING
    for name in config.projects.keys() {
        if state_manager.get_target_state(name).await == TargetState::Running {
            let sup = Arc::clone(&supervisor);
            let n = name.clone();
            tokio::spawn(async move {
                let _ = sup.start_project(&n).await;
            });
        }
    }

    let ipc_server = IpcServer::new(
        config.ipc_host,
        config.ipc_port,
        token,
        Arc::clone(&supervisor),
    );

    tokio::select! {
        res = ipc_server.run() => {
            res?;
        }
        _ = wait_for_shutdown(shutdown_rx) => {
            info!("Shutdown signal received — gracefully stopping all managed instances...");
            supervisor.stop_all().await;
        }
    }

    Ok(())
}

pub async fn run_daemon() -> Result<(), anyhow::Error> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    run_daemon_with_shutdown(rx).await
}

async fn wait_for_shutdown(mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    #[cfg(unix)]
    let mut sigterm = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => Some(s),
        Err(_) => None,
    };

    #[cfg(unix)]
    {
        tokio::select! {
            _ = async {
                loop {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    if shutdown_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } => {}
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }

    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = async {
                loop {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    if shutdown_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
}
