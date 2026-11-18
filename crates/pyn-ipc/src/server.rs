use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tracing::{info, warn};

use pyn_process::Supervisor;

/// Headers larger than this are rejected before authentication.
const MAX_HEADER_SIZE: usize = 16 * 1024;
const MAX_IPC_BODY_SIZE: usize = 1024 * 1024;
/// A client must send its headers / body within these limits (protects against idle or slow clients).
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// Concurrent IPC connections; more wait in the accept queue.
const MAX_CONNECTIONS: usize = 64;

pub struct IpcServer {
    listener: TcpListener,
    auth_token: Arc<String>,
    supervisor: Arc<Supervisor>,
}

impl IpcServer {
    /// Binds the IPC port. Fails when another daemon already owns it, before anything is started.
    pub async fn bind(host: &str, port: u16, auth_token: String, supervisor: Arc<Supervisor>) -> Result<Self, std::io::Error> {
        let addr: SocketAddr = format!("{}:{}", host, port)
            .parse()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let listener = TcpListener::bind(addr).await?;
        info!("IPC server listening on http://{}", addr);
        Ok(Self { listener, auth_token: Arc::new(auth_token), supervisor })
    }

    pub async fn run(&self) -> Result<(), std::io::Error> {
        let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let mut error_backoff = Duration::from_millis(50);
        loop {
            let permit = Arc::clone(&limit).acquire_owned().await.expect("semaphore is never closed");
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    error_backoff = Duration::from_millis(50);
                    let supervisor = Arc::clone(&self.supervisor);
                    let token = Arc::clone(&self.auth_token);
                    tokio::spawn(async move {
                        let _permit = permit;
                        handle_ipc_client(stream, supervisor, token).await;
                    });
                }
                Err(e) => {
                    warn!("IPC accept error: {} (retrying in {:?})", e, error_backoff);
                    tokio::time::sleep(error_backoff).await;
                    error_backoff = (error_backoff * 2).min(Duration::from_secs(1));
                }
            }
        }
    }
}

const MAX_IPC_BODY_SIZE: usize = 10 * 1024 * 1024; // 10 MB limit

fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let res = a
        .as_bytes()
        .iter()
        .zip(b.as_bytes())
        .fold(0, |acc, (x, y)| acc | (x ^ y));
    res == 0
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let res = a
        .as_bytes()
        .iter()
        .zip(b.as_bytes())
        .fold(0, |acc, (x, y)| acc | (x ^ y));
    res == 0
}

struct Request {
    method: String,
    path: String,
    authed: bool,
    content_length: usize,
    /// Body bytes that arrived together with the headers.
    body_prefix: Vec<u8>,
}

async fn read_head(stream: &mut TcpStream, auth_token: &str) -> Result<Request, (u16, &'static str, String)> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buffer.len() > MAX_HEADER_SIZE {
            return Err((431, "Request Header Fields Too Large", "Headers too large".to_string()));
        }
        match stream.read(&mut chunk).await {
            Ok(n) if n > 0 => buffer.extend_from_slice(&chunk[..n]),
            _ => return Err((400, "Bad Request", "Connection closed before headers ended".to_string())),
        }
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.lines();
    let mut parts = lines.next().unwrap_or("").split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return Err((400, "Bad Request", "Malformed request line".to_string()));
    };

    let mut authed = false;
    let mut content_length = 0usize;
    for line in lines {
        let Some((key, value)) = line.split_once(':') else { continue };
        let (key, value) = (key.trim(), value.trim());
        if key.eq_ignore_ascii_case("X-Auth-Token") && !auth_token.is_empty() && constant_time_eq(value, auth_token) {
            authed = true;
        } else if key.eq_ignore_ascii_case("Content-Length") {
            content_length = value.parse().map_err(|_| (400, "Bad Request", "Invalid Content-Length".to_string()))?;
        }
    }

    Ok(Request {
        method: method.to_string(),
        path: path.to_string(),
        authed,
        content_length,
        body_prefix: buffer[header_end + 4..].to_vec(),
    })
}

async fn read_body(stream: &mut TcpStream, request: &Request) -> Result<Vec<u8>, String> {
    let mut body = request.body_prefix.clone();
    body.truncate(request.content_length);
    let mut chunk = [0u8; 8192];
    while body.len() < request.content_length {
        let want = (request.content_length - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..want]).await {
            Ok(n) if n > 0 => body.extend_from_slice(&chunk[..n]),
            _ => return Err("Connection closed before the body was complete".to_string()),
        }
    }
    Ok(body)
}

async fn handle_ipc_client(mut stream: TcpStream, supervisor: Arc<Supervisor>, auth_token: Arc<String>) {
    let request = match tokio::time::timeout(HEADER_TIMEOUT, read_head(&mut stream, &auth_token)).await {
        Ok(Ok(request)) => request,
        Ok(Err((code, status, message))) => {
            send_response(&mut stream, code, status, json!({"error": message})).await;
            return;
        }
        Err(_) => return, // idle client: just drop it
    };

    // Authenticate before reading (and buffering) any body.
    if !request.authed {
        send_response(&mut stream, 401, "Unauthorized", json!({"error": "Invalid auth token"})).await;
        return;
    }
    if request.content_length > MAX_IPC_BODY_SIZE {
        let message = format!("Payload of {} bytes exceeds the {} byte limit", request.content_length, MAX_IPC_BODY_SIZE);
        send_response(&mut stream, 413, "Payload Too Large", json!({"error": message})).await;
        return;
    }
    let body = match tokio::time::timeout(BODY_TIMEOUT, read_body(&mut stream, &request)).await {
        Ok(Ok(body)) => body,
        Ok(Err(message)) => {
            send_response(&mut stream, 400, "Bad Request", json!({"error": message})).await;
            return;
        }
        Err(_) => {
            send_response(&mut stream, 408, "Request Timeout", json!({"error": "Body not received in time"})).await;
            return;
        }
    };
    let body_json: serde_json::Value = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    let (method, path) = (request.method.as_str(), request.path.as_str());

    match (method, path) {
        ("GET", "/status") => {
            let projects = supervisor.get_status_list().await;
            send_response(&mut stream, 200, "OK", json!({
                "status": "ok",
                "daemon": "running",
                "projects": projects,
            })).await;
        }
        ("POST", "/start") => {
            let project = body_json["project"].as_str().unwrap_or("").trim();
            if !pyn_core::is_valid_project_name(project) {
                send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", project)})).await;
                return;
            }
            let project = body_json["project"].as_str().unwrap_or("").trim();
            if !pyn_core::is_valid_project_name(project) {
                send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", project)})).await;
                return;
            }
            match supervisor.start_project(project).await {
                Ok(_) => send_response(&mut stream, 200, "OK", json!({"status": "started", "project": project})).await,
                Err(e) => send_response(&mut stream, 500, "Internal Server Error", json!({"error": e})).await,
            }
        }
        ("POST", "/stop") => {
            let project = body_json["project"].as_str().unwrap_or("").trim();
            if !pyn_core::is_valid_project_name(project) {
                send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", project)})).await;
                return;
            }
            let project = body_json["project"].as_str().unwrap_or("").trim();
            if !pyn_core::is_valid_project_name(project) {
                send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", project)})).await;
                return;
            }
            match supervisor.stop_project(project).await {
                Ok(_) => send_response(&mut stream, 200, "OK", json!({"status": "stopped", "project": project})).await,
                Err(e) => send_response(&mut stream, 500, "Internal Server Error", json!({"error": e})).await,
            }
        }
        ("POST", "/restart") => {
            let project = body_json["project"].as_str().unwrap_or("").trim();
            if !pyn_core::is_valid_project_name(project) {
                send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", project)})).await;
                return;
            }
            let project = body_json["project"].as_str().unwrap_or("").trim();
            if !pyn_core::is_valid_project_name(project) {
                send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", project)})).await;
                return;
            }
            let force = body_json["force"].as_bool().unwrap_or(false);
            let image = body_json["image"].as_str();

            match supervisor.restart_project(project, force, image).await {
                Ok(_) => {
                    if let Some(new_img) = image {
                        let save_path = pyn_core::get_pyn_projects_dir().join(format!("{}.yaml", project));
                        if save_path.exists() {
                            if let Ok(mut cfg) = pyn_core::load_single_project_file(&save_path) {
                                cfg.image = Some(new_img.to_string());
                                if let Ok(yaml) = serde_yaml::to_string(&cfg) {
                                    let _ = tokio::fs::write(&save_path, yaml).await;
                                }
                            }
                        }
                    }
                    send_response(&mut stream, 200, "OK", json!({"status": "restarted", "project": project})).await
                }
                Err(e) => send_response(&mut stream, 500, "Internal Server Error", json!({"error": e})).await,
            }
        }
        ("POST", "/info") => {
            let project = body_json["project"].as_str().unwrap_or("").trim();
            if !pyn_core::is_valid_project_name(project) {
                send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", project)})).await;
                return;
            }
            let project = body_json["project"].as_str().unwrap_or("").trim();
            if !pyn_core::is_valid_project_name(project) {
                send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", project)})).await;
                return;
            }
            if let Some(mut info) = supervisor.get_project_info(project).await {
                let reg = pyn_core::RegistryManager::new(None);
                let cfg_path = reg.list().get(project).cloned().or_else(|| {
                    let p = pyn_core::get_pyn_projects_dir().join(format!("{}.yaml", project));
                    if p.exists() { Some(p) } else { None }
                });
                info.config_path = cfg_path.map(|p| p.to_string_lossy().to_string());
                send_response(&mut stream, 200, "OK", json!(info)).await
            } else {
                send_response(&mut stream, 404, "Not Found", json!({"error": format!("Project '{}' not found", project)})).await
            }
        }
        ("POST", "/add_project") => {
            match serde_json::from_value::<pyn_core::ProjectConfig>(body_json.clone()) {
                Ok(cfg) => {
                    let name = cfg.name.clone();
                    if let Err(e) = cfg.validate() {
                        send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid config for '{}': {}", name, e)})).await;
                        return;
                    }
                    match supervisor.add_project(cfg).await {
                        Ok(_) => send_response(&mut stream, 200, "OK", json!({"status": "added", "project": name})).await,
                        Err(e) => send_response(&mut stream, 400, "Bad Request", json!({"error": e})).await,
                    }
                }
                Err(e) => send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid config: {}", e)})).await,
            }
        }
        ("POST", "/link") => {
            let path_str = body_json["path"].as_str().unwrap_or("");
            let path = std::path::Path::new(path_str);
            match pyn_core::load_single_project_file(path) {
                Ok(cfg) => {
                    let name = cfg.name.clone();
                    if !pyn_core::is_valid_project_name(&name) {
                        send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", name)})).await;
                        return;
                    }
                    if !pyn_core::is_valid_project_name(&name) {
                        send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", name)})).await;
                        return;
                    }
                    let reg = pyn_core::RegistryManager::new(None);
                    let _ = reg.register(&name, path);
                    match supervisor.add_project(cfg).await {
                        Ok(_) => send_response(&mut stream, 200, "OK", json!({"status": "linked", "project": name})).await,
                        Err(e) => send_response(&mut stream, 500, "Internal Server Error", json!({"error": e})).await,
                    }
                }
                Err(e) => send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Failed to read project config: {}", e)})).await,
            }
        }
        ("POST", "/unlink") => {
            let project = body_json["project"].as_str().unwrap_or("").trim();
            if !pyn_core::is_valid_project_name(project) {
                send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", project)})).await;
            if !pyn_core::is_valid_project_name(project) {
                send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", project)})).await;
                return;
            }
            let reg = pyn_core::RegistryManager::new(None);
            let reg_removed = reg.unregister(project).unwrap_or(None).is_some();
            let sup_result = supervisor.remove_project(project).await;

            if !reg_removed && sup_result.is_err() {
                send_response(&mut stream, 404, "Not Found", json!({"error": format!("Project '{}' not found", project)})).await;
            } else {
                send_response(&mut stream, 200, "OK", json!({"status": "unlinked", "project": project})).await;
            }
        }
        _ => {
            send_response(&mut stream, 404, "Not Found", json!({"error": "Endpoint not found"})).await;
        }
    }
}

async fn send_response(stream: &mut TcpStream, code: u16, status: &str, body: serde_json::Value) {
    let body_str = body.to_string();
    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        code, status, body_str.len(), body_str
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq("abcdef123456", "abcdef123456"));
        assert!(!constant_time_eq("abcdef123456", "abcdef123457"));
        assert!(!constant_time_eq("abcdef123456", "abcdef"));
        assert!(!constant_time_eq("", "abcdef"));
        assert!(constant_time_eq("", ""));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq("abcdef123456", "abcdef123456"));
        assert!(!constant_time_eq("abcdef123456", "abcdef123457"));
        assert!(!constant_time_eq("abcdef123456", "abcdef"));
        assert!(!constant_time_eq("", "abcdef"));
        assert!(constant_time_eq("", ""));
    }
}
