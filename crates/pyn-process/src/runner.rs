use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tracing::{error, info, warn};

use pyn_core::{PortLease, ProjectConfig, SharedLog};

#[cfg(windows)]
use crate::windows_job::job::{resume_process, JobObject};
#[cfg(windows)]
use std::sync::Arc;

/// How long a killed tree may take to disappear before we report it.
const KILL_WAIT: Duration = Duration::from_secs(10);

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// Unique id for every started instance (process or container). The supervisor compares ids to tell
/// "the current instance crashed" apart from "an instance we replaced or stopped on purpose exited".
pub fn next_instance_id() -> u64 {
    NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
}

/// A running app process and its whole process tree.
///
/// The `Child` is owned by a waiter task that publishes the exit on a watch channel, so the exit is
/// observed exactly once (by tokio) and any number of tasks can wait for it.
/// Dropping a `RunningProcess` whose process is still alive kills the tree: an instance can never leak.
pub struct RunningProcess {
    pub id: u64,
    pub name: String,
    pub pid: u32,
    /// Identifies this exact process across daemon restarts (see `proc_table::start_marker`).
    pub pid_start_time: Option<u64>,
    port: Option<PortLease>,
    exit_rx: watch::Receiver<bool>,
    #[cfg(windows)]
    job: Arc<JobObject>,
}

/// A spawned child with its OS containment.
struct Contained {
    child: Child,
    pid: u32,
    #[cfg(windows)]
    job: Arc<JobObject>,
}

impl RunningProcess {
    pub async fn spawn(config: &ProjectConfig, port: Option<PortLease>, log: SharedLog) -> std::io::Result<Self> {
        let cmd_str = config
            .cmd
            .as_deref()
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no 'cmd' configured"))?;
        let internal_port = port.as_ref().map(PortLease::port);
        let enriched = match internal_port {
            Some(p) => cmd_str.replace("{port}", &p.to_string()),
            None => cmd_str.to_string(),
        };

        let mut env = resolved_env(config).await?;
        if let Some(p) = internal_port {
            env.insert("PORT".to_string(), p.to_string());
        }

        let max_job_bytes = config
            .max_memory_mb
            .filter(|_| config.hard_memory_limit)
            .map(|mb| (mb * 1024.0 * 1024.0) as usize);
        let Contained { mut child, pid, #[cfg(windows)] job } =
            spawn_contained(&enriched, &config.cwd, &env, max_job_bytes)?;

        let pid_start_time = crate::proc_table::start_marker(pid);
        info!("[{}] Spawned process (PID: {}, Port: {:?})", config.name, pid, internal_port);
        log.lock().await.note(&format!("started (pid {}, port {:?})", pid, internal_port)).await;

        if let Some(out) = child.stdout.take() {
            tokio::spawn(pyn_core::logs::pump(out, log.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(pyn_core::logs::pump(err, log.clone()));
        }

        let (exit_tx, exit_rx) = watch::channel(false);
        let name = config.name.clone();
        #[cfg(windows)]
        let job_for_waiter = Arc::clone(&job);
        tokio::spawn(async move {
            let status = child.wait().await;
            // The leader is gone: sweep whatever is left of its tree (orphaned workers, helpers).
            #[cfg(unix)]
            {
                crate::unix_proc::signal_group(pid, nix::sys::signal::Signal::SIGKILL);
                crate::unix_proc::untrack_child(pid);
            }
            #[cfg(windows)]
            job_for_waiter.terminate();
            // Publish the exit before touching the log: the log lock may be held by an output pump
            // (or a slow disk), and the supervisor must learn about the exit without waiting for it.
            let _ = exit_tx.send(true);
            let description = match &status {
                Ok(s) => format!("exited ({})", s),
                Err(e) => format!("exit status unavailable: {}", e),
            };
            info!("[{}] Process {} {}", name, pid, description);
            log.lock().await.note(&format!("pid {} {}", pid, description)).await;
        });

        Ok(Self {
            id: next_instance_id(),
            name: config.name.clone(),
            pid,
            pid_start_time,
            port,
            exit_rx,
            #[cfg(windows)]
            job,
        })
    }

    pub fn internal_port(&self) -> Option<u16> {
        self.port.as_ref().map(PortLease::port)
    }

    pub fn has_exited(&self) -> bool {
        *self.exit_rx.borrow()
    }

    pub async fn wait_exit(&self) {
        let mut rx = self.exit_rx.clone();
        let _ = rx.wait_for(|exited| *exited).await;
    }

    /// Working set of the whole tree, read from the instance's Job Object (blocking Win32 calls:
    /// call from `spawn_blocking`).
    #[cfg(windows)]
    pub fn tree_memory_bytes(&self) -> Option<u64> {
        self.job.working_set_bytes().ok()
    }

    /// Immediately kills the whole tree (SIGKILL to the process group / TerminateJobObject).
    pub fn kill_tree(&self) {
        if self.has_exited() {
            return;
        }
        #[cfg(unix)]
        crate::unix_proc::signal_group(self.pid, nix::sys::signal::Signal::SIGKILL);
        #[cfg(windows)]
        self.job.terminate();
    }

    /// Graceful stop: SIGTERM to the group, up to `stop_timeout` seconds, then kill the tree.
    /// Windows has no graceful signal for windowless console apps, so the tree is ended directly
    /// (traffic has already been drained by the caller).
    pub async fn terminate(&self, stop_timeout: u64) {
        if self.has_exited() {
            return;
        }
        info!("[{}] Stopping process {} (stop timeout {}s)", self.name, self.pid, stop_timeout);

        #[cfg(unix)]
        {
            crate::unix_proc::signal_group(self.pid, nix::sys::signal::Signal::SIGTERM);
            if tokio::time::timeout(Duration::from_secs(stop_timeout), self.wait_exit()).await.is_ok() {
                return;
            }
            warn!("[{}] Process {} ignored SIGTERM for {}s, killing its process group", self.name, self.pid, stop_timeout);
        }
        #[cfg(windows)]
        let _ = stop_timeout;

        self.kill_tree();
        if tokio::time::timeout(KILL_WAIT, self.wait_exit()).await.is_err() {
            error!("[{}] Process {} still running {}s after kill", self.name, self.pid, KILL_WAIT.as_secs());
        }
    }
}

impl Drop for RunningProcess {
    fn drop(&mut self) {
        // Safety net: every code path should terminate first, but a dropped live instance must not leak.
        if !self.has_exited() {
            warn!("[{}] Instance {} dropped while running; killing its process tree", self.name, self.pid);
            self.kill_tree();
        }
    }
}

/// The app environment; reading `env_file` is file I/O, so it runs on the blocking pool.
pub(crate) async fn resolved_env(config: &ProjectConfig) -> std::io::Result<HashMap<String, String>> {
    if config.env_file.is_none() {
        return Ok(config.resolved_env());
    }
    let config = config.clone();
    tokio::task::spawn_blocking(move || config.resolved_env())
        .await
        .map_err(|e| std::io::Error::other(format!("loading env_file failed: {}", e)))
}

/// Runs `cmd` through the platform shell in its own process group (Unix) or Job Object (Windows),
/// with stdout/stderr piped and stdin closed.
fn spawn_contained(
    cmd: &str,
    cwd: &str,
    env: &HashMap<String, String>,
    #[allow(unused_variables)] max_job_bytes: Option<usize>,
) -> std::io::Result<Contained> {
    #[cfg(unix)]
    let mut command = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd);
        c.process_group(0);
        c
    };
    #[cfg(windows)]
    let mut command = {
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
        let mut c = Command::new("cmd.exe");
        // /S + one quoted string: cmd strips exactly the outer quotes, so the command is passed verbatim.
        c.args(["/S", "/C"]).raw_arg(format!("\"{}\"", cmd));
        c.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        c
    };

    if !cwd.is_empty() {
        command.current_dir(cwd);
    }
    command
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // If the waiter task is ever dropped (runtime shutdown), the direct child is killed with it.
        .kill_on_drop(true);

    #[cfg(unix)]
    {
        let child = crate::unix_proc::spawn_tracked(&mut command)?;
        let pid = child.id().ok_or_else(|| std::io::Error::other("spawned process has no pid"))?;
        Ok(Contained { child, pid })
    }

    #[cfg(windows)]
    {
        let mut child = command.spawn()?;
        let pid = child.id().ok_or_else(|| std::io::Error::other("spawned process has no pid"))?;
        let contain = |child: &Child| -> std::io::Result<Arc<JobObject>> {
            let job = JobObject::new(max_job_bytes)?;
            let handle = child.raw_handle().ok_or_else(|| std::io::Error::other("no process handle"))?;
            job.assign(handle)?;
            resume_process(handle, pid)?;
            Ok(Arc::new(job))
        };
        match contain(&child) {
            Ok(job) => Ok(Contained { child, pid, job }),
            Err(e) => {
                // Never leave a suspended, uncontained process behind.
                let _ = child.start_kill();
                Err(std::io::Error::other(format!("could not contain process {} in a Job Object: {}", pid, e)))
            }
        }
    }
}

/// Runs a lifecycle hook (`pre_start` / `post_start`) with the project's environment, writing its
/// output to the project log. The whole hook tree is killed when it exceeds `hook_timeout`.
pub async fn run_hook(kind: &str, cmd: &str, config: &ProjectConfig, log: &SharedLog) -> Result<(), String> {
    info!("[{}] Running {} hook: {}", config.name, kind, cmd);
    log.lock().await.note(&format!("{} hook: {}", kind, cmd)).await;

    let env = resolved_env(config).await.map_err(|e| format!("{} hook: {}", kind, e))?;
    let Contained { mut child, pid, #[cfg(windows)] job } =
        spawn_contained(cmd, &config.cwd, &env, None).map_err(|e| format!("{} hook could not start: {}", kind, e))?;
    // If this future is dropped early (shutdown, cancelled pre_start), the hook's whole group still dies.
    // On Windows, dropping `job` (KILL_ON_JOB_CLOSE) does the same.
    #[cfg(unix)]
    let mut group_guard = crate::unix_proc::GroupKillGuard::new(pid);

    let out =child.stdout.take().map(|o| tokio::spawn(pyn_core::logs::pump(o, log.clone())));
    let err = child.stderr.take().map(|e| tokio::spawn(pyn_core::logs::pump(e, log.clone())));

    let timeout = Duration::from_secs(config.hook_timeout.max(1));
    let result = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("{} hook failed ({})", kind, status)),
        Ok(Err(e)) => Err(format!("{} hook: could not read exit status: {}", kind, e)),
        Err(_) => Err(format!("{} hook timed out after {}s and was killed", kind, timeout.as_secs())),
    };

    // Whatever happened, nothing the hook started may outlive it.
    #[cfg(unix)]
    {
        crate::unix_proc::signal_group(pid, nix::sys::signal::Signal::SIGKILL);
        let _ = child.wait().await;
        crate::unix_proc::untrack_child(pid);
        group_guard.disarm();
    }
    #[cfg(windows)]
    {
        let _ = pid;
        job.terminate();
        let _ = child.wait().await;
    }
    for task in [out, err].into_iter().flatten() {
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    let summary = match &result {
        Ok(()) => format!("{} hook finished", kind),
        Err(e) => e.clone(),
    };
    log.lock().await.note(&summary).await;
    result
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[tokio::test]
    async fn contained_tree_is_resumed_listed_measured_and_killed() {
        // cmd.exe starts ping.exe: a child only appears if the suspended process was resumed.
        let Contained { mut child, pid, job } =
            spawn_contained("ping -n 30 127.0.0.1 >NUL", "", &HashMap::new(), None).unwrap();

        let mut members = Vec::new();
        for _ in 0..50 {
            members = job.process_ids().unwrap();
            if members.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(members.contains(&pid), "the job lists the root process");
        assert!(members.len() >= 2, "the child was started, so the process was resumed: {:?}", members);
        assert!(job.working_set_bytes().unwrap() > 0);

        job.terminate();
        tokio::time::timeout(Duration::from_secs(10), child.wait()).await.unwrap().unwrap();
        for _ in 0..50 {
            if job.process_ids().unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("job still has processes after terminate: {:?}", job.process_ids().unwrap());
    }
}
