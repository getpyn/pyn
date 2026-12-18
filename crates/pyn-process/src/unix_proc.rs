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

/// True while any process is still in the group. EPERM means members exist that we may not signal.
pub fn group_alive(pgid: u32) -> bool {
    if pgid <= 1 {
        return false;
    }
    match killpg(Pid::from_raw(pgid as i32), None) {
        Ok(()) | Err(Errno::EPERM) => true,
        Err(_) => false,
    }
}

/// The current soft open-file limit, if it can be read.
pub fn nofile_limit() -> Option<u64> {
    use nix::sys::resource::{getrlimit, Resource};
    getrlimit(Resource::RLIMIT_NOFILE).ok().map(|(soft, _)| soft)
}

/// The daemon's soft open-file limit before `raise_nofile_limit`. Apps get it back (see `ChildSetup`): some
/// close every descriptor up to the limit at startup or use `select()`, which breaks above 1024.
static ORIGINAL_NOFILE_SOFT: OnceLock<u64> = OnceLock::new();

/// Raises the soft open-file limit to the hard limit. The proxy holds two sockets per connection;
/// the common default soft limit of 1024 would otherwise cap it at a few hundred clients.
pub fn raise_nofile_limit() {
    use nix::sys::resource::{getrlimit, setrlimit, Resource};
    match getrlimit(Resource::RLIMIT_NOFILE) {
        Ok((soft, hard)) if soft < hard => match setrlimit(Resource::RLIMIT_NOFILE, hard, hard) {
            Ok(()) => {
                let _ = ORIGINAL_NOFILE_SOFT.set(soft);
                info!("Raised open-file limit from {} to {}", soft, hard);
            }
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

/// Spawns `command` and marks its PID as owned in one step. The tracking lock is held across the spawn:
/// a child that dies instantly (e.g. command not found) is a zombie the reaper could otherwise collect
/// before it is tracked, and tokio would then lose its exit status.
pub fn spawn_tracked(command: &mut tokio::process::Command) -> std::io::Result<tokio::process::Child> {
    let mut owned = owned().lock().unwrap_or_else(|p| p.into_inner());
    let child = command.spawn()?;
    if let Some(pid) = child.id() {
        owned.insert(pid);
    }
    Ok(child)
}

pub fn untrack_child(pid: u32) {
    owned().lock().unwrap_or_else(|p| p.into_inner()).remove(&pid);
}

/// Kills a hook's process group when the hook future is dropped before its own cleanup ran
/// (shutdown, or a cancelled `pre_start`). `kill_on_drop` alone only reaches the direct `sh`.
pub struct GroupKillGuard {
    pgid: u32,
    armed: bool,
}

impl GroupKillGuard {
    pub fn new(pgid: u32) -> Self {
        Self { pgid, armed: true }
    }

    /// The owner reaped the child and cleaned up itself: signalling the group afterwards could hit a
    /// recycled process group id.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for GroupKillGuard {
    fn drop(&mut self) {
        if self.armed {
            signal_group(self.pgid, Signal::SIGKILL);
            untrack_child(self.pgid);
        }
    }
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
            // Checked and reaped under the lock, so `spawn_tracked` can't register this PID in between.
            let owned = owned().lock().unwrap_or_else(|p| p.into_inner());
            if owned.contains(&pid) {
                continue;
            }
            if waitpid(Pid::from_raw(pid as i32), Some(WaitPidFlag::WNOHANG)).is_ok() {
                debug!("Reaped orphaned process {}", pid);
            }
        }
    }
}

/// A Unix account an app runs as, resolved in the daemon before the fork: name-service lookups may
/// allocate or block, which is not allowed between fork and exec.
#[derive(Debug, Clone)]
pub struct RunAs {
    pub name: String,
    pub uid: nix::unistd::Uid,
    pub gid: nix::unistd::Gid,
    pub groups: Vec<nix::unistd::Gid>,
    pub home: std::path::PathBuf,
}

/// Looks up `name` (blocking: NSS may ask LDAP or SSSD). Fails when the account does not exist.
pub fn resolve_run_as(name: &str) -> std::io::Result<RunAs> {
    use nix::unistd::User;
    let user = User::from_name(name)
        .map_err(|e| std::io::Error::other(format!("could not look up user '{}': {}", name, e)))?
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, format!("user '{}' does not exist", name)))?;
    #[cfg(target_os = "linux")]
    let groups = {
        let cname = std::ffi::CString::new(name)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "user name contains a NUL byte"))?;
        nix::unistd::getgrouplist(&cname, user.gid)
            .map_err(|e| std::io::Error::other(format!("could not read the groups of user '{}': {}", name, e)))?
    };
    #[cfg(not(target_os = "linux"))]
    let groups = vec![user.gid];
    Ok(RunAs { name: user.name, uid: user.uid, gid: user.gid, groups, home: user.dir })
}

/// What a spawned app or hook changes in itself between fork and exec.
pub struct ChildSetup {
    run_as: Option<RunAs>,
    nofile_soft: Option<u64>,
}

impl ChildSetup {
    pub fn new(run_as: Option<RunAs>) -> Self {
        Self { run_as, nofile_soft: ORIGINAL_NOFILE_SOFT.get().copied() }
    }

    /// Registers the setup on `command`. The closure only makes system calls with values prepared here.
    pub fn apply(self, command: &mut tokio::process::Command) {
        if self.run_as.is_none() && self.nofile_soft.is_none() {
            return;
        }
        let setup = self;
        // SAFETY: the closure runs in the forked child before exec; it does not allocate, lock or touch
        // shared state, and only calls setrlimit / setgroups / setgid / setuid.
        unsafe {
            command.pre_exec(move || setup.run_in_child());
        }
    }

    fn run_in_child(&self) -> std::io::Result<()> {
        use nix::sys::resource::{getrlimit, setrlimit, Resource};
        if let Some(soft) = self.nofile_soft {
            if let Ok((_, hard)) = getrlimit(Resource::RLIMIT_NOFILE) {
                setrlimit(Resource::RLIMIT_NOFILE, soft.min(hard), hard).map_err(std::io::Error::from)?;
            }
        }
        if let Some(run_as) = &self.run_as {
            // Groups first: once the uid is dropped, changing groups is no longer permitted.
            nix::unistd::setgroups(&run_as.groups).map_err(std::io::Error::from)?;
            nix::unistd::setgid(run_as.gid).map_err(std::io::Error::from)?;
            nix::unistd::setuid(run_as.uid).map_err(std::io::Error::from)?;
        }
        Ok(())
    }
}
