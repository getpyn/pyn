use std::fs;
use std::io::{ErrorKind, Write};
use tracing::info;

use crate::path::get_default_auth_token_path;

/// Reads the IPC token, creating it on first use.
///
/// The token is only (re)generated when the file does not exist: a token we cannot *read*
/// (e.g. a non-admin CLI against a system install) is an access error, never a reason to overwrite it.
pub fn get_or_create_auth_token() -> std::io::Result<String> {
    let token_path = get_default_auth_token_path();
    match fs::read_to_string(&token_path) {
        Ok(token) if !token.trim().is_empty() => return Ok(token.trim().to_string()),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            return Err(std::io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "Cannot read the PYN auth token at {:?}. Run this command as Administrator (Windows) or with sudo (Linux).",
                    token_path
                ),
            ));
        }
        Err(e) => return Err(e),
    }

    if let Some(parent) = token_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let token = generate_random_token();
    // Write to a private temp file and rename, so the token is never readable by others, even briefly.
    let tmp_path = token_path.with_extension("tmp");
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&tmp_path, &token_path)?;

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
