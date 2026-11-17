use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{error, info};

use pyn_process::Supervisor;

pub struct IpcServer {
    host: String,
    port: u16,
    auth_token: String,
    supervisor: Arc<Supervisor>,
}

impl IpcServer {
    pub fn new(host: String, port: u16, auth_token: String, supervisor: Arc<Supervisor>) -> Self {
        Self {
            host,
            port,
            auth_token,
            supervisor,
        }
    }

    pub async fn run(&self) -> Result<(), std::io::Error> {
        let addr: SocketAddr = format!("{}:{}", self.host, self.port)
            .parse()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

        let listener = TcpListener::bind(addr).await?;
        info!("IPC server listening on http://{}:{}", self.host, self.port);

        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let supervisor = Arc::clone(&self.supervisor);
                    let token = self.auth_token.clone();
                    tokio::spawn(async move {
                        handle_ipc_client(stream, supervisor, token).await;
                    });
                }
                Err(e) => {
                    error!("IPC accept error: {}", e);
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

async fn handle_ipc_client(
    mut stream: TcpStream,
    supervisor: Arc<Supervisor>,
    auth_token: String,
) {
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_length = 0;

    // Read until headers end
    while header_end.is_none() {
        let n = match stream.read(&mut chunk).await {
            Ok(n) if n > 0 => n,
            _ => return,
        };
        buffer.extend_from_slice(&chunk[..n]);
        if buffer.len() > MAX_IPC_BODY_SIZE {
            send_response(
                &mut stream,
                413,
                "Payload Too Large",
                json!({"error": "Headers exceed maximum allowed size"}),
            )
            .await;
            return;
        }
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos);
            let header_str = String::from_utf8_lossy(&buffer[..pos]);
            for line in header_str.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("Content-Length") {
                        content_length = v.trim().parse::<usize>().unwrap_or(0);
                        break;
                    }
                }
            }
        }
    }

    if content_length > MAX_IPC_BODY_SIZE {
        send_response(
            &mut stream,
            413,
            "Payload Too Large",
            json!({"error": format!("Payload of {} bytes exceeds 10 MB limit", content_length)}),
        )
        .await;
        return;
    }

    let header_pos = header_end.unwrap();
    let body_start = header_pos + 4;
    let required_len = body_start + content_length;

    // Read remaining body if needed
    while buffer.len() < required_len {
        let to_read = (required_len - buffer.len()).min(chunk.len());
        let n = match stream.read(&mut chunk[..to_read]).await {
            Ok(n) if n > 0 => n,
            _ => break,
        };
        buffer.extend_from_slice(&chunk[..n]);
    }

    let request_str = String::from_utf8_lossy(&buffer[..header_pos]);
    let mut lines = request_str.lines();

    let request_line = match lines.next() {
        Some(l) => l,
        None => return,
    };

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let path = parts[1];

    // Auth check using constant-time comparison
    let mut authed = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("X-Auth-Token")
                && constant_time_eq(v.trim(), &auth_token)
                && !auth_token.is_empty()
            {
                authed = true;
                break;
            }
        }
    }

    if !authed {
        send_response(&mut stream, 401, "Unauthorized", json!({"error": "Invalid auth token"})).await;
        return;
    }

    let body_slice = if buffer.len() >= body_start {
        &buffer[body_start..]
    } else {
        &[]
    };
    let body_json: serde_json::Value = serde_json::from_slice(body_slice).unwrap_or(serde_json::Value::Null);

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
                    if !pyn_core::is_valid_project_name(&name) {
                        send_response(&mut stream, 400, "Bad Request", json!({"error": format!("Invalid project name: '{}'", name)})).await;
                        return;
                    }
                    match supervisor.add_project(cfg).await {
                        Ok(_) => send_response(&mut stream, 200, "OK", json!({"status": "added", "project": name})).await,
                        Err(e) => send_response(&mut stream, 500, "Internal Server Error", json!({"error": e})).await,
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
