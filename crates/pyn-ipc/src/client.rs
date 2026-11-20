use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// Start of the error returned when the daemon answered with a non-200 status (it received the
/// request and refused it), as opposed to the daemon being unreachable.
const DAEMON_ERROR_PREFIX: &str = "Daemon returned error:";

/// True when an `ipc_call` error means the daemon processed the request and rejected it.
pub fn is_daemon_rejection(error: &str) -> bool {
    error.starts_with(DAEMON_ERROR_PREFIX)
}

pub fn ipc_call(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
    timeout_secs: u64,
) -> Result<Value, String> {
    let addr = format!("{}:{}", host, port);
    let mut stream = TcpStream::connect_timeout(
        &addr.parse().map_err(|e| format!("Invalid address {}: {}", addr, e))?,
        Duration::from_secs(timeout_secs),
    ).map_err(|e| format!("Failed to connect to PYN daemon on {}: {}. Is the service running?", addr, e))?;

    stream.set_read_timeout(Some(Duration::from_secs(timeout_secs))).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(Duration::from_secs(timeout_secs))).map_err(|e| e.to_string())?;

    let body_str = body.map(|b| b.to_string()).unwrap_or_default();
    let auth_header = token
        .map(|t| format!("X-Auth-Token: {}\r\n", t))
        .unwrap_or_default();

    let request = format!(
        "{} {} HTTP/1.1\r\nHost: {}:{}\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        method, path, host, port, auth_header, body_str.len(), body_str
    );

    stream.write_all(request.as_bytes()).map_err(|e| format!("Failed to send request: {}", e))?;

    let mut response_bytes = Vec::new();
    stream.read_to_end(&mut response_bytes).map_err(|e| format!("Failed to read response: {}", e))?;

    let response_str = String::from_utf8_lossy(&response_bytes);
    if let Some((headers, body)) = response_str.split_once("\r\n\r\n") {
        let status_line = headers.lines().next().unwrap_or("");
        if !status_line.contains("200 OK") {
            return Err(format!("{} {}\n{}", DAEMON_ERROR_PREFIX, status_line, body));
        }

        serde_json::from_str(body).map_err(|e| format!("Invalid JSON response from daemon: {}", e))
    } else {
        Err("Malformed HTTP response from daemon".to_string())
    }
}
