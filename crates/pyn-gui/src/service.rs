//! Starting and stopping the PYN daemon's system service: the Windows service `pyn` (Service Control Manager)
//! or the systemd unit `pyn`. Every call here blocks, so it is only used from worker threads.

use std::time::{Duration, Instant};

pub const SERVICE_NAME: &str = "pyn";
/// How often a start/stop is checked for completion.
const POLL: Duration = Duration::from_millis(300);
/// A start that takes longer than this is reported as a failure (the dot keeps showing the real state).
const START_WAIT: Duration = Duration::from_secs(60);
/// `systemctl` and `sc.exe` answer at once; one that hangs (a stuck D-Bus) must not block the worker forever.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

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
/// (up to its `shutdown_timeout`). A start that ends with the service stopped again, or that doesn't finish in
/// time, is an error.
pub fn run(op: ServiceOp, stop_timeout: Duration) -> Result<String, String> {
    match op {
        ServiceOp::Start => {
            platform::start()?;
            started(wait_for(ServiceState::Running, START_WAIT), "PYN daemon started")
        }
        ServiceOp::Stop => {
            platform::stop()?;
            stopped(wait_for(ServiceState::Stopped, stop_timeout), stop_timeout)
        }
        ServiceOp::Restart => {
            if query().state != ServiceState::Stopped {
                platform::stop()?;
                stopped(wait_for(ServiceState::Stopped, stop_timeout), stop_timeout)?;
            }
            platform::start()?;
            started(wait_for(ServiceState::Running, START_WAIT), "PYN daemon restarted")
        }
        ServiceOp::SetAutoStart(on) => {
            platform::set_auto_start(on)?;
            Ok(if on { "PYN now starts with the system".into() } else { "PYN no longer starts with the system".into() })
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Wait {
    Reached,
    /// Waiting for Running, the service went back to Stopped: it exited during start-up.
    Stopped,
    TimedOut(ServiceState),
}

fn started(wait: Wait, done: &str) -> Result<String, String> {
    match wait {
        Wait::Reached => Ok(done.to_string()),
        Wait::Stopped => Err("the PYN daemon stopped again right after starting; see the daemon log (Settings → Folders & logs)".into()),
        Wait::TimedOut(state) => Err(format!(
            "the PYN daemon did not finish starting within {} s (it is {}); see the daemon log",
            START_WAIT.as_secs(),
            describe_state(state)
        )),
    }
}

fn stopped(wait: Wait, timeout: Duration) -> Result<String, String> {
    match wait {
        Wait::Reached | Wait::Stopped => Ok("PYN daemon stopped".to_string()),
        Wait::TimedOut(state) => Err(format!("the PYN daemon did not stop within {} s (it is {}); try again", timeout.as_secs(), describe_state(state))),
    }
}

fn describe_state(state: ServiceState) -> &'static str {
    match state {
        ServiceState::Unknown => "in an unknown state",
        ServiceState::NotInstalled => "not installed",
        ServiceState::Stopped => "stopped",
        ServiceState::Starting => "still starting",
        ServiceState::Running => "running",
        ServiceState::Stopping => "still stopping",
    }
}

fn wait_for(target: ServiceState, timeout: Duration) -> Wait {
    wait_until(target, timeout, query_state)
}

fn query_state() -> ServiceState {
    query().state
}

/// Polls `state` until it reports `target`. While waiting for Running, a Stopped seen after the service has
/// left Stopped (or once a few polls passed) means it exited during start-up, which is reported at once instead
/// of after the whole timeout.
fn wait_until(target: ServiceState, timeout: Duration, mut state: impl FnMut() -> ServiceState) -> Wait {
    const POLLS_BEFORE_STOPPED_COUNTS: u32 = 5;
    let deadline = Instant::now() + timeout;
    let mut left_stopped = false;
    let mut polls = 0;
    loop {
        let last = state();
        if last == target {
            return Wait::Reached;
        }
        polls += 1;
        if target == ServiceState::Running {
            if last == ServiceState::Stopped && (left_stopped || polls > POLLS_BEFORE_STOPPED_COUNTS) {
                return Wait::Stopped;
            }
            left_stopped |= last != ServiceState::Stopped;
        }
        if Instant::now() >= deadline {
            return Wait::TimedOut(last);
        }
        std::thread::sleep(POLL);
    }
}

/// Runs a short service-manager command and kills it if it doesn't finish within `COMMAND_TIMEOUT`.
fn run_bounded(mut command: std::process::Command) -> Result<std::process::Output, String> {
    use std::process::Stdio;
    let name = command.get_program().to_string_lossy().to_string();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run {}: {}", name, e))?;
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    loop {
        match child.try_wait() {
            // The output is a few lines, far below the pipe buffer, so it can be read after the exit.
            Ok(Some(_)) => return child.wait_with_output().map_err(|e| format!("could not read the output of {}: {}", name, e)),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} did not answer within {} s", name, COMMAND_TIMEOUT.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("could not wait for {}: {}", name, e)),
        }
    }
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
        let mut command = std::process::Command::new("sc.exe");
        command.args(["config", SERVICE_NAME, "start=", mode]).creation_flags(CREATE_NO_WINDOW);
        let output = super::run_bounded(command)?;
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
    use super::{run_bounded, ServiceInfo, ServiceState, SERVICE_NAME};
    use std::process::Command;

    /// stdout of `systemctl args`, whatever its exit status (`is-active` exits non-zero for an inactive unit
    /// but still prints the state).
    fn systemctl(args: &[&str]) -> Result<std::process::Output, String> {
        let mut command = Command::new("systemctl");
        command.args(args);
        run_bounded(command)
    }

    fn checked(args: &[&str]) -> Result<String, String> {
        let output = systemctl(args)?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() {
            Ok(text)
        } else {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if err.is_empty() { text } else { err })
        }
    }

    fn stdout(args: &[&str]) -> Option<String> {
        systemctl(args).ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    }

    pub fn query() -> ServiceInfo {
        let load = stdout(&["show", "-p", "LoadState", "--value", SERVICE_NAME]).unwrap_or_default();
        let active = stdout(&["is-active", SERVICE_NAME]).unwrap_or_default();
        let enabled = stdout(&["is-enabled", SERVICE_NAME]).map(|s| s == "enabled");
        ServiceInfo { state: super::map_systemd(&load, &active), auto_start: enabled }
    }

    // --no-block: queue the job and return; `run` then waits for the state with its own deadline.
    pub fn start() -> Result<(), String> {
        checked(&["--no-block", "start", SERVICE_NAME]).map(|_| ())
    }

    pub fn stop() -> Result<(), String> {
        checked(&["--no-block", "stop", SERVICE_NAME]).map(|_| ())
    }

    pub fn set_auto_start(on: bool) -> Result<(), String> {
        checked(&[if on { "enable" } else { "disable" }, SERVICE_NAME]).map(|_| ())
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

    fn scripted(states: &[ServiceState]) -> impl FnMut() -> ServiceState + '_ {
        let mut index = 0;
        move || {
            let state = states[index.min(states.len() - 1)];
            index += 1;
            state
        }
    }

    #[test]
    fn a_start_that_falls_back_to_stopped_fails_at_once() {
        let states = [ServiceState::Starting, ServiceState::Starting, ServiceState::Stopped];
        let wait = wait_until(ServiceState::Running, Duration::from_secs(30), scripted(&states));
        assert_eq!(wait, Wait::Stopped);
        assert!(started(wait, "ok").is_err());
    }

    #[test]
    fn a_start_that_never_finishes_is_an_error() {
        let wait = wait_until(ServiceState::Running, Duration::from_millis(1), scripted(&[ServiceState::Starting]));
        assert_eq!(wait, Wait::TimedOut(ServiceState::Starting));
        assert!(started(wait, "ok").unwrap_err().contains("still starting"));
        assert_eq!(started(Wait::Reached, "PYN daemon started"), Ok("PYN daemon started".to_string()));
    }

    #[test]
    fn a_stop_that_never_finishes_is_an_error() {
        let wait = wait_until(ServiceState::Stopped, Duration::from_millis(1), scripted(&[ServiceState::Stopping]));
        assert!(stopped(wait, Duration::from_secs(90)).unwrap_err().contains("did not stop within 90 s"));
    }

    #[test]
    fn bounded_commands_return_their_output() {
        #[cfg(windows)]
        let command = {
            let mut c = std::process::Command::new("cmd.exe");
            c.args(["/C", "echo ok"]);
            c
        };
        #[cfg(unix)]
        let command = {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", "echo ok"]);
            c
        };
        let output = run_bounded(command).unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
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
