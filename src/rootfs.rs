//! Jailed access to the extraction root.
//!
//! An archive may contain a symlink such as `etc -> /` followed by an entry `etc/shadow`.
//! Resolving archive paths through the host filesystem would write outside `--target`
//! ("tar slip via symlink"). [`RootDir`] is the only place that touches the target tree by path:
//! every lookup is resolved *inside* the root, exactly like a `chroot` would, so legitimate
//! rootfs symlinks (`/bin -> usr/bin`, `/lib64 -> /usr/lib64`) keep working while escapes are
//! impossible.
//!
//! Resolution uses `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)`, which needs Linux 5.6+.
//! There is deliberately no fallback: a hand-written path walk is exactly the kind of code that
//! hides TOCTOU bugs, so [`RootDir::open`] panics if the kernel cannot do it.
//!
//! Per-file cost is unchanged: callers resolve a parent directory once, keep the returned fd,
//! and create every file in it with a single `openat(fd, name, O_CREAT | O_EXCL | O_NOFOLLOW)`.

use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, CWD};
use rustix::io::Errno;

/// Mode of directories created implicitly or eagerly; final metadata is applied at stream end.
pub const DEFAULT_DIR_MODE: u32 = 0o755;

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);
const JAILED: ResolveFlags = ResolveFlags::IN_ROOT.union(ResolveFlags::NO_MAGICLINKS);

fn dir_mode() -> Mode {
    Mode::from_bits_truncate(DEFAULT_DIR_MODE as _)
}

/// Removes `name` below `parent` without following symlinks; directories are removed recursively.
fn remove_at(parent: impl AsFd, name: &OsStr) -> std::result::Result<(), Errno> {
    let parent = parent.as_fd();
    match fs::unlinkat(parent, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => return Ok(()),
        // Linux reports ISDIR for directories; POSIX permits PERM.
        Err(Errno::ISDIR) | Err(Errno::PERM) => {}
        Err(e) => return Err(e),
    }

    let dir = fs::openat(parent, name, DIR_FLAGS | OFlags::NOFOLLOW, Mode::empty())?;
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let child = entry.file_name().to_bytes();
        if matches!(child, b"." | b"..") {
            continue;
        }
        remove_at(&dir, OsStr::from_bytes(child))?;
    }
    fs::unlinkat(parent, name, AtFlags::REMOVEDIR)
}

fn is_dir_at(parent: impl AsFd, name: &OsStr) -> std::result::Result<bool, Errno> {
    let st = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    Ok(FileType::from_raw_mode(st.st_mode) == FileType::Directory)
}

/// Kind of special file created by [`RootDir::mknod`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Fifo,
    CharDevice,
    BlockDevice,
}

impl NodeKind {
    fn file_type(self) -> FileType {
        match self {
            NodeKind::Fifo => FileType::Fifo,
            NodeKind::CharDevice => FileType::CharacterDevice,
            NodeKind::BlockDevice => FileType::BlockDevice,
        }
    }
}

impl fmt::Display for NodeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            NodeKind::Fifo => "FIFO",
            NodeKind::CharDevice => "character device",
            NodeKind::BlockDevice => "block device",
        })
    }
}

/// Handle to the extraction root. Cheap to share between threads (`Arc<RootDir>`).
#[derive(Debug)]
pub struct RootDir {
    path: PathBuf,
    fd: OwnedFd,
}

impl RootDir {
    /// Opens `target` as the extraction root.
    ///
    /// # Panics
    /// If the kernel does not support `openat2` (Linux < 5.6, or blocked by a seccomp filter).
    pub fn open(target: &Path) -> Result<Self> {
        let fd = fs::openat(CWD, target, DIR_FLAGS, Mode::empty()).map_err(|e| {
            Error::io(
                "open target root",
                Some(target.to_path_buf()),
                io::Error::from(e),
            )
        })?;

        if let Err(e) = fs::openat2(&fd, ".", DIR_FLAGS, Mode::empty(), JAILED) {
            panic!(
                "daetar requires the openat2(2) system call (Linux 5.6 or newer) to extract \
                 archives safely, but it failed: {e}. Upgrade the kernel, or allow openat2 in the \
                 seccomp profile if running in a container."
            );
        }
        Ok(Self {
            path: target.to_path_buf(),
            fd,
        })
    }

    /// Absolute path of the root as given at construction.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Path of `abs` relative to the root; error if it lies outside.
    fn rel<'a>(&self, abs: &'a Path) -> Result<&'a Path> {
        abs.strip_prefix(&self.path).map_err(|_| {
            Error::io(
                "resolve path",
                Some(abs.to_path_buf()),
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "'{}' is outside the extraction root '{}'",
                        abs.display(),
                        self.path.display()
                    ),
                ),
            )
        })
    }

    /// Opens `rel` (relative to the root) resolving every symlink *inside* the root.
    /// With `follow_last == false` a symlink in the final component is not followed.
    fn open_in_root(
        &self,
        rel: &Path,
        flags: OFlags,
        follow_last: bool,
    ) -> std::result::Result<OwnedFd, Errno> {
        let mut flags = flags | OFlags::CLOEXEC;
        if !follow_last {
            flags |= OFlags::NOFOLLOW;
        }
        let rel = if rel.as_os_str().is_empty() {
            Path::new(".")
        } else {
            rel
        };
        fs::openat2(&self.fd, rel, flags, Mode::empty(), JAILED)
    }

    /// Opens the directory `abs` (which must be below the root).
    /// `follow_last = false` refuses a symlink in the final component.
    pub fn open_dir(&self, abs: &Path, follow_last: bool) -> Result<OwnedFd> {
        let rel = self.rel(abs)?;
        self.open_in_root(rel, DIR_FLAGS, follow_last).map_err(|e| {
            Error::io(
                "open directory",
                Some(rel.to_path_buf()),
                io::Error::from(e),
            )
        })
    }

    /// Opens the existing parent directory of `abs`.
    pub fn open_parent(&self, abs: &Path) -> Result<OwnedFd> {
        self.open_dir(Self::parent_of(abs)?, true)
    }

    fn parent_of(abs: &Path) -> Result<&Path> {
        abs.parent().ok_or_else(|| {
            Error::io(
                "resolve path",
                Some(abs.to_path_buf()),
                io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"),
            )
        })
    }

    /// `mkdir -p` confined to the root; returns the directory.
    pub fn ensure_dir_all(&self, abs_dir: &Path) -> Result<OwnedFd> {
        let rel = self.rel(abs_dir)?;
        match self.open_in_root(rel, DIR_FLAGS, true) {
            Ok(fd) => return Ok(fd),
            Err(Errno::NOENT) => {}
            Err(e) => {
                return Err(Error::io(
                    "open directory",
                    Some(rel.to_path_buf()),
                    io::Error::from(e),
                ))
            }
        }

        // Slow path, once per new directory: walk down from the root creating what is missing.
        let mut prefix = PathBuf::new();
        let mut dir = self
            .fd
            .try_clone()
            .map_err(|e| Error::io("clone root fd", Some(rel.to_path_buf()), e))?;
        for comp in rel.components() {
            let name = match comp {
                Component::Normal(n) => n,
                Component::CurDir => continue,
                _ => {
                    return Err(Error::io(
                        "ensure directory",
                        Some(abs_dir.to_path_buf()),
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("unexpected component in '{}'", abs_dir.display()),
                        ),
                    ))
                }
            };
            prefix.push(name);
            dir = match self.open_in_root(&prefix, DIR_FLAGS, true) {
                Ok(fd) => fd,
                Err(Errno::NOENT) => match fs::mkdirat(&dir, name, dir_mode()) {
                    Ok(()) => fs::openat(&dir, name, DIR_FLAGS | OFlags::NOFOLLOW, Mode::empty())
                        .map_err(|e| {
                        Error::io("open directory", Some(prefix.clone()), io::Error::from(e))
                    })?,
                    // Lost a race with another thread that created it first.
                    Err(Errno::EXIST) => {
                        self.open_in_root(&prefix, DIR_FLAGS, true).map_err(|e| {
                            Error::io("open directory", Some(prefix.clone()), io::Error::from(e))
                        })?
                    }
                    Err(e) => {
                        return Err(Error::io("mkdir", Some(prefix.clone()), io::Error::from(e)))
                    }
                },
                Err(e) => {
                    return Err(Error::io(
                        "open directory",
                        Some(prefix.clone()),
                        io::Error::from(e),
                    ))
                }
            };
        }
        Ok(dir)
    }

    /// Opens the parent directory of `abs`, creating missing ancestors.
    pub fn ensure_parent(&self, abs: &Path) -> Result<OwnedFd> {
        self.ensure_dir_all(Self::parent_of(abs)?)
    }

    /// File name of `abs`, rejecting the root itself (which has no parent inside the root).
    fn entry_name<'a>(&self, abs: &'a Path) -> Result<&'a OsStr> {
        if self.rel(abs)?.as_os_str().is_empty() {
            return Err(Error::io(
                "resolve entry",
                Some(abs.to_path_buf()),
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "operation not permitted on the extraction root itself",
                ),
            ));
        }
        abs.file_name().ok_or_else(|| {
            Error::io(
                "resolve entry",
                Some(abs.to_path_buf()),
                io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"),
            )
        })
    }

    /// Opens the existing parent directory of `abs` and returns it with the entry's file name,
    /// for `*at` operations on the entry itself (e.g. changing a symlink's own metadata).
    pub fn parent_and_name<'a>(&self, abs: &'a Path) -> Result<(OwnedFd, &'a OsStr)> {
        let name = self.entry_name(abs)?;
        Ok((self.open_parent(abs)?, name))
    }

    /// Creates the directory `abs`, replacing a non-directory entry. Existing directories are kept.
    pub fn create_dir(&self, abs: &Path) -> Result<()> {
        let rel = self.rel(abs)?;
        if rel.as_os_str().is_empty() {
            return Ok(());
        }
        let name = self.entry_name(abs)?;
        let parent = self.ensure_parent(abs)?;
        let rel_buf = rel.to_path_buf();
        match fs::mkdirat(&parent, name, dir_mode()) {
            Err(Errno::EXIST) => {
                let is_dir = is_dir_at(&parent, name).map_err(|e| {
                    Error::io("stat directory", Some(rel_buf.clone()), io::Error::from(e))
                })?;
                if !is_dir {
                    remove_at(&parent, name).map_err(|e| {
                        Error::io(
                            "remove existing file",
                            Some(rel_buf.clone()),
                            io::Error::from(e),
                        )
                    })?;
                    fs::mkdirat(&parent, name, dir_mode())
                        .map_err(|e| Error::io("mkdir", Some(rel_buf), io::Error::from(e)))?;
                }
                Ok(())
            }
            Err(e) => Err(Error::io("mkdir", Some(rel_buf), io::Error::from(e))),
            Ok(()) => Ok(()),
        }
    }

    /// Creates the symlink `abs_link -> target`, replacing whatever is there.
    /// The target string is stored verbatim; it is only ever resolved inside the root.
    pub fn symlink(&self, abs_link: &Path, target: &Path) -> Result<()> {
        let rel = self.rel(abs_link)?;
        let name = self.entry_name(abs_link)?;
        let parent = self.ensure_parent(abs_link)?;
        let rel_buf = rel.to_path_buf();
        match fs::symlinkat(target, &parent, name) {
            Err(Errno::EXIST) => {
                remove_at(&parent, name).map_err(|e| {
                    Error::io(
                        "remove existing entry",
                        Some(rel_buf.clone()),
                        io::Error::from(e),
                    )
                })?;
                fs::symlinkat(target, &parent, name)
                    .map_err(|e| Error::io("symlink", Some(rel_buf), io::Error::from(e)))?;
                Ok(())
            }
            Err(e) => Err(Error::io("symlink", Some(rel_buf), io::Error::from(e))),
            Ok(()) => Ok(()),
        }
    }

    /// Creates a FIFO or device node at `abs`, replacing whatever is there. Device nodes need
    /// `CAP_MKNOD`; the kernel's `EPERM` is returned to the caller unchanged.
    pub fn mknod(
        &self,
        abs: &Path,
        kind: NodeKind,
        mode: u32,
        major: u32,
        minor: u32,
    ) -> Result<()> {
        let rel = self.rel(abs)?;
        let name = self.entry_name(abs)?;
        let parent = self.ensure_parent(abs)?;
        let mode = Mode::from_bits_truncate((mode & 0o7777) as _);
        let dev = fs::makedev(major, minor);
        let rel_buf = rel.to_path_buf();
        match fs::mknodat(&parent, name, kind.file_type(), mode, dev) {
            Err(Errno::EXIST) => {
                remove_at(&parent, name).map_err(|e| {
                    Error::io(
                        "remove existing entry",
                        Some(rel_buf.clone()),
                        io::Error::from(e),
                    )
                })?;
                fs::mknodat(&parent, name, kind.file_type(), mode, dev)
                    .map_err(|e| Error::io("mknod", Some(rel_buf), io::Error::from(e)))?;
                Ok(())
            }
            Err(e) => Err(Error::io("mknod", Some(rel_buf), io::Error::from(e))),
            Ok(()) => Ok(()),
        }
    }

    /// Creates `abs_link` as a hard link to the existing `abs_target`, replacing `abs_link`.
    pub fn hard_link(&self, abs_target: &Path, abs_link: &Path) -> Result<()> {
        if abs_target == abs_link {
            return Ok(());
        }
        let rel_link = self.rel(abs_link)?;
        let tname = self.entry_name(abs_target)?;
        let lname = self.entry_name(abs_link)?;
        let tparent = self.open_parent(abs_target)?;
        let lparent = self.ensure_parent(abs_link)?;
        let rel_buf = rel_link.to_path_buf();
        // Flags empty: never follow a symlink at the final component.
        match fs::linkat(&tparent, tname, &lparent, lname, AtFlags::empty()) {
            Err(Errno::EXIST) => {
                remove_at(&lparent, lname).map_err(|e| {
                    Error::io(
                        "remove existing entry",
                        Some(rel_buf.clone()),
                        io::Error::from(e),
                    )
                })?;
                fs::linkat(&tparent, tname, &lparent, lname, AtFlags::empty())
                    .map_err(|e| Error::io("link", Some(rel_buf), io::Error::from(e)))?;
                Ok(())
            }
            Err(e) => Err(Error::io("link", Some(rel_buf), io::Error::from(e))),
            Ok(()) => Ok(()),
        }
    }

    /// Creates the regular file `name` in `parent` with `O_CREAT | O_EXCL` (never following a
    /// symlink). An existing entry is removed and creation retried; the flag reports whether that
    /// happened.
    pub fn create_file(&self, parent: impl AsFd, name: &OsStr, mode: u32) -> Result<(File, bool)> {
        const FLAGS: OFlags = OFlags::CREATE
            .union(OFlags::EXCL)
            .union(OFlags::WRONLY)
            .union(OFlags::CLOEXEC)
            .union(OFlags::NOFOLLOW);
        let parent = parent.as_fd();
        let mode = Mode::from_bits_truncate(mode as _);
        let path = PathBuf::from(name);
        match fs::openat(parent, name, FLAGS, mode) {
            Ok(fd) => Ok((File::from(fd), false)),
            Err(Errno::EXIST) => {
                remove_at(parent, name).map_err(|e| {
                    Error::io(
                        "remove existing file",
                        Some(path.clone()),
                        io::Error::from(e),
                    )
                })?;
                let fd = fs::openat(parent, name, FLAGS, mode)
                    .map_err(|e| Error::io("create file", Some(path), io::Error::from(e)))?;
                Ok((File::from(fd), true))
            }
            Err(e) => Err(Error::io("create file", Some(path), io::Error::from(e))),
        }
    }

    /// Opens `abs` for reading, following symlinks but only inside the root.
    pub fn open_read(&self, abs: &Path) -> Result<File> {
        let rel = self.rel(abs)?;
        let fd = self
            .open_in_root(rel, OFlags::RDONLY, true)
            .map_err(|e| Error::io("open file", Some(rel.to_path_buf()), io::Error::from(e)))?;
        Ok(File::from(fd))
    }

    /// Resolves `link_target` of a symlink stored at `abs_link` (relative targets start at the
    /// link's directory, absolute ones at the root) and opens it for reading, inside the root.
    ///
    /// The link's directory is computed lexically, which only matters for pathological `..`
    /// chains through other symlinks; the result can never leave the root.
    pub fn open_symlink_target(&self, abs_link: &Path, link_target: &Path) -> Result<File> {
        let lookup = if link_target.is_absolute() {
            link_target.to_path_buf()
        } else {
            self.rel(abs_link)?
                .parent()
                .unwrap_or(Path::new(""))
                .join(link_target)
        };
        let lookup: PathBuf = lookup
            .components()
            .filter(|c| !matches!(c, Component::RootDir))
            .collect();
        let fd = self
            .open_in_root(&lookup, OFlags::RDONLY, true)
            .map_err(|e| Error::io("open symlink target", Some(lookup), io::Error::from(e)))?;
        Ok(File::from(fd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::fs::symlink;
    use tempfile::{tempdir, TempDir};

    /// A root directory nested in a scratch dir, so tests can place "host" files next to it.
    fn setup() -> (TempDir, RootDir) {
        let outer = tempdir().unwrap();
        let root = outer.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let rd = RootDir::open(&root).unwrap();
        (outer, rd)
    }

    fn write(rd: &RootDir, abs: &Path, data: &[u8]) {
        let parent = rd.ensure_parent(abs).unwrap();
        let (mut f, _) = rd
            .create_file(&parent, abs.file_name().unwrap(), 0o644)
            .unwrap();
        f.write_all(data).unwrap();
    }

    #[test]
    fn absolute_symlink_is_resolved_inside_root() {
        let (outer, rd) = setup();
        let outside = outer.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, rd.path().join("escape")).unwrap();

        // Chroot-style, `escape` points at <root>/<host path>, which does not exist: refused.
        assert!(rd.ensure_parent(&rd.path().join("escape/pwned")).is_err());
        assert!(!outside.join("pwned").exists(), "escaped the root");

        // Once the in-root equivalent exists, the write lands there and never on the host.
        let mirrored = rd.path().join(outside.strip_prefix("/").unwrap());
        std::fs::create_dir_all(&mirrored).unwrap();
        write(&rd, &rd.path().join("escape/pwned"), b"x");
        assert!(mirrored.join("pwned").exists());
        assert!(!outside.join("pwned").exists(), "escaped the root");
    }

    #[test]
    fn dotdot_symlink_cannot_climb_out() {
        let (outer, rd) = setup();
        let outside = outer.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        symlink("../outside", rd.path().join("escape")).unwrap();

        // `..` is clamped at the root, so the link means <root>/outside, which does not exist.
        assert!(rd.ensure_parent(&rd.path().join("escape/pwned")).is_err());
        assert!(!outside.join("pwned").exists(), "escaped the root");

        std::fs::create_dir(rd.path().join("outside")).unwrap();
        write(&rd, &rd.path().join("escape/pwned"), b"x");
        assert!(rd.path().join("outside/pwned").exists());
        assert!(!outside.join("pwned").exists(), "escaped the root");
    }

    #[test]
    fn legitimate_directory_symlinks_work() {
        let (_outer, rd) = setup();
        std::fs::create_dir_all(rd.path().join("usr/bin")).unwrap();
        symlink("usr/bin", rd.path().join("bin")).unwrap();
        symlink("/usr/bin", rd.path().join("sbin")).unwrap();

        write(&rd, &rd.path().join("bin/sh"), b"sh");
        write(&rd, &rd.path().join("sbin/ls"), b"ls");

        assert_eq!(std::fs::read(rd.path().join("usr/bin/sh")).unwrap(), b"sh");
        assert_eq!(std::fs::read(rd.path().join("usr/bin/ls")).unwrap(), b"ls");
    }

    #[test]
    fn symlink_loop_is_an_error() {
        let (_outer, rd) = setup();
        symlink("b", rd.path().join("a")).unwrap();
        symlink("a", rd.path().join("b")).unwrap();
        assert!(rd.open_dir(&rd.path().join("a"), true).is_err());
    }

    #[test]
    fn open_dir_can_refuse_final_symlink() {
        let (_outer, rd) = setup();
        std::fs::create_dir(rd.path().join("real")).unwrap();
        symlink("real", rd.path().join("link")).unwrap();
        assert!(rd.open_dir(&rd.path().join("link"), true).is_ok());
        assert!(rd.open_dir(&rd.path().join("link"), false).is_err());
    }

    #[test]
    fn ensure_dir_all_creates_missing_ancestors() {
        let (_outer, rd) = setup();
        rd.ensure_dir_all(&rd.path().join("a/b/c")).unwrap();
        assert!(rd.path().join("a/b/c").is_dir());
        rd.ensure_dir_all(&rd.path().join("a/b/c")).unwrap();
    }

    #[test]
    fn create_dir_replaces_files_and_symlinks() {
        let (_outer, rd) = setup();
        std::fs::write(rd.path().join("f"), b"x").unwrap();
        rd.create_dir(&rd.path().join("f")).unwrap();
        assert!(rd.path().join("f").is_dir());

        symlink("f", rd.path().join("l")).unwrap();
        rd.create_dir(&rd.path().join("l")).unwrap();
        assert!(!rd.path().join("l").is_symlink() && rd.path().join("l").is_dir());

        // Existing directories (and the root itself) are left alone.
        rd.create_dir(&rd.path().join("f")).unwrap();
        rd.create_dir(rd.path()).unwrap();
    }

    #[test]
    fn create_file_replaces_existing_trees() {
        let (_outer, rd) = setup();
        std::fs::create_dir_all(rd.path().join("d/sub")).unwrap();
        std::fs::write(rd.path().join("d/sub/x"), b"x").unwrap();
        let parent = rd.ensure_parent(&rd.path().join("d")).unwrap();
        let (_, retried) = rd.create_file(&parent, OsStr::new("d"), 0o600).unwrap();
        assert!(retried);
        assert!(rd.path().join("d").is_file());
    }

    #[test]
    fn symlink_and_hard_link_replace_existing() {
        let (_outer, rd) = setup();
        write(&rd, &rd.path().join("target"), b"data");
        std::fs::write(rd.path().join("old"), b"old").unwrap();

        rd.hard_link(&rd.path().join("target"), &rd.path().join("old"))
            .unwrap();
        assert_eq!(std::fs::read(rd.path().join("old")).unwrap(), b"data");

        rd.symlink(&rd.path().join("old"), Path::new("target"))
            .unwrap();
        assert_eq!(
            std::fs::read_link(rd.path().join("old")).unwrap(),
            Path::new("target")
        );

        // Linking a path to itself must never delete it.
        rd.hard_link(&rd.path().join("target"), &rd.path().join("target"))
            .unwrap();
        assert_eq!(std::fs::read(rd.path().join("target")).unwrap(), b"data");
    }

    #[test]
    fn mknod_creates_fifo_and_replaces_existing() {
        use std::os::unix::fs::FileTypeExt;
        let (_outer, rd) = setup();
        std::fs::write(rd.path().join("pipe"), b"old").unwrap();
        rd.mknod(&rd.path().join("pipe"), NodeKind::Fifo, 0o600, 0, 0)
            .unwrap();
        assert!(std::fs::symlink_metadata(rd.path().join("pipe"))
            .unwrap()
            .file_type()
            .is_fifo());

        // Missing parents are created.
        rd.mknod(&rd.path().join("a/b/pipe2"), NodeKind::Fifo, 0o600, 0, 0)
            .unwrap();
        assert!(rd.path().join("a/b/pipe2").exists());
    }

    #[test]
    fn mknod_device_needs_privileges() {
        use std::os::unix::fs::FileTypeExt;
        let (_outer, rd) = setup();
        let result = rd.mknod(&rd.path().join("null"), NodeKind::CharDevice, 0o666, 1, 3);
        if rustix::process::geteuid().is_root() {
            result.unwrap();
            assert!(std::fs::symlink_metadata(rd.path().join("null"))
                .unwrap()
                .file_type()
                .is_char_device());
        } else {
            assert_eq!(
                result.unwrap_err().raw_os_error(),
                Some(rustix::io::Errno::PERM.raw_os_error())
            );
        }
    }

    #[test]
    fn open_symlink_target_is_jailed() {
        let (outer, rd) = setup();
        std::fs::write(outer.path().join("secret"), b"host").unwrap();
        write(&rd, &rd.path().join("boot/vmlinuz-1"), b"kernel");

        let link = rd.path().join("boot/vmlinuz");
        let mut s = String::new();
        rd.open_symlink_target(&link, Path::new("vmlinuz-1"))
            .unwrap()
            .read_to_string(&mut s)
            .unwrap();
        assert_eq!(s, "kernel");

        // `../../secret` is clamped at the root, so the host file is unreachable.
        let err = rd
            .open_symlink_target(&link, Path::new("../../secret"))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn paths_outside_root_are_rejected() {
        let (outer, rd) = setup();
        assert!(rd.open_dir(outer.path(), true).is_err());
    }
}
