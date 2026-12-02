use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::info;

use crate::path::{get_default_auth_token_path, secure_token_file};

/// Reads the IPC token, creating it on first use.
///
/// The token is only (re)generated when the file does not exist: a token we cannot *read*
/// (e.g. a non-admin CLI against a system install) is an access error, never a reason to overwrite it.
pub fn get_or_create_auth_token() -> std::io::Result<String> {
    get_or_create_token_at(&get_default_auth_token_path())
}

fn get_or_create_token_at(token_path: &Path) -> std::io::Result<String> {
    let token_path = token_path.to_path_buf();
    match fs::read_to_string(&token_path) {
        Ok(token) if !token.trim().is_empty() => {
            // A token created before the operators group existed becomes readable for it (owner only).
            secure_token_file(&token_path);
            return Ok(token.trim().to_string());
        }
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
    // Written completely to a private temp file first, so the token is never readable by others (or half
    // written), even briefly. The name is unique, so concurrent creators never share a temp file.
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let tmp_path = token_path.with_extension(format!("{}.{}.tmp", std::process::id(), nanos));
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        let written = file.write_all(token.as_bytes()).and_then(|()| file.sync_all());
        if let Err(e) = written {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
    }

    // A hard link publishes the file only if none exists yet. When the daemon and a CLI/GUI both create a token
    // on first run, exactly one wins and the other adopts it; a plain rename would let the loser replace the
    // token the daemon already holds in memory, locking every client out.
    let published = fs::hard_link(&tmp_path, &token_path);
    let result = match published {
        Ok(()) => Ok(token),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => match fs::read_to_string(&token_path) {
            Ok(existing) if !existing.trim().is_empty() => Ok(existing.trim().to_string()),
            // An empty leftover from an older version: replace it.
            _ => fs::rename(&tmp_path, &token_path).map(|()| token),
        },
        // File systems without hard links: fall back to the rename.
        Err(_) => fs::rename(&tmp_path, &token_path).map(|()| token),
    };
    let _ = fs::remove_file(&tmp_path);
    let token = result?;

    secure_token_file(&token_path);
    info!("IPC auth token ready at {:?}", token_path);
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

    #[test]
    fn concurrent_creators_all_get_the_same_token() {
        let dir = std::env::temp_dir().join(format!("pyn_auth_race_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.token");
        let tokens: Vec<String> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || get_or_create_token_at(&path).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(tokens.iter().all(|t| *t == on_disk), "every creator must end up with the token on disk");
        let leftovers = fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 1, "temp files are cleaned up");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_token_file_is_replaced() {
        let dir = std::env::temp_dir().join(format!("pyn_auth_empty_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.token");
        fs::write(&path, "").unwrap();
        let token = get_or_create_token_at(&path).unwrap();
        assert_eq!(token.len(), 64);
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        let _ = fs::remove_dir_all(&dir);
    }
}
