use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;
use tracing::error;

use crate::path::get_default_state_path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum TargetState {
    Running,
    #[default]
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ProjectState {
    pub target_state: TargetState,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Process start time (seconds since epoch). With `pid` it identifies the exact process,
    /// so a leftover from a previous daemon run is never confused with a recycled PID.
    #[serde(default)]
    pub pid_start_time: Option<u64>,
    #[serde(default)]
    pub container_id: Option<String>,
    #[serde(default)]
    pub internal_port: Option<u16>,
}

/// What is running for a project right now (written whenever an instance starts or stops).
#[derive(Debug, Clone, Default)]
pub struct RuntimeRecord {
    pub pid: Option<u32>,
    pub pid_start_time: Option<u64>,
    pub internal_port: Option<u16>,
    pub container_id: Option<String>,
}

/// Owner of `state.json`. Keeps the state in memory and writes it durably on every change.
pub struct StateManager {
    state_file: PathBuf,
    state: Mutex<HashMap<String, ProjectState>>,
}

impl StateManager {
    pub fn new(state_file: Option<PathBuf>) -> Self {
        let path = state_file.unwrap_or_else(get_default_state_path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let state = load(&path);
        Self { state_file: path, state: Mutex::new(state) }
    }

    pub async fn get_target_state(&self, name: &str) -> TargetState {
        self.state.lock().await.get(name).map(|s| s.target_state.clone()).unwrap_or_default()
    }

    /// Copy of every project's persisted state (used to clean up leftovers at startup).
    pub async fn snapshot(&self) -> HashMap<String, ProjectState> {
        self.state.lock().await.clone()
    }

    pub async fn set_target_state(&self, name: &str, target: TargetState) {
        self.update(name, |entry| entry.target_state = target).await;
    }

    pub async fn update_runtime_info(&self, name: &str, record: RuntimeRecord) {
        self.update(name, |entry| apply_record(entry, record)).await;
    }

    /// Like `update_runtime_info`, but never recreates a project that was removed meanwhile
    /// (crash handling can finish after `remove_project`).
    pub async fn update_runtime_info_if_present(&self, name: &str, record: RuntimeRecord) {
        let mut state = self.state.lock().await;
        let Some(entry) = state.get_mut(name) else { return };
        let before = entry.clone();
        apply_record(entry, record);
        if *entry != before {
            self.persist(&state).await;
        }
    }

    pub async fn remove_project(&self, name: &str) {
        let mut state = self.state.lock().await;
        if state.remove(name).is_some() {
            self.persist(&state).await;
        }
    }

    async fn update(&self, name: &str, change: impl FnOnce(&mut ProjectState)) {
        let mut state = self.state.lock().await;
        let entry = state.entry(name.to_string()).or_default();
        let before = entry.clone();
        change(entry);
        if *entry != before {
            self.persist(&state).await;
        }
    }

    /// Writes while the lock is held, so writes land in the same order as the changes.
    async fn persist(&self, state: &HashMap<String, ProjectState>) {
        let json = match serde_json::to_vec_pretty(state) {
            Ok(json) => json,
            Err(e) => {
                error!("Could not serialise state: {}", e);
                return;
            }
        };
        let path = self.state_file.clone();
        let result = tokio::task::spawn_blocking(move || write_durably(&path, &json)).await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => error!("Could not write state file {:?}: {} (changes are kept in memory)", self.state_file, e),
            Err(e) => error!("State write task failed: {}", e),
        }
    }
}

fn apply_record(entry: &mut ProjectState, record: RuntimeRecord) {
    entry.pid = record.pid;
    entry.pid_start_time = record.pid_start_time;
    entry.internal_port = record.internal_port;
    entry.container_id = record.container_id;
}

fn load(path: &Path) -> HashMap<String, ProjectState> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(e) => {
            error!("Could not read state file {:?}: {}. Starting with empty state.", path, e);
            return HashMap::new();
        }
    };
    match serde_json::from_str(&content) {
        Ok(state) => state,
        Err(e) => {
            // Keep the broken file for inspection instead of silently overwriting it.
            let backup = path.with_extension(format!("corrupt-{}", unix_now()));
            let _ = std::fs::rename(path, &backup);
            error!(
                "State file {:?} is corrupt ({}). Moved it to {:?}; projects will not auto-start until started again.",
                path, e, backup
            );
            HashMap::new()
        }
    }
}

/// tmp file → fsync → rename → fsync dir: after a crash or power loss the file is either the old or the new version.
fn write_durably(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp_path = path.with_extension("tmp");
    {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(data)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp_path, path)?;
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

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pyn_state_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("state.json")
    }

    #[tokio::test]
    async fn persists_and_reloads() {
        let file = temp_state_file("persist");
        let manager = StateManager::new(Some(file.clone()));
        assert_eq!(manager.get_target_state("app").await, TargetState::Stopped);

        manager.set_target_state("app", TargetState::Running).await;
        manager
            .update_runtime_info("app", RuntimeRecord { pid: Some(1234), pid_start_time: Some(99), internal_port: Some(19001), container_id: None })
            .await;

        let reloaded = StateManager::new(Some(file.clone()));
        let snapshot = reloaded.snapshot().await;
        let app = snapshot.get("app").unwrap();
        assert_eq!(app.target_state, TargetState::Running);
        assert_eq!(app.pid, Some(1234));
        assert_eq!(app.pid_start_time, Some(99));

        reloaded.remove_project("app").await;
        assert_eq!(StateManager::new(Some(file.clone())).get_target_state("app").await, TargetState::Stopped);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[tokio::test]
    async fn update_if_present_never_recreates_a_removed_project() {
        let file = temp_state_file("if_present");
        let manager = StateManager::new(Some(file.clone()));
        let record = RuntimeRecord { pid: Some(7), ..RuntimeRecord::default() };
        manager.update_runtime_info_if_present("gone", record.clone()).await;
        assert!(manager.snapshot().await.is_empty());

        manager.set_target_state("app", TargetState::Running).await;
        manager.update_runtime_info_if_present("app", record).await;
        assert_eq!(manager.snapshot().await.get("app").unwrap().pid, Some(7));
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[tokio::test]
    async fn corrupt_file_is_moved_aside() {
        let file = temp_state_file("corrupt");
        std::fs::write(&file, "{not json").unwrap();
        let manager = StateManager::new(Some(file.clone()));
        assert!(manager.snapshot().await.is_empty());
        let backups = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("corrupt-"))
            .count();
        assert_eq!(backups, 1);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
