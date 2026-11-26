use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::{debug, warn};

use crate::path::{get_pyn_data_dir, simplify_path};

pub struct RegistryManager {
    registry_file: PathBuf,
    lock: Mutex<()>,
}

impl RegistryManager {
    pub fn new(custom_path: Option<PathBuf>) -> Self {
        let path = custom_path.unwrap_or_else(|| get_pyn_data_dir().join("registered.json"));
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Self {
            registry_file: path,
            lock: Mutex::new(()),
        }
    }

    fn read_unlocked(&self) -> HashMap<String, PathBuf> {
        if !self.registry_file.exists() {
            return HashMap::new();
        }
        match fs::read_to_string(&self.registry_file) {
            // Entries written by older versions may carry the `\\?\` prefix: hand out the plain form.
            Ok(content) => serde_json::from_str::<HashMap<String, PathBuf>>(&content)
                .unwrap_or_default()
                .into_iter()
                .map(|(name, path)| (name, simplify_path(&path)))
                .collect(),
            Err(e) => {
                warn!("Failed to read registry file {:?}: {}", self.registry_file, e);
                HashMap::new()
            }
        }
    }

    fn write_unlocked(&self, map: &HashMap<String, PathBuf>) -> std::io::Result<()> {
        let tmp_path = self.registry_file.with_extension("tmp");
        let json_data = serde_json::to_string_pretty(map)?;
        fs::write(&tmp_path, json_data)?;
        fs::rename(&tmp_path, &self.registry_file)?;
        Ok(())
    }

    pub fn register(&self, name: &str, path: &Path) -> std::io::Result<()> {
        let _guard = self.lock.lock().unwrap();
        let mut map = self.read_unlocked();
        let canonical = simplify_path(&fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
        map.insert(name.to_string(), canonical);
        self.write_unlocked(&map)?;
        debug!("Registered project '{}' at {:?}", name, path);
        Ok(())
    }

    pub fn unregister(&self, name: &str) -> std::io::Result<Option<PathBuf>> {
        let _guard = self.lock.lock().unwrap();
        let mut map = self.read_unlocked();
        let removed = map.remove(name);
        if removed.is_some() {
            self.write_unlocked(&map)?;
            debug!("Unregistered project '{}'", name);
        }
        Ok(removed)
    }

    pub fn list(&self) -> HashMap<String, PathBuf> {
        let _guard = self.lock.lock().unwrap();
        self.read_unlocked()
    }
}
