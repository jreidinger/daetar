use std::path::{Component, Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub enum SecurityError {
    PathTraversal(PathBuf),
    InvalidPath(String),
    SymlinkJailBreach { link: PathBuf, target: PathBuf },
}

impl std::fmt::Display for SecurityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecurityError::PathTraversal(p) => {
                write!(
                    f,
                    "Tar Slip detected: archive path '{}' attempts to escape target root",
                    p.display()
                )
            }
            SecurityError::InvalidPath(msg) => write!(f, "Invalid archive path: {}", msg),
            SecurityError::SymlinkJailBreach { link, target } => {
                write!(
                    f,
                    "Symlink jail breach: link '{}' targets '{}' outside target root",
                    link.display(),
                    target.display()
                )
            }
        }
    }
}

impl std::error::Error for SecurityError {}

/// Sanitizes an archive entry path against Tar Slip attacks, returning an absolute destination path
/// guaranteed to reside strictly within `target_root`.
pub fn sanitize_archive_path(
    target_root: &Path,
    entry_path: &Path,
) -> Result<PathBuf, SecurityError> {
    let mut normalized_components = Vec::new();

    for component in entry_path.components() {
        match component {
            Component::Prefix(_) => {
                return Err(SecurityError::InvalidPath(format!(
                    "Windows prefix not permitted in Linux tar entry: '{}'",
                    entry_path.display()
                )));
            }
            Component::RootDir => {
                // In Linux tarballs, absolute paths like /etc/passwd are stripped of leading slash
                // and treated relative to target root.
                continue;
            }
            Component::CurDir => {
                // './foo' is ignored
                continue;
            }
            Component::ParentDir => {
                // '..' pops the last component; if empty, it attempts to escape target_root!
                if normalized_components.pop().is_none() {
                    return Err(SecurityError::PathTraversal(entry_path.to_path_buf()));
                }
            }
            Component::Normal(c) => {
                normalized_components.push(c);
            }
        }
    }

    if normalized_components.is_empty() {
        // Points to target_root itself
        return Ok(target_root.to_path_buf());
    }

    let mut dest = target_root.to_path_buf();
    for comp in normalized_components {
        dest.push(comp);
    }

    Ok(dest)
}

/// Jails a symlink target within `target_root`.
/// Handles both relative targets (`vmlinuz-6.x`) and chroot-absolute targets (`/boot/vmlinuz-6.x`).
pub fn jail_symlink_target(
    target_root: &Path,
    link_path: &Path,
    link_target: &Path,
) -> Result<PathBuf, SecurityError> {
    let base = if link_target.is_absolute() {
        // Absolute targets are jailed to target_root as chroot
        target_root.to_path_buf()
    } else {
        // Relative targets resolve from link parent
        link_path.parent().unwrap_or(target_root).to_path_buf()
    };

    let mut normalized = base.clone();
    for component in link_target.components() {
        match component {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => continue,
            Component::ParentDir => {
                // Ensure popping doesn't escape target_root
                if normalized == target_root || !normalized.starts_with(target_root) {
                    return Err(SecurityError::SymlinkJailBreach {
                        link: link_path.to_path_buf(),
                        target: link_target.to_path_buf(),
                    });
                }
                normalized.pop();
            }
            Component::Normal(c) => {
                normalized.push(c);
            }
        }
    }

    if !normalized.starts_with(target_root) {
        return Err(SecurityError::SymlinkJailBreach {
            link: link_path.to_path_buf(),
            target: link_target.to_path_buf(),
        });
    }

    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_valid_paths() {
        let root = Path::new("/mnt/target");

        assert_eq!(
            sanitize_archive_path(root, Path::new("usr/bin/ls")).unwrap(),
            PathBuf::from("/mnt/target/usr/bin/ls")
        );
        assert_eq!(
            sanitize_archive_path(root, Path::new("./usr/bin/ls")).unwrap(),
            PathBuf::from("/mnt/target/usr/bin/ls")
        );
        assert_eq!(
            sanitize_archive_path(root, Path::new("/etc/passwd")).unwrap(),
            PathBuf::from("/mnt/target/etc/passwd")
        );
        assert_eq!(
            sanitize_archive_path(root, Path::new("usr/lib/../bin/ls")).unwrap(),
            PathBuf::from("/mnt/target/usr/bin/ls")
        );
    }

    #[test]
    fn test_sanitize_tar_slip_rejection() {
        let root = Path::new("/mnt/target");

        assert!(matches!(
            sanitize_archive_path(root, Path::new("../evil.txt")),
            Err(SecurityError::PathTraversal(_))
        ));
        assert!(matches!(
            sanitize_archive_path(root, Path::new("usr/../../evil.txt")),
            Err(SecurityError::PathTraversal(_))
        ));
        assert!(matches!(
            sanitize_archive_path(root, Path::new("/../../../../etc/shadow")),
            Err(SecurityError::PathTraversal(_))
        ));
    }

    #[test]
    fn test_jail_symlink() {
        let root = Path::new("/mnt/target");
        let link = Path::new("/mnt/target/boot/vmlinuz");

        // Relative target inside boot
        let target_rel = Path::new("vmlinuz-6.11");
        assert_eq!(
            jail_symlink_target(root, link, target_rel).unwrap(),
            PathBuf::from("/mnt/target/boot/vmlinuz-6.11")
        );

        // Absolute target inside chroot
        let target_abs = Path::new("/boot/vmlinuz-6.11");
        assert_eq!(
            jail_symlink_target(root, link, target_abs).unwrap(),
            PathBuf::from("/mnt/target/boot/vmlinuz-6.11")
        );

        // Traversal escaping target root
        let target_escape = Path::new("../../etc/shadow");
        assert!(matches!(
            jail_symlink_target(root, link, target_escape),
            Err(SecurityError::SymlinkJailBreach { .. })
        ));
    }

    #[test]
    fn test_security_error_display() {
        let err = SecurityError::PathTraversal(PathBuf::from("../evil"));
        assert_eq!(
            err.to_string(),
            "Tar Slip detected: archive path '../evil' attempts to escape target root"
        );

        let err_jail = SecurityError::SymlinkJailBreach {
            link: PathBuf::from("a/b"),
            target: PathBuf::from("../../etc/shadow"),
        };
        assert_eq!(
            err_jail.to_string(),
            "Symlink jail breach: link 'a/b' targets '../../etc/shadow' outside target root"
        );
    }
}
