use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::time::sleep;
use tracing::{debug, warn};

use crate::config::HealthCheckType;

/// Waits until an internal port responds to health check or timeout expires.
/// Returns (is_healthy, last_latency_ms).
pub async fn wait_for_health(
    port: u16,
    check_type: &HealthCheckType,
    path: &str,
    timeout_secs: u64,
) -> (bool, Option<f64>) {
    if *check_type == HealthCheckType::None {
        return (true, Some(0.1));
    }

    let start = Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let mut poll_interval = Duration::from_millis(300);

    let clean_path = if path.starts_with('/') { path } else { "/" };

    while start.elapsed() < timeout {
        let (ok, latency) = probe_endpoint(port, check_type, clean_path).await;
        if ok {
            debug!("Health check succeeded on port {} (latency: {:?})", port, latency);
            return (true, latency);
        }

        sleep(poll_interval).await;
        // Jittered backoff: 300ms -> 450ms -> 675ms -> ... max 1500ms
        poll_interval = (poll_interval * 3 / 2).min(Duration::from_millis(1500));
    }

    warn!("Health check timed out after {}s on port {}", timeout_secs, port);
    (false, None)
}

/// Actively probes the endpoint once and returns (is_healthy, latency_ms).
pub async fn probe_endpoint(
    port: u16,
    check_type: &HealthCheckType,
    path: &str,
) -> (bool, Option<f64>) {
    let t0 = Instant::now();
    match check_type {
        HealthCheckType::None => (true, Some(0.1)),
        HealthCheckType::Tcp => {
            let addr: SocketAddr = match format!("127.0.0.1:{}", port).parse() {
                Ok(a) => a,
                Err(_) => return (false, None),
            };
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(800), TcpStream::connect(addr)).await {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                (true, Some((ms * 10.0).round() / 10.0))
            } else {
                (false, None)
            }
        }
        HealthCheckType::Http => {
            if probe_http(port, path).await {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                (true, Some((ms * 10.0).round() / 10.0))
            } else {
                (false, None)
            }
        }
        HealthCheckType::Https => {
            // For HTTPS backends listening internally with TLS, probe TCP connectivity
            let addr: SocketAddr = match format!("127.0.0.1:{}", port).parse() {
                Ok(a) => a,
                Err(_) => return (false, None),
            };
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(800), TcpStream::connect(addr)).await {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                (true, Some((ms * 10.0).round() / 10.0))
            } else {
                (false, None)
            }
        }
    }
}

async fn probe_http(port: u16, path: &str) -> bool {
    let addr: SocketAddr = match format!("127.0.0.1:{}", port).parse() {
        Ok(a) => a,
        Err(_) => return false,
    };

    let mut stream = match tokio::time::timeout(Duration::from_millis(800), TcpStream::connect(addr)).await {
        Ok(Ok(s)) => s,
        _ => return false,
    };

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let request = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUser-Agent: PYN-HealthCheck/1.0\r\nConnection: close\r\n\r\n",
        path, port
    );

    if stream.write_all(request.as_bytes()).await.is_err() {
        return false;
    }

    let mut buffer = [0u8; 512];
    let n = match stream.read(&mut buffer).await {
        Ok(n) if n > 0 => n,
        _ => return false,
    };

    let response = String::from_utf8_lossy(&buffer[..n]);
    if let Some(status_line) = response.lines().next() {
        let parts: Vec<&str> = status_line.split_whitespace().collect();
        if parts.len() >= 2 {
            if let Ok(code) = parts[1].parse::<u16>() {
                return (200..400).contains(&code);
            }
        }
    }

    false
}
