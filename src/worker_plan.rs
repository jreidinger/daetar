//! How many writer threads to run, decided once and shared by the extractor and the reporting.

use std::fmt;

use crate::cli::Cli;
use crate::profiler::MountTable;

/// Upper bound for automatic parallel sizing: more writers only add contention on directory
/// inode locks (`i_rwsem`) during `openat(O_CREAT)`.
const MAX_AUTO_PARALLEL: usize = 16;
/// Rotary (HDD/network) writers stay few so the disk sees mostly sequential writes.
const MIN_ROTARY: usize = 2;
const MAX_ROTARY: usize = 4;

/// Thread counts for the two worker pools (the reader thread is not included).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkerPlan {
    /// Writers for SSD/NVMe mounts. Always at least 1.
    pub parallel: usize,
    /// Writers for HDD/network mounts; 0 when no mount under the target needs them.
    pub rotary: usize,
}

impl WorkerPlan {
    /// Sizes the pools.
    ///
    /// * `override_workers`: the `--workers N` value, if given.
    /// * `cpus`: available hardware threads.
    /// * `needs_rotary`: whether any mount under the target is rotational or network-backed.
    ///
    /// Automatic sizing leaves half of the cores to the upstream decompressor
    /// (`zstd -d -T0` and friends): parallel = `clamp(cpus / 2, 2, 16)`, rotary =
    /// `clamp(cpus / 4, 2, 4)`. With `--workers N`, parallel = `N` and rotary = `clamp(N / 2, 2, 4)`.
    pub fn new(override_workers: Option<usize>, cpus: usize, needs_rotary: bool) -> Self {
        let (parallel, rotary) = match override_workers {
            Some(n) => (n.max(1), (n / 2).clamp(MIN_ROTARY, MAX_ROTARY)),
            None => (
                (cpus / 2).clamp(2, MAX_AUTO_PARALLEL),
                (cpus / 4).clamp(MIN_ROTARY, MAX_ROTARY),
            ),
        };
        Self {
            parallel,
            rotary: if needs_rotary { rotary } else { 0 },
        }
    }

    /// Plan for this machine, the CLI options and the discovered mounts.
    pub fn detect(cli: &Cli, mounts: &MountTable) -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(4);
        Self::new(cli.workers, cpus, mounts.has_rotational_mount())
    }
}

impl fmt::Display for WorkerPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} Parallel, {} Rotary", self.parallel, self.rotary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_sizing_follows_cpu_count() {
        let plan = |cpus| WorkerPlan::new(None, cpus, true);
        assert_eq!(
            plan(1),
            WorkerPlan {
                parallel: 2,
                rotary: 2
            }
        );
        assert_eq!(
            plan(8),
            WorkerPlan {
                parallel: 4,
                rotary: 2
            }
        );
        assert_eq!(
            plan(16),
            WorkerPlan {
                parallel: 8,
                rotary: 4
            }
        );
        assert_eq!(
            plan(64),
            WorkerPlan {
                parallel: 16,
                rotary: 4
            }
        ); // both capped
    }

    #[test]
    fn override_sets_parallel_and_clamps_rotary() {
        let plan = |n| WorkerPlan::new(Some(n), 64, true);
        assert_eq!(
            plan(1),
            WorkerPlan {
                parallel: 1,
                rotary: 2
            }
        );
        assert_eq!(
            plan(6),
            WorkerPlan {
                parallel: 6,
                rotary: 3
            }
        );
        // A large override must not turn an HDD into dozens of competing writers.
        assert_eq!(
            plan(64),
            WorkerPlan {
                parallel: 64,
                rotary: 4
            }
        );
    }

    #[test]
    fn no_rotary_pool_without_rotational_mounts() {
        assert_eq!(WorkerPlan::new(None, 32, false).rotary, 0);
        assert_eq!(WorkerPlan::new(Some(8), 32, false).rotary, 0);
    }

    #[test]
    fn parallel_is_never_zero() {
        assert_eq!(WorkerPlan::new(Some(0), 8, false).parallel, 1);
    }

    #[test]
    fn displays_for_the_stats_report() {
        assert_eq!(
            WorkerPlan {
                parallel: 6,
                rotary: 0
            }
            .to_string(),
            "6 Parallel, 0 Rotary"
        );
    }
}
