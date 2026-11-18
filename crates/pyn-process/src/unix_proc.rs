//! Unix process helpers: process-group signals, the open-file limit, and zombie reaping when PYN is PID 1.
//!
//! Every app runs in its own process group (`setpgid`), so one signal reaches the whole tree.
//! PYN does not register as a child subreaper: orphaned grandchildren go to init/systemd, which reaps
//! them, and tokio keeps exclusive ownership of the exit status of the children it spawned.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use tracing::{debug, info, warn};

use nix::errno::Errno;
use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;

/// Sends `signal` to the process group led by `pgid`. Refuses 0 and 1: `killpg(0)` would signal
/// PYN's own group and `killpg(1)` init's.
pub fn signal_group(pgid: u32, signal: Signal) {
    if pgid <= 1 {
        warn!("Refusing to signal process group {}", pgid);
        return;
    }
    match killpg(Pid::from_raw(pgid as i32), signal) {
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(e) => warn!("Failed to send {:?} to process group {}: {}", signal, pgid, e),
    }
}

/// Raises the soft open-file limit to the hard limit. The proxy holds two sockets per connection;
/// the common default soft limit of 1024 would otherwise cap it at a few hundred clients.
pub fn raise_nofile_limit() {
    use nix::sys::resource::{getrlimit, setrlimit, Resource};
    match getrlimit(Resource::RLIMIT_NOFILE) {
        Ok((soft, hard)) if soft < hard => match setrlimit(Resource::RLIMIT_NOFILE, hard, hard) {
            Ok(()) => info!("Raised open-file limit from {} to {}", soft, hard),
            Err(e) => warn!("Could not raise open-file limit (soft {}, hard {}): {}", soft, hard, e),
        },
        Ok(_) => {}
        Err(e) => warn!("Could not read open-file limit: {}", e),
    }
}

fn owned() -> &'static Mutex<HashSet<u32>> {
    static OWNED: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
    OWNED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Marks a PID as spawned (and waited on) by PYN, so the PID-1 reaper leaves it to tokio.
pub fn track_child(pid: u32) {
    owned().lock().unwrap_or_else(|p| p.into_inner()).insert(pid);
}

pub fn untrack_child(pid: u32) {
    owned().lock().unwrap_or_else(|p| p.into_inner()).remove(&pid);
}

pub fn is_pid1() -> bool {
    std::process::id() == 1
}

/// Reaps zombie children that PYN did not spawn itself (orphans re-parented to PID 1).
/// Only needed when PYN runs as PID 1 in a container without `--init`. Linux only (/proc).
pub fn reap_foreign_zombies() {
    #[cfg(target_os = "linux")]
    {
        use nix::sys::wait::{waitpid, WaitPidFlag};
        let me = std::process::id();
        let Ok(entries) = std::fs::read_dir("/proc") else { return };
        for entry in entries.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) else { continue };
            // Format: "pid (comm) state ppid ..."; comm may contain spaces, so parse after the last ')'.
            let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { continue };
            let mut fields = rest.split_whitespace();
            let state = fields.next();
            let ppid = fields.next().and_then(|p| p.parse::<u32>().ok());
            if state != Some("Z") || ppid != Some(me) {
                continue;
            }
            if owned().lock().unwrap_or_else(|p| p.into_inner()).contains(&pid) {
                continue;
            }
            if waitpid(Pid::from_raw(pid as i32), Some(WaitPidFlag::WNOHANG)).is_ok() {
                debug!("Reaped orphaned process {}", pid);
            }
        }
    }
}
