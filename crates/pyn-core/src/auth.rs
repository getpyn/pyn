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

    // Generate cryptographically secure 32-byte hex token (64 hex chars)
    let token = generate_random_token();
    fs::write(&token_path, &token)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = fs::metadata(&token_path) {
            let mut perms = metadata.permissions();
            perms.set_mode(0o600);
            let _ = fs::set_permissions(&token_path, perms);
        }
    }

    info!("Generated new IPC auth token at {:?}", token_path);
    Ok(token)
}

fn generate_random_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_random_token_entropy_and_length() {
        let t1 = generate_random_token();
        let t2 = generate_random_token();
        assert_eq!(t1.len(), 64);
        assert_eq!(t2.len(), 64);
        assert_ne!(t1, t2, "Consecutive tokens must be cryptographically distinct");
        assert!(t1.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
