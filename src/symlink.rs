use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use crate::cli::FatSymlinkPolicy;
use crate::metadata::{apply_file_metadata, FileMetadata};
use crate::security::jail_symlink_target;

#[derive(Debug, Clone)]
pub struct DeferredFatSymlink {
    pub link_path: PathBuf,
    pub raw_target: PathBuf,
    pub uid: u64,
    pub gid: u64,
    pub mode: u32,
    pub mtime: i64,
}

/// Handles a symlink entry during archive parsing according to filesystem capability and policy.
/// Returns Ok(true) if handled immediately, Ok(false) if deferred or skipped.
#[allow(clippy::too_many_arguments)]
pub fn handle_symlink_entry(
    _target_root: &Path,
    link_path: &Path,
    raw_target: &Path,
    supports_symlinks: bool,
    policy: FatSymlinkPolicy,
    deferred: &mut Vec<DeferredFatSymlink>,
    uid: u64,
    gid: u64,
    mode: u32,
    mtime: i64,
) -> std::io::Result<bool> {
    if supports_symlinks {
        // Optimistic symlink creation:
        // Attempt symlink creation directly. Only if it fails (e.g. existing stale symlink or missing parent)
        // do we remove the existing entry or ensure parent directory, avoiding 24,000+ phantom unlink() calls.
        if let Err(e) = symlink(raw_target, link_path) {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                if link_path.is_dir() {
                    let _ = std::fs::remove_dir_all(link_path);
                } else {
                    let _ = std::fs::remove_file(link_path);
                }
                symlink(raw_target, link_path)?;
            } else if e.kind() == std::io::ErrorKind::NotFound {
                if let Some(parent) = link_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                symlink(raw_target, link_path)?;
            } else {
                return Err(e);
            }
        }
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

/// Resolves all deferred FAT symlinks by copying target files onto the destination.
/// Resolves symlink chains and verifies the target exists within target_root.
pub fn resolve_deferred_fat_symlinks(
    target_root: &Path,
    deferred: Vec<DeferredFatSymlink>,
) -> std::io::Result<u64> {
    let mut resolved_count = 0u64;

    for item in deferred {
        if let Some(parent) = item.link_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Jail initial target path
        let initial_target = jail_symlink_target(target_root, &item.link_path, &item.raw_target)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string()))?;

        // Follow symlink chains (up to 16 hops to prevent circular loops)
        let mut final_target = initial_target;
        let mut hops = 0;
        while final_target.is_symlink() {
            hops += 1;
            if hops > 16 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Symlink loop detected while resolving '{:?}'", item.link_path),
                ));
            }
            let link_dest = std::fs::read_link(&final_target)?;
            final_target = jail_symlink_target(target_root, &final_target, &link_dest)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string()))?;
        }

        if !final_target.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "Dangling FAT symlink target '{:?}' for symlink '{:?}'",
                    final_target, item.link_path
                ),
            ));
        }

        // Perform regular file copy onto the FAT destination
        std::fs::copy(&final_target, &item.link_path)?;

        // Apply metadata to copied file
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&item.link_path) {
            let meta = FileMetadata {
                uid: item.uid,
                gid: item.gid,
                mode: item.mode,
                mtime: item.mtime,
                atime: None,
                xattrs: std::collections::HashMap::new(),
            };
            let _ = apply_file_metadata(&file, &meta, None);
        }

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
            mtime: 1700000000,
        }];

        let count = resolve_deferred_fat_symlinks(target_root, deferred).unwrap();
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
            mtime: 1700000000,
        }];

        let result = resolve_deferred_fat_symlinks(target_root, deferred);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }
}
