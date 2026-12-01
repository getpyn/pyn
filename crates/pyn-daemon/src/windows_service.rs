#[cfg(windows)]
pub mod service {
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, OnceLock};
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

    fn run_service() -> Result<(), Box<dyn std::error::Error>> {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let status_handle_slot: Arc<OnceLock<ServiceStatusHandle>> = Arc::new(OnceLock::new());
        let handler_slot = Arc::clone(&status_handle_slot);
        let stopping = Arc::new(AtomicBool::new(false));
        let handler_stopping = Arc::clone(&stopping);

        let event_handler = move |control_event| -> ServiceControlHandlerResult {
            match control_event {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    info!("Received stop/shutdown from the Service Control Manager");
                    handler_stopping.store(true, Ordering::SeqCst);
                    if let Some(handle) = handler_slot.get() {
                        let _ = handle.set_service_status(status(
                            ServiceState::StopPending,
                            ServiceControlAccept::empty(),
                            ServiceExitCode::Win32(0),
                            1,
                            STOP_PROGRESS_INTERVAL * 3,
                        ));
                    }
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
            Duration::from_secs(30),
        ))?;

        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;

        // Advance the StopPending checkpoint while shutdown drains instances (can take minutes).
        let checkpoint = Arc::new(AtomicU32::new(1));
        let progress_stop = Arc::new(AtomicBool::new(false));
        let progress = {
            let (stopping, checkpoint, progress_stop) = (Arc::clone(&stopping), Arc::clone(&checkpoint), Arc::clone(&progress_stop));
            std::thread::spawn(move || {
                while !progress_stop.load(Ordering::SeqCst) {
                    std::thread::sleep(STOP_PROGRESS_INTERVAL);
                    if stopping.load(Ordering::SeqCst) && !progress_stop.load(Ordering::SeqCst) {
                        let next = checkpoint.fetch_add(1, Ordering::SeqCst) + 1;
                        let _ = status_handle.set_service_status(status(
                            ServiceState::StopPending,
                            ServiceControlAccept::empty(),
                            ServiceExitCode::Win32(0),
                            next,
                            STOP_PROGRESS_INTERVAL * 3,
                        ));
                    }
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
                        let _ = status_handle.set_service_status(status(
                            ServiceState::Running,
                            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
                            ServiceExitCode::Win32(0),
                            0,
                            Duration::default(),
                        ));
                    }
                    daemon.await
                }
            }
        });

        progress_stop.store(true, Ordering::SeqCst);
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
    }
}
