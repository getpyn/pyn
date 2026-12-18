use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tracing::{error, info, warn};

use pyn_core::{PortLease, ProjectConfig, SharedLog};

#[cfg(windows)]
use crate::windows_job::job::{resume_process, JobObject};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;

/// How often a stopping instance's process group is checked after its leader exited.
#[cfg(unix)]
const GROUP_POLL: Duration = Duration::from_millis(100);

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
    /// Set by `terminate` before SIGTERM, cleared once the group is confirmed gone. While set, the leader's
    /// exit does not SIGKILL the group: with `sh -c "a && b"` or a wrapper script the leader is the shell,
    /// which dies on SIGTERM at once while gunicorn / celery are still finishing their work.
    #[cfg(unix)]
    stopping: Arc<AtomicBool>,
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

        let (mut env, run_as) = launch_env(config).await?;
        if let Some(p) = internal_port {
            env.insert("PORT".to_string(), p.to_string());
        }

        let max_job_bytes = config
            .max_memory_mb
            .filter(|_| config.hard_memory_limit)
            .map(|mb| (mb * 1024.0 * 1024.0) as usize);
        let Contained { mut child, pid, #[cfg(windows)] job } =
            spawn_contained(&enriched, &config.cwd, &env, max_job_bytes, run_as)?;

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
        #[cfg(unix)]
        let stopping = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let stopping_for_waiter = Arc::clone(&stopping);
        tokio::spawn(async move {
            let status = child.wait().await;
            #[cfg(unix)]
            {
                // An unexpected exit: sweep whatever is left of its tree (orphaned workers, helpers).
                // During a stop, `terminate` gives the rest of the group its stop_timeout instead.
                if !stopping_for_waiter.load(Ordering::SeqCst) {
                    crate::unix_proc::signal_group(pid, nix::sys::signal::Signal::SIGKILL);
                }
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
            #[cfg(unix)]
            stopping,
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
        // A stopping group can outlive its leader; once the waiter has swept it (or `terminate` saw it
        // empty), signalling the id again could hit a recycled process group.
        #[cfg(unix)]
        if !self.has_exited() || self.stopping.load(Ordering::SeqCst) {
            crate::unix_proc::signal_group(self.pid, nix::sys::signal::Signal::SIGKILL);
        }
        #[cfg(windows)]
        if !self.has_exited() {
            self.job.terminate();
        }
    }

    /// Waits until the leader has exited and no process is left in its group.
    #[cfg(unix)]
    async fn wait_group_gone(&self) {
        self.wait_exit().await;
        while crate::unix_proc::group_alive(self.pid) {
            tokio::time::sleep(GROUP_POLL).await;
        }
    }

    /// Graceful stop: SIGTERM to the group, up to `stop_timeout` seconds for every process in it to exit,
    /// then kill the tree. Windows has no graceful signal for windowless console apps, so the tree is ended
    /// directly (traffic has already been drained by the caller).
    pub async fn terminate(&self, stop_timeout: u64) {
        #[cfg(unix)]
        {
            if self.has_exited() && !self.stopping.load(Ordering::SeqCst) {
                return;
            }
            info!("[{}] Stopping process {} (stop timeout {}s)", self.name, self.pid, stop_timeout);
            // Set before the signal, so the waiter sees it when the leader dies from that signal.
            self.stopping.store(true, Ordering::SeqCst);
            crate::unix_proc::signal_group(self.pid, nix::sys::signal::Signal::SIGTERM);
            if tokio::time::timeout(Duration::from_secs(stop_timeout), self.wait_group_gone()).await.is_ok() {
                self.stopping.store(false, Ordering::SeqCst);
                return;
            }
            warn!("[{}] Process group {} ignored SIGTERM for {}s, killing it", self.name, self.pid, stop_timeout);
            self.kill_tree();
            if tokio::time::timeout(KILL_WAIT, self.wait_group_gone()).await.is_ok() {
                self.stopping.store(false, Ordering::SeqCst);
            } else {
                error!("[{}] Process group {} still running {}s after kill", self.name, self.pid, KILL_WAIT.as_secs());
            }
        }
        #[cfg(windows)]
        {
            if self.has_exited() {
                return;
            }
            info!("[{}] Stopping process {}", self.name, self.pid);
            let _ = stop_timeout;
            self.kill_tree();
            if tokio::time::timeout(KILL_WAIT, self.wait_exit()).await.is_err() {
                error!("[{}] Process {} still running {}s after kill", self.name, self.pid, KILL_WAIT.as_secs());
            }
        }
    }
}

impl Drop for RunningProcess {
    fn drop(&mut self) {
        // Safety net: every code path should terminate first, but a dropped live instance must not leak.
        // On Unix this also covers a `terminate` cancelled after the leader exited (shutdown deadline).
        #[cfg(unix)]
        let leftover = !self.has_exited() || self.stopping.load(Ordering::SeqCst);
        #[cfg(windows)]
        let leftover = !self.has_exited();
        if leftover {
            warn!("[{}] Instance {} dropped while running; killing its process tree", self.name, self.pid);
            self.kill_tree();
        }
    }
}

#[cfg(unix)]
type RunAs = crate::unix_proc::RunAs;
/// Never constructed: `user` is refused on Windows by `ProjectConfig::validate`.
#[cfg(windows)]
#[derive(Debug, Clone)]
enum RunAs {}

/// Environment and account for an app or hook. The account is looked up on the blocking pool (NSS may
/// block); HOME / USER / LOGNAME follow it unless the project sets them, so apps don't see root's home.
async fn launch_env(config: &ProjectConfig) -> std::io::Result<(HashMap<String, String>, Option<RunAs>)> {
    let mut env = resolved_env(config).await?;
    let Some(name) = config.user.clone() else {
        return Ok((env, None));
    };
    #[cfg(unix)]
    {
        let run_as = tokio::task::spawn_blocking(move || crate::unix_proc::resolve_run_as(&name))
            .await
            .map_err(|e| std::io::Error::other(format!("user lookup failed: {}", e)))??;
        env.entry("HOME".to_string()).or_insert_with(|| run_as.home.to_string_lossy().into_owned());
        env.entry("USER".to_string()).or_insert_with(|| run_as.name.clone());
        env.entry("LOGNAME".to_string()).or_insert_with(|| run_as.name.clone());
        Ok((env, Some(run_as)))
    }
    #[cfg(windows)]
    {
        let _ = &mut env;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("'user: {}' is only supported on Linux / Unix", name),
        ))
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
    #[allow(unused_variables)] run_as: Option<RunAs>,
) -> std::io::Result<Contained> {
    #[cfg(unix)]
    let mut command = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd);
        c.process_group(0);
        crate::unix_proc::ChildSetup::new(run_as).apply(&mut c);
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

    let (env, run_as) = launch_env(config).await.map_err(|e| format!("{} hook: {}", kind, e))?;
    let Contained { mut child, pid, #[cfg(windows)] job } = spawn_contained(cmd, &config.cwd, &env, None, run_as)
        .map_err(|e| format!("{} hook could not start: {}", kind, e))?;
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
            spawn_contained("ping -n 30 127.0.0.1 >NUL", "", &HashMap::new(), None, None).unwrap();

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

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;

    fn config(name: &str, cmd: String, cwd: &std::path::Path) -> ProjectConfig {
        ProjectConfig {
            name: name.into(),
            cmd: Some(cmd),
            cwd: cwd.to_string_lossy().into_owned(),
            log_file: Some(cwd.join("app.log")),
            ..ProjectConfig::default()
        }
    }

    #[tokio::test]
    async fn stop_lets_workers_finish_after_the_wrapper_shell_dies() {
        let dir = std::env::temp_dir().join(format!("pyn_runner_stop_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("finished");
        let _ = std::fs::remove_file(&marker);
        // The outer shell (group leader) dies on SIGTERM at once; the worker needs ~1s of clean shutdown,
        // like gunicorn or celery behind `source venv/bin/activate && ...`.
        let script = dir.join("worker.sh");
        std::fs::write(
            &script,
            format!("trap 'sleep 1; echo ok > \"{}\"; exit 0' TERM\nwhile :; do sleep 0.1; done\n", marker.display()),
        )
        .unwrap();
        let cmd = format!("sh \"{}\"; true", script.display());
        let cfg = config("stopwrap", cmd, &dir);
        let log = pyn_core::RotatingLog::shared(dir.join("app.log"), 1, 1);

        let instance = RunningProcess::spawn(&cfg, None, log).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!instance.has_exited(), "the worker should still be running before the stop");
        instance.terminate(10).await;

        assert!(marker.exists(), "the worker was killed before its SIGTERM handler finished");
        assert!(!crate::unix_proc::group_alive(instance.pid), "nothing of the group is left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_run_as_user_fails_the_start_with_a_clear_error() {
        let dir = std::env::temp_dir().join(format!("pyn_runner_nouser_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = config("nouser", "true".to_string(), &dir);
        cfg.user = Some("pyn-no-such-user-for-tests".into());
        let log = pyn_core::RotatingLog::shared(dir.join("app.log"), 1, 1);

        let err = RunningProcess::spawn(&cfg, None, log).await.err().expect("spawn must fail");
        assert!(err.to_string().contains("does not exist"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Needs root (CI runs it in the Linux job only when the tests run as root; `sudo -E cargo test` locally).
    #[tokio::test]
    async fn app_and_hooks_run_as_the_configured_user() {
        if !nix::unistd::geteuid().is_root() {
            eprintln!("skipped: needs root");
            return;
        }
        let nobody = crate::unix_proc::resolve_run_as("nobody").expect("the 'nobody' account exists");
        let dir = std::env::temp_dir().join(format!("pyn_runner_runas_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The app cannot write to a root-owned temp dir as nobody: report through the log instead.
        let mut cfg = config("runas", "echo \"ids=$(id -u):$(id -g) groups=$(id -G) home=$HOME\"".to_string(), &dir);
        cfg.user = Some("nobody".into());
        let log_path = dir.join("app.log");
        let log = pyn_core::RotatingLog::shared(log_path.clone(), 1, 1);

        let instance = RunningProcess::spawn(&cfg, None, log.clone()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), instance.wait_exit()).await.unwrap();
        run_hook("pre_start", "echo \"hook=$(id -u)\"", &cfg, &log).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        let out = std::fs::read_to_string(&log_path).unwrap();
        let uid = nobody.uid.as_raw();
        assert!(out.contains(&format!("ids={}:{}", uid, nobody.gid.as_raw())), "{}", out);
        assert!(!out.contains("groups=0") && !out.contains(" 0 "), "root group kept: {}", out);
        assert!(out.contains(&format!("home={}", nobody.home.display())), "{}", out);
        assert!(out.contains(&format!("hook={}", uid)), "{}", out);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_kills_a_group_that_ignores_sigterm_after_the_timeout() {
        let dir = std::env::temp_dir().join(format!("pyn_runner_kill_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("stubborn.sh");
        std::fs::write(&script, "trap '' TERM\nwhile :; do sleep 0.1; done\n").unwrap();
        let cmd = format!("sh \"{}\"; true", script.display());
        let cfg = config("stopkill", cmd, &dir);
        let log = pyn_core::RotatingLog::shared(dir.join("app.log"), 1, 1);

        let instance = RunningProcess::spawn(&cfg, None, log).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!instance.has_exited(), "the worker should still be running before the stop");
        let started = std::time::Instant::now();
        instance.terminate(1).await;

        assert!(started.elapsed() < Duration::from_secs(8), "stop_timeout was not enforced");
        assert!(!crate::unix_proc::group_alive(instance.pid), "the SIGTERM-ignoring worker survived");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
