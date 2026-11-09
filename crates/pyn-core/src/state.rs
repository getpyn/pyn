use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::sync::Mutex;
use tracing::warn;

use crate::path::get_default_state_path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum TargetState {
    Running,
    #[default]
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProjectState {
    pub target_state: TargetState,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub container_id: Option<String>,
    #[serde(default)]
    pub internal_port: Option<u16>,
}

pub struct StateManager {
    state_file: PathBuf,
    lock: Mutex<()>,
}

impl StateManager {
    pub fn new(state_file: Option<PathBuf>) -> Self {
        let path = state_file.unwrap_or_else(get_default_state_path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        Self {
            state_file: path,
            lock: Mutex::new(()),
        }
    }

    fn read_unlocked(&self) -> HashMap<String, ProjectState> {
        if !self.state_file.exists() {
            return HashMap::new();
        }
        match std::fs::read_to_string(&self.state_file) {
            Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
            Err(e) => {
                warn!("Failed to read state file {:?}: {}", self.state_file, e);
                HashMap::new()
            }
        }
    }

    fn write_unlocked(&self, state: &HashMap<String, ProjectState>) -> std::io::Result<()> {
        let tmp_path = self.state_file.with_extension("tmp");
        let json_data = serde_json::to_string_pretty(state)?;
        std::fs::write(&tmp_path, json_data)?;
        std::fs::rename(&tmp_path, &self.state_file)?;
        Ok(())
    }

    pub async fn get_target_state(&self, name: &str) -> TargetState {
        let _guard = self.lock.lock().await;
        let map = self.read_unlocked();
        map.get(name)
            .map(|s| s.target_state.clone())
            .unwrap_or(TargetState::Stopped)
    }

    pub async fn set_target_state(&self, name: &str, state: TargetState) {
        let _guard = self.lock.lock().await;
        let mut map = self.read_unlocked();
        let entry = map.entry(name.to_string()).or_default();
        entry.target_state = state;
        let _ = self.write_unlocked(&map);
    }

    pub async fn update_runtime_info(&self, name: &str, pid: Option<u32>, internal_port: Option<u16>, container_id: Option<String>) {
        let _guard = self.lock.lock().await;
        let mut map = self.read_unlocked();
        let entry = map.entry(name.to_string()).or_default();
        entry.pid = pid;
        entry.internal_port = internal_port;
        entry.container_id = container_id;
        let _ = self.write_unlocked(&map);
    }

    pub async fn remove_project(&self, name: &str) {
        let _guard = self.lock.lock().await;
        let mut map = self.read_unlocked();
        if map.remove(name).is_some() {
            let _ = self.write_unlocked(&map);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_state_manager_async_lifecycle() {
        let temp_dir = std::env::temp_dir().join(format!("pyn_state_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let state_file = temp_dir.join("state.json");

        let manager = StateManager::new(Some(state_file.clone()));
        assert_eq!(manager.get_target_state("app").await, TargetState::Stopped);

        manager.set_target_state("app", TargetState::Running).await;
        assert_eq!(manager.get_target_state("app").await, TargetState::Running);

        manager.update_runtime_info("app", Some(1234), Some(19001), Some("cid-abc".to_string())).await;
        let read = manager.read_unlocked();
        let app = read.get("app").unwrap();
        assert_eq!(app.pid, Some(1234));
        assert_eq!(app.internal_port, Some(19001));
        assert_eq!(app.container_id.as_deref(), Some("cid-abc"));

        manager.remove_project("app").await;
        assert_eq!(manager.get_target_state("app").await, TargetState::Stopped);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
