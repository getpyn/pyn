#[cfg(unix)]
pub mod subreaper {
    use tracing::{debug, error};

    pub fn set_subreaper() {
        #[cfg(target_os = "linux")]
        unsafe {
            let res = libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
            if res != 0 {
                error!("Failed to set PR_SET_CHILD_SUBREAPER");
            } else {
                debug!("Successfully registered as child subreaper");
            }
        }
    }

    pub fn kill_process_group(pid: u32, sigkill: bool) {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;

        let pgid = Pid::from_raw(-(pid as i32));
        let sig = if sigkill { Signal::SIGKILL } else { Signal::SIGTERM };
        let _ = kill(pgid, sig);
    }

    pub fn reap_zombies() {
        use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
        use nix::unistd::Pid;

        loop {
            match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::Exited(pid, status)) => {
                    debug!("Reaped orphaned child process {} (status {})", pid, status);
                }
                Ok(WaitStatus::Signaled(pid, sig, _)) => {
                    debug!("Reaped orphaned child process {} (signal {:?})", pid, sig);
                }
                Ok(WaitStatus::StillAlive) | Err(_) => break,
                _ => break,
            }
        }
    }
}
