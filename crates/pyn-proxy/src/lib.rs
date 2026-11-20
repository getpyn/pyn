use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Concurrent connections per public port.
const MAX_CONNECTIONS: usize = 8192;
const BACKEND_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Per direction, per connection. 8 KiB matches tokio's own copy buffer and keeps a full proxy
/// (MAX_CONNECTIONS) at ~128 MiB of buffers instead of ~256 MiB.
const COPY_BUFFER_SIZE: usize = 8 * 1024;
const LISTENER_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct ProxySettings {
    /// Address the public ports listen on ("0.0.0.0" = all interfaces, "127.0.0.1" behind nginx).
    pub bind_host: String,
    /// Connections idle in both directions for this long are closed (frees sockets held by dead clients).
    pub idle_timeout: Duration,
}

impl Default for ProxySettings {
    fn default() -> Self {
        Self { bind_host: "0.0.0.0".to_string(), idle_timeout: Duration::from_secs(300) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Backend {
    port: u16,
    proxy_protocol: bool,
}

/// Open connections per backend port, so a drain can finish as soon as the old instance is idle.
type ConnectionCounts = Arc<Mutex<HashMap<u16, Arc<AtomicUsize>>>>;

pub struct ProjectProxy {
    public_port: u16,
    proxy_protocol: bool,
    target_tx: watch::Sender<Option<Backend>>,
    connections: ConnectionCounts,
    cancel_token: CancellationToken,
    /// Accept loop; it owns the listener, so the port is free once this task has finished.
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl ProjectProxy {
    pub async fn start(public_port: u16, proxy_protocol: bool, settings: &ProxySettings) -> Result<Self, std::io::Error> {
        Self::start_with(public_port, proxy_protocol, settings, None, Arc::new(Mutex::new(HashMap::new()))).await
    }

    /// `initial_backend` and `connections` let a replacement listener keep routing to the current
    /// instance and keep counting the connections the old listener accepted (so drains stay accurate).
    async fn start_with(
        public_port: u16,
        proxy_protocol: bool,
        settings: &ProxySettings,
        initial_backend: Option<u16>,
        connections: ConnectionCounts,
    ) -> Result<Self, std::io::Error> {
        let addr: SocketAddr = format!("{}:{}", settings.bind_host, public_port)
            .parse()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let listener = TcpListener::bind(addr).await?;
        info!("Proxy listening on {}", addr);

        let initial = initial_backend.map(|port| Backend { port, proxy_protocol });
        let (target_tx, target_rx) = watch::channel(initial);
        let cancel_token = CancellationToken::new();
        let loop_cancel = cancel_token.clone();
        let loop_connections = Arc::clone(&connections);
        let idle_timeout = settings.idle_timeout;

        let accept_task = tokio::spawn(async move {
            let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
            let mut error_backoff = Duration::from_millis(50);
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

                let Some(backend) = *target_rx.borrow() else {
                    debug!("Connection on port {} rejected: no active backend", public_port);
                    continue;
                };
                let Ok(permit) = Arc::clone(&limit).try_acquire_owned() else {
                    warn!("Proxy on port {} reached {} connections, dropping a new one", public_port, MAX_CONNECTIONS);
                    continue;
                };
                let counter = counter_for(&loop_connections, backend.port);
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _guard = CountGuard(counter);
                    if let Err(e) = handle_connection(client, client_addr, public_port, backend, idle_timeout).await {
                        debug!("Proxy connection {} -> :{} failed: {}", client_addr, backend.port, e);
                    }
                });
            }
            debug!("Proxy loop on port {} stopped", public_port);
        });

        Ok(Self {
            public_port,
            proxy_protocol,
            target_tx,
            connections,
            cancel_token,
            accept_task: Mutex::new(Some(accept_task)),
        })
    }

    fn current_backend_port(&self) -> Option<u16> {
        self.target_tx.borrow().map(|b| b.port)
    }

    /// Routes all new connections to `port` (or rejects them with `None`). Open connections keep their backend.
    pub fn swap_target(&self, port: Option<u16>) {
        info!("Proxy on public port {}: backend is now {:?}", self.public_port, port);
        let backend = port.map(|p| Backend { port: p, proxy_protocol: self.proxy_protocol });
        let _ = self.target_tx.send(backend);
    }

    pub fn active_connections(&self, port: u16) -> usize {
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&port)
            .map(|c| c.load(Ordering::SeqCst))
            .unwrap_or(0)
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

fn counter_for(connections: &ConnectionCounts, port: u16) -> Arc<AtomicUsize> {
    let mut map = connections.lock().unwrap_or_else(|p| p.into_inner());
    // Forget counters of idle backends so the map doesn't grow with every port ever used.
    map.retain(|p, c| *p == port || c.load(Ordering::SeqCst) > 0);
    Arc::clone(map.entry(port).or_default())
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
) -> std::io::Result<()> {
    let mut server = tokio::time::timeout(BACKEND_CONNECT_TIMEOUT, connect_backend(backend.port))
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

/// The app on 127.0.0.1, or on [::1] when it listens only on the IPv6 loopback
/// (e.g. Node 17+ bound to "localhost"). Returns the IPv4 error if both fail.
async fn connect_backend(port: u16) -> std::io::Result<TcpStream> {
    match TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port))).await {
        Ok(stream) => Ok(stream),
        Err(v4_error) => TcpStream::connect(SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)))
            .await
            .map_err(|_| v4_error),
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

        let backend = existing.current_backend_port();
        let connections = Arc::clone(&existing.connections);
        if existing.public_port == public_port {
            // Same port, new protocol: the old listener must be gone before the port can be bound again.
            existing.close().await;
        }
        // A different port is bound before the old listener closes, so a failed bind leaves the project as it was.
        let replacement = ProjectProxy::start_with(public_port, proxy_protocol, &self.settings, backend, connections).await;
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

    pub fn active_connections(&self, project_name: &str, port: u16) -> usize {
        self.get(project_name).map(|p| p.active_connections(port)).unwrap_or(0)
    }

    /// Waits until no client connection uses `port` any more, or `timeout` passes. Returns true when drained.
    pub async fn wait_drained(&self, project_name: &str, port: u16, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.active_connections(project_name, port) == 0 {
                return true;
            }
            if Instant::now() >= deadline {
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
    fn proxy_header_formats() {
        let s: SocketAddr = "203.0.113.7:51234".parse().unwrap();
        let d: SocketAddr = "10.0.0.2:443".parse().unwrap();
        assert_eq!(proxy_v1_header(s, d), "PROXY TCP4 203.0.113.7 10.0.0.2 51234 443\r\n");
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
        let manager = ProxyManager::new(ProxySettings { bind_host: "127.0.0.1".into(), idle_timeout: Duration::from_secs(30) });
        manager.ensure_proxy("app", public_port, false).await.unwrap();
        manager.swap_target("app", Some(backend_port)).await;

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
        let manager = ProxyManager::new(ProxySettings { bind_host: "127.0.0.1".into(), idle_timeout: Duration::from_millis(500) });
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
        let manager = ProxyManager::new(ProxySettings { bind_host: "127.0.0.1".into(), idle_timeout: Duration::from_secs(30) });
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
        let manager = ProxyManager::new(ProxySettings { bind_host: "127.0.0.1".into(), idle_timeout: Duration::from_secs(30) });
        manager.ensure_proxy("v6", public_port, false).await.unwrap();
        manager.swap_target("v6", Some(backend_port)).await;
        let _client = round_trip(public_port).await;
        manager.remove_proxy("v6").await;
    }

    #[tokio::test]
    async fn removed_proxy_releases_the_port_immediately() {
        let port = free_port().await;
        let manager = ProxyManager::new(ProxySettings { bind_host: "127.0.0.1".into(), idle_timeout: Duration::from_secs(30) });
        manager.ensure_proxy("app", port, false).await.unwrap();
        manager.remove_proxy("app").await;
        assert!(!manager.has_proxy("app"));
        // Rebinding right away must work (stop + start of a project).
        manager.ensure_proxy("app", port, false).await.unwrap();
        manager.remove_proxy("app").await;
    }
}
