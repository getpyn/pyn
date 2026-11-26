//! Adding a project for good: save its YAML in the projects folder, register it, and hand it to the daemon.
//! Shared by the CLI (`pyn add`) and the GUI, so a project added either way survives a daemon restart.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use pyn_core::{get_pyn_projects_dir, is_valid_project_name, ProjectConfig, RegistryManager};

use crate::client::{ipc_call, is_daemon_rejection};

const ADD_TIMEOUT_SECS: u64 = 10;

#[derive(Debug, Clone, PartialEq)]
pub enum RegisterError {
    /// The project was refused before anything was written.
    Invalid(String),
    /// The project file or registry could not be written.
    Io(String),
    /// The daemon refused the project (port clash, reserved port, invalid config); nothing was kept.
    Rejected(String),
    /// The daemon could not be reached; the project was saved and loads when the daemon starts.
    Unreachable(String),
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(e) => write!(f, "{}", e),
            Self::Io(e) => write!(f, "could not save the project: {}", e),
            Self::Rejected(e) => write!(f, "the daemon refused the project: {}", e),
            Self::Unreachable(e) => write!(f, "{} (the project was saved and loads when the daemon starts)", e),
        }
    }
}

impl std::error::Error for RegisterError {}

/// Saves `config` to `<projects>/<name>.yaml`, registers it, and adds it to the running daemon.
/// If the daemon rejects it, the previous file and registry entry are restored.
pub fn register_project(config: &ProjectConfig, host: &str, port: u16, token: Option<&str>) -> Result<PathBuf, RegisterError> {
    if !is_valid_project_name(&config.name) {
        return Err(RegisterError::Invalid(format!(
            "invalid project name '{}': use 1-100 letters, digits, '_' or '-'",
            config.name
        )));
    }
    let projects_dir = get_pyn_projects_dir();
    fs::create_dir_all(&projects_dir).map_err(|e| RegisterError::Io(e.to_string()))?;
    let save_path = projects_dir.join(format!("{}.yaml", config.name));
    let yaml = serde_yaml::to_string(config).map_err(|e| RegisterError::Io(e.to_string()))?;
    let body = serde_json::to_value(config).map_err(|e| RegisterError::Io(e.to_string()))?;

    let registry = RegistryManager::new(None);
    let previous = PreviousRegistration::capture(&registry, &config.name, &save_path);
    fs::write(&save_path, yaml).map_err(|e| RegisterError::Io(e.to_string()))?;
    if let Err(e) = registry.register(&config.name, &save_path) {
        previous.restore(&registry, &config.name, &save_path);
        return Err(RegisterError::Io(e.to_string()));
    }

    match ipc_call(host, port, "POST", "/add_project", token, Some(&body), ADD_TIMEOUT_SECS) {
        Ok(_) => Ok(save_path),
        Err(e) if is_daemon_rejection(&e) => {
            previous.restore(&registry, &config.name, &save_path);
            Err(RegisterError::Rejected(e))
        }
        Err(e) => Err(RegisterError::Unreachable(e)),
    }
}

/// Saves new settings for a project that PYN stores (`<projects>/<name>.yaml`) and hands them to the daemon,
/// which applies them on the next start/restart. If the daemon rejects them, the previous file is restored.
/// Projects defined in a user's own file (a linked `pyn.yaml`, a compose file) are never rewritten here.
pub fn update_project(config: &ProjectConfig, host: &str, port: u16, token: Option<&str>) -> Result<PathBuf, RegisterError> {
    if !is_valid_project_name(&config.name) {
        return Err(RegisterError::Invalid(format!("invalid project name '{}'", config.name)));
    }
    let save_path = stored_project_path(&config.name)
        .ok_or_else(|| RegisterError::Invalid(format!("'{}' is not stored by PYN; edit its own configuration file", config.name)))?;
    let yaml = serde_yaml::to_string(config).map_err(|e| RegisterError::Io(e.to_string()))?;
    let body = serde_json::to_value(config).map_err(|e| RegisterError::Io(e.to_string()))?;
    let registry = RegistryManager::new(None);
    let previous = PreviousRegistration::capture(&registry, &config.name, &save_path);
    fs::write(&save_path, yaml).map_err(|e| RegisterError::Io(e.to_string()))?;

    match ipc_call(host, port, "POST", "/add_project", token, Some(&body), ADD_TIMEOUT_SECS) {
        Ok(_) => Ok(save_path),
        Err(e) if is_daemon_rejection(&e) => {
            previous.restore(&registry, &config.name, &save_path);
            Err(RegisterError::Rejected(e))
        }
        Err(e) => Err(RegisterError::Unreachable(e)),
    }
}

/// The YAML file PYN keeps for `name`, if the project is registered from PYN's own projects folder.
pub fn stored_project_path(name: &str) -> Option<PathBuf> {
    let candidate = get_pyn_projects_dir().join(format!("{}.yaml", name));
    let registered = RegistryManager::new(None).list().get(name).cloned()?;
    let same_file = |a: &Path, b: &Path| match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    same_file(&registered, &candidate).then_some(candidate)
}

/// Removes a project from the daemon, the registry and the projects folder. Only PYN's stored copy is
/// deleted; a `pyn.yaml` linked from a repository is left alone.
pub fn unregister_project(name: &str, host: &str, port: u16, token: Option<&str>) -> Result<(), String> {
    if !is_valid_project_name(name) {
        return Err(format!("invalid project name '{}'", name));
    }
    let body = serde_json::json!({ "project": name });
    ipc_call(host, port, "POST", "/unlink", token, Some(&body), 15)?;
    if let Err(e) = RegistryManager::new(None).unregister(name) {
        tracing::warn!("Could not remove '{}' from the registry: {}", name, e);
    }
    let stored = get_pyn_projects_dir().join(format!("{}.yaml", name));
    match fs::remove_file(&stored) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("removed from the daemon, but {:?} could not be deleted: {}", stored, e)),
    }
}

/// A project's stored file and registry entry before an add changed them.
struct PreviousRegistration {
    yaml: Option<String>,
    registered_path: Option<PathBuf>,
}

impl PreviousRegistration {
    fn capture(registry: &RegistryManager, name: &str, save_path: &Path) -> Self {
        Self { yaml: fs::read_to_string(save_path).ok(), registered_path: registry.list().get(name).cloned() }
    }

    /// Best effort: the add already failed, so a rollback problem is reported but not fatal.
    fn restore(&self, registry: &RegistryManager, name: &str, save_path: &Path) {
        let file_result = match &self.yaml {
            Some(yaml) => fs::write(save_path, yaml),
            None => fs::remove_file(save_path),
        };
        if let Err(e) = file_result {
            tracing::warn!("Could not roll back {:?}: {}", save_path, e);
        }
        let registry_result = match &self.registered_path {
            Some(path) => registry.register(name, path),
            None => registry.unregister(name).map(|_| ()),
        };
        if let Err(e) = registry_result {
            tracing::warn!("Could not roll back the registration of '{}': {}", name, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pyn_register_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn restore_removes_a_new_project_completely() {
        let dir = temp_dir("new");
        let registry = RegistryManager::new(Some(dir.join("registered.json")));
        let save_path = dir.join("app.yaml");
        let previous = PreviousRegistration::capture(&registry, "app", &save_path);

        fs::write(&save_path, "name: app\n").unwrap();
        registry.register("app", &save_path).unwrap();
        previous.restore(&registry, "app", &save_path);

        assert!(!save_path.exists());
        assert!(!registry.list().contains_key("app"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_puts_back_the_previous_version() {
        let dir = temp_dir("existing");
        let registry = RegistryManager::new(Some(dir.join("registered.json")));
        let save_path = dir.join("app.yaml");
        fs::write(&save_path, "name: app\nport: 3000\n").unwrap();
        registry.register("app", &save_path).unwrap();
        let previous = PreviousRegistration::capture(&registry, "app", &save_path);

        fs::write(&save_path, "name: app\nport: 46800\n").unwrap();
        previous.restore(&registry, "app", &save_path);

        assert_eq!(fs::read_to_string(&save_path).unwrap(), "name: app\nport: 3000\n");
        // The registry stores canonical paths, without the Windows `\\?\` prefix.
        assert_eq!(registry.list().get("app"), Some(&pyn_core::simplify_path(&fs::canonicalize(&save_path).unwrap())));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_names_are_refused_before_writing() {
        let config = ProjectConfig { name: "../evil".into(), ..ProjectConfig::default() };
        assert!(matches!(register_project(&config, "127.0.0.1", 1, None), Err(RegisterError::Invalid(_))));
    }
}
