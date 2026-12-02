use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, error};

use crate::path::{get_pyn_data_dir, simplify_path};

/// `registered.json`: project name → project file. The CLI, the GUI and the daemon are separate processes that all
/// read-modify-write it, so every change happens under an OS file lock (`registered.lock`).
pub struct RegistryManager {
    registry_file: PathBuf,
}

impl RegistryManager {
    pub fn new(custom_path: Option<PathBuf>) -> Self {
        let path = custom_path.unwrap_or_else(|| get_pyn_data_dir().join("registered.json"));
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Self { registry_file: path }
    }

    /// The lock is released when the returned file is dropped.
    fn lock(&self) -> io::Result<File> {
        let lock_path = self.registry_file.with_extension("lock");
        // A shared lock file created by another account may not be writable for us; locking only needs a handle.
        let file = match OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::PermissionDenied => File::open(&lock_path)?,
            Err(e) => return Err(e),
        };
        file.lock()?;
        Ok(file)
    }

    /// The current entries. A missing file is an empty registry; a file that can't be read or parsed is an error,
    /// so a damaged registry is never mistaken for an empty one and overwritten.
    fn read_locked(&self) -> io::Result<HashMap<String, PathBuf>> {
        let content = match fs::read_to_string(&self.registry_file) {
            Ok(content) => content,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(e) => return Err(io::Error::new(e.kind(), format!("could not read {:?}: {}", self.registry_file, e))),
        };
        if content.trim().is_empty() {
            return Ok(HashMap::new());
        }
        let map = serde_json::from_str::<HashMap<String, PathBuf>>(&content).map_err(|e| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("{:?} is damaged ({}); fix or remove it, then add the projects again", self.registry_file, e),
            )
        })?;
        // Entries written by older versions may carry the `\\?\` prefix: hand out the plain form.
        Ok(map.into_iter().map(|(name, path)| (name, simplify_path(&path))).collect())
    }

    fn write_locked(&self, map: &HashMap<String, PathBuf>) -> io::Result<()> {
        let json_data = serde_json::to_string_pretty(map)?;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let tmp_path = self.registry_file.with_extension(format!("{}.{}.tmp", std::process::id(), nanos));
        let written = (|| {
            let mut file = File::create(&tmp_path)?;
            file.write_all(json_data.as_bytes())?;
            // Without this, a power loss after the rename can leave an empty registry.
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &self.registry_file)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        written?;
        #[cfg(unix)]
        if let Some(dir) = self.registry_file.parent() {
            if let Ok(dir) = File::open(dir) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    fn canonical(path: &Path) -> PathBuf {
        simplify_path(&fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
    }

    /// Adds or replaces `name`.
    pub fn register(&self, name: &str, path: &Path) -> io::Result<()> {
        let _lock = self.lock()?;
        let mut map = self.read_locked()?;
        map.insert(name.to_string(), Self::canonical(path));
        self.write_locked(&map)?;
        debug!("Registered project '{}' at {:?}", name, path);
        Ok(())
    }

    /// Adds `name` only if no project with that name (compared without case: Windows file names ignore it) is
    /// registered. Check and insert happen under one lock, so two concurrent adds can't both win.
    pub fn register_new(&self, name: &str, path: &Path) -> io::Result<bool> {
        let _lock = self.lock()?;
        let mut map = self.read_locked()?;
        if map.keys().any(|existing| existing.eq_ignore_ascii_case(name)) {
            return Ok(false);
        }
        map.insert(name.to_string(), Self::canonical(path));
        self.write_locked(&map)?;
        debug!("Registered new project '{}' at {:?}", name, path);
        Ok(true)
    }

    pub fn unregister(&self, name: &str) -> io::Result<Option<PathBuf>> {
        let _lock = self.lock()?;
        let mut map = self.read_locked()?;
        let removed = map.remove(name);
        if removed.is_some() {
            self.write_locked(&map)?;
            debug!("Unregistered project '{}'", name);
        }
        Ok(removed)
    }

    /// Every entry; a damaged or unreadable registry is logged and reads as empty (writes still refuse it).
    pub fn list(&self) -> HashMap<String, PathBuf> {
        self.try_list().unwrap_or_else(|e| {
            error!("Project registry unavailable: {}", e);
            HashMap::new()
        })
    }

    pub fn try_list(&self) -> io::Result<HashMap<String, PathBuf>> {
        let _lock = self.lock()?;
        self.read_locked()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pyn_registry_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn register_new_refuses_names_that_differ_only_in_case() {
        let dir = temp_dir("case");
        let registry = RegistryManager::new(Some(dir.join("registered.json")));
        assert!(registry.register_new("api", &dir.join("api.yaml")).unwrap());
        assert!(!registry.register_new("API", &dir.join("API.yaml")).unwrap());
        assert!(!registry.register_new("api", &dir.join("other.yaml")).unwrap());
        assert_eq!(registry.list().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_registry_is_never_overwritten() {
        let dir = temp_dir("damaged");
        let file = dir.join("registered.json");
        fs::write(&file, "{\"web\": \"/srv/web.yaml\", trunc").unwrap();
        let registry = RegistryManager::new(Some(file.clone()));

        assert!(registry.register("api", &dir.join("api.yaml")).is_err());
        assert!(registry.register_new("api", &dir.join("api.yaml")).is_err());
        assert!(registry.unregister("web").is_err());
        assert!(registry.try_list().is_err());
        assert!(registry.list().is_empty());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{\"web\": \"/srv/web.yaml\", trunc", "left for repair");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_writers_lose_no_entries() {
        let dir = temp_dir("concurrent");
        let file = dir.join("registered.json");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let file = file.clone();
                let dir = dir.clone();
                std::thread::spawn(move || {
                    // A separate manager per thread, like separate processes.
                    let registry = RegistryManager::new(Some(file));
                    for j in 0..5 {
                        let name = format!("p{}_{}", i, j);
                        registry.register(&name, &dir.join(format!("{}.yaml", name))).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(RegistryManager::new(Some(file)).list().len(), 40);
        let leftovers = fs::read_dir(&dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).count();
        assert_eq!(leftovers, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_file_reads_as_empty_registry() {
        let dir = temp_dir("empty");
        let file = dir.join("registered.json");
        fs::write(&file, "").unwrap();
        let registry = RegistryManager::new(Some(file));
        assert!(registry.register_new("api", &dir.join("api.yaml")).unwrap());
        assert_eq!(registry.list().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
