use std::path::{Path, PathBuf};

use crate::cli::FatSymlinkPolicy;
use crate::error::{Error, Result};
use crate::metadata::{apply_file_metadata, FileMetadata};
use crate::rootfs::RootDir;
use crate::stats::Warning;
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

#[derive(Debug, PartialEq, Eq)]
pub enum SymlinkOutcome {
    Created,
    Skipped { warning: Option<Warning> },
    Deferred,
}

/// Handles a symlink entry during archive parsing according to filesystem capability and policy.
/// Returns Ok(SymlinkOutcome) describing the action taken, or an Error if creation or policy fails.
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
) -> Result<SymlinkOutcome> {
    if supports_symlinks {
        // Jailed creation: parents are resolved inside the root and an existing entry is replaced.
        root.symlink(link_path, raw_target)?;
        return Ok(SymlinkOutcome::Created);
    }

    // Filesystem does NOT support symlinks (e.g. FAT32 /boot ESP)
    match policy {
        FatSymlinkPolicy::Error => Err(Error::Unsupported {
            what: format!(
                "Symlink '{}' -> '{}' not supported on target filesystem (e.g. FAT /boot). Use --fat-symlinks=copy to resolve as regular file copies.",
                link_path.display(),
                raw_target.display()
            ),
        }),
        FatSymlinkPolicy::Warn => Ok(SymlinkOutcome::Skipped {
            warning: Some(Warning(format!(
                "skipping symlink '{}' -> '{}' on filesystem without symlink support",
                link_path.display(),
                raw_target.display()
            ))),
        }),
        FatSymlinkPolicy::Skip => Ok(SymlinkOutcome::Skipped { warning: None }),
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
            Ok(SymlinkOutcome::Deferred)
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
) -> Result<u64> {
    let mut resolved_count = 0u64;

    for item in deferred {
        let mut source = root
            .open_symlink_target(&item.link_path, &item.raw_target)
            .map_err(|e| {
                e.prefix_context(format!(
                    "resolve FAT symlink '{}'",
                    item.link_path.display()
                ))
            })?;
        let meta = source
            .metadata()
            .map_err(|e| Error::io("stat symlink source", Some(item.raw_target.clone()), e))?;
        if !meta.is_file() {
            return Err(Error::io(
                "resolve FAT symlink",
                Some(item.link_path.clone()),
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "FAT symlink '{}' -> '{}' does not point to a regular file",
                        item.link_path.display(),
                        item.raw_target.display()
                    ),
                ),
            ));
        }

        let name = item.link_path.file_name().ok_or_else(|| {
            Error::io(
                "resolve destination",
                Some(item.link_path.clone()),
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "symlink path has no file name",
                ),
            )
        })?;
        let parent = root.ensure_parent(&item.link_path)?;
        let (mut dest, _) = root.create_file(&parent, name, item.mode & 0o7777)?;
        std::io::copy(&mut source, &mut dest)
            .map_err(|e| Error::io("copy file data", Some(item.link_path.clone()), e))?;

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
        let err = result.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            err.raw_os_error(),
            Some(rustix::io::Errno::NOENT.raw_os_error())
        );
        let link_str = boot_dir.join("vmlinuz").display().to_string();
        let target_str = "nonexistent-kernel";
        let msg = err.to_string();
        assert_eq!(
            msg.matches(&link_str).count(),
            1,
            "link path must appear exactly once in '{msg}'"
        );
        assert_eq!(
            msg.matches(target_str).count(),
            1,
            "target path must appear exactly once in '{msg}'"
        );
    }

    #[test]
    fn test_handle_symlink_entry_outcomes() {
        let dir = tempdir().unwrap();
        let root = RootDir::open(dir.path()).unwrap();
        let link = dir.path().join("link");
        let target = Path::new("target");

        // Warn policy
        let mut def = Vec::new();
        let res = handle_symlink_entry(
            &root,
            &link,
            target,
            false,
            FatSymlinkPolicy::Warn,
            &mut def,
            0,
            0,
            0o755,
            Timestamp::from_secs(0),
        )
        .unwrap();
        assert_eq!(
            res,
            SymlinkOutcome::Skipped {
                warning: Some(Warning(format!(
                    "skipping symlink '{}' -> '{}' on filesystem without symlink support",
                    link.display(),
                    target.display()
                )))
            }
        );
        assert!(def.is_empty());

        // Skip policy
        let res = handle_symlink_entry(
            &root,
            &link,
            target,
            false,
            FatSymlinkPolicy::Skip,
            &mut def,
            0,
            0,
            0o755,
            Timestamp::from_secs(0),
        )
        .unwrap();
        assert_eq!(res, SymlinkOutcome::Skipped { warning: None });
        assert!(def.is_empty());

        // Copy policy
        let res = handle_symlink_entry(
            &root,
            &link,
            target,
            false,
            FatSymlinkPolicy::Copy,
            &mut def,
            0,
            0,
            0o755,
            Timestamp::from_secs(0),
        )
        .unwrap();
        assert_eq!(res, SymlinkOutcome::Deferred);
        assert_eq!(def.len(), 1);

        // Error policy
        let err = handle_symlink_entry(
            &root,
            &link,
            target,
            false,
            FatSymlinkPolicy::Error,
            &mut def,
            0,
            0,
            0o755,
            Timestamp::from_secs(0),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    }
}
