use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Where PYN keeps its files. Resolved once per process; every path helper below reads from it.
///
/// | | Windows | Linux (root / system install) | Linux (user) | `PYN_ROOT=/x` (Docker) |
/// |---|---|---|---|---|
/// | config | `C:\pyn` | `/etc/pyn` | `~/.pyn` | `/x` |
/// | data   | `C:\pyn\data` | `/var/lib/pyn` | `~/.pyn/data` | `/x/data` |
/// | logs   | `C:\pyn\logs` | `/var/log/pyn` | `~/.pyn/logs` | `/x/logs` |
struct Layout {
    config_root: PathBuf,
    data_dir: PathBuf,
    log_dir: PathBuf,
}

static LAYOUT: OnceLock<Layout> = OnceLock::new();

fn layout() -> &'static Layout {
    LAYOUT.get_or_init(|| {
        let layout = resolve_layout();
        let _ = std::fs::create_dir_all(&layout.config_root);
        let _ = std::fs::create_dir_all(&layout.log_dir);
        if std::fs::create_dir_all(&layout.data_dir).is_ok() {
            // The data dir holds the IPC token, which grants full control of the daemon.
            secure_private_dir(&layout.data_dir);
        }
        layout
    })
}

fn under_root(root: PathBuf) -> Layout {
    Layout { data_dir: root.join("data"), log_dir: root.join("logs"), config_root: root }
}

fn resolve_layout() -> Layout {
    if let Some(root) = std::env::var_os("PYN_ROOT").filter(|v| !v.is_empty()) {
        return under_root(PathBuf::from(root));
    }

    if cfg!(windows) {
        let system = PathBuf::from(r"C:\pyn");
        if system.exists() || std::fs::create_dir_all(&system).is_ok() {
            return under_root(system);
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return under_root(PathBuf::from(local).join("pyn"));
        }
        if let Some(home) = std::env::var_os("USERPROFILE") {
            return under_root(PathBuf::from(home).join(".pyn"));
        }
        return under_root(system);
    }

    // A system install (or a root process) uses the FHS locations; anyone else falls back to $HOME.
    let system_data = PathBuf::from("/var/lib/pyn");
    if system_data.exists() || std::fs::create_dir_all(&system_data).is_ok() {
        return Layout {
            config_root: PathBuf::from("/etc/pyn"),
            data_dir: system_data,
            log_dir: PathBuf::from("/var/log/pyn"),
        };
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    under_root(home.join(".pyn"))
}

/// Restricts a directory to its owner (Unix 0700) or to SYSTEM + Administrators (Windows protected DACL).
pub fn secure_private_dir(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
            tracing::warn!("Could not restrict permissions on {:?}: {}", dir, e);
        }
    }
    #[cfg(windows)]
    windows_acl::protect_dir(dir);
}

#[cfg(windows)]
mod windows_acl {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Foundation::{LocalFree, ERROR_SUCCESS};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };

    /// Full control for SYSTEM and Administrators only, inherited by files and subfolders,
    /// with inheritance from C:\ cut off (C:\ grants Users read access by default).
    const SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn protect_dir(dir: &Path) {
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(SDDL).as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
                tracing::warn!("Could not build the security descriptor for {:?}", dir);
                return;
            }
            let mut present = 0;
            let mut defaulted = 0;
            let mut dacl = std::ptr::null_mut();
            if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) != 0 && present != 0 {
                let path: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                let status = SetNamedSecurityInfoW(
                    path.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    dacl,
                    std::ptr::null(),
                );
                if status != ERROR_SUCCESS {
                    // Expected when a non-admin CLI runs against an existing system install.
                    tracing::debug!("Could not restrict ACL on {:?} (error {})", dir, status);
                }
            }
            LocalFree(sd as _);
        }
    }
}

pub fn get_pyn_root() -> PathBuf {
    layout().config_root.clone()
}

pub fn get_pyn_data_dir() -> PathBuf {
    layout().data_dir.clone()
}

pub fn get_default_log_dir() -> PathBuf {
    layout().log_dir.clone()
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

/// Default log file of a project when its config doesn't set `log_file`.
pub fn get_project_log_path(name: &str) -> PathBuf {
    get_default_log_dir().join(format!("{}.log", name))
}

/// Removes the `\\?\` prefix that `fs::canonicalize` adds on Windows, when that doesn't change what the path
/// points to. Such paths are unreadable for people, and `cmd.exe` rejects them as a working directory
/// (it silently falls back to `C:\Windows`). Other platforms: unchanged.
pub fn simplify_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(text) = path.to_str() {
        return PathBuf::from(simplify_verbatim(text));
    }
    path.to_path_buf()
}

/// `\\?\C:\x` → `C:\x` and `\\?\UNC\srv\share\x` → `\\srv\share\x`. Left alone when the long form is required
/// (260+ characters) or when dropping the prefix would change the meaning (`/`, `.` or `..` components, which a
/// verbatim path takes literally).
#[cfg_attr(not(windows), allow(dead_code))]
fn simplify_verbatim(path: &str) -> String {
    const MAX_PATH: usize = 260;
    let plain = |rest: &str| !rest.contains('/') && rest.split('\\').all(|c| c != "." && c != "..");
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        let simple = format!(r"\\{}", rest);
        if simple.len() < MAX_PATH && plain(rest) {
            return simple;
        }
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        let drive = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
        if drive && rest.len() < MAX_PATH && plain(rest) {
            return rest.to_string();
        }
    }
    path.to_string()
}

#[cfg(test)]
mod simplify_tests {
    use super::simplify_verbatim;

    #[test]
    fn verbatim_prefix_is_removed_when_safe() {
        assert_eq!(simplify_verbatim(r"\\?\D:\index"), r"D:\index");
        assert_eq!(simplify_verbatim(r"\\?\C:\"), r"C:\");
        assert_eq!(simplify_verbatim(r"\\?\UNC\server\share\app"), r"\\server\share\app");
    }

    #[test]
    fn paths_that_need_the_prefix_are_kept() {
        assert_eq!(simplify_verbatim(r"D:\index"), r"D:\index", "already simple");
        assert_eq!(simplify_verbatim(r"\\?\Volume{1234}\x"), r"\\?\Volume{1234}\x", "not a drive path");
        assert_eq!(simplify_verbatim(r"\\?\C:\a\..\b"), r"\\?\C:\a\..\b", ".. is literal in a verbatim path");
        let long = format!(r"\\?\C:\{}", "x".repeat(300));
        assert_eq!(simplify_verbatim(&long), long, "260+ characters need the long form");
    }
}
