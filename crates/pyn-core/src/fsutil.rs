use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Replaces `path` with `data` so that after a crash or power loss the file is either the old or the new
/// version, never truncated: unique temp file → fsync → rename → fsync of the folder (Unix).
/// Blocking: call from `spawn_blocking` in async code.
pub fn write_durably(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp_path = temp_path_for(path);
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        // A fresh name every time, never through a planted symlink: the daemon runs as root.
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(nix::libc::O_NOFOLLOW);
        }
        let mut file = options.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(crate::path::shared_file_mode()))?;
        }
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    written?;
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        if let Ok(dir) = std::fs::File::open(dir) {
            if let Err(e) = dir.sync_all() {
                tracing::warn!("Could not fsync {:?}: {}", path.parent(), e);
            }
        }
    }
    Ok(())
}

/// Unique per process and call, so the CLI and the daemon never write the same temp file.
fn temp_path_for(path: &Path) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{}.{}.{}.tmp", file_name, std::process::id(), nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_the_file_and_leaves_no_temp_behind() {
        let dir = std::env::temp_dir().join(format!("pyn_fsutil_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.yaml");
        std::fs::write(&path, "old: content that is longer than the new one\n").unwrap();

        write_durably(&path, b"new: 1\n").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new: 1\n");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {:?}", leftovers);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
