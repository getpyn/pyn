use std::path::PathBuf;

pub fn get_pyn_root() -> PathBuf {
    if cfg!(windows) {
        let p = PathBuf::from(r"C:\pyn");
        if p.exists() {
            return p;
        }
        if std::fs::create_dir_all(&p).is_ok() {
            return p;
        }
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let user_pyn = PathBuf::from(local_app_data).join("pyn");
            let _ = std::fs::create_dir_all(&user_pyn);
            return user_pyn;
        }
        if let Some(user_home) = std::env::var_os("USERPROFILE") {
            let user_pyn = PathBuf::from(user_home).join(".pyn");
            let _ = std::fs::create_dir_all(&user_pyn);
            return user_pyn;
        }
        p
    } else {
        let p = PathBuf::from("/etc/pyn");
        if p.exists() {
            return p;
        }
        if std::fs::create_dir_all(&p).is_ok() {
            return p;
        }
        if let Some(home) = std::env::var_os("HOME") {
            let user_pyn = PathBuf::from(home).join(".pyn");
            let _ = std::fs::create_dir_all(&user_pyn);
            return user_pyn;
        }
        p
    }
}

pub fn get_pyn_data_dir() -> PathBuf {
    let root = get_pyn_root();
    let data_dir = root.join("data");
    let _ = std::fs::create_dir_all(&data_dir);
    data_dir
}

pub fn get_default_log_dir() -> PathBuf {
    let root = get_pyn_root();
    let log_dir = root.join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    log_dir
}

pub fn get_default_config_path() -> PathBuf {
    get_pyn_root().join("config.yaml")
}

pub fn get_default_auth_token_path() -> PathBuf {
    get_pyn_data_dir().join("auth.token")
}

pub fn get_default_state_path() -> PathBuf {
    get_pyn_data_dir().join("state.json")
}

pub fn get_pyn_projects_dir() -> PathBuf {
    let dir = get_pyn_data_dir().join("projects");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn get_service_error_log_path() -> PathBuf {
    get_pyn_data_dir().join("service_error.log")
}
