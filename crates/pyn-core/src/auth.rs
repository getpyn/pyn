use std::fs;
use tracing::info;

use crate::path::get_default_auth_token_path;

pub fn get_or_create_auth_token() -> std::io::Result<String> {
    let token_path = get_default_auth_token_path();
    if token_path.exists() {
        if let Ok(token) = fs::read_to_string(&token_path) {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
    }

    if let Some(parent) = token_path.parent() {
        fs::create_dir_all(parent)?;
    }

    // Generate random 32-byte hex token
    let token = generate_random_token();
    fs::write(&token_path, &token)?;
    info!("Generated new IPC auth token at {:?}", token_path);
    Ok(token)
}

fn generate_random_token() -> String {
    use std::time::SystemTime;
    let seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    
    format!("{:032x}{:032x}", seed, std::process::id())
}
