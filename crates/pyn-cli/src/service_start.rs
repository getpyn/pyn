//! Starting the installed PYN service (Windows SCM / systemd) instead of spawning a daemon. A daemon spawned by
//! the CLI would run under the caller's account and session (its apps die at logoff) and keep the IPC port, so
//! the real service could not start.

/// Outcome of asking the service manager to start the PYN service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceStart {
    /// No PYN service is installed on this machine.
    NotInstalled,
    /// The service was stopped and has been asked to start, or is already starting/running.
    Requested,
    /// The service exists but could not be started; the message says why.
    Failed(String),
}

/// True when the daemon for this layout is the machine-wide service. `PYN_ROOT` (tests, Docker, a second
/// daemon) always means a self-managed daemon.
pub fn uses_system_service() -> bool {
    !std::env::var_os("PYN_ROOT").is_some_and(|v| !v.is_empty())
}

#[cfg(windows)]
pub fn start_installed_service() -> ServiceStart {
    use windows_service::service::{ServiceAccess, ServiceState};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;

    let manager = match ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) {
        Ok(manager) => manager,
        Err(e) => return ServiceStart::Failed(format!("could not connect to the service manager: {}", e)),
    };
    let service = match manager.open_service("pyn", ServiceAccess::QUERY_STATUS | ServiceAccess::START) {
        Ok(service) => service,
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
            return ServiceStart::NotInstalled
        }
        Err(windows_service::Error::Winapi(e)) => {
            return ServiceStart::Failed(format!(
                "the PYN service is stopped and could not be opened for starting ({}); start it as administrator \
                 (sc start pyn) or as a member of 'PYN Operators'",
                e
            ))
        }
        Err(e) => return ServiceStart::Failed(format!("could not open the PYN service: {}", e)),
    };
    match service.query_status() {
        Ok(status) if status.current_state == ServiceState::Stopped => match service.start::<&str>(&[]) {
            Ok(()) => ServiceStart::Requested,
            Err(windows_service::Error::Winapi(e)) => ServiceStart::Failed(format!("the PYN service did not start: {}", e)),
            Err(e) => ServiceStart::Failed(format!("the PYN service did not start: {}", e)),
        },
        Ok(_) => ServiceStart::Requested,
        Err(e) => ServiceStart::Failed(format!("could not query the PYN service: {}", e)),
    }
}

#[cfg(target_os = "linux")]
pub fn start_installed_service() -> ServiceStart {
    use std::time::Duration;
    let loaded = match run_with_timeout("systemctl", &["show", "-p", "LoadState", "--value", "pyn.service"], Duration::from_secs(5)) {
        // No systemd (containers, WSL without systemd) means no service.
        Err(_) => return ServiceStart::NotInstalled,
        Ok((_, stdout, _)) => stdout.trim() == "loaded",
    };
    if !loaded {
        return ServiceStart::NotInstalled;
    }
    // --no-block: the CLI waits for the daemon's IPC port itself, with its own deadline.
    match run_with_timeout("systemctl", &["start", "--no-block", "--no-ask-password", "pyn.service"], Duration::from_secs(15)) {
        Ok((true, _, _)) => ServiceStart::Requested,
        Ok((false, _, stderr)) => ServiceStart::Failed(format!(
            "systemctl could not start pyn.service: {} (try: sudo systemctl start pyn)",
            stderr.trim()
        )),
        Err(e) => ServiceStart::Failed(e),
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn start_installed_service() -> ServiceStart {
    ServiceStart::NotInstalled
}

/// Runs a command and kills it at the deadline. Returns (success, stdout, stderr).
#[cfg(target_os = "linux")]
fn run_with_timeout(program: &str, args: &[&str], timeout: std::time::Duration) -> Result<(bool, String, String), String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run {}: {}", program, e))?;
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} {} did not finish within {}s", program, args.join(" "), timeout.as_secs()));
            }
            Err(e) => return Err(format!("could not wait for {}: {}", program, e)),
        }
    };
    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }
    Ok((status.success(), stdout, stderr))
}
