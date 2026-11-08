use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use tracing::warn;

use crate::path::get_default_state_path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "UPPERCASE")]
pub enum TargetState {
    Running,
    Stopped,
}

impl Default for TargetState {
    fn default() -> Self {
        TargetState::Stopped
    }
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
            let _ = fs::create_dir_all(parent);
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
        match fs::read_to_string(&self.state_file) {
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
        fs::write(&tmp_path, json_data)?;
        fs::rename(&tmp_path, &self.state_file)?;
        Ok(())
    }

    pub fn get_target_state(&self, name: &str) -> TargetState {
        let _guard = self.lock.lock().unwrap();
        let map = self.read_unlocked();
        map.get(name)
            .map(|s| s.target_state.clone())
            .unwrap_or(TargetState::Stopped)
    }

    pub fn set_target_state(&self, name: &str, state: TargetState) {
        let _guard = self.lock.lock().unwrap();
        let mut map = self.read_unlocked();
        let entry = map.entry(name.to_string()).or_default();
        entry.target_state = state;
        let _ = self.write_unlocked(&map);
    }

    pub fn update_runtime_info(&self, name: &str, pid: Option<u32>, internal_port: Option<u16>, container_id: Option<String>) {
        let _guard = self.lock.lock().unwrap();
        let mut map = self.read_unlocked();
        let entry = map.entry(name.to_string()).or_default();
        entry.pid = pid;
        entry.internal_port = internal_port;
        entry.container_id = container_id;
        let _ = self.write_unlocked(&map);
    }

    pub fn remove_project(&self, name: &str) {
        let _guard = self.lock.lock().unwrap();
        let mut map = self.read_unlocked();
        if map.remove(name).is_some() {
            let _ = self.write_unlocked(&map);
        }
    }
}
