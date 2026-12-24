//! Private storage: refuse unsafe existing directories rather than chmodding a
//! possibly attacker-controlled path. Deletion is not physical erasure on SSD/APFS.
use crate::core::Failure;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub fn data_dir() -> Result<PathBuf, Failure> {
    dirs::data_local_dir()
        .map(|p| p.join("ca.clipocr.desktop"))
        .ok_or(Failure::UnsafeStorage)
}
#[cfg(unix)]
pub fn assure_private_dir(path: &Path) -> Result<(), Failure> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|_| Failure::UnsafeStorage)?;
        }
    }
    let created = match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(_) => return Err(Failure::UnsafeStorage),
    };
    let mut m = fs::symlink_metadata(path).map_err(|_| Failure::UnsafeStorage)?;
    // Linux mkdir(2) inherits S_ISGID (0o2000) from a setgid parent even when
    // mode 0o700 is requested. Clear the inherited bit only on a directory we
    // just created ourselves, never chmodding pre-existing paths.
    if created
        && m.is_dir()
        && !m.file_type().is_symlink()
        && m.uid() == unsafe { libc::geteuid() }
        && m.mode() & 0o7777 == 0o2700
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|_| Failure::UnsafeStorage)?;
        m = fs::symlink_metadata(path).map_err(|_| Failure::UnsafeStorage)?;
    }
    validate_metadata(m.is_dir(), m.file_type().is_symlink(), m.uid(), m.mode())
}
#[cfg(unix)]
fn validate_metadata(is_dir: bool, symlink: bool, uid: u32, mode: u32) -> Result<(), Failure> {
    let perms = mode & 0o7777;
    // SAFETY: geteuid takes no arguments and has no memory preconditions.
    if !is_dir
        || symlink
        || uid != unsafe { libc::geteuid() }
        || (perms != 0o700 && perms != 0o2700)
    {
        return Err(Failure::UnsafeStorage);
    }
    Ok(())
}
#[cfg(target_os = "windows")]
mod win_security {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::{PCWSTR, PWSTR},
        Win32::{
            Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS, GENERIC_ALL, HANDLE, HLOCAL},
            Security::{
                AclSizeInformation,
                Authorization::{
                    GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW,
                    EXPLICIT_ACCESS_W, MULTIPLE_TRUSTEE_OPERATION, SET_ACCESS, SE_FILE_OBJECT,
                    TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
                },
                EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
                GetTokenInformation, TokenUser, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
                ACL_SIZE_INFORMATION, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION,
                OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION,
                PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PRESENT,
                SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct LocalFreeGuard(*mut std::ffi::c_void);
    impl Drop for LocalFreeGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0)));
                }
            }
        }
    }

    struct CurrentUserSid {
        // Backing storage keeps the PSID pointer valid for its lifetime.
        _buf: Vec<u64>,
        sid: PSID,
    }

    fn current_user_sid() -> Result<CurrentUserSid, Failure> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(|_| Failure::UnsafeStorage)?;
        let _token_guard = HandleGuard(token);

        let mut needed: u32 = 0;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return Err(Failure::UnsafeStorage);
        }
        // u64 backing guarantees 8-byte alignment for TOKEN_USER.
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                (buf.len() * 8) as u32,
                &mut needed,
            )
        }
        .map_err(|_| Failure::UnsafeStorage)?;
        let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        if sid.0.is_null() {
            return Err(Failure::UnsafeStorage);
        }
        Ok(CurrentUserSid { _buf: buf, sid })
    }

    fn to_wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub fn apply_owner_only_dacl(path: &Path) -> Result<(), Failure> {
        let user = current_user_sid()?;
        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: GENERIC_ALL.0,
            grfAccessMode: SET_ACCESS,
            grfInheritance: CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: MULTIPLE_TRUSTEE_OPERATION::default(),
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: PWSTR(user.sid.0.cast()),
            },
        };
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let acl_status = unsafe { SetEntriesInAclW(Some(&[ea]), None, &mut dacl) };
        let _acl_guard = LocalFreeGuard(dacl.cast());
        if acl_status != ERROR_SUCCESS || dacl.is_null() {
            return Err(Failure::UnsafeStorage);
        }

        let wide = to_wide(path);
        let set_status = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(wide.as_ptr()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                Some(user.sid),
                None,
                Some(dacl.cast_const()),
                None,
            )
        };
        if set_status != ERROR_SUCCESS {
            return Err(Failure::UnsafeStorage);
        }
        Ok(())
    }

    /// Revalidate that `path` is owned by the current user SID and has a
    /// non-null protected DACL whose ACEs exclusively grant access to the
    /// current user SID (never inherited or foreign-user/Everyone ACEs).
    pub fn verify_owner_only_dacl(path: &Path) -> Result<(), Failure> {
        let user = current_user_sid()?;
        let wide = to_wide(path);
        let mut owner_sid = PSID::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut psd = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(wide.as_ptr()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&mut owner_sid),
                None,
                Some(&mut dacl),
                None,
                &mut psd,
            )
        };
        let _sd_guard = LocalFreeGuard(psd.0);
        if status != ERROR_SUCCESS || owner_sid.0.is_null() || dacl.is_null() {
            return Err(Failure::UnsafeStorage);
        }
        // Owner must match the current user SID.
        unsafe { EqualSid(owner_sid, user.sid) }.map_err(|_| Failure::UnsafeStorage)?;

        // DACL must be explicitly present and protected against inheritance.
        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        unsafe { GetSecurityDescriptorControl(psd, &mut control, &mut revision) }
            .map_err(|_| Failure::UnsafeStorage)?;
        let required = SE_DACL_PRESENT.0 | SE_DACL_PROTECTED.0;
        if (control & required) != required {
            return Err(Failure::UnsafeStorage);
        }

        let mut acl_info = ACL_SIZE_INFORMATION::default();
        unsafe {
            GetAclInformation(
                dacl.cast_const(),
                (&mut acl_info as *mut ACL_SIZE_INFORMATION).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        }
        .map_err(|_| Failure::UnsafeStorage)?;
        if acl_info.AceCount == 0 {
            return Err(Failure::UnsafeStorage);
        }
        for idx in 0..acl_info.AceCount {
            let mut ace_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            unsafe { GetAce(dacl.cast_const(), idx, &mut ace_ptr) }
                .map_err(|_| Failure::UnsafeStorage)?;
            if ace_ptr.is_null() {
                return Err(Failure::UnsafeStorage);
            }
            let header = unsafe { *(ace_ptr as *const ACE_HEADER) };
            if header.AceType != ACCESS_ALLOWED_ACE_TYPE
                || usize::from(header.AceSize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>()
            {
                return Err(Failure::UnsafeStorage);
            }
            let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
            let ace_sid = PSID((&ace.SidStart as *const u32).cast_mut().cast());
            unsafe { EqualSid(ace_sid, user.sid) }.map_err(|_| Failure::UnsafeStorage)?;
        }
        Ok(())
    }
}

#[cfg(not(unix))]
pub fn assure_private_dir(path: &Path) -> Result<(), Failure> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|_| Failure::UnsafeStorage)?;
        }
    }
    let created = match fs::create_dir(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(_) => return Err(Failure::UnsafeStorage),
    };
    let m = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => {
            if created {
                let _ = fs::remove_dir(path);
            }
            return Err(Failure::UnsafeStorage);
        }
    };
    let is_reparse_point = {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
            (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    };
    if !m.is_dir() || m.file_type().is_symlink() || is_reparse_point {
        if created {
            let _ = fs::remove_dir(path);
        }
        return Err(Failure::UnsafeStorage);
    }
    #[cfg(target_os = "windows")]
    {
        if created {
            if let Err(e) = win_security::apply_owner_only_dacl(path) {
                // Remove freshly created directory if ACL hardening fails so a
                // subsequent call never treats the partial directory as valid.
                let _ = fs::remove_dir(path);
                return Err(e);
            }
        }
        if let Err(e) = win_security::verify_owner_only_dacl(path) {
            if created {
                let _ = fs::remove_dir(path);
            }
            return Err(e);
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = created;
    Ok(())
}

pub fn capture_dir(root: &Path) -> Result<PathBuf, Failure> {
    assure_private_dir(root)?;
    let dir = root.join("capture-tmp");
    assure_private_dir(&dir)?;
    Ok(dir)
}

/// Revalidate and return the private application config directory path for
/// diagnostics and Settings "Open config folder" without relaxing `0700`/DACL
/// security checks.
pub fn config_dir_path(root: &Path) -> Result<PathBuf, Failure> {
    assure_private_dir(root)?;
    Ok(root.to_path_buf())
}
pub struct RemoveOnDrop(pub PathBuf);
impl RemoveOnDrop {
    pub fn remove(&self) -> Result<(), Failure> {
        match fs::remove_file(&self.0) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(Failure::UnsafeStorage),
        }
    }
}
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

/// Sweep only our own old regular capture files, after acquiring the instance
/// lock (no live child from another instance can be writing them).
pub fn sweep(dir: &Path) -> Result<(), Failure> {
    for entry in fs::read_dir(dir).map_err(|_| Failure::UnsafeStorage)? {
        let entry = entry.map_err(|_| Failure::UnsafeStorage)?;
        if entry.file_name().to_string_lossy().starts_with("capture-") {
            if !entry
                .file_type()
                .map_err(|_| Failure::UnsafeStorage)?
                .is_file()
            {
                return Err(Failure::UnsafeStorage);
            }
            fs::remove_file(entry.path()).map_err(|_| Failure::UnsafeStorage)?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    #[test]
    fn private_directory_revalidated_on_every_call() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("private");
        assure_private_dir(&p).unwrap();
        assure_private_dir(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(assure_private_dir(&p), Err(Failure::UnsafeStorage));
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
    #[test]
    fn symlinks_files_and_other_owners_rejected() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("link");
        symlink(t.path(), &p).unwrap();
        assert!(assure_private_dir(&p).is_err());
        fs::remove_file(&p).unwrap();
        fs::write(&p, []).unwrap();
        assert!(assure_private_dir(&p).is_err());
        assert!(validate_metadata(
            true,
            false,
            unsafe { libc::geteuid() }.wrapping_add(1),
            0o700
        )
        .is_err());
    }
    #[test]
    fn capture_file_removed_on_unwind() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("capture-test");
        fs::write(&p, b"synthetic").unwrap();
        let _ = std::panic::catch_unwind(|| {
            let _cleanup = RemoveOnDrop(p.clone());
            panic!("synthetic");
        });
        assert!(!p.exists());
    }
    #[test]
    fn setgid_parent_and_inherited_sgid_are_handled_without_relaxing_access_bits() {
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let parent = t.path().join("sgid-parent");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o2700)).unwrap();
        let child = parent.join("private");
        assure_private_dir(&child).unwrap();
        let mode = fs::symlink_metadata(&child).unwrap().mode() & 0o7777;
        assert_eq!(mode, 0o700);
        assure_private_dir(&child).unwrap();
        let uid = unsafe { libc::geteuid() };
        assert!(validate_metadata(true, false, uid, 0o2700).is_ok());
        assert_eq!(
            validate_metadata(true, false, uid, 0o2750),
            Err(Failure::UnsafeStorage)
        );
        assert_eq!(
            validate_metadata(true, false, uid, 0o4700),
            Err(Failure::UnsafeStorage)
        );
        assert_eq!(
            validate_metadata(true, false, uid, 0o1700),
            Err(Failure::UnsafeStorage)
        );
    }

    #[test]
    fn config_dir_path_validates_private_dir_and_rejects_unsafe() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("private-cfg");
        assert_eq!(config_dir_path(&p), Ok(p.clone()));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(config_dir_path(&p), Err(Failure::UnsafeStorage));

        let link = t.path().join("link-cfg");
        symlink(t.path(), &link).unwrap();
        assert_eq!(config_dir_path(&link), Err(Failure::UnsafeStorage));
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn assure_private_dir_creates_missing_nested_parents() {
        let t = tempfile::tempdir().unwrap();
        let leaf = t
            .path()
            .join("missing")
            .join("share")
            .join("ca.clipocr.desktop");
        assure_private_dir(&leaf).unwrap();
        assert!(leaf.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let mode = fs::symlink_metadata(&leaf).unwrap().mode() & 0o7777;
            assert!(mode == 0o700 || mode == 0o2700, "unexpected mode {mode:#o}");
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_assure_private_dir_verifies_existing_dacl_and_rejects_inherited() {
        let t = tempfile::tempdir().unwrap();
        // Fresh directory gets owner-only protected DACL and passes revalidation.
        let private = t.path().join("private");
        assure_private_dir(&private).unwrap();
        assure_private_dir(&private).unwrap();

        // Pre-existing directory with default inherited ACLs must be rejected.
        let inherited = t.path().join("preexisting-inherited");
        fs::create_dir(&inherited).unwrap();
        assert_eq!(assure_private_dir(&inherited), Err(Failure::UnsafeStorage));

        // Regular file at target path is rejected.
        let file = t.path().join("not-a-dir");
        fs::write(&file, b"x").unwrap();
        assert_eq!(assure_private_dir(&file), Err(Failure::UnsafeStorage));
    }

    #[test]
    fn config_dir_path_returns_validated_private_directory() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("cfg-dir");
        assert_eq!(config_dir_path(&dir), Ok(dir.clone()));
        assert!(dir.is_dir());
    }
}
