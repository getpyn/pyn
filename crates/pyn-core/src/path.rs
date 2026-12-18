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
        if std::fs::create_dir_all(&layout.log_dir).is_ok() {
            // App output routinely contains connection strings and tokens: same audience as the data dir.
            secure_private_dir(&layout.log_dir);
        }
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

/// Windows local group whose members may control PYN without administrator rights (PYN Manager without a UAC
/// prompt, the CLI from a normal terminal, CI). Created by the installer. Members can make the SYSTEM service run
/// any program, so membership is equivalent to administrator rights on this machine.
pub const OPERATORS_GROUP_WINDOWS: &str = "PYN Operators";
/// Unix group with the same role (`sudo groupadd pyn && sudo usermod -aG pyn <user>`).
pub const OPERATORS_GROUP_UNIX: &str = "pyn";

/// Windows permissions (SDDL) of the data folder: full control for SYSTEM and Administrators, plus Modify
/// (read the token, write project files; no right to change permissions) for the operators group when it
/// exists. Protected, so nothing is inherited from `C:\` (which grants every user access).
pub fn data_dir_sddl(operators_sid: Option<&str>) -> String {
    let mut sddl = String::from("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    if let Some(sid) = operators_sid.filter(|sid| is_sid_string(sid)) {
        sddl.push_str(&format!("(A;OICI;0x1301bf;;;{})", sid));
    }
    sddl
}

/// `S-1-5-21-…`: only digits and dashes, so it can't change the meaning of the SDDL it is put into.
pub fn is_sid_string(sid: &str) -> bool {
    sid.starts_with("S-1-") && sid.len() > 4 && sid[4..].chars().all(|c| c.is_ascii_digit() || c == '-')
}

/// Unix mode of the data dir: owner only, or owner + operators group (setgid: new files keep the group).
pub fn unix_data_dir_mode(has_operators_group: bool) -> u32 {
    if has_operators_group {
        0o2770
    } else {
        0o700
    }
}

/// Unix mode of data files that operators change from their own CLI (registry, project files, state):
/// group-writable when the operators group exists. Set explicitly, because the service's umask (0027)
/// would otherwise strip the group's write bit.
pub fn unix_shared_file_mode(has_operators_group: bool) -> u32 {
    if has_operators_group {
        0o660
    } else {
        0o600
    }
}

/// `unix_shared_file_mode` for this machine.
#[cfg(unix)]
pub fn shared_file_mode() -> u32 {
    unix_shared_file_mode(unix_acl::operators_gid().is_some())
}

/// Unix mode of the token file: readable by the operators group when it exists.
pub fn unix_token_mode(has_operators_group: bool) -> u32 {
    if has_operators_group {
        0o640
    } else {
        0o600
    }
}

/// Restricts the data and log directories: Windows protected DACL (SYSTEM, Administrators, PYN Operators); Unix
/// owner-only or owner + `pyn` group. Only the directory's owner (the daemon / an administrator) can change it; for
/// other callers, such as an operator's CLI, this quietly does nothing.
pub fn secure_private_dir(dir: &Path) {
    #[cfg(unix)]
    unix_acl::protect_dir(dir);
    #[cfg(windows)]
    windows_acl::protect_dir(dir);
}

/// Gives the token file the mode that matches the data dir (Unix; Windows files inherit the folder's DACL).
pub fn secure_token_file(path: &Path) {
    #[cfg(unix)]
    unix_acl::protect_token(path);
    #[cfg(windows)]
    let _ = path;
}

#[cfg(windows)]
pub use windows_acl::{local_group_sid, operators_group_sid};

#[cfg(unix)]
mod unix_acl {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    use super::{unix_data_dir_mode, unix_token_mode, OPERATORS_GROUP_UNIX};

    pub(super) fn operators_gid() -> Option<nix::unistd::Gid> {
        nix::unistd::Group::from_name(OPERATORS_GROUP_UNIX).ok().flatten().map(|g| g.gid)
    }

    /// Only the owner may change permissions; anyone else (an operator's CLI) leaves them alone.
    fn owned_by_me(path: &Path) -> bool {
        std::fs::metadata(path).map(|m| m.uid() == nix::unistd::geteuid().as_raw()).unwrap_or(false)
    }

    pub fn protect_dir(dir: &Path) {
        if !owned_by_me(dir) {
            return;
        }
        let gid = operators_gid();
        if let Some(gid) = gid {
            if let Err(e) = nix::unistd::chown(dir, None, Some(gid)) {
                tracing::warn!("Could not give {:?} to group '{}': {}", dir, OPERATORS_GROUP_UNIX, e);
            }
        }
        if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(unix_data_dir_mode(gid.is_some()))) {
            tracing::warn!("Could not restrict permissions on {:?}: {}", dir, e);
        }
    }

    pub fn protect_token(path: &Path) {
        if !owned_by_me(path) {
            return;
        }
        let mode = unix_token_mode(operators_gid().is_some());
        if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)) {
            tracing::warn!("Could not set permissions on {:?}: {}", path, e);
        }
    }
}

#[cfg(windows)]
mod windows_acl {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::core::PWSTR;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, LocalFree, ERROR_SUCCESS, HANDLE, PSID};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, GetTokenInformation, LookupAccountNameW, SidTypeAlias, TokenElevation,
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SID_NAME_USE,
        TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::{data_dir_sddl, OPERATORS_GROUP_WINDOWS};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// SID of this computer's local "PYN Operators" group, if it exists.
    pub fn operators_group_sid() -> Option<String> {
        local_group_sid(OPERATORS_GROUP_WINDOWS)
    }

    /// SID of a local group of this computer. Qualified with the computer name and required to be a local group
    /// (alias), so a same-named domain group or user never matches.
    pub fn local_group_sid(name: &str) -> Option<String> {
        let computer = std::env::var("COMPUTERNAME").ok().filter(|c| !c.is_empty())?;
        let account = wide(&format!("{}\\{}", computer, name));
        unsafe {
            let (mut sid_len, mut domain_len, mut kind): (u32, u32, SID_NAME_USE) = (0, 0, 0);
            // First call: ask for the buffer sizes.
            LookupAccountNameW(std::ptr::null(), account.as_ptr(), std::ptr::null_mut(), &mut sid_len, std::ptr::null_mut(), &mut domain_len, &mut kind);
            if sid_len == 0 {
                return None; // the group doesn't exist
            }
            let mut sid = vec![0u8; sid_len as usize];
            let mut domain = vec![0u16; domain_len.max(1) as usize];
            let found = LookupAccountNameW(
                std::ptr::null(),
                account.as_ptr(),
                sid.as_mut_ptr() as PSID,
                &mut sid_len,
                domain.as_mut_ptr(),
                &mut domain_len,
                &mut kind,
            );
            if found == 0 || kind != SidTypeAlias {
                return None;
            }
            let mut text: PWSTR = std::ptr::null_mut();
            if ConvertSidToStringSidW(sid.as_mut_ptr() as PSID, &mut text) == 0 || text.is_null() {
                return None;
            }
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            let result = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text as _);
            Some(result)
        }
    }

    /// True for an elevated administrator or SYSTEM (the service): for those, failing to set the ACL is a real
    /// problem (the token or the logs would keep the readable permissions of `C:\`).
    fn process_is_elevated() -> bool {
        unsafe {
            let mut token: HANDLE = 0;
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut returned = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                &mut elevation as *mut TOKEN_ELEVATION as *mut _,
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            );
            CloseHandle(token);
            ok != 0 && elevation.TokenIsElevated != 0
        }
    }

    pub fn protect_dir(dir: &Path) {
        let sddl = data_dir_sddl(operators_group_sid().as_deref());
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(&sddl).as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
                tracing::error!("Could not build the security descriptor for {:?} (error {})", dir, GetLastError());
                return;
            }
            let mut present = 0;
            let mut defaulted = 0;
            let mut dacl = std::ptr::null_mut();
            if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == 0 || present == 0 {
                tracing::error!("Could not read the access list built for {:?} (error {})", dir, GetLastError());
                LocalFree(sd as _);
                return;
            }
            let path: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            // Also propagates the inheritable entries to existing files (e.g. an older auth.token).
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
                if process_is_elevated() {
                    tracing::warn!("Could not restrict the permissions of {:?} (error {}); it may be readable by other users", dir, status);
                } else {
                    // Expected when an operator's (non-administrator) CLI or GUI starts: only admins may change it.
                    tracing::debug!("Could not restrict ACL on {:?} (error {})", dir, status);
                }
            }
            LocalFree(sd as _);
        }
    }
}

#[cfg(test)]
mod acl_tests {
    use super::*;

    #[test]
    fn data_dir_sddl_adds_the_operators_group_only_when_it_exists() {
        assert_eq!(data_dir_sddl(None), "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        let with_group = data_dir_sddl(Some("S-1-5-21-1111-2222-3333-1001"));
        assert!(with_group.ends_with("(A;OICI;0x1301bf;;;S-1-5-21-1111-2222-3333-1001)"), "{}", with_group);
        assert!(with_group.starts_with("D:P"), "stays protected from C:\\ inheritance");
    }

    #[test]
    fn malformed_sids_are_never_put_into_the_sddl() {
        assert_eq!(data_dir_sddl(Some("S-1-5)(A;OICI;FA;;;WD")), data_dir_sddl(None), "no injected 'Everyone' entry");
        assert!(!is_sid_string("S-1-"));
        assert!(is_sid_string("S-1-5-32-544"));
    }

    #[cfg(windows)]
    #[test]
    fn local_group_lookup_returns_a_sid_or_nothing() {
        assert_eq!(local_group_sid("pyn-no-such-group-for-tests"), None);
        // Docker Desktop creates the local group docker-users; where it exists, the lookup must yield its SID.
        if let Some(sid) = local_group_sid("docker-users") {
            eprintln!("docker-users resolved to {}", sid);
            assert!(is_sid_string(&sid), "{}", sid);
        }
        // Built-in groups are not local groups of this computer and must not match.
        assert_eq!(local_group_sid("Administrators"), None);
    }

    #[test]
    fn unix_modes_follow_the_group() {
        assert_eq!(unix_data_dir_mode(false), 0o700);
        assert_eq!(unix_data_dir_mode(true), 0o2770);
        assert_eq!(unix_token_mode(false), 0o600);
        assert_eq!(unix_token_mode(true), 0o640);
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
    // Operators write project files here from their own CLI: same permissions as the data dir, whoever
    // created the folder (only its owner can change them; for anyone else this does nothing).
    secure_private_dir(&dir);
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
