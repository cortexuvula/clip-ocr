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
fn apply_owner_only_dacl(path: &Path) -> Result<(), Failure> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::{PCWSTR, PWSTR},
        Win32::{
            Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS, GENERIC_ALL, HANDLE, HLOCAL},
            Security::{
                Authorization::{
                    SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W,
                    MULTIPLE_TRUSTEE_OPERATION, SET_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID,
                    TRUSTEE_IS_USER, TRUSTEE_W,
                },
                GetTokenInformation, TokenUser, ACL, CONTAINER_INHERIT_ACE,
                DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION,
                TOKEN_QUERY, TOKEN_USER,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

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
    struct LocalAclGuard(*mut ACL);
    impl Drop for LocalAclGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0.cast())));
                }
            }
        }
    }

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

    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: GENERIC_ALL.0,
        grfAccessMode: SET_ACCESS,
        grfInheritance: CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: MULTIPLE_TRUSTEE_OPERATION::default(),
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: PWSTR(sid.0.cast()),
        },
    };
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let acl_status = unsafe { SetEntriesInAclW(Some(&[ea]), None, &mut dacl) };
    let _acl_guard = LocalAclGuard(dacl);
    if acl_status != ERROR_SUCCESS || dacl.is_null() {
        return Err(Failure::UnsafeStorage);
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let set_status = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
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
    let m = fs::symlink_metadata(path).map_err(|_| Failure::UnsafeStorage)?;
    if !m.is_dir() || m.file_type().is_symlink() {
        return Err(Failure::UnsafeStorage);
    }
    #[cfg(target_os = "windows")]
    if created {
        apply_owner_only_dacl(path)?;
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
}
