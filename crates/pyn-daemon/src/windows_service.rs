#[cfg(windows)]
pub mod service {
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;
    use tracing::{error, info};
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
        if let Err(e) = run_service() {
            error!("Error running Windows service: {}", e);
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
}
