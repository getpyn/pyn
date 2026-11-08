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
    let mut buffer = [0u8; 4096];
    let n = match stream.read(&mut buffer).await {
        Ok(n) if n > 0 => n,
        _ => return,
    };

    let request_str = String::from_utf8_lossy(&buffer[..n]);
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
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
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

    // Body parsing
    let body_str = request_str.split("\r\n\r\n").nth(1).unwrap_or("");
    let body_json: serde_json::Value = serde_json::from_str(body_str).unwrap_or(serde_json::Value::Null);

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
