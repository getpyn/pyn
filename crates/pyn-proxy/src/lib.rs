use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Concurrent connections per public port.
const MAX_CONNECTIONS: usize = 8192;
/// Bounds of the daemon-wide budget (see `ProxySettings::connection_budget`).
const MIN_CONNECTION_BUDGET: usize = 256;
const MAX_CONNECTION_BUDGET: usize = 65_536;
const BACKEND_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Per direction, per connection. 8 KiB matches tokio's own copy buffer and keeps a full proxy
/// (MAX_CONNECTIONS) at ~128 MiB of buffers instead of ~256 MiB.
const COPY_BUFFER_SIZE: usize = 8 * 1024;
const LISTENER_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// A full proxy reports dropped connections at most this often instead of once per connection.
const LIMIT_WARNING_INTERVAL: Duration = Duration::from_secs(10);
/// Remembered loopback families are forgotten past this many backend ports (ports rotate round-robin).
const MAX_REMEMBERED_FAMILIES: usize = 64;

#[derive(Debug, Clone)]
pub struct ProxySettings {
    /// Address the public ports listen on: an IP literal ("0.0.0.0" = all IPv4 interfaces, "127.0.0.1"
    /// behind nginx, "::" for IPv6; brackets are accepted).
    pub bind_host: String,
    /// Connections idle in both directions for this long are closed (frees sockets held by dead clients).
    pub idle_timeout: Duration,
    /// Shared by every public port. The per-port limit alone lets a few busy ports use up the daemon's
    /// file descriptors, after which IPC, health probes, logs and spawns fail too.
    pub connection_budget: Arc<Semaphore>,
}

impl ProxySettings {
    /// Daemon-wide connection budget for a process allowed `nofile_limit` open files: each proxied connection
    /// holds two sockets, and `reserve` descriptors stay free for everything else.
    pub fn budget_for_fd_limit(nofile_limit: u64, reserve: u64) -> usize {
        let usable = nofile_limit.saturating_sub(reserve) / 2;
        usize::try_from(usable).unwrap_or(usize::MAX).clamp(MIN_CONNECTION_BUDGET, MAX_CONNECTION_BUDGET)
    }
}

impl Default for ProxySettings {
    fn default() -> Self {
        Self {
            bind_host: "0.0.0.0".to_string(),
            idle_timeout: Duration::from_secs(300),
            connection_budget: Arc::new(Semaphore::new(MAX_CONNECTION_BUDGET)),
        }
    }
}

/// The listen address for `bind_host` and `port`. Built from the parsed IP, not a `host:port`
/// string: `format!("{}:{}")` of an IPv6 address does not parse.
fn bind_addr(bind_host: &str, port: u16) -> Result<SocketAddr, std::io::Error> {
    let host = bind_host.trim();
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    let ip: IpAddr = host.parse().map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("proxy bind address '{}' is not an IP address: {}", bind_host, e),
        )
    })?;
    Ok(SocketAddr::new(ip, port))
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Backend {
    port: u16,
    proxy_protocol: bool,
}

/// Current backend and open connections per backend port. One lock covers both, so a connection is
/// counted against its backend before a swap can be observed: once a drain sees zero connections on
/// the old port, no connection can still be on its way there.
#[derive(Default)]
struct Routing {
    backend: Option<u16>,
    counts: HashMap<u16, Arc<AtomicUsize>>,
}

impl Routing {
    /// Picks the backend for one new connection and counts it until the returned guard is dropped.
    fn route(&mut self) -> Option<(u16, CountGuard)> {
        let port = self.backend?;
        // Forget counters of idle backends so the map doesn't grow with every port ever used.
        self.counts.retain(|p, c| *p == port || c.load(Ordering::SeqCst) > 0);
        let counter = Arc::clone(self.counts.entry(port).or_default());
        counter.fetch_add(1, Ordering::SeqCst);
        Some((port, CountGuard(counter)))
    }

    fn active(&self, port: u16) -> usize {
        self.counts.get(&port).map(|c| c.load(Ordering::SeqCst)).unwrap_or(0)
    }
}

type SharedRouting = Arc<Mutex<Routing>>;

fn lock_routing(routing: &SharedRouting) -> MutexGuard<'_, Routing> {
    routing.lock().unwrap_or_else(|p| p.into_inner())
}

/// Which loopback address answered for a backend port. An app bound only to `[::1]` would otherwise
/// pay for a refused IPv4 connect on every connection (about 2 s on Windows, which retries the SYN).
#[derive(Default)]
struct LoopbackHints {
    ipv6: Mutex<HashMap<u16, bool>>,
}

impl LoopbackHints {
    fn prefers_ipv6(&self, port: u16) -> bool {
        self.ipv6.lock().unwrap_or_else(|p| p.into_inner()).get(&port).copied().unwrap_or(false)
    }

    fn remember(&self, port: u16, ipv6: bool) {
        let mut map = self.ipv6.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= MAX_REMEMBERED_FAMILIES && !map.contains_key(&port) {
            map.clear();
        }
        map.insert(port, ipv6);
    }
}

pub struct ProjectProxy {
    public_port: u16,
    proxy_protocol: bool,
    routing: SharedRouting,
    hints: Arc<LoopbackHints>,
    cancel_token: CancellationToken,
    /// Accept loop; it owns the listener, so the port is free once this task has finished.
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl ProjectProxy {
    pub async fn start(public_port: u16, proxy_protocol: bool, settings: &ProxySettings) -> Result<Self, std::io::Error> {
        Self::start_with(public_port, proxy_protocol, settings, SharedRouting::default(), Arc::default()).await
    }

    /// `routing` and `hints` are shared with the listener being replaced, so the new one keeps routing to
    /// the current instance and keeps counting the old listener's connections (drains stay accurate).
    async fn start_with(
        public_port: u16,
        proxy_protocol: bool,
        settings: &ProxySettings,
        routing: SharedRouting,
        hints: Arc<LoopbackHints>,
    ) -> Result<Self, std::io::Error> {
        let addr = bind_addr(&settings.bind_host, public_port)?;
        let listener = TcpListener::bind(addr).await?;
        info!("Proxy listening on {}", addr);

        let cancel_token = CancellationToken::new();
        let loop_cancel = cancel_token.clone();
        let loop_routing = Arc::clone(&routing);
        let loop_hints = Arc::clone(&hints);
        let idle_timeout = settings.idle_timeout;
        let budget = Arc::clone(&settings.connection_budget);

        let accept_task = tokio::spawn(async move {
            let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
            let mut error_backoff = Duration::from_millis(50);
            let mut limit_warned_at: Option<Instant> = None;
            let mut dropped_at_limit: u64 = 0;
            loop {
                let accepted = tokio::select! {
                    _ = loop_cancel.cancelled() => break,
                    res = listener.accept() => res,
                };
                let (client, client_addr) = match accepted {
                    Ok(pair) => {
                        error_backoff = Duration::from_millis(50);
                        pair
                    }
                    Err(e) => {
                        // e.g. EMFILE: retrying immediately would spin at 100% CPU and flood the log.
                        warn!("Accept error on proxy port {}: {} (retrying in {:?})", public_port, e, error_backoff);
                        tokio::select! {
                            _ = loop_cancel.cancelled() => break,
                            _ = tokio::time::sleep(error_backoff) => {}
                        }
                        error_backoff = (error_backoff * 2).min(Duration::from_secs(1));
                        continue;
                    }
                };

                let Ok(permit) = Arc::clone(&limit).try_acquire_owned() else {
                    dropped_at_limit += 1;
                    if limit_warned_at.is_none_or(|t| t.elapsed() >= LIMIT_WARNING_INTERVAL) {
                        warn!(
                            "Proxy on port {} is at its limit of {} connections; dropped {} new connection(s)",
                            public_port, MAX_CONNECTIONS, dropped_at_limit
                        );
                        limit_warned_at = Some(Instant::now());
                        dropped_at_limit = 0;
                    }
                    continue;
                };
                let Ok(budget_permit) = Arc::clone(&budget).try_acquire_owned() else {
                    dropped_at_limit += 1;
                    if limit_warned_at.is_none_or(|t| t.elapsed() >= LIMIT_WARNING_INTERVAL) {
                        warn!(
                            "Proxy daemon-wide connection budget is used up; dropped {} new connection(s) on port {}",
                            dropped_at_limit, public_port
                        );
                        limit_warned_at = Some(Instant::now());
                        dropped_at_limit = 0;
                    }
                    continue;
                };
                let Some((backend_port, guard)) = lock_routing(&loop_routing).route() else {
                    debug!("Connection on port {} rejected: no active backend", public_port);
                    continue;
                };
                let backend = Backend { port: backend_port, proxy_protocol };
                let hints = Arc::clone(&loop_hints);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _budget_permit = budget_permit;
                    let _guard = guard;
                    if let Err(e) = handle_connection(client, client_addr, public_port, backend, idle_timeout, &hints).await {
                        debug!("Proxy connection {} -> :{} failed: {}", client_addr, backend.port, e);
                    }
                });
            }
            debug!("Proxy loop on port {} stopped", public_port);
        });

        Ok(Self {
            public_port,
            proxy_protocol,
            routing,
            hints,
            cancel_token,
            accept_task: Mutex::new(Some(accept_task)),
        })
    }

    fn current_backend_port(&self) -> Option<u16> {
        lock_routing(&self.routing).backend
    }

    /// Routes all new connections to `port` (or rejects them with `None`). Open connections keep their backend.
    pub fn swap_target(&self, port: Option<u16>) {
        info!("Proxy on public port {}: backend is now {:?}", self.public_port, port);
        lock_routing(&self.routing).backend = port;
    }

    pub fn active_connections(&self, port: u16) -> usize {
        lock_routing(&self.routing).active(port)
    }

    pub fn stop(&self) {
        self.cancel_token.cancel();
    }

    /// Stops accepting and waits until the listener is closed, so the port can be bound again at once.
    /// Connections already accepted keep running until they finish or go idle.
    pub async fn close(&self) {
        self.cancel_token.cancel();
        let task = self.accept_task.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(task) = task {
            if tokio::time::timeout(LISTENER_CLOSE_TIMEOUT, task).await.is_err() {
                warn!("Proxy listener on port {} did not close within {:?}", self.public_port, LISTENER_CLOSE_TIMEOUT);
            }
        }
    }
}

impl Drop for ProjectProxy {
    fn drop(&mut self) {
        self.cancel_token.cancel();
    }
}

struct CountGuard(Arc<AtomicUsize>);

impl Drop for CountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn handle_connection(
    client: TcpStream,
    client_addr: SocketAddr,
    public_port: u16,
    backend: Backend,
    idle_timeout: Duration,
    hints: &LoopbackHints,
) -> std::io::Result<()> {
    let mut server = tokio::time::timeout(BACKEND_CONNECT_TIMEOUT, connect_backend(backend.port, hints))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "backend connect timed out"))??;
    let _ = client.set_nodelay(true);
    let _ = server.set_nodelay(true);

    if backend.proxy_protocol {
        let local = client.local_addr().unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], public_port)));
        server.write_all(proxy_v1_header(client_addr, local).as_bytes()).await?;
    }

    copy_with_idle_timeout(client, server, idle_timeout).await;
    Ok(())
}

/// The app on 127.0.0.1, or on [::1] when it listens only on the IPv6 loopback (e.g. Node 17+ bound
/// to "localhost"). The family that answered for this port before is tried first. Returns the first
/// attempt's error if both fail.
async fn connect_backend(port: u16, hints: &LoopbackHints) -> std::io::Result<TcpStream> {
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
    let (first, second) = if hints.prefers_ipv6(port) { (v6, v4) } else { (v4, v6) };
    match TcpStream::connect(first).await {
        Ok(stream) => Ok(stream),
        Err(first_error) => match TcpStream::connect(second).await {
            Ok(stream) => {
                hints.remember(port, second.is_ipv6());
                Ok(stream)
            }
            Err(_) => Err(first_error),
        },
    }
}

/// PROXY protocol v1 header (haproxy spec), understood by gunicorn `--proxy-protocol`, nginx, HAProxy...
fn proxy_v1_header(source: SocketAddr, destination: SocketAddr) -> String {
    match (source, destination) {
        (SocketAddr::V4(s), SocketAddr::V4(d)) => format!("PROXY TCP4 {} {} {} {}\r\n", s.ip(), d.ip(), s.port(), d.port()),
        (SocketAddr::V6(s), SocketAddr::V6(d)) => format!("PROXY TCP6 {} {} {} {}\r\n", s.ip(), d.ip(), s.port(), d.port()),
        _ => "PROXY UNKNOWN\r\n".to_string(),
    }
}

/// Bidirectional copy with half-close propagation, closed when no bytes flow either way for `idle`.
async fn copy_with_idle_timeout(client: TcpStream, server: TcpStream, idle: Duration) {
    let started = Instant::now();
    let last_activity = Arc::new(AtomicU64::new(0));
    let (client_read, client_write) = client.into_split();
    let (server_read, server_write) = server.into_split();

    let upstream = pipe(client_read, server_write, Arc::clone(&last_activity), started);
    let downstream = pipe(server_read, client_write, Arc::clone(&last_activity), started);
    let watchdog = async {
        let tick = (idle / 4).clamp(Duration::from_millis(250), Duration::from_secs(5));
        loop {
            tokio::time::sleep(tick).await;
            let last = Duration::from_millis(last_activity.load(Ordering::Relaxed));
            if started.elapsed().saturating_sub(last) >= idle {
                break;
            }
        }
    };

    tokio::select! {
        _ = async { tokio::join!(upstream, downstream) } => {}
        _ = watchdog => debug!("Closing proxy connection idle for {:?}", idle),
    }
}

async fn pipe(mut reader: OwnedReadHalf, mut writer: OwnedWriteHalf, last_activity: Arc<AtomicU64>, started: Instant) {
    let mut buf = vec![0u8; COPY_BUFFER_SIZE];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if writer.write_all(&buf[..n]).await.is_err() {
                    break;
                }
                last_activity.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
        }
    }
    // Propagate end-of-stream so the other side sees the half-close.
    let _ = writer.shutdown().await;
}

/// All public proxies, one per project. The map lock is never held across an `.await`.
pub struct ProxyManager {
    settings: ProxySettings,
    proxies: Mutex<HashMap<String, Arc<ProjectProxy>>>,
}

impl Default for ProxyManager {
    fn default() -> Self {
        Self::new(ProxySettings::default())
    }
}

impl ProxyManager {
    pub fn new(settings: ProxySettings) -> Self {
        Self { settings, proxies: Mutex::new(HashMap::new()) }
    }

    fn get(&self, project_name: &str) -> Option<Arc<ProjectProxy>> {
        self.proxies.lock().unwrap_or_else(|p| p.into_inner()).get(project_name).cloned()
    }

    /// Binds the project's public port if it isn't bound yet. Never changes the current backend:
    /// when the public port or protocol changed, the new listener keeps routing to the current
    /// instance and shares the old listener's connection counts, so a later drain still waits for them.
    pub async fn ensure_proxy(&self, project_name: &str, public_port: u16, proxy_protocol: bool) -> Result<(), std::io::Error> {
        let Some(existing) = self.get(project_name) else {
            let proxy = Arc::new(ProjectProxy::start(public_port, proxy_protocol, &self.settings).await?);
            self.proxies.lock().unwrap_or_else(|p| p.into_inner()).insert(project_name.to_string(), proxy);
            return Ok(());
        };
        if existing.public_port == public_port && existing.proxy_protocol == proxy_protocol {
            return Ok(());
        }

        if existing.public_port == public_port {
            // Same port, new protocol: the old listener must be gone before the port can be bound again.
            existing.close().await;
        }
        // A different port is bound before the old listener closes, so a failed bind leaves the project as it was.
        let replacement = ProjectProxy::start_with(
            public_port,
            proxy_protocol,
            &self.settings,
            Arc::clone(&existing.routing),
            Arc::clone(&existing.hints),
        )
        .await;
        let proxy = match replacement {
            Ok(proxy) => Arc::new(proxy),
            Err(e) => {
                if existing.public_port == public_port {
                    self.proxies.lock().unwrap_or_else(|p| p.into_inner()).remove(project_name);
                }
                return Err(e);
            }
        };
        let old = self.proxies.lock().unwrap_or_else(|p| p.into_inner()).insert(project_name.to_string(), proxy);
        if let Some(old) = old {
            old.close().await;
        }
        info!("Proxy for '{}' moved from port {} to {}", project_name, existing.public_port, public_port);
        Ok(())
    }

    pub async fn swap_target(&self, project_name: &str, new_internal_port: Option<u16>) {
        if let Some(proxy) = self.get(project_name) {
            proxy.swap_target(new_internal_port);
        }
    }

    /// The backend new connections of the project go to, if it has a public port.
    pub fn current_backend(&self, project_name: &str) -> Option<u16> {
        self.get(project_name).and_then(|p| p.current_backend_port())
    }

    pub fn active_connections(&self, project_name: &str, port: u16) -> usize {
        self.get(project_name).map(|p| p.active_connections(port)).unwrap_or(0)
    }

    /// Waits until no client connection uses `port` any more, or `timeout` passes. Returns true when drained.
    pub async fn wait_drained(&self, project_name: &str, port: u16, timeout: Duration) -> bool {
        // An absurd drain_timeout must not panic on Instant overflow; it just never expires.
        let deadline = Instant::now().checked_add(timeout);
        loop {
            if self.active_connections(project_name, port) == 0 {
                return true;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Closes the project's public port. Returns once the port can be bound again.
    pub async fn remove_proxy(&self, project_name: &str) {
        let removed = self.proxies.lock().unwrap_or_else(|p| p.into_inner()).remove(project_name);
        if let Some(proxy) = removed {
            proxy.close().await;
        }
    }

    pub fn has_proxy(&self, project_name: &str) -> bool {
        self.get(project_name).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_budget_leaves_descriptors_for_the_daemon() {
        // systemd LimitNOFILE=65536 with 1024 kept back: two sockets per connection.
        assert_eq!(ProxySettings::budget_for_fd_limit(65_536, 1024), 32_256);
        // A tiny limit still allows a usable minimum; a huge one is capped.
        assert_eq!(ProxySettings::budget_for_fd_limit(1024, 1024), MIN_CONNECTION_BUDGET);
        assert_eq!(ProxySettings::budget_for_fd_limit(u64::MAX, 1024), MAX_CONNECTION_BUDGET);
    }

    #[test]
    fn proxy_header_formats() {
        let s: SocketAddr = "203.0.113.7:51234".parse().unwrap();
        let d: SocketAddr = "10.0.0.2:443".parse().unwrap();
        assert_eq!(proxy_v1_header(s, d), "PROXY TCP4 203.0.113.7 10.0.0.2 51234 443\r\n");
    }

    #[test]
    fn bind_address_accepts_ipv4_and_ipv6_literals() {
        assert_eq!(bind_addr("0.0.0.0", 3000).unwrap(), "0.0.0.0:3000".parse::<SocketAddr>().unwrap());
        assert_eq!(bind_addr("::", 3000).unwrap(), "[::]:3000".parse::<SocketAddr>().unwrap());
        assert_eq!(bind_addr("[::1]", 3000).unwrap(), "[::1]:3000".parse::<SocketAddr>().unwrap());
        assert_eq!(bind_addr(" 127.0.0.1 ", 80).unwrap().port(), 80);
        assert_eq!(bind_addr("localhost", 3000).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn routing_counts_against_the_backend_seen_under_the_same_lock() {
        let routing = SharedRouting::default();
        assert!(lock_routing(&routing).route().is_none(), "no backend: connection rejected");
        lock_routing(&routing).backend = Some(19001);
        let (port, guard) = lock_routing(&routing).route().unwrap();
        assert_eq!(port, 19001);
        lock_routing(&routing).backend = Some(19002);
        // The swap happened after routing: the old backend still counts the connection.
        assert_eq!(lock_routing(&routing).active(19001), 1);
        drop(guard);
        assert_eq!(lock_routing(&routing).active(19001), 0);
    }

    #[test]
    fn loopback_hints_are_remembered_and_bounded() {
        let hints = LoopbackHints::default();
        assert!(!hints.prefers_ipv6(1));
        hints.remember(1, true);
        assert!(hints.prefers_ipv6(1));
        for port in 2..=(MAX_REMEMBERED_FAMILIES as u16 + 2) {
            hints.remember(port, true);
        }
        assert!(hints.ipv6.lock().unwrap().len() <= MAX_REMEMBERED_FAMILIES);
    }

    #[tokio::test]
    async fn huge_drain_timeout_does_not_overflow() {
        let manager = ProxyManager::default();
        assert!(manager.wait_drained("none", 1, Duration::MAX).await);
    }

    #[tokio::test]
    async fn forwards_counts_and_drains() {
        // Echo backend.
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = backend.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    while let Ok(n) = socket.read(&mut buf).await {
                        if n == 0 || socket.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let public_port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        let manager = ProxyManager::new(ProxySettings { bind_host: "127.0.0.1".into(), idle_timeout: Duration::from_secs(30) , ..Default::default() });
        manager.ensure_proxy("app", public_port, false).await.unwrap();
        manager.swap_target("app", Some(backend_port)).await;
        assert_eq!(manager.current_backend("app"), Some(backend_port));

        let mut client = TcpStream::connect(("127.0.0.1", public_port)).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        assert_eq!(manager.active_connections("app", backend_port), 1);

        // ensure_proxy again must not reset the backend.
        manager.ensure_proxy("app", public_port, false).await.unwrap();
        assert_eq!(manager.active_connections("app", backend_port), 1);

        drop(client);
        assert!(manager.wait_drained("app", backend_port, Duration::from_secs(5)).await);
        manager.remove_proxy("app").await;
    }

    #[tokio::test]
    async fn idle_connections_are_closed() {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (_socket, _) = backend.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let public_port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        let manager = ProxyManager::new(ProxySettings { bind_host: "127.0.0.1".into(), idle_timeout: Duration::from_millis(500) , ..Default::default() });
        manager.ensure_proxy("idle", public_port, false).await.unwrap();
        manager.swap_target("idle", Some(backend_port)).await;

        let mut client = TcpStream::connect(("127.0.0.1", public_port)).await.unwrap();
        let mut buf = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf)).await.unwrap().unwrap();
        assert_eq!(n, 0, "proxy should close the idle connection");
    }

    async fn echo_backend() -> u16 {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = backend.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    while let Ok(n) = socket.read(&mut buf).await {
                        if n == 0 || socket.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        port
    }

    async fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port()
    }

    async fn round_trip(port: u16) -> TcpStream {
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut reply)).await.unwrap().unwrap();
        assert_eq!(&reply, b"ping");
        client
    }

    #[tokio::test]
    async fn moving_the_public_port_keeps_backend_and_connection_counts() {
        let backend_port = echo_backend().await;
        let (old_port, new_port) = (free_port().await, free_port().await);
        let manager = ProxyManager::new(ProxySettings { bind_host: "127.0.0.1".into(), idle_timeout: Duration::from_secs(30) , ..Default::default() });
        manager.ensure_proxy("app", old_port, false).await.unwrap();
        manager.swap_target("app", Some(backend_port)).await;
        let open_on_old = round_trip(old_port).await;

        manager.ensure_proxy("app", new_port, false).await.unwrap();
        let _open_on_new = round_trip(new_port).await;
        assert_eq!(manager.active_connections("app", backend_port), 2, "old listener's connection is still counted");
        assert!(TcpStream::connect(("127.0.0.1", old_port)).await.is_err(), "old port is closed");

        drop(open_on_old);
        manager.remove_proxy("app").await;
    }

    #[tokio::test]
    async fn forwards_to_an_app_listening_only_on_ipv6_loopback() {
        let Ok(backend) = TcpListener::bind("[::1]:0").await else {
            return; // host without IPv6
        };
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = backend.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    while let Ok(n) = socket.read(&mut buf).await {
                        if n == 0 || socket.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let public_port = free_port().await;
        let manager = ProxyManager::new(ProxySettings { bind_host: "127.0.0.1".into(), idle_timeout: Duration::from_secs(30) , ..Default::default() });
        manager.ensure_proxy("v6", public_port, false).await.unwrap();
        manager.swap_target("v6", Some(backend_port)).await;
        let _client = round_trip(public_port).await;
        let hinted = manager.get("v6").unwrap().hints.prefers_ipv6(backend_port);
        assert!(hinted, "the IPv6 loopback is tried first next time");
        let _second = round_trip(public_port).await;
        manager.remove_proxy("v6").await;
    }

    #[tokio::test]
    async fn binds_an_ipv6_address() {
        if TcpListener::bind("[::1]:0").await.is_err() {
            return; // host without IPv6
        }
        let manager = ProxyManager::new(ProxySettings { bind_host: "::1".into(), idle_timeout: Duration::from_secs(30) , ..Default::default() });
        let port = free_port().await;
        manager.ensure_proxy("v6bind", port, false).await.unwrap();
        manager.remove_proxy("v6bind").await;
    }

    #[tokio::test]
    async fn removed_proxy_releases_the_port_immediately() {
        let port = free_port().await;
        let manager = ProxyManager::new(ProxySettings { bind_host: "127.0.0.1".into(), idle_timeout: Duration::from_secs(30) , ..Default::default() });
        manager.ensure_proxy("app", port, false).await.unwrap();
        manager.remove_proxy("app").await;
        assert!(!manager.has_proxy("app"));
        // Rebinding right away must work (stop + start of a project).
        manager.ensure_proxy("app", port, false).await.unwrap();
        manager.remove_proxy("app").await;
    }
}
