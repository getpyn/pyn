use serde_json::Value;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::Duration;

use crate::peer::verify_daemon_peer;

/// Start of the error returned when the daemon answered with a non-200 status (it received the
/// request and refused it), as opposed to the daemon being unreachable.
const DAEMON_ERROR_PREFIX: &str = "Daemon returned error:";

/// True when an `ipc_call` error means the daemon processed the request and rejected it.
pub fn is_daemon_rejection(error: &str) -> bool {
    error.starts_with(DAEMON_ERROR_PREFIX)
}

/// The daemon's socket address. `format!("{}:{}")` would break IPv6 literals such as `::1`.
pub fn daemon_address(host: &str, port: u16) -> Result<SocketAddr, String> {
    let ip: IpAddr = host.trim().parse().map_err(|e| format!("Invalid ipc_host '{}': {}", host, e))?;
    Ok(SocketAddr::new(ip, port))
}

/// What listens on the IPC port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonProbe {
    /// The PYN daemon (verified owner).
    Daemon,
    /// Nothing accepts connections.
    NotListening,
    /// Something else holds the port, or its owner could not be verified; the message says which.
    Unverified(String),
}

/// Checks the IPC port without sending anything, so a squatter is never mistaken for the daemon.
pub fn probe_daemon(host: &str, port: u16, timeout: Duration) -> DaemonProbe {
    let addr = match daemon_address(host, port) {
        Ok(addr) => addr,
        Err(e) => return DaemonProbe::Unverified(e),
    };
    match TcpStream::connect_timeout(&addr, timeout) {
        Ok(stream) => match verify_daemon_peer(&stream) {
            Ok(()) => DaemonProbe::Daemon,
            Err(e) => DaemonProbe::Unverified(e),
        },
        Err(_) => DaemonProbe::NotListening,
    }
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
    let addr = daemon_address(host, port)?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(timeout_secs))
        .map_err(|e| format!("Failed to connect to PYN daemon on {}: {}. Is the service running?", addr, e))?;
    // The token grants full control of the daemon, and request bodies carry project env (secrets):
    // never hand either to whatever happens to hold the port.
    verify_daemon_peer(&stream)?;

    stream.set_read_timeout(Some(Duration::from_secs(timeout_secs))).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(Duration::from_secs(timeout_secs))).map_err(|e| e.to_string())?;

    let body_str = body.map(|b| b.to_string()).unwrap_or_default();
    let auth_header = token
        .map(|t| format!("X-Auth-Token: {}\r\n", t))
        .unwrap_or_default();

    let request = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        method, path, addr, auth_header, body_str.len(), body_str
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_hosts_make_valid_addresses() {
        assert_eq!(daemon_address("::1", 46800).unwrap().to_string(), "[::1]:46800");
        assert_eq!(daemon_address("127.0.0.1", 46800).unwrap().to_string(), "127.0.0.1:46800");
        assert!(daemon_address("localhost", 46800).is_err());
    }

    #[test]
    fn a_closed_port_is_not_listening() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert_eq!(probe_daemon("127.0.0.1", port, Duration::from_millis(300)), DaemonProbe::NotListening);
    }

    #[test]
    fn a_listener_of_our_own_user_is_accepted() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // This process owns the listener, so it passes the same-user rule on Windows and Linux.
        assert_eq!(probe_daemon("127.0.0.1", port, Duration::from_secs(2)), DaemonProbe::Daemon);
    }
}
