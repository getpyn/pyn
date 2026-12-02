#[cfg(windows)]
pub mod service {
    use std::ffi::OsString;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;
    use tracing::{error, info, warn};
    use windows_service::{
        define_windows_service,
        service::{ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType},
        service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
        service_dispatcher,
    };

    pub const SERVICE_NAME: &str = "pyn";
    pub const SERVICE_DISPLAY_NAME: &str = "PYN - Process You Need";

    /// How often the StopPending checkpoint is advanced while instances drain, so the SCM sees progress.
    const STOP_PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

    define_windows_service!(ffi_service_main, pyn_service_main);

    pub fn start_dispatcher() -> Result<(), windows_service::Error> {
        service_dispatcher::start(SERVICE_NAME, ffi_service_main)
    }

    fn pyn_service_main(_arguments: Vec<OsString>) {
        let _log_guard = crate::init_daemon_logging();
        grant_operators_service_access();
        if let Err(e) = run_service() {
            error!("Error running Windows service: {}", e);
        }
    }

    /// Windows' default permissions for a service (what `sc create` sets).
    const DEFAULT_SERVICE_DACL: &str =
        "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)";
    /// Query status and configuration, start, stop, interrogate. Deliberately not "change configuration".
    const OPERATORS_SERVICE_RIGHTS: &str = "CCLCSWRPWPDTLOCRRC";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// The service's permissions: the Windows default, plus start/stop/query for the PYN Operators group.
    pub fn service_sddl(operators_sid: Option<&str>) -> String {
        match operators_sid.filter(|sid| pyn_core::is_sid_string(sid)) {
            Some(sid) => format!("{}(A;;{};;;{})", DEFAULT_SERVICE_DACL, OPERATORS_SERVICE_RIGHTS, sid),
            None => DEFAULT_SERVICE_DACL.to_string(),
        }
    }

    /// Lets members of "PYN Operators" start, stop and query this service without administrator rights (PYN
    /// Manager's daemon controls, CI). Applied at every start (the service runs as SYSTEM), so adding the group
    /// later only needs a service restart. A failure is logged; the service runs anyway.
    fn grant_operators_service_access() {
        use std::os::windows::process::CommandExt;
        let sddl = service_sddl(pyn_core::operators_group_sid().as_deref());
        // Full path: never pick up another sc.exe from the working directory or PATH.
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let sc = std::path::Path::new(&system_root).join("System32").join("sc.exe");
        match std::process::Command::new(&sc).args(["sdset", SERVICE_NAME, &sddl]).creation_flags(CREATE_NO_WINDOW).output() {
            Ok(output) if output.status.success() => info!("Service permissions set ({})", if sddl.len() > DEFAULT_SERVICE_DACL.len() { "PYN Operators may start/stop" } else { "default" }),
            Ok(output) => warn!("Could not set the service permissions: {}", String::from_utf8_lossy(&output.stdout).trim()),
            Err(e) => warn!("Could not run {:?}: {}", sc, e),
        }
    }

    fn status(state: ServiceState, accept: ServiceControlAccept, exit: ServiceExitCode, checkpoint: u32, wait: Duration) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: exit,
            checkpoint,
            wait_hint: wait,
            process_id: None,
        }
    }

    /// Where the service is in its lifecycle, and the last checkpoint reported. Every status report goes through
    /// one lock, so a late progress tick can never overwrite RUNNING or STOP_PENDING with an older state.
    struct Lifecycle {
        phase: Phase,
        checkpoint: u32,
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Phase {
        Starting,
        Running,
        Stopping,
        Done,
    }

    /// Bootstrap (config, leftover cleanup, Docker cleanup) normally takes seconds; a slow Docker engine can take
    /// minutes. Progress is reported that long; after it the SCM's own start timeout applies.
    const MAX_START_PROGRESS: Duration = Duration::from_secs(600);
    /// Added to the daemon's shutdown_timeout for the preshutdown timeout: drain plus process teardown.
    const PRESHUTDOWN_MARGIN: Duration = Duration::from_secs(30);

    /// The next status to report for a progress tick, if any: StartPending while starting (within the cap),
    /// StopPending while stopping.
    fn progress_status(phase: Phase, started_for: Duration) -> Option<ServiceState> {
        match phase {
            Phase::Starting if started_for < MAX_START_PROGRESS => Some(ServiceState::StartPending),
            Phase::Stopping => Some(ServiceState::StopPending),
            _ => None,
        }
    }

    /// Without this, Windows gives services about 10-20 s at system shutdown, far less than the default 90 s
    /// shutdown_timeout that lets apps drain. The service runs as SYSTEM, which may change its own config.
    fn set_preshutdown_timeout() {
        use windows_service::service::ServiceAccess;
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
        let config = pyn_core::PynConfig::load_from_file(pyn_core::get_default_config_path()).unwrap_or_default();
        let timeout = Duration::from_secs(config.shutdown_timeout.clamp(1, 3600)) + PRESHUTDOWN_MARGIN;
        let result = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .and_then(|manager| manager.open_service(SERVICE_NAME, ServiceAccess::CHANGE_CONFIG))
            .and_then(|service| service.set_preshutdown_timeout(timeout));
        match result {
            Ok(()) => info!("Preshutdown timeout set to {}s", timeout.as_secs()),
            Err(e) => warn!("Could not set the preshutdown timeout ({}); apps may get less time to stop at system shutdown", e),
        }
    }

    fn run_service() -> Result<(), Box<dyn std::error::Error>> {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let status_handle_slot: Arc<OnceLock<ServiceStatusHandle>> = Arc::new(OnceLock::new());
        let lifecycle = Arc::new(Mutex::new(Lifecycle { phase: Phase::Starting, checkpoint: 1 }));
        let handler_slot = Arc::clone(&status_handle_slot);
        let handler_lifecycle = Arc::clone(&lifecycle);

        let event_handler = move |control_event| -> ServiceControlHandlerResult {
            match control_event {
                ServiceControl::Stop | ServiceControl::Preshutdown | ServiceControl::Shutdown => {
                    info!("Received {:?} from the Service Control Manager", control_event);
                    let mut state = handler_lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                    if state.phase != Phase::Done {
                        state.phase = Phase::Stopping;
                        state.checkpoint += 1;
                        if let Some(handle) = handler_slot.get() {
                            let _ = handle.set_service_status(status(
                                ServiceState::StopPending,
                                ServiceControlAccept::empty(),
                                ServiceExitCode::Win32(0),
                                state.checkpoint,
                                STOP_PROGRESS_INTERVAL * 3,
                            ));
                        }
                    }
                    drop(state);
                    let _ = shutdown_tx.send(true);
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        };

        let status_handle = service_control_handler::register(SERVICE_NAME, event_handler)?;
        let _ = status_handle_slot.set(status_handle);
        status_handle.set_service_status(status(
            ServiceState::StartPending,
            ServiceControlAccept::empty(),
            ServiceExitCode::Win32(0),
            1,
            STOP_PROGRESS_INTERVAL * 3,
        ))?;
        set_preshutdown_timeout();

        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;

        // Advance the checkpoint while the daemon boots (StartPending) and while shutdown drains instances
        // (StopPending): either can take minutes, and the SCM gives up on a service that shows no progress.
        let progress = {
            let lifecycle = Arc::clone(&lifecycle);
            let started = std::time::Instant::now();
            std::thread::spawn(move || loop {
                std::thread::sleep(STOP_PROGRESS_INTERVAL);
                let mut state = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                if state.phase == Phase::Done {
                    return;
                }
                if let Some(pending) = progress_status(state.phase, started.elapsed()) {
                    state.checkpoint += 1;
                    let _ = status_handle.set_service_status(status(
                        pending,
                        ServiceControlAccept::empty(),
                        ServiceExitCode::Win32(0),
                        state.checkpoint,
                        STOP_PROGRESS_INTERVAL * 3,
                    ));
                }
            })
        };

        let result = rt.block_on(async {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let daemon = crate::run_daemon_inner(shutdown_rx, Some(ready_tx));
            tokio::pin!(daemon);
            tokio::select! {
                res = &mut daemon => res,
                ready = ready_rx => {
                    if ready.is_ok() {
                        let mut state = lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                        if state.phase == Phase::Starting {
                            state.phase = Phase::Running;
                            state.checkpoint = 0;
                            let _ = status_handle.set_service_status(status(
                                ServiceState::Running,
                                ServiceControlAccept::STOP | ServiceControlAccept::PRESHUTDOWN,
                                ServiceExitCode::Win32(0),
                                0,
                                Duration::default(),
                            ));
                        }
                    }
                    daemon.await
                }
            }
        });

        lifecycle.lock().unwrap_or_else(|e| e.into_inner()).phase = Phase::Done;
        let _ = progress.join();

        // A failure exit code lets the SCM recovery actions (set by the installer) restart the service.
        let exit_code = match &result {
            Ok(()) => ServiceExitCode::Win32(0),
            Err(e) => {
                error!("Daemon exited with error: {}", e);
                ServiceExitCode::ServiceSpecific(1)
            }
        };
        status_handle.set_service_status(status(ServiceState::Stopped, ServiceControlAccept::empty(), exit_code, 0, Duration::default()))?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn service_permissions_add_the_group_without_config_rights() {
            assert_eq!(service_sddl(None), DEFAULT_SERVICE_DACL);
            let sddl = service_sddl(Some("S-1-5-21-1-2-3-1009"));
            assert!(sddl.ends_with("(A;;CCLCSWRPWPDTLOCRRC;;;S-1-5-21-1-2-3-1009)"), "{}", sddl);
            assert!(!sddl[DEFAULT_SERVICE_DACL.len()..].contains("DC"), "operators may not change the service configuration");
            assert_eq!(service_sddl(Some("S-1-1)(A;;GA;;;WD")), DEFAULT_SERVICE_DACL, "malformed SIDs are ignored");
        }

        #[test]
        fn progress_is_reported_only_while_pending() {
            assert_eq!(progress_status(Phase::Starting, Duration::from_secs(5)), Some(ServiceState::StartPending));
            assert_eq!(progress_status(Phase::Starting, MAX_START_PROGRESS), None, "a hung start is left to the SCM");
            assert_eq!(progress_status(Phase::Stopping, Duration::from_secs(3600)), Some(ServiceState::StopPending));
            assert_eq!(progress_status(Phase::Running, Duration::from_secs(5)), None);
            assert_eq!(progress_status(Phase::Done, Duration::from_secs(5)), None);
        }
    }
}
