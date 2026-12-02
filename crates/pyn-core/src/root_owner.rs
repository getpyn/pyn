//! Who owns the PYN root folder. On Windows the root (`C:\pyn`) holds `pyn.exe` and `config.yaml`, which decide
//! what the SYSTEM service runs. Folders at the root of `C:` can be created by any signed-in user, and a folder's
//! owner can always rewrite its permissions, so a root created by an ordinary user before PYN was installed stays
//! under that user's control. The daemon refuses to run from such a folder.

/// SIDs that may own the system root: LocalSystem, BUILTIN\Administrators, NT SERVICE\TrustedInstaller.
pub const TRUSTED_ROOT_OWNER_SIDS: [&str; 3] = [
    "S-1-5-18",
    "S-1-5-32-544",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// True when a folder owned by `sid` can only be changed by the system or administrators.
pub fn is_trusted_root_owner(sid: &str) -> bool {
    TRUSTED_ROOT_OWNER_SIDS.iter().any(|trusted| trusted.eq_ignore_ascii_case(sid.trim()))
}

/// Ok when the PYN root is safe to run from; Err explains who owns it and how to fix it.
///
/// Checked only for the machine-wide root on Windows: a `PYN_ROOT` (tests, Docker) or a per-user fallback under
/// the user's own profile is owned by that user by design. Other platforms: the system layout lives in root-owned
/// FHS directories, so there is nothing to check.
pub fn check_system_root_owner() -> Result<(), String> {
    #[cfg(windows)]
    {
        if std::env::var_os("PYN_ROOT").is_some_and(|v| !v.is_empty()) {
            return Ok(());
        }
        let root = crate::path::get_pyn_root();
        let in_user_profile = ["LOCALAPPDATA", "USERPROFILE"]
            .iter()
            .filter_map(std::env::var_os)
            .filter(|v| !v.is_empty())
            .any(|profile| root.starts_with(std::path::Path::new(&profile)));
        if in_user_profile {
            return Ok(());
        }
        let owner = windows_owner::owner_sid(&root).map_err(|e| format!("could not read the owner of {:?}: {}", root, e))?;
        if is_trusted_root_owner(&owner) {
            Ok(())
        } else {
            Err(format!(
                "{:?} is owned by {}, not by SYSTEM or Administrators, so that account can change what this service \
                 runs. Check the folder's contents, then make Administrators its owner (as administrator: \
                 icacls \"{}\" /setowner *S-1-5-32-544 /T /C) or reinstall PYN.",
                root,
                owner,
                root.display()
            ))
        }
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

#[cfg(windows)]
mod windows_owner {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Foundation::{LocalFree, ERROR_SUCCESS, PSID};
    use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};

    /// The owner of a file or folder, as an SDDL SID string (`S-1-5-…`).
    pub fn owner_sid(path: &Path) -> Result<String, String> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut owner: PSID = std::ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: valid null-terminated path; `owner` points into `descriptor`, which is freed below.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(format!("GetNamedSecurityInfoW failed with error {}", rc));
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: `owner` is valid while `descriptor` lives; the string and descriptor are freed with LocalFree.
        let result = unsafe {
            let converted = if owner.is_null() || ConvertSidToStringSidW(owner, &mut text) == 0 {
                Err("the folder has no readable owner".to_string())
            } else {
                let len = (0..).take_while(|&i| *text.add(i) != 0).count();
                let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
                LocalFree(text.cast());
                Ok(sid)
            };
            LocalFree(descriptor);
            converted
        };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_system_administrators_and_trustedinstaller_are_trusted() {
        assert!(is_trusted_root_owner("S-1-5-18"));
        assert!(is_trusted_root_owner("S-1-5-32-544"));
        assert!(is_trusted_root_owner("S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"));
        assert!(!is_trusted_root_owner("S-1-5-21-1004336348-1177238915-682003330-1001"), "an ordinary user");
        assert!(!is_trusted_root_owner("S-1-5-32-545"), "BUILTIN\\Users");
        assert!(!is_trusted_root_owner("S-1-5-11"), "Authenticated Users");
        assert!(!is_trusted_root_owner(""));
    }

    #[cfg(windows)]
    #[test]
    fn the_owner_of_a_new_folder_is_read() {
        let dir = std::env::temp_dir().join(format!("pyn_root_owner_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sid = windows_owner::owner_sid(&dir).unwrap();
        assert!(sid.starts_with("S-1-"), "{}", sid);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
