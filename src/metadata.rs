use crate::error::{Error, Result};
use crate::rootfs::RootDir;
use crate::stats::OpCounters;
use crate::timestamp::Timestamp;
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

static IS_ROOT: AtomicBool = AtomicBool::new(false);

/// Detects process privilege level once at startup.
pub fn init_process_privileges() {
    let is_root = rustix::process::geteuid().is_root();
    IS_ROOT.store(is_root, Ordering::Relaxed);
}

pub fn is_root() -> bool {
    IS_ROOT.load(Ordering::Relaxed)
}

/// How to treat `EPERM` when applying metadata.
///
/// `Strict`: running as root on a filesystem that supports ownership, where `EPERM` means a real
/// problem and must fail the extraction. `Tolerant`: an unprivileged run (cannot change owners
/// by design) or a mount without POSIX ownership (FAT, network), where it is expected.
/// `ENOTSUP` (the filesystem cannot store that attribute) is tolerated in both modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionPolicy {
    Strict,
    #[default]
    Tolerant,
}

impl PermissionPolicy {
    /// Policy for a mount, given whether it supports ownership (see `MountEntry`).
    pub fn for_mount(supports_ownership: bool) -> Self {
        if is_root() && supports_ownership {
            PermissionPolicy::Strict
        } else {
            PermissionPolicy::Tolerant
        }
    }

    /// True if an error with this `errno` should be ignored.
    fn tolerates(self, errno: i32) -> bool {
        let err = rustix::io::Errno::from_raw_os_error(errno);
        err == rustix::io::Errno::NOTSUP
            || err == rustix::io::Errno::OPNOTSUPP
            || (err == rustix::io::Errno::PERM && self == PermissionPolicy::Tolerant)
    }
}

#[derive(Debug, Clone)]
pub struct FileMetadata {
    pub uid: u64,
    pub gid: u64,
    pub mode: u32,
    pub mtime: Timestamp,
    pub xattrs: HashMap<String, Vec<u8>>,
    pub policy: PermissionPolicy,
}

#[derive(Debug, Clone)]
pub struct DirMetadata {
    pub path: PathBuf,
    pub uid: u64,
    pub gid: u64,
    pub mode: u32,
    pub mtime: Timestamp,
    pub xattrs: HashMap<String, Vec<u8>>,
    pub policy: PermissionPolicy,
}

/// Narrows a tar uid/gid to the kernel's 32-bit id; larger values cannot exist on Linux.
/// Note: POSIX fchown treats `(uid_t)-1` (`u32::MAX`) as a sentinel meaning "do not change",
/// so a tar header attribute equal to `u32::MAX` will leave ownership unchanged.
fn id_u32(value: u64, what: &'static str) -> Result<u32> {
    u32::try_from(value).map_err(|_| Error::Header {
        entry: PathBuf::new(),
        field: what,
        reason: format!("{what} {value} is out of range"),
    })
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
) -> Result<()> {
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
        let uid = id_u32(meta.uid, "uid")?;
        let gid = id_u32(meta.gid, "gid")?;
        if let Err(e) = std::os::unix::fs::fchown(file, Some(uid), Some(gid)) {
            // If not running as root, ignore EPERM for chown
            if !meta.policy.tolerates(e.raw_os_error().unwrap_or(0)) {
                return Err(Error::io("fchown", None, e));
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
        let perms = std::fs::Permissions::from_mode(mode_bits);
        if let Err(e) = file.set_permissions(perms) {
            if !meta.policy.tolerates(e.raw_os_error().unwrap_or(0)) {
                return Err(Error::io("fchmod", None, e));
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
            if let Err(e) = set_fd_xattr(file, key, val) {
                let raw_err = e.raw_os_error().unwrap_or(0);
                if !meta.policy.tolerates(raw_err) {
                    return Err(e);
                }
            }
        }
    }

    // 4. futimens (restore timestamps)
    if let Some(o) = ops {
        o.futimens_calls.fetch_add(1, Ordering::Relaxed);
    }
    // Like GNU tar, access time is set to the modification time.
    let when = meta.mtime.to_system_time();
    let times = std::fs::FileTimes::new()
        .set_accessed(when)
        .set_modified(when);
    if let Err(e) = file.set_times(times) {
        let raw_err = e.raw_os_error().unwrap_or(0);
        if !meta.policy.tolerates(raw_err) {
            return Err(Error::io("futimens", None, e));
        }
    }

    Ok(())
}

/// Metadata of an entry that is not opened as a file: symlinks, FIFOs and device nodes.
#[derive(Debug, Clone, Copy)]
pub struct NodeMetadata {
    pub uid: u64,
    pub gid: u64,
    /// `None` for symlinks, whose permission bits are meaningless on Linux.
    pub mode: Option<u32>,
    pub mtime: Timestamp,
    pub policy: PermissionPolicy,
}

/// Applies ownership, mode and timestamps to the entry `path` itself, never following a symlink
/// (so a symlink's target is untouched). Order matches files: chown, chmod, utimens.
pub fn apply_nofollow_metadata(root: &RootDir, path: &Path, meta: &NodeMetadata) -> Result<()> {
    use rustix::fs::{chmodat, chownat, utimensat, AtFlags, Mode, Timestamps};
    use rustix::fs::{Gid, Uid};

    let (dir, name) = root.parent_and_name(path)?;
    let path_buf = path.to_path_buf();
    let tolerate = |op: &'static str, res: std::result::Result<(), rustix::io::Errno>| match res {
        Err(e) if !meta.policy.tolerates(e.raw_os_error()) => {
            Err(Error::io(op, Some(path_buf.clone()), io::Error::from(e)))
        }
        _ => Ok(()),
    };

    // A newly created entry is already owned by the running user; only root can change that.
    if is_root() && (meta.uid != 0 || meta.gid != 0) {
        let uid = Uid::from_raw(id_u32(meta.uid, "uid")?);
        let gid = Gid::from_raw(id_u32(meta.gid, "gid")?);
        tolerate(
            "chownat",
            chownat(&dir, name, Some(uid), Some(gid), AtFlags::SYMLINK_NOFOLLOW),
        )?;
    }

    // Only used for nodes we just created, never for symlinks.
    if let Some(mode) = meta.mode {
        tolerate(
            "chmodat",
            chmodat(
                &dir,
                name,
                Mode::from_bits_truncate((mode & 0o7777) as _),
                AtFlags::empty(),
            ),
        )?;
    }

    let ts = rustix::fs::Timespec {
        tv_sec: meta.mtime.sec,
        tv_nsec: meta.mtime.nsec as _,
    };
    let times = Timestamps {
        last_access: ts,
        last_modification: ts,
    };
    tolerate(
        "utimensat",
        utimensat(&dir, name, &times, AtFlags::SYMLINK_NOFOLLOW),
    )
}

/// Sets an extended attribute on an open file descriptor via rustix
fn set_fd_xattr(fd: impl std::os::fd::AsFd, key: &str, val: &[u8]) -> Result<()> {
    rustix::fs::fsetxattr(fd, key, val, rustix::fs::XattrFlags::empty())
        .map_err(|e| Error::io(format!("fsetxattr '{key}'"), None, io::Error::from(e)))
}

/// Applies directory metadata in reverse depth order so child writes never overwrite
/// parent directory mtimes. Each directory is opened inside the jailed root (never following a
/// symlink in its last component) and metadata is applied through the descriptor:
/// 1. fchown
/// 2. fchmod
/// 3. fsetxattr
/// 4. futimens
pub fn apply_deferred_directory_metadata(root: &RootDir, mut dirs: Vec<DirMetadata>) -> Result<()> {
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
                    e.raw_os_error().map(rustix::io::Errno::from_raw_os_error),
                    Some(rustix::io::Errno::NOENT)
                        | Some(rustix::io::Errno::NOTDIR)
                        | Some(rustix::io::Errno::LOOP)
                ) =>
            {
                continue
            }
            Err(e) => return Err(e),
        };
        let file = File::from(fd);

        // 1. chown
        if !is_root || dir.uid != 0 || dir.gid != 0 {
            let uid = id_u32(dir.uid, "uid")?;
            let gid = id_u32(dir.gid, "gid")?;
            if let Err(e) = std::os::unix::fs::fchown(&file, Some(uid), Some(gid)) {
                if !dir.policy.tolerates(e.raw_os_error().unwrap_or(0)) {
                    return Err(Error::io("fchown", Some(dir.path.clone()), e));
                }
            }
        }

        // 2. chmod
        let perms = std::fs::Permissions::from_mode(dir.mode & 0o7777);
        if let Err(e) = file.set_permissions(perms) {
            if !dir.policy.tolerates(e.raw_os_error().unwrap_or(0)) {
                return Err(Error::io("fchmod", Some(dir.path.clone()), e));
            }
        }

        // 3. setxattr
        for (key, val) in &dir.xattrs {
            if let Err(e) = set_fd_xattr(&file, key, val) {
                let raw_err = e.raw_os_error().unwrap_or(0);
                if !dir.policy.tolerates(raw_err) {
                    return Err(e.with_path(dir.path.clone()));
                }
            }
        }

        // 4. futimens (restores directory mtime and atime last!)
        let times = std::fs::FileTimes::new()
            .set_accessed(dir.mtime.to_system_time())
            .set_modified(dir.mtime.to_system_time());
        if let Err(e) = file.set_times(times) {
            let raw_err = e.raw_os_error().unwrap_or(0);
            if !dir.policy.tolerates(raw_err) {
                return Err(Error::io("futimens", Some(dir.path.clone()), e));
            }
        }
    }

    Ok(())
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
            mtime: Timestamp::from_secs(1700000000),
            xattrs: HashMap::new(),
            policy: PermissionPolicy::Tolerant,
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
                mtime: Timestamp::from_secs(1700000000),
                xattrs: HashMap::new(),
                policy: PermissionPolicy::Tolerant,
            },
            DirMetadata {
                path: child.clone(),
                uid: 1000,
                gid: 1000,
                mode: 0o700,
                mtime: Timestamp::from_secs(1700000010),
                xattrs: HashMap::new(),
                policy: PermissionPolicy::Tolerant,
            },
        ];

        let root = RootDir::open(dir.path()).unwrap();
        apply_deferred_directory_metadata(&root, dir_metas).unwrap();

        let parent_stat = std::fs::metadata(&parent).unwrap();
        let child_stat = std::fs::metadata(&child).unwrap();

        assert_eq!(parent_stat.permissions().mode() & 0o777, 0o750);
        assert_eq!(child_stat.permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn nofollow_metadata_changes_the_link_not_its_target() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempdir().unwrap();
        let root = RootDir::open(dir.path()).unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"x").unwrap();
        std::fs::File::open(&target)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(Timestamp::from_secs(1_000_000_000).to_system_time()),
            )
            .unwrap();
        std::os::unix::fs::symlink("target", dir.path().join("link")).unwrap();

        let meta = NodeMetadata {
            uid: 0,
            gid: 0,
            mode: None,
            mtime: Timestamp::from_secs(1_700_000_000),
            policy: PermissionPolicy::Tolerant,
        };
        apply_nofollow_metadata(&root, &dir.path().join("link"), &meta).unwrap();

        let link_mtime = std::fs::symlink_metadata(dir.path().join("link"))
            .unwrap()
            .mtime();
        assert_eq!(link_mtime, 1_700_000_000);
        assert_eq!(
            std::fs::metadata(&target).unwrap().mtime(),
            1_000_000_000,
            "target was modified"
        );
    }

    #[test]
    fn nofollow_metadata_sets_mode_on_nodes() {
        let dir = tempdir().unwrap();
        let root = RootDir::open(dir.path()).unwrap();
        root.mknod(
            &dir.path().join("pipe"),
            crate::rootfs::NodeKind::Fifo,
            0o600,
            0,
            0,
        )
        .unwrap();

        let meta = NodeMetadata {
            uid: 0,
            gid: 0,
            mode: Some(0o660),
            mtime: Timestamp::from_secs(1_700_000_000),
            policy: PermissionPolicy::Tolerant,
        };
        apply_nofollow_metadata(&root, &dir.path().join("pipe"), &meta).unwrap();

        let st = std::fs::symlink_metadata(dir.path().join("pipe")).unwrap();
        assert_eq!(st.permissions().mode() & 0o7777, 0o660);
        assert_eq!(std::os::unix::fs::MetadataExt::mtime(&st), 1_700_000_000);
    }

    /// A non-root process cannot chown to another user: tolerated by default, fatal when strict.
    #[test]
    fn strict_policy_turns_eperm_into_an_error() {
        if rustix::process::geteuid().is_root() {
            return; // root can chown anywhere, so there is no EPERM to observe
        }
        let dir = tempdir().unwrap();
        let file = File::create(dir.path().join("f")).unwrap();
        let mut meta = FileMetadata {
            uid: 0,
            gid: 0,
            mode: 0o644,
            mtime: Timestamp::from_secs(0),
            xattrs: HashMap::new(),
            policy: PermissionPolicy::Tolerant,
        };
        // The process-wide root flag is unset here, so the chown to 0:0 is attempted and the
        // kernel refuses it (EPERM) for this unprivileged user.
        apply_file_metadata(&file, &meta, None).expect("tolerant policy ignores EPERM");
        meta.policy = PermissionPolicy::Strict;
        let err = apply_file_metadata(&file, &meta, None).expect_err("strict policy reports EPERM");
        assert_eq!(
            err.raw_os_error(),
            Some(rustix::io::Errno::PERM.raw_os_error())
        );
    }

    #[test]
    fn policy_for_mount_is_tolerant_without_ownership_support() {
        assert_eq!(
            PermissionPolicy::for_mount(false),
            PermissionPolicy::Tolerant
        );
        // ENOTSUP is never fatal; EPERM only under Strict.
        assert!(PermissionPolicy::Strict.tolerates(rustix::io::Errno::NOTSUP.raw_os_error()));
        assert!(!PermissionPolicy::Strict.tolerates(rustix::io::Errno::PERM.raw_os_error()));
        assert!(PermissionPolicy::Tolerant.tolerates(rustix::io::Errno::PERM.raw_os_error()));
        assert!(!PermissionPolicy::Tolerant.tolerates(rustix::io::Errno::IO.raw_os_error()));
    }

    #[test]
    fn ids_beyond_u32_are_rejected_not_truncated() {
        assert_eq!(id_u32(4_294_967_295, "uid").unwrap(), u32::MAX);
        // 2^32 would silently become 0 (root) with `as u32`.
        let err = id_u32(1 << 32, "uid").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_xattr_roundtrip_through_metadata() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("xattr_test");
        let file = File::create(&file_path).unwrap();

        let mut xattrs = HashMap::new();
        xattrs.insert("user.daetar.test".to_string(), b"hello_xattr".to_vec());

        let meta = FileMetadata {
            uid: 0,
            gid: 0,
            mode: 0o644,
            mtime: Timestamp::from_secs(0),
            xattrs,
            policy: PermissionPolicy::Tolerant,
        };

        // Try to apply metadata
        if let Err(e) = apply_file_metadata(&file, &meta, None) {
            println!("skipping xattr test: failed to apply xattr ({e})");
            return;
        }

        // Verify with rustix::fs::getxattr
        let mut buf = vec![0u8; 64];
        match rustix::fs::getxattr(&file_path, "user.daetar.test", &mut buf) {
            Ok(len) => {
                assert_eq!(&buf[..len], b"hello_xattr");
            }
            Err(e) if e == rustix::io::Errno::NOTSUP || e == rustix::io::Errno::PERM => {
                println!("skipping xattr assertion: filesystem does not support user xattrs ({e})");
            }
            Err(e) => panic!("unexpected getxattr error: {e}"),
        }
    }
}
