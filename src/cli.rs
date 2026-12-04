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
    /// Force multi-threaded parallel workers and io_uring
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

    // Benchmark-only experimental knobs, to be removed after performance decisions are settled.
    #[arg(
        long,
        hide = true,
        value_name = "KEY=VALUE[,..]",
        value_parser = parse_experiment,
        default_value = ""
    )]
    pub experiment: Experiment,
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
            experiment: Experiment::default(),
        }
    }
}

/// Benchmark-only experimental knobs, to be removed after performance decisions are settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IoUringExperiment {
    #[default]
    Auto,
    Off,
}

/// Directory affinity fanout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FanoutExperiment {
    #[default]
    One,
    Two,
    Four,
    All,
}

/// Large-file streaming strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LargeFileExperiment {
    #[default]
    Sync,
    NoFadvise,
    SyncRange,
    Double,
}

/// Benchmark experiment configuration parsed from `--experiment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Experiment {
    pub io_uring: IoUringExperiment,
    pub fanout: FanoutExperiment,
    pub large: LargeFileExperiment,
    pub reader_ensure_parent: bool,
}

impl Default for Experiment {
    fn default() -> Self {
        Self {
            io_uring: IoUringExperiment::Auto,
            fanout: FanoutExperiment::One,
            large: LargeFileExperiment::Sync,
            reader_ensure_parent: true,
        }
    }
}

impl Experiment {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn to_string_non_default(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.io_uring != IoUringExperiment::Auto {
            parts.push(format!("io_uring={:?}", self.io_uring).to_lowercase());
        }
        if self.fanout != FanoutExperiment::One {
            let s = match self.fanout {
                FanoutExperiment::One => "1",
                FanoutExperiment::Two => "2",
                FanoutExperiment::Four => "4",
                FanoutExperiment::All => "all",
            };
            parts.push(format!("fanout={s}"));
        }
        if self.large != LargeFileExperiment::Sync {
            let s = match self.large {
                LargeFileExperiment::Sync => "sync",
                LargeFileExperiment::NoFadvise => "no-fadvise",
                LargeFileExperiment::SyncRange => "sync-range",
                LargeFileExperiment::Double => "double",
            };
            parts.push(format!("large={s}"));
        }
        if !self.reader_ensure_parent {
            parts.push("reader_ensure_parent=off".to_string());
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(","))
        }
    }
}

pub fn parse_experiment(s: &str) -> std::result::Result<Experiment, String> {
    let mut exp = Experiment::default();
    if s.is_empty() {
        return Ok(exp);
    }
    for pair in s.split(',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').ok_or_else(|| {
            format!("Invalid experiment format: '{pair}'. Expected KEY=VALUE. Valid keys: io_uring, fanout, large, reader_ensure_parent")
        })?;
        match k.trim() {
            "io_uring" => match v.trim() {
                "auto" => exp.io_uring = IoUringExperiment::Auto,
                "off" => exp.io_uring = IoUringExperiment::Off,
                other => return Err(format!("Invalid value '{other}' for io_uring. Valid values: auto, off")),
            },
            "fanout" => match v.trim() {
                "1" => exp.fanout = FanoutExperiment::One,
                "2" => exp.fanout = FanoutExperiment::Two,
                "4" => exp.fanout = FanoutExperiment::Four,
                "all" => exp.fanout = FanoutExperiment::All,
                other => return Err(format!("Invalid value '{other}' for fanout. Valid values: 1, 2, 4, all")),
            },
            "large" => match v.trim() {
                "sync" => exp.large = LargeFileExperiment::Sync,
                "no-fadvise" => exp.large = LargeFileExperiment::NoFadvise,
                "sync-range" => exp.large = LargeFileExperiment::SyncRange,
                "double" => exp.large = LargeFileExperiment::Double,
                other => return Err(format!("Invalid value '{other}' for large. Valid values: sync, no-fadvise, sync-range, double")),
            },
            "reader_ensure_parent" => match v.trim() {
                "on" => exp.reader_ensure_parent = true,
                "off" => exp.reader_ensure_parent = false,
                other => return Err(format!("Invalid value '{other}' for reader_ensure_parent. Valid values: on, off")),
            },
            other => return Err(format!("Unknown experiment key: '{other}'. Valid keys: io_uring, fanout, large, reader_ensure_parent")),
        }
    }
    Ok(exp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_experiment_defaults_and_valid() {
        assert_eq!(parse_experiment("").unwrap(), Experiment::default());
        assert!(Experiment::default().is_default());
        assert_eq!(Experiment::default().to_string_non_default(), None);

        let parsed =
            parse_experiment("io_uring=off,fanout=2,large=double,reader_ensure_parent=off")
                .unwrap();
        assert_eq!(parsed.io_uring, IoUringExperiment::Off);
        assert_eq!(parsed.fanout, FanoutExperiment::Two);
        assert_eq!(parsed.large, LargeFileExperiment::Double);
        assert!(!parsed.reader_ensure_parent);
        assert_eq!(
            parsed.to_string_non_default(),
            Some("io_uring=off,fanout=2,large=double,reader_ensure_parent=off".to_string())
        );

        let parsed_range = parse_experiment("large=sync-range,fanout=all").unwrap();
        assert_eq!(parsed_range.large, LargeFileExperiment::SyncRange);
        assert_eq!(parsed_range.fanout, FanoutExperiment::All);
    }

    #[test]
    fn test_parse_experiment_unknown_keys_and_values() {
        let err_key = parse_experiment("bogus=1").unwrap_err();
        assert!(err_key.contains("Unknown experiment key: 'bogus'"));

        let err_val = parse_experiment("io_uring=fast").unwrap_err();
        assert!(err_val.contains("Invalid value 'fast' for io_uring"));

        let err_fmt = parse_experiment("no_equals").unwrap_err();
        assert!(err_fmt.contains("Invalid experiment format"));
    }
}
