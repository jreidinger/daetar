use crate::rootfs::RootDir;
use crate::stats::OpCounters;
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

static IS_ROOT: AtomicBool = AtomicBool::new(false);

/// Detects process privilege level once at startup.
pub fn init_process_privileges() {
    let is_root = unsafe { libc::geteuid() == 0 };
    IS_ROOT.store(is_root, Ordering::Relaxed);
}

pub fn is_root() -> bool {
    IS_ROOT.load(Ordering::Relaxed)
}

#[derive(Debug, Clone)]
pub struct FileMetadata {
    pub uid: u64,
    pub gid: u64,
    pub mode: u32,
    pub mtime: i64,
    pub atime: Option<i64>,
    pub xattrs: HashMap<String, Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct DirMetadata {
    pub path: PathBuf,
    pub uid: u64,
    pub gid: u64,
    pub mode: u32,
    pub mtime: i64,
    pub atime: Option<i64>,
    pub xattrs: HashMap<String, Vec<u8>>,
}

/// Converts seconds since the epoch (possibly negative) to a `SystemTime`.
fn system_time(secs: i64) -> std::time::SystemTime {
    if secs >= 0 {
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64)
    } else {
        std::time::SystemTime::UNIX_EPOCH - std::time::Duration::from_secs(secs.unsigned_abs())
    }
}

/// Applies metadata to an open regular file in the strict kernel sequence:
/// 1. fchown (UID/GID) - must precede chmod and xattrs to avoid clearing setuid/caps
/// 2. fchmod (preserving S_ISUID, S_ISGID, S_ISVTX)
/// 3. fsetxattr (SELinux contexts, file capabilities, user xattrs)
/// 4. futimens (restore mtime and atime)
pub fn apply_file_metadata(
    file: &File,
    meta: &FileMetadata,
    ops: Option<&OpCounters>,
) -> std::io::Result<()> {
    let raw_fd = file.as_raw_fd();
    let is_root = is_root();

    // 1. fchown (UID/GID):
    // Checked once at startup: when running as root, newly created files are already
    // owned by root:root (uid=0, gid=0) via O_CREAT.
    // If the archive entry is also root:root (meta.uid == 0 && meta.gid == 0),
    // calling fchown is completely redundant and forces the kernel to take inode locks.
    // We only issue fchown if non-root ownership is requested, or if not running as root.
    let needs_chown = !is_root || meta.uid != 0 || meta.gid != 0;
    if needs_chown {
        if let Some(o) = ops {
            o.fchown_calls.fetch_add(1, Ordering::Relaxed);
        }
        let uid = nix::unistd::Uid::from_raw(meta.uid as u32);
        let gid = nix::unistd::Gid::from_raw(meta.gid as u32);
        if let Err(e) = nix::unistd::fchown(raw_fd, Some(uid), Some(gid)) {
            // If not running as root, ignore EPERM for chown
            if e != nix::errno::Errno::EPERM {
                return Err(std::io::Error::from_raw_os_error(e as i32));
            }
        }
    } else if let Some(o) = ops {
        o.fchown_skipped.fetch_add(1, Ordering::Relaxed);
    }

    // 2. fchmod:
    // With umask(0) set at startup, open(O_CREAT, mode) already applied the exact permissions.
    // On Linux, fchown strips S_ISUID (04000) and S_ISGID (02000).
    // We only need to call fchmod if:
    // a) fchown was executed (which might have stripped special bits), OR
    // b) special bits (setuid, setgid, sticky) are present in the target mode.
    let mode_bits = meta.mode & 0o7777;
    let needs_chmod = needs_chown || (mode_bits & 0o7000) != 0;
    if needs_chmod {
        if let Some(o) = ops {
            o.fchmod_calls.fetch_add(1, Ordering::Relaxed);
        }
        let mode = nix::sys::stat::Mode::from_bits_truncate(mode_bits);
        if let Err(e) = nix::sys::stat::fchmod(raw_fd, mode) {
            if e != nix::errno::Errno::EPERM {
                return Err(std::io::Error::from_raw_os_error(e as i32));
            }
        }
    } else if let Some(o) = ops {
        o.fchmod_skipped.fetch_add(1, Ordering::Relaxed);
    }

    // 3. fsetxattr (if any xattrs are present)
    if !meta.xattrs.is_empty() {
        if let Some(o) = ops {
            o.fsetxattr_calls
                .fetch_add(meta.xattrs.len() as u64, Ordering::Relaxed);
        }
        for (key, val) in &meta.xattrs {
            if let Err(e) = set_fd_xattr(raw_fd, key, val) {
                let raw_err = e.raw_os_error().unwrap_or(0);
                if raw_err != libc::ENOTSUP && raw_err != libc::EOPNOTSUPP && raw_err != libc::EPERM {
                    return Err(e);
                }
            }
        }
    }

    // 4. futimens (restore timestamps)
    if let Some(o) = ops {
        o.futimens_calls.fetch_add(1, Ordering::Relaxed);
    }
    let atime_system = system_time(meta.atime.unwrap_or(meta.mtime));
    let mtime_system = system_time(meta.mtime);

    let times = std::fs::FileTimes::new()
        .set_accessed(atime_system)
        .set_modified(mtime_system);
    if let Err(e) = file.set_times(times) {
        let raw_err = e.raw_os_error().unwrap_or(0);
        if raw_err != libc::EPERM && raw_err != libc::ENOTSUP && raw_err != libc::EOPNOTSUPP {
            return Err(e);
        }
    }

    Ok(())
}

/// Sets an extended attribute on an open file descriptor via libc
fn set_fd_xattr(fd: std::os::unix::io::RawFd, key: &str, val: &[u8]) -> std::io::Result<()> {
    use std::ffi::CString;
    let c_key = CString::new(key)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid xattr key"))?;

    let ret = unsafe {
        libc::fsetxattr(
            fd,
            c_key.as_ptr(),
            val.as_ptr() as *const libc::c_void,
            val.len(),
            0,
        )
    };

    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Applies directory metadata in reverse depth order so child writes never overwrite
/// parent directory mtimes. Each directory is opened inside the jailed root (never following a
/// symlink in its last component) and metadata is applied through the descriptor:
/// 1. fchown
/// 2. fchmod
/// 3. fsetxattr
/// 4. futimens
pub fn apply_deferred_directory_metadata(
    root: &RootDir,
    mut dirs: Vec<DirMetadata>,
) -> std::io::Result<()> {
    // Sort deepest first (longest path component count first, then reverse path)
    dirs.sort_by(|a, b| {
        b.path
            .components()
            .count()
            .cmp(&a.path.components().count())
            .then_with(|| b.path.cmp(&a.path))
    });

    let is_root = is_root();
    for dir in dirs {
        // A later archive entry may have replaced the directory by a file or symlink, or removed it.
        let fd = match root.open_dir(&dir.path, false) {
            Ok(fd) => fd,
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOENT) | Some(libc::ENOTDIR) | Some(libc::ELOOP)
                ) =>
            {
                continue
            }
            Err(e) => return Err(e),
        };
        let file = File::from(fd);
        let raw_fd = file.as_raw_fd();

        // 1. chown
        if !is_root || dir.uid != 0 || dir.gid != 0 {
            let uid = nix::unistd::Uid::from_raw(dir.uid as u32);
            let gid = nix::unistd::Gid::from_raw(dir.gid as u32);
            if let Err(e) = nix::unistd::fchown(raw_fd, Some(uid), Some(gid)) {
                if e != nix::errno::Errno::EPERM {
                    return Err(std::io::Error::from_raw_os_error(e as i32));
                }
            }
        }

        // 2. chmod
        let mode = nix::sys::stat::Mode::from_bits_truncate(dir.mode & 0o7777);
        if let Err(e) = nix::sys::stat::fchmod(raw_fd, mode) {
            if e != nix::errno::Errno::EPERM {
                return Err(std::io::Error::from_raw_os_error(e as i32));
            }
        }

        // 3. setxattr
        for (key, val) in &dir.xattrs {
            if let Err(e) = set_fd_xattr(raw_fd, key, val) {
                let raw_err = e.raw_os_error().unwrap_or(0);
                if raw_err != libc::ENOTSUP && raw_err != libc::EOPNOTSUPP && raw_err != libc::EPERM {
                    return Err(e);
                }
            }
        }

        // 4. futimens (restores directory mtime and atime last!)
        let times = std::fs::FileTimes::new()
            .set_accessed(system_time(dir.atime.unwrap_or(dir.mtime)))
            .set_modified(system_time(dir.mtime));
        if let Err(e) = file.set_times(times) {
            let raw_err = e.raw_os_error().unwrap_or(0);
            if raw_err != libc::EPERM && raw_err != libc::ENOTSUP && raw_err != libc::EOPNOTSUPP {
                return Err(e);
            }
        }
    }

    Ok(())
}

/// Parses PAX extended attributes from a tar entry, extracting security.selinux, capabilities, etc.
pub fn parse_pax_xattrs<R: std::io::Read>(entry: &mut tar::Entry<R>) -> HashMap<String, Vec<u8>> {
    let mut xattrs = HashMap::new();

    if let Ok(Some(exts)) = entry.pax_extensions() {
        for ext in exts.flatten() {
            if let Ok(key) = ext.key() {
                // SCHILY.xattr.<name> or LIBARCHIVE.xattr.<name>
                let attr_name = if let Some(stripped) = key.strip_prefix("SCHILY.xattr.") {
                    stripped
                } else if let Some(stripped) = key.strip_prefix("LIBARCHIVE.xattr.") {
                    stripped
                } else {
                    continue;
                };

                let val = ext.value_bytes();
                xattrs.insert(attr_name.to_string(), val.to_vec());
            }
        }
    }

    xattrs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    #[test]
    fn test_file_metadata_ordering() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test_file.txt");
        let file = File::create(&file_path).unwrap();

        let meta = FileMetadata {
            uid: 1000,
            gid: 1000,
            mode: 0o644,
            mtime: 1700000000,
            atime: Some(1700000000),
            xattrs: HashMap::new(),
        };

        apply_file_metadata(&file, &meta, None).unwrap();
        drop(file);

        let stat = std::fs::metadata(&file_path).unwrap();
        assert_eq!(stat.permissions().mode() & 0o777, 0o644);
    }

    #[test]
    fn test_deferred_dir_ordering() {
        let dir = tempdir().unwrap();
        let parent = dir.path().join("a");
        let child = parent.join("b");

        std::fs::create_dir_all(&child).unwrap();

        let dir_metas = vec![
            DirMetadata {
                path: parent.clone(),
                uid: 1000,
                gid: 1000,
                mode: 0o750,
                mtime: 1700000000,
                atime: None,
                xattrs: HashMap::new(),
            },
            DirMetadata {
                path: child.clone(),
                uid: 1000,
                gid: 1000,
                mode: 0o700,
                mtime: 1700000010,
                atime: None,
                xattrs: HashMap::new(),
            },
        ];

        let root = RootDir::open(dir.path()).unwrap();
        apply_deferred_directory_metadata(&root, dir_metas).unwrap();

        let parent_stat = std::fs::metadata(&parent).unwrap();
        let child_stat = std::fs::metadata(&child).unwrap();

        assert_eq!(parent_stat.permissions().mode() & 0o777, 0o750);
        assert_eq!(child_stat.permissions().mode() & 0o777, 0o700);
    }
}
