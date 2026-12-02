use std::path::{Path, PathBuf};

use crate::cli::FatSymlinkPolicy;
use crate::metadata::{apply_file_metadata, FileMetadata};
use crate::rootfs::RootDir;
use crate::timestamp::Timestamp;

#[derive(Debug, Clone)]
pub struct DeferredFatSymlink {
    pub link_path: PathBuf,
    pub raw_target: PathBuf,
    pub uid: u64,
    pub gid: u64,
    pub mode: u32,
    pub mtime: Timestamp,
}

/// Handles a symlink entry during archive parsing according to filesystem capability and policy.
/// Returns Ok(true) if handled immediately, Ok(false) if deferred or skipped.
#[allow(clippy::too_many_arguments)]
pub fn handle_symlink_entry(
    root: &RootDir,
    link_path: &Path,
    raw_target: &Path,
    supports_symlinks: bool,
    policy: FatSymlinkPolicy,
    deferred: &mut Vec<DeferredFatSymlink>,
    uid: u64,
    gid: u64,
    mode: u32,
    mtime: Timestamp,
) -> std::io::Result<bool> {
    if supports_symlinks {
        // Jailed creation: parents are resolved inside the root and an existing entry is replaced.
        root.symlink(link_path, raw_target)?;
        return Ok(true);
    }

    // Filesystem does NOT support symlinks (e.g. FAT32 /boot ESP)
    match policy {
        FatSymlinkPolicy::Error => {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!(
                    "Symlink '{:?}' -> '{:?}' not supported on target filesystem (e.g. FAT /boot). Use --fat-symlinks=copy to resolve as regular file copies.",
                    link_path, raw_target
                ),
            ))
        }
        FatSymlinkPolicy::Warn => {
            eprintln!(
                "daetar: warning: skipping symlink '{:?}' -> '{:?}' on filesystem without symlink support",
                link_path, raw_target
            );
            Ok(false)
        }
        FatSymlinkPolicy::Skip => Ok(false),
        FatSymlinkPolicy::Copy => {
            // Defer copy resolution until all regular files have been extracted
            deferred.push(DeferredFatSymlink {
                link_path: link_path.to_path_buf(),
                raw_target: raw_target.to_path_buf(),
                uid,
                gid,
                mode,
                mtime,
            });
            Ok(false)
        }
    }
}

/// Resolves all deferred FAT symlinks by copying their targets onto the link paths.
///
/// Targets are resolved by the kernel *inside* the root (chains, `..` and absolute links
/// included), so a link can never make us read a host file.
pub fn resolve_deferred_fat_symlinks(
    root: &RootDir,
    deferred: Vec<DeferredFatSymlink>,
) -> std::io::Result<u64> {
    let mut resolved_count = 0u64;

    for item in deferred {
        let mut source = root
            .open_symlink_target(&item.link_path, &item.raw_target)
            .map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!(
                        "Cannot resolve FAT symlink '{:?}' -> '{:?}': {}",
                        item.link_path, item.raw_target, e
                    ),
                )
            })?;
        if !source.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "FAT symlink '{:?}' -> '{:?}' does not point to a regular file",
                    item.link_path, item.raw_target
                ),
            ));
        }

        let name = item.link_path.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "symlink path has no file name",
            )
        })?;
        let parent = root.ensure_parent(&item.link_path)?;
        let (mut dest, _) = root.create_file(&parent, name, item.mode & 0o7777)?;
        std::io::copy(&mut source, &mut dest)?;

        let meta = FileMetadata {
            uid: item.uid,
            gid: item.gid,
            mode: item.mode,
            mtime: item.mtime,
            xattrs: std::collections::HashMap::new(),
            // FAT cannot store ownership; other failures are real errors.
            policy: crate::metadata::PermissionPolicy::Tolerant,
        };
        apply_file_metadata(&dest, &meta, None)?;

        resolved_count += 1;
    }

    Ok(resolved_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_fat_symlink_copy_resolution() {
        let dir = tempdir().unwrap();
        let target_root = dir.path();

        let boot_dir = target_root.join("boot");
        std::fs::create_dir_all(&boot_dir).unwrap();

        // Create actual kernel binary
        let kernel_file = boot_dir.join("vmlinuz-6.11");
        std::fs::write(&kernel_file, b"kernel-data").unwrap();

        // Defer symlink /boot/vmlinuz -> vmlinuz-6.11
        let vmlinuz_link = boot_dir.join("vmlinuz");
        let deferred = vec![DeferredFatSymlink {
            link_path: vmlinuz_link.clone(),
            raw_target: PathBuf::from("vmlinuz-6.11"),
            uid: 0,
            gid: 0,
            mode: 0o755,
            mtime: Timestamp::from_secs(1700000000),
        }];

        let root = RootDir::open(target_root).unwrap();
        let count = resolve_deferred_fat_symlinks(&root, deferred).unwrap();
        assert_eq!(count, 1);

        assert!(vmlinuz_link.is_file());
        assert!(!vmlinuz_link.is_symlink());
        assert_eq!(std::fs::read(&vmlinuz_link).unwrap(), b"kernel-data");
    }

    #[test]
    fn test_dangling_fat_symlink_error() {
        let dir = tempdir().unwrap();
        let target_root = dir.path();
        let boot_dir = target_root.join("boot");
        std::fs::create_dir_all(&boot_dir).unwrap();

        let deferred = vec![DeferredFatSymlink {
            link_path: boot_dir.join("vmlinuz"),
            raw_target: PathBuf::from("nonexistent-kernel"),
            uid: 0,
            gid: 0,
            mode: 0o755,
            mtime: Timestamp::from_secs(1700000000),
        }];

        let root = RootDir::open(target_root).unwrap();
        let result = resolve_deferred_fat_symlinks(&root, deferred);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }
}
