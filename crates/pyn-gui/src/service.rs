//! Starting and stopping the PYN daemon's system service: the Windows service `pyn` (Service Control Manager)
//! or the systemd unit `pyn`. Every call here blocks, so it is only used from worker threads.

use std::time::{Duration, Instant};

pub const SERVICE_NAME: &str = "pyn";
/// How often a start/stop is checked for completion.
const POLL: Duration = Duration::from_millis(300);
/// A start that takes longer than this is reported as still in progress (the dot keeps showing "starting").
const START_WAIT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ServiceState {
    /// Not queried yet, or the query failed.
    Unknown,
    /// No `pyn` service on this machine (e.g. the daemon runs in a terminal via `pyn daemon`).
    NotInstalled,
    Stopped,
    Starting,
    Running,
    Stopping,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ServiceOp {
    Start,
    Stop,
    Restart,
    /// Start with the OS (Windows: automatic / manual start; systemd: enable / disable).
    SetAutoStart(bool),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ServiceInfo {
    pub state: ServiceState,
    pub auto_start: Option<bool>,
}

/// Starts this program again with administrator rights (Windows shows its UAC prompt). The caller closes its
/// own window afterwards. For accounts that are not in "PYN Operators".
#[cfg(windows)]
pub fn relaunch_elevated() -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (verb, file) = (wide(std::ffi::OsStr::new("runas")), wide(exe.as_os_str()));
    let result = unsafe { ShellExecuteW(0, verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
    // ShellExecute convention: values above 32 mean success; below means failed or declined at the UAC prompt.
    if result > 32 {
        Ok(())
    } else {
        Err("PYN Manager was not started as administrator".to_string())
    }
}

#[cfg(not(windows))]
pub fn relaunch_elevated() -> Result<(), String> {
    Err("Run PYN Manager with sudo, or add your user to the 'pyn' group".to_string())
}

/// Current state of the service.
pub fn query() -> ServiceInfo {
    platform::query()
}

/// Runs `op` and waits until it has taken effect. `stop_timeout` bounds a stop: the daemon drains its apps first
/// (up to its `shutdown_timeout`).
pub fn run(op: ServiceOp, stop_timeout: Duration) -> Result<String, String> {
    match op {
        ServiceOp::Start => {
            platform::start()?;
            Ok(wait_for(ServiceState::Running, START_WAIT, "PYN daemon started", "PYN daemon is still starting"))
        }
        ServiceOp::Stop => {
            platform::stop()?;
            Ok(wait_for(ServiceState::Stopped, stop_timeout, "PYN daemon stopped", "PYN daemon is still stopping"))
        }
        ServiceOp::Restart => {
            if query().state != ServiceState::Stopped {
                platform::stop()?;
                wait_for(ServiceState::Stopped, stop_timeout, "", "");
                if query().state != ServiceState::Stopped {
                    return Err("the PYN daemon did not stop in time; try again".into());
                }
            }
            platform::start()?;
            Ok(wait_for(ServiceState::Running, START_WAIT, "PYN daemon restarted", "PYN daemon is still starting"))
        }
        ServiceOp::SetAutoStart(on) => {
            platform::set_auto_start(on)?;
            Ok(if on { "PYN now starts with the system".into() } else { "PYN no longer starts with the system".into() })
        }
    }
}

fn wait_for(target: ServiceState, timeout: Duration, done: &str, pending: &str) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if query().state == target {
            return done.to_string();
        }
        std::thread::sleep(POLL);
    }
    pending.to_string()
}

#[cfg(windows)]
mod platform {
    use super::{ServiceInfo, ServiceState, SERVICE_NAME};
    use std::ffi::OsStr;
    use std::os::windows::process::CommandExt;
    use windows_service::service::{Service, ServiceAccess, ServiceStartType, ServiceState as WinState};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

    const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
    const ERROR_SERVICE_NOT_ACTIVE: i32 = 1062;
    const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
    /// Keeps `sc.exe` from flashing a console window.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn open(access: ServiceAccess) -> Result<Option<Service>, String> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).map_err(describe)?;
        match manager.open_service(SERVICE_NAME, access) {
            Ok(service) => Ok(Some(service)),
            Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
            Err(e) => Err(describe(e)),
        }
    }

    fn require(access: ServiceAccess) -> Result<Service, String> {
        open(access)?.ok_or_else(|| "the PYN service is not installed on this machine".to_string())
    }

    pub fn query() -> ServiceInfo {
        let service = match open(ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG) {
            Ok(Some(service)) => service,
            Ok(None) => return ServiceInfo { state: ServiceState::NotInstalled, auto_start: None },
            Err(_) => return ServiceInfo { state: ServiceState::Unknown, auto_start: None },
        };
        let state = service.query_status().map(|s| map_state(s.current_state)).unwrap_or(ServiceState::Unknown);
        let auto_start = service.query_config().ok().map(|c| c.start_type == ServiceStartType::AutoStart);
        ServiceInfo { state, auto_start }
    }

    pub fn map_state(state: WinState) -> ServiceState {
        match state {
            WinState::Running => ServiceState::Running,
            WinState::StartPending | WinState::ContinuePending => ServiceState::Starting,
            WinState::StopPending | WinState::PausePending => ServiceState::Stopping,
            WinState::Stopped | WinState::Paused => ServiceState::Stopped,
        }
    }

    pub fn start() -> Result<(), String> {
        match require(ServiceAccess::START)?.start::<&OsStr>(&[]) {
            Ok(()) => Ok(()),
            Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_ALREADY_RUNNING) => Ok(()),
            Err(e) => Err(describe(e)),
        }
    }

    pub fn stop() -> Result<(), String> {
        match require(ServiceAccess::STOP)?.stop() {
            Ok(_) => Ok(()),
            Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_NOT_ACTIVE) => Ok(()),
            Err(e) => Err(describe(e)),
        }
    }

    /// `sc.exe config` changes only the start type; the windows-service API would need the full configuration.
    pub fn set_auto_start(on: bool) -> Result<(), String> {
        let mode = if on { "auto" } else { "demand" };
        let output = std::process::Command::new("sc.exe")
            .args(["config", SERVICE_NAME, "start=", mode])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("could not run sc.exe: {}", e))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
    }

    fn describe(error: windows_service::Error) -> String {
        match error {
            windows_service::Error::Winapi(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                // Operators may start/stop/query; changing the start type stays with Administrators.
                "access denied: your account is not in \"PYN Operators\", or this change needs an administrator".to_string()
            }
            windows_service::Error::Winapi(e) => e.to_string(),
            other => other.to_string(),
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::{ServiceInfo, ServiceState, SERVICE_NAME};
    use std::process::Command;

    fn systemctl(args: &[&str]) -> Result<String, String> {
        let output = Command::new("systemctl").args(args).output().map_err(|e| format!("could not run systemctl: {}", e))?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() {
            Ok(text)
        } else {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if err.is_empty() { text } else { err })
        }
    }

    pub fn query() -> ServiceInfo {
        let load = systemctl(&["show", "-p", "LoadState", "--value", SERVICE_NAME]).unwrap_or_default();
        // `is-active` exits non-zero for inactive units but still prints the state.
        let active = Command::new("systemctl")
            .args(["is-active", SERVICE_NAME])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let enabled = Command::new("systemctl")
            .args(["is-enabled", SERVICE_NAME])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "enabled");
        ServiceInfo { state: super::map_systemd(&load, &active), auto_start: enabled }
    }

    pub fn start() -> Result<(), String> {
        systemctl(&["start", SERVICE_NAME]).map(|_| ())
    }

    pub fn stop() -> Result<(), String> {
        systemctl(&["stop", SERVICE_NAME]).map(|_| ())
    }

    pub fn set_auto_start(on: bool) -> Result<(), String> {
        systemctl(&[if on { "enable" } else { "disable" }, SERVICE_NAME]).map(|_| ())
    }
}

/// systemd `LoadState` + `ActiveState` → service state.
#[cfg_attr(not(unix), allow(dead_code))]
fn map_systemd(load_state: &str, active_state: &str) -> ServiceState {
    if load_state == "not-found" {
        return ServiceState::NotInstalled;
    }
    match active_state {
        "active" | "reloading" => ServiceState::Running,
        "activating" => ServiceState::Starting,
        "deactivating" => ServiceState::Stopping,
        "inactive" | "failed" => ServiceState::Stopped,
        _ => ServiceState::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_states_map() {
        assert_eq!(map_systemd("not-found", "inactive"), ServiceState::NotInstalled);
        assert_eq!(map_systemd("loaded", "active"), ServiceState::Running);
        assert_eq!(map_systemd("loaded", "activating"), ServiceState::Starting);
        assert_eq!(map_systemd("loaded", "deactivating"), ServiceState::Stopping);
        assert_eq!(map_systemd("loaded", "failed"), ServiceState::Stopped);
        assert_eq!(map_systemd("", ""), ServiceState::Unknown);
    }

    #[cfg(windows)]
    #[test]
    fn windows_states_map() {
        use windows_service::service::ServiceState as WinState;
        assert_eq!(platform::map_state(WinState::Running), ServiceState::Running);
        assert_eq!(platform::map_state(WinState::StartPending), ServiceState::Starting);
        assert_eq!(platform::map_state(WinState::StopPending), ServiceState::Stopping);
        assert_eq!(platform::map_state(WinState::Stopped), ServiceState::Stopped);
    }

    #[cfg(windows)]
    #[test]
    fn querying_works_without_elevation() {
        // Tests run unelevated: the query must still answer (any state), never panic or hang.
        let _ = query();
    }
}
