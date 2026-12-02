use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use crate::cli::IoProfileMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountIoProfile {
    Parallel,
    Sequential,
}

#[derive(Debug, Clone)]
pub struct MountEntry {
    pub mount_point: PathBuf,
    pub fstype: String,
    pub major_minor: (u32, u32),
    pub supports_symlinks: bool,
    /// False where POSIX ownership/permission changes are refused or meaningless (FAT, network
    /// filesystems); permission errors on such mounts are not extraction failures.
    pub supports_ownership: bool,
    pub supports_fallocate: bool,
    pub io_profile: MountIoProfile,
}

impl MountEntry {
    pub fn default_for_path(path: &Path, cli_profile: IoProfileMode) -> Self {
        let (major_minor, rotational) = Self::inspect_path_device(path);

        let profile = match cli_profile {
            IoProfileMode::Parallel => MountIoProfile::Parallel,
            IoProfileMode::Sequential => MountIoProfile::Sequential,
            IoProfileMode::Auto => {
                if rotational.unwrap_or(false) {
                    MountIoProfile::Sequential
                } else {
                    MountIoProfile::Parallel
                }
            }
        };

        Self {
            mount_point: path.to_path_buf(),
            fstype: "detected".to_string(),
            major_minor,
            supports_symlinks: true,
            supports_ownership: true,
            supports_fallocate: profile != MountIoProfile::Sequential,
            io_profile: profile,
        }
    }

    fn inspect_path_device(path: &Path) -> ((u32, u32), Option<bool>) {
        use std::os::unix::fs::MetadataExt;
        if let Ok(stat) = std::fs::metadata(path) {
            let dev = stat.dev();
            let major = libc::major(dev) as u32;
            let minor = libc::minor(dev) as u32;
            let rot = MountTable::detect_rotational(major, minor);
            return ((major, minor), rot);
        }
        ((0, 0), None)
    }
}

#[derive(Debug, Clone)]
pub struct MountTable {
    pub entries: Vec<MountEntry>,
    pub default_entry: MountEntry,
}

impl MountTable {
    /// Discovers active mounts under and including `target_root` by reading `/proc/self/mountinfo`
    pub fn discover(target_root: &Path, cli_profile: IoProfileMode) -> std::io::Result<Self> {
        let mountinfo_path = Path::new("/proc/self/mountinfo");
        if !mountinfo_path.exists() {
            return Ok(Self {
                entries: Vec::new(),
                default_entry: MountEntry::default_for_path(target_root, cli_profile),
            });
        }

        let file = File::open(mountinfo_path)?;
        let reader = BufReader::new(file);
        let mut lines = Vec::new();
        for line in reader.lines() {
            lines.push(line?);
        }

        Ok(Self::parse_mountinfo_lines(&lines, target_root, cli_profile))
    }

    /// Parses lines from `/proc/self/mountinfo`
    pub fn parse_mountinfo_lines(lines: &[String], target_root: &Path, cli_profile: IoProfileMode) -> Self {
        let canonical_target = target_root.canonicalize().unwrap_or_else(|_| target_root.to_path_buf());
        let mut entries = Vec::new();

        for line in lines {
            if let Some(entry) = Self::parse_line(line, &canonical_target, cli_profile) {
                entries.push(entry);
            }
        }

        // Sort by mount point path length descending (deepest mounts first) for longest-prefix match
        entries.sort_by(|a, b| {
            b.mount_point
                .components()
                .count()
                .cmp(&a.mount_point.components().count())
                .then_with(|| b.mount_point.cmp(&a.mount_point))
        });

        // The default entry is the deepest mount covering canonical_target
        let default_entry = entries
            .iter()
            .find(|e| canonical_target.starts_with(&e.mount_point))
            .cloned()
            .unwrap_or_else(|| MountEntry::default_for_path(&canonical_target, cli_profile));

        Self {
            entries,
            default_entry,
        }
    }

    /// Resolves which mount point an archive destination path targets using longest-prefix match
    pub fn route<'a>(&'a self, path: &Path) -> &'a MountEntry {
        let mut best_match: Option<&'a MountEntry> = None;
        let mut best_depth = 0;

        for entry in &self.entries {
            if path.starts_with(&entry.mount_point) {
                let depth = entry.mount_point.components().count();
                if depth > best_depth {
                    best_depth = depth;
                    best_match = Some(entry);
                }
            }
        }

        best_match.unwrap_or(&self.default_entry)
    }

    /// Checks if any mount point under target is sequential (rotational HDD or NFS)
    pub fn has_rotational_mount(&self) -> bool {
        self.entries
            .iter()
            .any(|e| e.io_profile == MountIoProfile::Sequential)
            || self.default_entry.io_profile == MountIoProfile::Sequential
    }

    fn parse_line(line: &str, target_root: &Path, cli_profile: IoProfileMode) -> Option<MountEntry> {
        // Format: ID, ParentID, Major:Minor, Root, MountPoint, MountOptions, [Optional tags] - FsType, MountSource, SuperOptions
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 7 {
            return None;
        }

        let major_minor_str = parts[2];
        let mount_point = PathBuf::from(parts[4]);

        // Find separator '-'
        let sep_pos = parts.iter().position(|&p| p == "-")?;
        if parts.len() <= sep_pos + 1 {
            return None;
        }
        let fstype = parts[sep_pos + 1].to_ascii_lowercase();

        // Relevant mounts:
        // 1. Parent mounts covering target_root (e.g. /data-fast or /)
        // 2. Child mounts inside target_root (e.g. /data-fast/.../tmp/boot)
        if !target_root.starts_with(&mount_point) && !mount_point.starts_with(target_root) {
            return None;
        }

        let major_minor = Self::parse_major_minor(major_minor_str).unwrap_or((0, 0));
        let supports_symlinks = Self::check_symlink_support(&fstype);
        let supports_ownership = Self::check_ownership_support(&fstype);

        let io_profile = match cli_profile {
            IoProfileMode::Parallel => MountIoProfile::Parallel,
            IoProfileMode::Sequential => MountIoProfile::Sequential,
            IoProfileMode::Auto => {
                if Self::is_network_fs(&fstype) {
                    MountIoProfile::Sequential
                } else if let Some(rotational) = Self::detect_rotational(major_minor.0, major_minor.1) {
                    if rotational {
                        MountIoProfile::Sequential
                    } else {
                        MountIoProfile::Parallel
                    }
                } else {
                    MountIoProfile::Parallel
                }
            }
        };

        let mut supports_fallocate = Self::check_fallocate_support(&fstype);
        if io_profile == MountIoProfile::Sequential {
            supports_fallocate = false;
        }

        Some(MountEntry {
            mount_point,
            fstype,
            major_minor,
            supports_symlinks,
            supports_ownership,
            supports_fallocate,
            io_profile,
        })
    }

    fn parse_major_minor(s: &str) -> Option<(u32, u32)> {
        let mut split = s.split(':');
        let major = split.next()?.parse().ok()?;
        let minor = split.next()?.parse().ok()?;
        Some((major, minor))
    }

    pub fn check_symlink_support(fstype: &str) -> bool {
        !matches!(
            fstype,
            "vfat" | "msdos" | "fat" | "exfat" | "iso9660" | "udf"
        )
    }

    /// Whether `chown`/`chmod` are honored. FAT-like filesystems have no owners (`chown` fails with
    /// `EPERM` even for root unless it matches the mount options); network filesystems may squash
    /// root or map ids on the server.
    pub fn check_ownership_support(fstype: &str) -> bool {
        Self::check_symlink_support(fstype) && !Self::is_network_fs(fstype)
    }

    pub fn check_fallocate_support(fstype: &str) -> bool {
        // Exclude btrfs: on btrfs (especially with compression), fallocate forces uncompressed
        // extent allocation and synchronous extent tree metadata commits, destroying sequential write throughput.
        // xfs, ext4, f2fs, and tmpfs handle fallocate efficiently with delayed allocation.
        matches!(
            fstype,
            "xfs" | "ext4" | "ext3" | "ext2" | "f2fs" | "tmpfs"
        )
    }

    pub fn is_network_fs(fstype: &str) -> bool {
        matches!(
            fstype,
            "nfs" | "nfs4" | "cifs" | "smb3" | "glusterfs" | "ceph"
        )
    }

    /// Queries `/sys/dev/block/{major}:{minor}/queue/rotational`
    pub fn detect_rotational(major: u32, minor: u32) -> Option<bool> {
        let dev_block = format!("/sys/dev/block/{}:{}", major, minor);
        let dev_path = Path::new(&dev_block);
        if !dev_path.exists() {
            return None;
        }

        let target = dev_path.canonicalize().ok()?;

        // 1. Loop device detection:
        // If it is a loop device (major == 7 or has loop/backing_file), follow backing_file
        // to check the underlying physical storage device (e.g. /dev/sda on HDD)!
        let backing_file_path = dev_path.join("loop/backing_file");
        let parent_backing = target.parent().map(|p| p.join("loop/backing_file"));
        let backing = if backing_file_path.exists() {
            Some(backing_file_path)
        } else if let Some(ref pb) = parent_backing {
            if pb.exists() {
                Some(pb.clone())
            } else {
                None
            }
        } else {
            None
        };

        if let Some(bf) = backing {
            if let Ok(bf_str) = std::fs::read_to_string(&bf) {
                let path = Path::new(bf_str.trim());
                if let Ok(stat) = std::fs::metadata(path) {
                    use std::os::unix::fs::MetadataExt;
                    let dev = stat.dev();
                    let host_major = (dev >> 8) as u32;
                    let host_minor = (dev & 0xff) as u32;
                    if (host_major, host_minor) != (major, minor) {
                        if let Some(rot) = Self::detect_rotational(host_major, host_minor) {
                            return Some(rot);
                        }
                    }
                }
            }
        }

        // 2. Direct queue check (for non-partitioned devices)
        let direct_queue = dev_path.join("queue/rotational");
        if let Ok(content) = std::fs::read_to_string(&direct_queue) {
            return Some(content.trim() == "1");
        }

        // 3. Parent queue check (for partitioned devices, e.g. /sys/dev/block/8:1 -> ../../devices/.../sda/sda1)
        if let Some(parent) = target.parent() {
            let parent_queue = parent.join("queue/rotational");
            if let Ok(content) = std::fs::read_to_string(&parent_queue) {
                return Some(content.trim() == "1");
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mountinfo_parsing_and_longest_prefix_routing() {
        let mock_lines = vec![
            // Root mount
            "21 1 259:2 / /mnt/target rw,relatime - btrfs /dev/nvme0n1p2 rw".to_string(),
            // Boot mount under target (FAT32)
            "22 21 259:1 / /mnt/target/boot rw,relatime - vfat /dev/nvme0n1p1 rw".to_string(),
            // External mount not under target
            "23 1 8:1 / /home rw,relatime - xfs /dev/sda1 rw".to_string(),
        ];

        let target = Path::new("/mnt/target");
        let table = MountTable::parse_mountinfo_lines(&mock_lines, target, IoProfileMode::Auto);

        assert_eq!(table.entries.len(), 2);

        // Longest-prefix match for /boot file
        let boot_file = Path::new("/mnt/target/boot/vmlinuz-6.11");
        let boot_route = table.route(boot_file);
        assert_eq!(boot_route.mount_point, PathBuf::from("/mnt/target/boot"));
        assert_eq!(boot_route.fstype, "vfat");
        assert!(!boot_route.supports_symlinks);
        assert!(!boot_route.supports_ownership);
        assert!(!boot_route.supports_fallocate);

        // Longest-prefix match for /usr file
        let usr_file = Path::new("/mnt/target/usr/bin/ls");
        let root_route = table.route(usr_file);
        assert_eq!(root_route.mount_point, PathBuf::from("/mnt/target"));
        assert_eq!(root_route.fstype, "btrfs");
        assert!(root_route.supports_symlinks);
        assert!(root_route.supports_ownership);
        assert!(!root_route.supports_fallocate); // Btrfs fallocate is disabled to avoid extent tree seek storms
        assert!(MountTable::check_fallocate_support("xfs"));
        assert!(MountTable::check_fallocate_support("ext4"));
    }

    #[test]
    fn test_ownership_support_by_filesystem() {
        for fs in ["ext4", "xfs", "btrfs", "tmpfs", "f2fs"] {
            assert!(MountTable::check_ownership_support(fs), "{fs}");
        }
        for fs in ["vfat", "msdos", "exfat", "iso9660", "udf", "nfs", "nfs4", "cifs"] {
            assert!(!MountTable::check_ownership_support(fs), "{fs}");
        }
    }

    #[test]
    fn test_io_profile_cli_override() {
        let mock_lines = vec![
            "21 1 8:0 / /mnt/target rw,relatime - ext4 /dev/sda rw".to_string(),
        ];

        let target = Path::new("/mnt/target");

        // Force Parallel
        let table_par = MountTable::parse_mountinfo_lines(&mock_lines, target, IoProfileMode::Parallel);
        assert_eq!(table_par.entries[0].io_profile, MountIoProfile::Parallel);

        // Force Sequential
        let table_seq = MountTable::parse_mountinfo_lines(&mock_lines, target, IoProfileMode::Sequential);
        assert_eq!(table_seq.entries[0].io_profile, MountIoProfile::Sequential);
    }

    #[test]
    fn test_parent_mount_discovery_for_subdirectory_target() {
        let mock_lines = vec![
            "20 1 8:0 / /data-fast rw,relatime - ext4 /dev/sda rw".to_string(),
        ];

        let target = Path::new("/data-fast/jreidinger/test_container/tmp");
        let table = MountTable::parse_mountinfo_lines(&mock_lines, target, IoProfileMode::Sequential);

        assert_eq!(table.entries.len(), 1);
        assert_eq!(table.entries[0].mount_point, PathBuf::from("/data-fast"));
        assert_eq!(table.default_entry.mount_point, PathBuf::from("/data-fast"));

        let file_path = target.join("some/file.txt");
        let route = table.route(&file_path);
        assert_eq!(route.mount_point, PathBuf::from("/data-fast"));
        assert_eq!(route.io_profile, MountIoProfile::Sequential);
        assert!(table.has_rotational_mount());
    }
}
