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
        if buffer.len() > 10 * 1024 * 1024 { // 10 MB safety ceiling
            return;
        }
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos);
            let header_str = String::from_utf8_lossy(&buffer[..pos]);
            for line in header_str.lines() {
                if let Some(val) = line.strip_prefix("Content-Length:") {
                    content_length = val.trim().parse::<usize>().unwrap_or(0);
                    break;
                }
            }
        }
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

    // Auth check
    let mut authed = false;
    for line in lines {
        if let Some(token_val) = line.strip_prefix("X-Auth-Token:") {
            if token_val.trim() == auth_token {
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
            let project = body_json["project"].as_str().unwrap_or("");
            match supervisor.start_project(project).await {
                Ok(_) => send_response(&mut stream, 200, "OK", json!({"status": "started", "project": project})).await,
                Err(e) => send_response(&mut stream, 500, "Internal Server Error", json!({"error": e})).await,
            }
        }
        ("POST", "/stop") => {
            let project = body_json["project"].as_str().unwrap_or("");
            match supervisor.stop_project(project).await {
                Ok(_) => send_response(&mut stream, 200, "OK", json!({"status": "stopped", "project": project})).await,
                Err(e) => send_response(&mut stream, 500, "Internal Server Error", json!({"error": e})).await,
            }
        }
        ("POST", "/restart") => {
            let project = body_json["project"].as_str().unwrap_or("");
            let force = body_json["force"].as_bool().unwrap_or(false);
            let image = body_json["image"].as_str();

            match supervisor.restart_project(project, force, image).await {
                Ok(_) => send_response(&mut stream, 200, "OK", json!({"status": "restarted", "project": project})).await,
                Err(e) => send_response(&mut stream, 500, "Internal Server Error", json!({"error": e})).await,
            }
        }
        ("POST", "/deploy") => {
            let image = match body_json["image"].as_str() {
                Some(img) => img.to_string(),
                None => {
                    send_response(&mut stream, 400, "Bad Request", json!({"error": "image is required"})).await;
                    return;
                }
            };
            let project = body_json["project"].as_str().unwrap_or("").trim().to_string();
            if project.is_empty() {
                send_response(&mut stream, 400, "Bad Request", json!({"error": "project name is required"})).await;
                return;
            }

            let port = body_json["port"].as_u64().unwrap_or(3000) as u16;
            let health_check = body_json["health_check"].as_str().unwrap_or("/").to_string();
            let container_port = body_json["container_port"].as_u64().map(|p| p as u16);

            // Auto-register if not already known to the supervisor
            let status_list = supervisor.get_status_list().await;
            let is_known = status_list.iter().any(|p| p.name == project);
            if !is_known {
                let cfg = pyn_core::ProjectConfig {
                    name: project.clone(),
                    image: Some(image.clone()),
                    port: Some(port),
                    container_port,
                    health_check: health_check.clone(),
                    health_check_type: pyn_core::HealthCheckType::Http,
                    runtime: Some("docker".to_string()),
                    graceful_restart: true,
                    restart_on_crash: true,
                    startup_timeout: 120,
                    ..Default::default()
                };
                if let Err(e) = supervisor.add_project(cfg).await {
                    send_response(&mut stream, 500, "Internal Server Error", json!({"error": e})).await;
                    return;
                }
            }

            // Start if not running, otherwise zero-downtime swap
            let status_list = supervisor.get_status_list().await;
            let is_running = status_list.iter().any(|p| p.name == project && p.status == "RUNNING");

            let result = if is_running {
                supervisor.restart_project(&project, false, Some(&image)).await
            } else {
                supervisor.start_project(&project).await
            };

            match result {
                Ok(_) => send_response(&mut stream, 200, "OK", json!({"status": "deployed", "project": project, "image": image})).await,
                Err(e) => send_response(&mut stream, 500, "Internal Server Error", json!({"error": e})).await,
            }
        }
        ("POST", "/add_project") => {
            match serde_json::from_value::<pyn_core::ProjectConfig>(body_json.clone()) {
                Ok(cfg) => {
                    let name = cfg.name.clone();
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
            if project.is_empty() {
                send_response(&mut stream, 400, "Bad Request", json!({"error": "Project name is required"})).await;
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
