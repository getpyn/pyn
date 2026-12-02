use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime};
use bollard::errors::Error as DockerError;
use bollard::models::{ContainerCreateBody, HostConfig, HostConfigLogConfig, PortBinding};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectContainerOptions, KillContainerOptions,
    ListContainersOptionsBuilder, LogsOptionsBuilder, RemoveContainerOptionsBuilder, StartContainerOptions,
    StatsOptionsBuilder, StopContainerOptionsBuilder, WaitContainerOptionsBuilder,
};
use bollard::Docker;
use futures_util::{StreamExt, TryStreamExt};
use tokio::sync::{watch, OnceCell};
use tracing::{debug, error, info, warn};

use pyn_core::{PortLease, ProjectConfig, PullPolicy, SharedLog};

use crate::runner::next_instance_id;

/// Label on every container PYN creates, so leftovers from a crashed daemon can be found and removed.
pub const MANAGED_LABEL: &str = "pyn.managed";
const PROJECT_LABEL: &str = "pyn.project";
/// Which daemon created the container (see `daemon_instance_id`). Several daemons can share one Docker
/// engine (a test daemon with its own PYN_ROOT, WSL next to Windows, system and user mode on Linux);
/// startup cleanup must only ever touch its own leftovers.
const INSTANCE_LABEL: &str = "pyn.instance";
/// Consecutive failed log-stream attaches before PYN stops following a container's output.
const MAX_LOG_REATTACH: u32 = 10;
/// A log stream that stayed attached this long counts as healthy (resets the failure count), even
/// when the app printed nothing meanwhile.
const LOG_STREAM_HEALTHY_AFTER: Duration = Duration::from_secs(30);
/// An image pull may not block a start/restart longer than this.
const PULL_TIMEOUT: Duration = Duration::from_secs(600);
/// Every Docker API call that is not a pull or a long-poll wait is bounded by this.
const API_TIMEOUT: Duration = Duration::from_secs(60);
/// "Is the engine up?" must answer quickly: it runs inside the 15 s liveness loop.
const ENGINE_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// Whether the Docker engine answers right now (e.g. false while Docker Desktop is closed).
pub(crate) async fn engine_reachable() -> bool {
    let check = async {
        let client = docker().await.ok()?;
        client.ping().await.ok()
    };
    matches!(tokio::time::timeout(ENGINE_CHECK_TIMEOUT, check).await, Ok(Some(_)))
}

pub struct RunningContainer {
    pub id: u64,
    pub name: String,
    pub container_id: String,
    port: Option<PortLease>,
    exit_rx: watch::Receiver<bool>,
    log_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for RunningContainer {
    fn drop(&mut self) {
        if let Some(handle) = self.log_task.take() {
            handle.abort();
        }
        if !self.has_exited() {
            warn!("[{}] Container {} dropped while running; removing it", self.name, self.container_id);
            remove_in_background(self.container_id.clone());
        }
    }
}

static DOCKER: OnceCell<Docker> = OnceCell::const_new();

/// Shared Docker Engine client (named pipe on Windows, Unix socket elsewhere, `DOCKER_HOST` honoured).
/// Only a successful connection is cached, so PYN keeps working when Docker starts after it.
pub(crate) async fn docker() -> Result<&'static Docker, std::io::Error> {
    DOCKER
        .get_or_try_init(|| async {
            if let Ok(client) = Docker::connect_with_defaults() {
                if matches!(tokio::time::timeout(API_TIMEOUT, client.ping()).await, Ok(Ok(_))) {
                    return Ok(client);
                }
            }
            #[cfg(windows)]
            if std::env::var_os("DOCKER_HOST").is_none() {
                if let Ok(client) = Docker::connect_with_named_pipe(r"\\.\pipe\dockerDesktopLinuxEngine", 120, bollard::API_DEFAULT_VERSION) {
                    if matches!(tokio::time::timeout(API_TIMEOUT, client.ping()).await, Ok(Ok(_))) {
                        return Ok(client);
                    }
                }
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Cannot connect to Docker Engine (is Docker Desktop / dockerd running?)",
            ))
        })
        .await
}

fn is_not_found(e: &DockerError) -> bool {
    matches!(e, DockerError::DockerResponseServerError { status_code: 404, .. })
}

fn remove_in_background(container_id: String) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            if let Ok(d) = docker().await {
                let opts = RemoveContainerOptionsBuilder::new().force(true).build();
                let _ = tokio::time::timeout(API_TIMEOUT, d.remove_container(&container_id, Some(opts))).await;
            }
        });
    }
}

/// Stable id of this daemon: a hash of its root folder, so it survives daemon restarts.
fn daemon_instance_id() -> String {
    instance_id_for(&pyn_core::get_pyn_root())
}

fn instance_id_for(root: &std::path::Path) -> String {
    let root = pyn_core::simplify_path(root).to_string_lossy().to_string();
    // Windows paths are case-insensitive; the same root must always give the same id.
    let root = if cfg!(windows) { root.to_lowercase() } else { root };
    format!("{:016x}", fnv1a(root.as_bytes()))
}

/// FNV-1a: tiny and stable across Rust versions (unlike `DefaultHasher`), which matters for an id
/// stored on containers.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, &b| (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// Whether a PYN container found at startup is a leftover this daemon may remove: it belongs to one of
/// `allowed_projects` and was created by this daemon. Containers from before the instance label existed
/// are matched by project name only.
fn is_own_leftover(labels: &HashMap<String, String>, instance: &str, allowed_projects: &HashSet<String>) -> bool {
    let Some(project) = labels.get(PROJECT_LABEL) else { return false };
    if !allowed_projects.contains(project) {
        return false;
    }
    labels.get(INSTANCE_LABEL).is_none_or(|owner| owner == instance)
}

fn memory_mb_from_stats(mem: &bollard::models::ContainerMemoryStats) -> Option<f64> {
    let usage = mem.usage?;
    // Same page-cache deduction as `docker stats`: cgroup v1 reports `total_inactive_file`, v2
    // `inactive_file`. `cache` (older engines) also counts active file pages, so it is the last resort.
    let cache = mem
        .stats
        .as_ref()
        .and_then(|s| s.get("total_inactive_file").or_else(|| s.get("inactive_file")).or_else(|| s.get("cache")))
        .copied()
        .unwrap_or(0);
    let used_bytes = usage.saturating_sub(cache);
    Some(used_bytes as f64 / (1024.0 * 1024.0))
}

fn has_explicit_tag_or_digest(image: &str) -> bool {
    image.contains('@')
        || image.rsplit('/').next().is_some_and(|last| last.contains(':'))
}

/// One-shot memory usage (MB) of a running container.
pub(crate) async fn get_container_memory_mb(container_id: &str) -> Option<f64> {
    let d = docker().await.ok()?;
    let opts = StatsOptionsBuilder::new().stream(false).one_shot(true).build();
    let mut stream = d.stats(container_id, Some(opts));
    match tokio::time::timeout(API_TIMEOUT, stream.next()).await {
        Ok(Some(Ok(stats))) => stats.memory_stats.as_ref().and_then(memory_mb_from_stats),
        _ => None,
    }
}

/// Returns once the container is confirmed not running (exited, removed, or killed).
/// A broken stream or an unreachable Docker Engine is *not* treated as an exit: PYN re-checks
/// until it knows, so a Docker restart doesn't trigger crash handling.
async fn wait_for_container_exit(container_id: &str) {
    loop {
        if let Ok(d) = docker().await {
            let opts = WaitContainerOptionsBuilder::new().condition("not-running").build();
            match d.wait_container(container_id, Some(opts)).next().await {
                Some(Ok(_)) => return,
                // bollard reports a non-zero exit code as an error: the container did exit.
                Some(Err(DockerError::DockerContainerWaitError { .. })) => return,
                Some(Err(e)) if is_not_found(&e) => return,
                Some(Err(e)) => debug!("Waiting for container {} failed: {}", container_id, e),
                None => {}
            }
            match tokio::time::timeout(API_TIMEOUT, d.inspect_container(container_id, None::<InspectContainerOptions>)).await {
                Ok(Ok(info)) if !info.state.as_ref().and_then(|s| s.running).unwrap_or(false) => return,
                Ok(Err(e)) if is_not_found(&e) => return,
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Removes this daemon's leftover containers of `allowed_projects` (the projects whose
/// `kill_orphans_on_start` is on). Called at daemon start, when no container is managed yet, so a
/// match is a leftover from a previous run. Containers of other daemons on the same engine, and of
/// projects that opted out, are never touched.
pub async fn cleanup_orphan_containers(allowed_projects: &HashSet<String>) {
    if allowed_projects.is_empty() {
        return;
    }
    let Ok(d) = docker().await else { return };
    let filters = HashMap::from([("label".to_string(), vec![format!("{}=true", MANAGED_LABEL)])]);
    let opts = ListContainersOptionsBuilder::new().all(true).filters(&filters).build();
    let containers = match tokio::time::timeout(API_TIMEOUT, d.list_containers(Some(opts))).await {
        Ok(Ok(list)) => list,
        Ok(Err(e)) => {
            warn!("Could not list leftover containers: {}", e);
            return;
        }
        Err(_) => {
            warn!("Listing leftover containers timed out");
            return;
        }
    };
    let instance = daemon_instance_id();
    for container in containers {
        let Some(id) = container.id else { continue };
        let labels = container.labels.unwrap_or_default();
        if !is_own_leftover(&labels, &instance, allowed_projects) {
            continue;
        }
        let project = labels.get(PROJECT_LABEL).cloned().unwrap_or_default();
        warn!("Removing leftover container {} (project '{}') from a previous daemon run", id, project);
        let rm = RemoveContainerOptionsBuilder::new().force(true).build();
        let _ = tokio::time::timeout(API_TIMEOUT, d.remove_container(&id, Some(rm))).await;
    }
}

fn extract_first_exposed_port(exposed_ports: Option<&[String]>) -> Option<u16> {
    exposed_ports?.iter().find_map(|entry| {
        let port_str = entry.split('/').next().unwrap_or(entry).trim();
        port_str.parse::<u16>().ok()
    })
}

async fn pull_image(d: &Docker, image: &str) -> Result<(), String> {
    let mut pull_builder = CreateImageOptionsBuilder::new().from_image(image);
    if !has_explicit_tag_or_digest(image) {
        pull_builder = pull_builder.tag("latest");
    }
    let pull = d.create_image(Some(pull_builder.build()), None, None).try_collect::<Vec<_>>();
    match tokio::time::timeout(PULL_TIMEOUT, pull).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("pull timed out after {}s", PULL_TIMEOUT.as_secs())),
    }
}

async fn image_exists(d: &Docker, image: &str) -> bool {
    matches!(tokio::time::timeout(API_TIMEOUT, d.inspect_image(image)).await, Ok(Ok(_)))
}

/// Makes sure the image is available according to the pull policy.
async fn ensure_image(d: &Docker, image: &str, policy: PullPolicy) -> Result<(), std::io::Error> {
    let present = image_exists(d, image).await;
    let pull = match policy {
        PullPolicy::Always => true,
        PullPolicy::Missing => !present,
        PullPolicy::Never => false,
    };
    if pull {
        if let Err(e) = pull_image(d, image).await {
            if !present {
                return Err(std::io::Error::other(format!("Image '{}' could not be pulled: {}", image, e)));
            }
            warn!("Pull of '{}' failed ({}); using the local image", image, e);
        }
    } else if !present {
        return Err(std::io::Error::other(format!("Image '{}' is not available locally (pull_policy: never)", image)));
    }
    Ok(())
}

/// Verifies Docker Engine is running and `image` exists locally (or can be pulled).
/// Returns the first `ExposedPorts` port if declared in the image manifest.
pub async fn verify_docker_and_image(image: &str) -> Result<Option<u16>, std::io::Error> {
    let d = docker().await?;
    ensure_image(d, image, PullPolicy::Missing).await?;
    let inspect = tokio::time::timeout(API_TIMEOUT, d.inspect_image(image))
        .await
        .map_err(|_| std::io::Error::other("inspect timed out"))?
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, format!("Docker image '{}' not found: {}", image, e)))?;
    Ok(extract_first_exposed_port(inspect.config.as_ref().and_then(|c| c.exposed_ports.as_deref())))
}

impl RunningContainer {
    pub async fn spawn(
        config: &ProjectConfig,
        port: Option<PortLease>,
        image_override: Option<&str>,
        log: SharedLog,
    ) -> Result<Self, std::io::Error> {
        let image = image_override.or(config.image.as_deref()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Project '{}' has type docker but no image specified", config.name),
            )
        })?;

        let d = docker().await?;
        ensure_image(d, image, config.pull_policy).await?;

        let internal_port = port.as_ref().map(PortLease::port);
        let container_port = config.container_port.or(config.port).unwrap_or(8000);
        let ts = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let container_name = format!("pyn-{}-{}", config.name, ts);
        info!(
            "[{}] Starting container '{}' (image {}, port {:?} -> {})",
            config.name, container_name, image, internal_port, container_port
        );

        let mut env = crate::runner::resolved_env(config).await?;
        env.insert("PORT".to_string(), container_port.to_string());

        let memory_limit = config
            .max_memory_mb
            .filter(|_| config.hard_memory_limit)
            .map(|mb| (mb * 1024.0 * 1024.0) as i64);
        let container_id = create_and_start(d, &container_name, image, config, internal_port, container_port, &env, memory_limit).await?;
        info!("[{}] Container started (ID: {})", config.name, container_id);
        log.lock().await.note(&format!("container {} started from {}", container_id, image)).await;

        let (exit_tx, exit_rx) = watch::channel(false);
        // Stream container output into the project log so `pyn logs` works live.
        let log_task = Some(tokio::spawn(follow_logs(d, container_id.clone(), config.name.clone(), log.clone(), exit_rx.clone())));
        {
            let cid = container_id.clone();
            let name = config.name.clone();
            tokio::spawn(async move {
                wait_for_container_exit(&cid).await;
                info!("[{}] Container {} is no longer running", name, cid);
                log.lock().await.note(&format!("container {} stopped", cid)).await;
                let _ = exit_tx.send(true);
            });
        }

        Ok(Self { id: next_instance_id(), name: config.name.clone(), container_id, port, exit_rx, log_task })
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

    pub async fn get_memory_mb(&self) -> Option<f64> {
        get_container_memory_mb(&self.container_id).await
    }

    /// Immediate kill (`docker kill`), without waiting.
    pub fn kill_tree(&self) {
        if self.has_exited() {
            return;
        }
        let cid = self.container_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Ok(d) = docker().await {
                    let _ = tokio::time::timeout(API_TIMEOUT, d.kill_container(&cid, None::<KillContainerOptions>)).await;
                }
            });
        }
    }

    /// `docker stop` (SIGTERM, then SIGKILL after `stop_timeout`) and remove.
    pub async fn terminate(&self, stop_timeout: u64) {
        info!("[{}] Stopping container {} (stop timeout {}s)", self.name, self.container_id, stop_timeout);
        match docker().await {
            Ok(d) => {
                let stop_opts = StopContainerOptionsBuilder::new().t(stop_timeout.min(i32::MAX as u64) as i32).build();
                let stop_budget = Duration::from_secs(stop_timeout).saturating_add(API_TIMEOUT);
                if let Err(e) = tokio::time::timeout(stop_budget, d.stop_container(&self.container_id, Some(stop_opts))).await {
                    warn!("[{}] docker stop timed out ({}); killing", self.name, e);
                    let _ = tokio::time::timeout(API_TIMEOUT, d.kill_container(&self.container_id, None::<KillContainerOptions>)).await;
                }
                let rm_opts = RemoveContainerOptionsBuilder::new().force(true).build();
                if let Ok(Err(e)) = tokio::time::timeout(API_TIMEOUT, d.remove_container(&self.container_id, Some(rm_opts))).await {
                    if !is_not_found(&e) {
                        warn!("[{}] Could not remove container {}: {}", self.name, self.container_id, e);
                    }
                }
                let _ = tokio::time::timeout(Duration::from_secs(10), self.wait_exit()).await;
            }
            Err(e) => warn!("[{}] Could not connect to Docker to stop container {}: {}", self.name, self.container_id, e),
        }
        if let Some(handle) = &self.log_task {
            handle.abort();
        }
    }
}

/// Copies the container's output into the project log until the container is gone. A broken stream
/// (engine hiccup, Docker restart with live-restore) is re-attached from the time it broke, so output
/// keeps flowing; after `MAX_LOG_REATTACH` failures in a row PYN gives up and says so.
async fn follow_logs(d: &'static Docker, cid: String, project: String, log: SharedLog, mut exit_rx: watch::Receiver<bool>) {
    let mut since: Option<i32> = None;
    let mut failures = 0u32;
    loop {
        let mut builder = LogsOptionsBuilder::new().follow(true).stdout(true).stderr(true);
        if let Some(since) = since {
            builder = builder.since(since);
        }
        let attached_at = Instant::now();
        let mut stream = d.logs(&cid, Some(builder.build()));
        let mut received = false;
        let error = loop {
            match stream.next().await {
                Some(Ok(output)) => {
                    received = true;
                    let mut log = log.lock().await;
                    if let Err(e) = log.write(output.as_ref()).await {
                        debug!("Container log write failed: {}", e);
                    }
                }
                Some(Err(e)) => break Some(e),
                None => break None,
            }
        };
        if *exit_rx.borrow() {
            return;
        }
        if received || attached_at.elapsed() >= LOG_STREAM_HEALTHY_AFTER {
            failures = 0;
        }
        failures += 1;
        if failures > MAX_LOG_REATTACH {
            warn!("[{}] Gave up following the output of container {} after {} failed attempts", project, cid, MAX_LOG_REATTACH);
            return;
        }
        match error {
            Some(e) => warn!("[{}] Output stream of container {} failed: {}; re-attaching", project, cid, e),
            // A stopping container also ends its stream; the exit watcher settles which one it was.
            None => debug!("[{}] Output stream of container {} ended", project, cid),
        }
        since = Some(unix_now_secs());
        let backoff = Duration::from_secs(1u64 << failures.min(5)).min(Duration::from_secs(30));
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = exit_rx.wait_for(|exited| *exited) => return,
        }
    }
}

fn unix_now_secs() -> i32 {
    let secs = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs();
    i32::try_from(secs).unwrap_or(i32::MAX)
}

#[allow(clippy::too_many_arguments)]
async fn create_and_start(
    d: &Docker,
    container_name: &str,
    image: &str,
    config: &ProjectConfig,
    internal_port: Option<u16>,
    container_port: u16,
    env: &HashMap<String, String>,
    memory_limit: Option<i64>,
) -> Result<String, std::io::Error> {
    let port_key = format!("{}/tcp", container_port);
    let port_bindings = internal_port.map(|p| {
        HashMap::from([(
            port_key.clone(),
            Some(vec![PortBinding { host_ip: Some("127.0.0.1".to_string()), host_port: Some(p.to_string()) }]),
        )])
    });

    let body = ContainerCreateBody {
        image: Some(image.to_string()),
        env: Some(env.iter().map(|(k, v)| format!("{}={}", k, v)).collect()),
        cmd: config.cmd.as_deref().map(split_shell_args).filter(|v| !v.is_empty()),
        exposed_ports: internal_port.map(|_| vec![port_key.clone()]),
        labels: Some(HashMap::from([
            (MANAGED_LABEL.to_string(), "true".to_string()),
            (PROJECT_LABEL.to_string(), config.name.clone()),
            (INSTANCE_LABEL.to_string(), daemon_instance_id()),
        ])),
        host_config: Some(HostConfig {
            port_bindings,
            // tini as PID 1 inside the container: reaps zombies and forwards signals.
            init: Some(true),
            memory: memory_limit,
            // Without this, Docker allows the same amount again as swap: the limit would not be a hard cap.
            memory_swap: memory_limit,
            // Docker's own log copy must not grow without bound (PYN keeps the real log).
            log_config: Some(HostConfigLogConfig {
                typ: Some("json-file".to_string()),
                config: Some(HashMap::from([
                    ("max-size".to_string(), "10m".to_string()),
                    ("max-file".to_string(), "3".to_string()),
                ])),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };

    let create_opts = CreateContainerOptionsBuilder::new().name(container_name).build();
    let created = tokio::time::timeout(API_TIMEOUT, d.create_container(Some(create_opts), body))
        .await
        .map_err(|_| std::io::Error::other("docker create timed out"))?
        .map_err(|e| {
            error!("Failed to create container '{}': {}", container_name, e);
            std::io::Error::other(format!("docker create_container failed: {}", e))
        })?;

    let started = tokio::time::timeout(API_TIMEOUT, d.start_container(&created.id, None::<StartContainerOptions>)).await;
    if !matches!(started, Ok(Ok(()))) {
        let reason = match started {
            Ok(Err(e)) => e.to_string(),
            _ => "timed out".to_string(),
        };
        error!("Failed to start container '{}': {}", container_name, reason);
        let cleanup = RemoveContainerOptionsBuilder::new().force(true).build();
        let _ = tokio::time::timeout(API_TIMEOUT, d.remove_container(&created.id, Some(cleanup))).await;
        return Err(std::io::Error::other(format!("docker start_container failed: {}", reason)));
    }

    Ok(created.id.chars().take(12).collect())
}

pub(crate) fn split_shell_args(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;

    for c in s.chars() {
        if escaped {
            current.push(c);
            escaped = false;
        } else if c == '\\' && !in_single_quote {
            escaped = true;
        } else if c == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
        } else if c == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
        } else if c.is_whitespace() && !in_single_quote && !in_double_quote {
            if !current.is_empty() {
                args.push(current.clone());
                current.clear();
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::ContainerMemoryStats;

    #[test]
    fn test_split_shell_args() {
        let args = split_shell_args("python -c \"import sys; print('hello')\" --port 8080");
        assert_eq!(args, vec!["python", "-c", "import sys; print('hello')", "--port", "8080"]);

        let single = split_shell_args("app --msg 'hello world'");
        assert_eq!(single, vec!["app", "--msg", "hello world"]);
    }

    #[test]
    fn test_has_explicit_tag_or_digest() {
        assert!(!has_explicit_tag_or_digest("nginx"));
        assert!(!has_explicit_tag_or_digest("localhost:5000/myuser/api"));
        assert!(has_explicit_tag_or_digest("sms-plugin:latest"));
        assert!(has_explicit_tag_or_digest("localhost:5000/myuser/api:v2"));
        assert!(has_explicit_tag_or_digest("nginx@sha256:abcdef"));
    }

    #[test]
    fn test_memory_mb_from_stats() {
        let mut stats_v2 = HashMap::new();
        stats_v2.insert("inactive_file".to_string(), 10 * 1024 * 1024);
        let mem = ContainerMemoryStats {
            usage: Some(50 * 1024 * 1024),
            stats: Some(stats_v2),
            ..Default::default()
        };
        assert_eq!(memory_mb_from_stats(&mem), Some(40.0));

        let mem_empty = ContainerMemoryStats::default();
        assert_eq!(memory_mb_from_stats(&mem_empty), None);
    }

    #[test]
    fn cgroup_v1_uses_total_inactive_file() {
        let stats = HashMap::from([
            ("total_inactive_file".to_string(), 20 * 1024 * 1024),
            ("cache".to_string(), 45 * 1024 * 1024),
        ]);
        let mem = ContainerMemoryStats { usage: Some(50 * 1024 * 1024), stats: Some(stats), ..Default::default() };
        assert_eq!(memory_mb_from_stats(&mem), Some(30.0));
    }

    fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn cleanup_only_touches_this_daemons_allowed_projects() {
        let allowed: HashSet<String> = ["api".to_string()].into();
        let me = "aaaa";
        assert!(is_own_leftover(&labels(&[(PROJECT_LABEL, "api"), (INSTANCE_LABEL, me)]), me, &allowed));
        assert!(!is_own_leftover(&labels(&[(PROJECT_LABEL, "api"), (INSTANCE_LABEL, "bbbb")]), me, &allowed), "another daemon's container");
        assert!(!is_own_leftover(&labels(&[(PROJECT_LABEL, "db"), (INSTANCE_LABEL, me)]), me, &allowed), "kill_orphans_on_start: false");
        assert!(is_own_leftover(&labels(&[(PROJECT_LABEL, "api")]), me, &allowed), "created before the instance label");
        assert!(!is_own_leftover(&labels(&[(INSTANCE_LABEL, me)]), me, &allowed), "no project label");
    }

    #[test]
    fn daemon_instance_id_is_stable_per_root() {
        let root = std::env::temp_dir().join("pyn-instance-a");
        assert_eq!(instance_id_for(&root), instance_id_for(&root));
        assert_eq!(instance_id_for(&root).len(), 16);
        assert_ne!(instance_id_for(&root), instance_id_for(&std::env::temp_dir().join("pyn-instance-b")));
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn test_extract_first_exposed_port() {
        let ports = vec!["8000/tcp".to_string(), "8443/tcp".to_string()];
        assert_eq!(extract_first_exposed_port(Some(&ports)), Some(8000));
        assert_eq!(extract_first_exposed_port(None), None);
        let invalid = vec!["abc/tcp".to_string()];
        assert_eq!(extract_first_exposed_port(Some(&invalid)), None);
    }
}
