use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::time::sleep;
use tracing::{debug, warn};

use crate::config::HealthCheckType;

pub async fn wait_for_health(
    port: u16,
    check_type: &HealthCheckType,
    path: &str,
    timeout_secs: u64,
) -> bool {
    if *check_type == HealthCheckType::None {
        return true;
    }

    let start = Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let poll_interval = Duration::from_millis(300);

    let clean_path = if path.starts_with('/') { path } else { "/" };

    while start.elapsed() < timeout {
        match check_type {
            HealthCheckType::Tcp => {
                let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();
                if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(500), TcpStream::connect(addr)).await {
                    debug!("TCP health check succeeded on port {}", port);
                    return true;
                }
            }
            HealthCheckType::Http => {
                let url = format!("http://127.0.0.1:{}{}", port, clean_path);
                // Simple async HTTP probe using raw TCP / HTTP 1.1 request
                if probe_http(port, clean_path).await {
                    debug!("HTTP health check succeeded for {}", url);
                    return true;
                }
            }
            HealthCheckType::Https | HealthCheckType::None => {
                return true;
            }
        }
        sleep(poll_interval).await;
    }

    warn!("Health check timed out after {}s on port {}", timeout_secs, port);
    false
}

async fn probe_http(port: u16, path: &str) -> bool {
    let addr: SocketAddr = match format!("127.0.0.1:{}", port).parse() {
        Ok(a) => a,
        Err(_) => return false,
    };

    let mut stream = match tokio::time::timeout(Duration::from_millis(500), TcpStream::connect(addr)).await {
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
