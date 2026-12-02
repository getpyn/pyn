use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tracing::{debug, warn};

use crate::config::HealthCheckType;

/// One probe (connect + request + status line) never takes longer than this, so a hung app
/// can't stall a health wait or the liveness loop.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(800);
/// The status line is in the first bytes; we never read more than this.
const MAX_STATUS_BYTES: usize = 1024;

/// What to probe on an instance.
#[derive(Debug, Clone)]
pub struct HealthTarget<'a> {
    pub port: u16,
    pub check_type: &'a HealthCheckType,
    pub path: &'a str,
    /// `Host` header for HTTP probes (e.g. a name in Django's ALLOWED_HOSTS). Default `127.0.0.1:<port>`.
    pub host_header: Option<&'a str>,
}

/// Polls until the target is healthy or `timeout_secs` elapse. Returns (is_healthy, last_latency_ms).
/// Callers that own a process should race this against the process exiting, so a crashed
/// candidate fails fast instead of after the full timeout.
pub async fn wait_for_health(target: &HealthTarget<'_>, timeout_secs: u64) -> (bool, Option<f64>) {
    if *target.check_type == HealthCheckType::None {
        return (true, None);
    }

    // Clamped so a config that skipped validation can't overflow `Instant + Duration` (a panic).
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.min(crate::config::MAX_TIMEOUT_SECS));
    let mut poll_interval = Duration::from_millis(300);

    while Instant::now() < deadline {
        let (ok, latency) = probe_endpoint(target).await;
        if ok {
            debug!("Health check succeeded on port {} (latency: {:?})", target.port, latency);
            return (true, latency);
        }
        sleep(poll_interval.min(deadline.saturating_duration_since(Instant::now()))).await;
        poll_interval = (poll_interval * 3 / 2).min(Duration::from_millis(1500));
    }

    warn!("Health check timed out after {}s on port {}", timeout_secs, target.port);
    (false, None)
}

/// Probes the endpoint once and returns (is_healthy, latency_ms). Bounded by `PROBE_TIMEOUT`.
pub async fn probe_endpoint(target: &HealthTarget<'_>) -> (bool, Option<f64>) {
    let started = Instant::now();
    let ok = match target.check_type {
        HealthCheckType::None => return (true, None),
        // `https` only verifies that the port accepts TCP connections (no TLS handshake).
        HealthCheckType::Tcp | HealthCheckType::Https => probe_tcp(target.port).await,
        HealthCheckType::Http => matches!(timeout(PROBE_TIMEOUT, probe_http(target)).await, Ok(true)),
    };
    if ok {
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        (true, Some((ms * 10.0).round() / 10.0))
    } else {
        (false, None)
    }
}

/// Connects to the app on 127.0.0.1, falling back to [::1]: runtimes that listen on "localhost"
/// (e.g. Node 17+) may bind only the IPv6 loopback. Each attempt is bounded by `CONNECT_TIMEOUT`.
pub async fn connect_loopback(port: u16) -> Option<TcpStream> {
    for addr in [SocketAddr::from(([127, 0, 0, 1], port)), SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port))] {
        if let Ok(Ok(stream)) = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            return Some(stream);
        }
    }
    None
}

async fn probe_tcp(port: u16) -> bool {
    connect_loopback(port).await.is_some()
}

async fn probe_http(target: &HealthTarget<'_>) -> bool {
    let Some(mut stream) = connect_loopback(target.port).await else { return false };

    // Validation rejects these values too; checked again because they go straight into the request text.
    let unsafe_text = |text: &str| text.chars().any(|c| c.is_control() || c == ' ');
    let path = if target.path.starts_with('/') && !unsafe_text(target.path) { target.path } else { "/" };
    let default_host = format!("127.0.0.1:{}", target.port);
    let host = target.host_header.filter(|h| !unsafe_text(h)).unwrap_or(&default_host);
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: PYN-HealthCheck/1.0\r\nConnection: close\r\n\r\n",
        path, host
    );
    if stream.write_all(request.as_bytes()).await.is_err() {
        return false;
    }

    // Read until the status line is complete (it may arrive split across packets).
    let mut buffer = Vec::with_capacity(256);
    let mut chunk = [0u8; 256];
    while !buffer.contains(&b'\n') && buffer.len() < MAX_STATUS_BYTES {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
    status_is_healthy(&buffer)
}

/// 2xx and 3xx count as healthy.
fn status_is_healthy(response: &[u8]) -> bool {
    let text = String::from_utf8_lossy(response);
    let Some(line) = text.lines().next() else { return false };
    let mut parts = line.split_whitespace();
    let is_http = parts.next().is_some_and(|v| v.starts_with("HTTP/"));
    let code = parts.next().and_then(|c| c.parse::<u16>().ok());
    is_http && code.is_some_and(|c| (200..400).contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parses_status_lines() {
        assert!(status_is_healthy(b"HTTP/1.1 200 OK\r\n"));
        assert!(status_is_healthy(b"HTTP/1.0 301 Moved\r\n"));
        assert!(!status_is_healthy(b"HTTP/1.1 404 Not Found\r\n"));
        assert!(!status_is_healthy(b"HTTP/1.1 500 Error\r\n"));
        assert!(!status_is_healthy(b"garbage 200\r\n"));
        assert!(!status_is_healthy(b""));
    }

    #[tokio::test]
    async fn hung_server_does_not_hang_the_probe() {
        // Accepts the connection but never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            sleep(Duration::from_secs(60)).await;
        });

        let target = HealthTarget { port, check_type: &HealthCheckType::Http, path: "/", host_header: None };
        let started = Instant::now();
        let (ok, _) = probe_endpoint(&target).await;
        assert!(!ok);
        assert!(started.elapsed() < PROBE_TIMEOUT + Duration::from_secs(1));
    }

    #[tokio::test]
    async fn app_listening_only_on_ipv6_loopback_is_healthy() {
        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            return; // host without IPv6
        };
        let port = listener.local_addr().unwrap().port();
        let _server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                // Read the request first: closing with unread data sends a reset that can discard the reply.
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
            }
        });
        let tcp = HealthTarget { port, check_type: &HealthCheckType::Tcp, path: "/", host_header: None };
        assert!(probe_endpoint(&tcp).await.0);
        let http = HealthTarget { port, check_type: &HealthCheckType::Http, path: "/", host_header: None };
        assert!(probe_endpoint(&http).await.0);
    }

    #[tokio::test]
    async fn sends_custom_host_header() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let n = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            request
        });

        let target = HealthTarget { port, check_type: &HealthCheckType::Http, path: "/healthz", host_header: Some("erp.local") };
        assert!(probe_endpoint(&target).await.0);
        let request = server.await.unwrap();
        assert!(request.starts_with("GET /healthz HTTP/1.1"));
        assert!(request.contains("Host: erp.local"));
    }
}
