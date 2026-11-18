use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Concurrent connections per public port.
const MAX_CONNECTIONS: usize = 8192;
const BACKEND_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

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
}

impl ProjectProxy {
    pub async fn start(public_port: u16, proxy_protocol: bool, settings: &ProxySettings) -> Result<Self, std::io::Error> {
        let addr: SocketAddr = format!("{}:{}", settings.bind_host, public_port)
            .parse()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let listener = TcpListener::bind(addr).await?;
        info!("Proxy listening on {}", addr);

        let (target_tx, target_rx) = watch::channel(None::<Backend>);
        let cancel_token = CancellationToken::new();
        let connections: ConnectionCounts = Arc::new(Mutex::new(HashMap::new()));
        let loop_cancel = cancel_token.clone();
        let loop_connections = Arc::clone(&connections);
        let idle_timeout = settings.idle_timeout;

        tokio::spawn(async move {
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

        Ok(Self { public_port, proxy_protocol, target_tx, connections, cancel_token })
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
    let target = SocketAddr::from(([127, 0, 0, 1], backend.port));
    let mut server = tokio::time::timeout(BACKEND_CONNECT_TIMEOUT, TcpStream::connect(target))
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
    let mut buf = vec![0u8; 16 * 1024];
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

    /// Binds the project's public port if it isn't bound yet. Never changes the current backend.
    pub async fn ensure_proxy(&self, project_name: &str, public_port: u16, proxy_protocol: bool) -> Result<(), std::io::Error> {
        if let Some(existing) = self.get(project_name) {
            if existing.public_port == public_port && existing.proxy_protocol == proxy_protocol {
                return Ok(());
            }
            // The public port (or protocol) changed in the config: replace the listener.
            self.remove_proxy(project_name).await;
        }
        let proxy = Arc::new(ProjectProxy::start(public_port, proxy_protocol, &self.settings).await?);
        self.proxies.lock().unwrap_or_else(|p| p.into_inner()).insert(project_name.to_string(), proxy);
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

    pub async fn remove_proxy(&self, project_name: &str) {
        let removed = self.proxies.lock().unwrap_or_else(|p| p.into_inner()).remove(project_name);
        if let Some(proxy) = removed {
            proxy.stop();
        }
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
}
