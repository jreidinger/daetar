use clap::{Parser, ValueEnum};
use std::path::PathBuf;

/// Policy for handling symlinks on filesystems that do not support them (e.g. FAT32)
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum FatSymlinkPolicy {
    /// Defer resolution and copy regular file content onto FAT destination
    Copy,
    /// Silently skip symlinks on FAT filesystems
    Skip,
    /// Print a warning and skip symlinks on FAT filesystems
    Warn,
    /// Abort extraction with an error upon encountering a symlink on FAT
    #[default]
    Error,
}

/// Override hardware-detected I/O profile
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum IoProfileMode {
    /// Automatically determine profile based on block device characteristics
    #[default]
    Auto,
    /// Force multi-threaded parallel workers
    Parallel,
    /// Force sequential writes with throttled concurrency
    Sequential,
}

/// Daetar: Disk-Aware Extractor of tar
#[derive(Parser, Debug)]
#[command(
    name = "daetar",
    author = "Josef Reidinger <jreidinger@suse.cz>",
    version,
    about = "Disk-Aware Extractor of tar streams",
    long_about = "High-throughput streaming tar archive extractor that adapts I/O concurrency and buffering to target filesystems and block devices."
)]
pub struct Cli {
    /// Root directory of the mounted target filesystem hierarchy
    #[arg(short, long, value_name = "PATH")]
    pub target: PathBuf,

    /// Behavior when encountering symlinks on filesystems without symlink support (e.g. FAT /boot)
    #[arg(long, value_enum, default_value_t = FatSymlinkPolicy::Error)]
    pub fat_symlinks: FatSymlinkPolicy,

    /// Memory budget for buffer pools and queues (e.g. 'auto', '128M', '2G')
    #[arg(long, default_value = "auto")]
    pub memory_limit: String,

    /// Override automatic worker thread pool sizing (excludes main reader thread)
    #[arg(
        short,
        long,
        value_name = "N",
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
    )]
    pub workers: Option<usize>,

    /// Override hardware-detected I/O profile
    #[arg(long, value_enum, default_value_t = IoProfileMode::Auto)]
    pub io_profile: IoProfileMode,

    /// Print detailed phase timings, throughput, and bottleneck diagnostics to stderr upon completion
    #[arg(long, default_value_t = false)]
    pub stats: bool,
}

impl Default for Cli {
    fn default() -> Self {
        Self {
            target: PathBuf::new(),
            fat_symlinks: FatSymlinkPolicy::default(),
            memory_limit: "auto".to_string(),
            workers: None,
            io_profile: IoProfileMode::default(),
            stats: false,
        }
    }
}
