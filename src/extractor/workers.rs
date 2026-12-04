use crossbeam_channel::{bounded, Sender};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::memory::MemoryBudget;
use crate::profiler::MountIoProfile;
use crate::rootfs::RootDir;
use crate::stats::{OpCounters, WorkerStats};
use crate::task::ExtractTask;
use crate::worker::WorkerPool;
use crate::worker_plan::WorkerPlan;

struct WorkerInFlight {
    hashes: Vec<u64>,
    cursor: usize,
    capacity: usize,
}

impl WorkerInFlight {
    fn new(capacity: usize) -> Self {
        Self {
            hashes: Vec::with_capacity(capacity),
            cursor: 0,
            capacity,
        }
    }

    fn record(&mut self, path_hash: u64) {
        if self.hashes.len() < self.capacity {
            self.hashes.push(path_hash);
        } else {
            self.hashes[self.cursor] = path_hash;
            self.cursor = (self.cursor + 1) % self.capacity;
        }
    }

    fn contains(&self, path_hash: u64) -> bool {
        self.hashes.contains(&path_hash)
    }

    fn clear(&mut self) {
        self.hashes.clear();
        self.cursor = 0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub profile: MountIoProfile,
    pub worker_index: usize,
    pub path_hash: u64,
}

pub struct Workers {
    parallel_pool: Option<WorkerPool>,
    rotary_pool: Option<WorkerPool>,
    pub parallel_txs: Vec<Sender<ExtractTask>>,
    pub rotary_txs: Option<Vec<Sender<ExtractTask>>>,
    parallel_in_flight: Vec<WorkerInFlight>,
    rotary_in_flight: Option<Vec<WorkerInFlight>>,
    fanout: crate::cli::FanoutExperiment,
}

impl Workers {
    /// Spawns the parallel worker pool (with io_uring enabled unless disabled by experiment) and optional rotary pool (standard POSIX).
    pub fn spawn(
        plan: &WorkerPlan,
        budget: &MemoryBudget,
        root: &Arc<RootDir>,
        ops: &Arc<OpCounters>,
        io_uring_exp: crate::cli::IoUringExperiment,
        fanout_exp: crate::cli::FanoutExperiment,
    ) -> Self {
        let enable_io_uring = io_uring_exp != crate::cli::IoUringExperiment::Off;
        let (parallel_pool, parallel_txs) = WorkerPool::spawn(
            plan.parallel,
            budget.parallel_channel_depth,
            Arc::clone(root),
            enable_io_uring,
            Arc::clone(ops),
        );

        let (rotary_pool, rotary_txs) = if plan.rotary > 0 {
            let (pool, txs) = WorkerPool::spawn(
                plan.rotary,
                budget.rotary_channel_depth,
                Arc::clone(root),
                false, // sequential POSIX writes
                Arc::clone(ops),
            );
            (Some(pool), Some(txs))
        } else {
            (None, None)
        };

        let parallel_in_flight = (0..plan.parallel)
            .map(|_| WorkerInFlight::new(budget.parallel_channel_depth + 1))
            .collect();

        let rotary_in_flight = if plan.rotary > 0 {
            Some(
                (0..plan.rotary)
                    .map(|_| WorkerInFlight::new(budget.rotary_channel_depth + 1))
                    .collect(),
            )
        } else {
            None
        };

        Self {
            parallel_pool: Some(parallel_pool),
            rotary_pool,
            parallel_txs,
            rotary_txs,
            parallel_in_flight,
            rotary_in_flight,
            fanout: fanout_exp,
        }
    }

    /// Returns true if any worker pool has encountered a failure.
    pub fn has_failed(&self) -> bool {
        self.parallel_pool.as_ref().is_some_and(|p| p.has_failed())
            || self.rotary_pool.as_ref().is_some_and(|p| p.has_failed())
    }

    /// Returns the first recorded worker error, preferring the parallel pool over the rotary pool.
    pub fn recorded_error(&self) -> Option<Error> {
        self.parallel_pool
            .as_ref()
            .and_then(|p| p.take_error())
            .or_else(|| self.rotary_pool.as_ref().and_then(|p| p.take_error()))
    }

    /// Resolves an error: if it is `WorkerDisconnected`, returns the recorded worker error
    /// (if present) or `WorkerDisconnected`; all other errors are returned untouched.
    pub fn resolve(&self, err: Error) -> Error {
        if matches!(err, Error::WorkerDisconnected) {
            self.recorded_error().unwrap_or(err)
        } else {
            err
        }
    }

    /// Computes routing information and path hashes for `dest_path`, computing the parent hash
    /// (for the owner worker) and the full-path hash (for the in-flight ring) with two hashes per dispatched entry.
    pub fn route_for(&self, profile: MountIoProfile, dest_path: &Path) -> Route {
        let parent = dest_path.parent().unwrap_or(dest_path);

        let mut parent_hasher = DefaultHasher::new();
        parent.hash(&mut parent_hasher);
        let parent_hash = parent_hasher.finish() as usize;

        let mut path_hasher = DefaultHasher::new();
        dest_path.hash(&mut path_hasher);
        let path_hash = path_hasher.finish();

        let (prof, worker_index) = match profile {
            MountIoProfile::Sequential if self.rotary_txs.is_some() => {
                let num = self.rotary_txs.as_ref().unwrap().len();
                let idx = if num <= 1 {
                    0
                } else {
                    let k = match self.fanout {
                        crate::cli::FanoutExperiment::One => 1,
                        crate::cli::FanoutExperiment::Two => 2.min(num),
                        crate::cli::FanoutExperiment::Four => 4.min(num),
                        crate::cli::FanoutExperiment::All => num,
                    };
                    let file_name_hash = (path_hash as usize) % k;
                    (parent_hash.wrapping_add(file_name_hash)) % num
                };
                (MountIoProfile::Sequential, idx)
            }
            _ => {
                let num = self.parallel_txs.len();
                let idx = if num <= 1 {
                    0
                } else {
                    let k = match self.fanout {
                        crate::cli::FanoutExperiment::One => 1,
                        crate::cli::FanoutExperiment::Two => 2.min(num),
                        crate::cli::FanoutExperiment::Four => 4.min(num),
                        crate::cli::FanoutExperiment::All => num,
                    };
                    let file_name_hash = (path_hash as usize) % k;
                    (parent_hash.wrapping_add(file_name_hash)) % num
                };
                (MountIoProfile::Parallel, idx)
            }
        };

        Route {
            profile: prof,
            worker_index,
            path_hash,
        }
    }

    /// Selects a worker channel based on precomputed route.
    pub fn sender(&self, route: &Route) -> &Sender<ExtractTask> {
        match route.profile {
            MountIoProfile::Sequential if self.rotary_txs.is_some() => {
                &self.rotary_txs.as_ref().unwrap()[route.worker_index]
            }
            _ => &self.parallel_txs[route.worker_index],
        }
    }

    /// Selects the primary channel (`txs[0]`) for sequential big-file handoff.
    pub fn big_file_sender(&self, profile: MountIoProfile) -> &Sender<ExtractTask> {
        match profile {
            MountIoProfile::Sequential => {
                let txs = self.rotary_txs.as_ref().unwrap_or(&self.parallel_txs);
                &txs[0]
            }
            MountIoProfile::Parallel => &self.parallel_txs[0],
        }
    }

    /// Records that a task has been queued to its owner worker using precomputed route.
    pub fn record_in_flight(&mut self, route: &Route) {
        match route.profile {
            MountIoProfile::Sequential => {
                if let Some(ref mut rings) = self.rotary_in_flight {
                    rings[route.worker_index].record(route.path_hash);
                }
            }
            MountIoProfile::Parallel => {
                self.parallel_in_flight[route.worker_index].record(route.path_hash);
            }
        }
    }

    /// Checks if a task targeting `route.path_hash` might still be pending in its owner worker's queue.
    pub fn is_in_flight(&self, route: &Route) -> bool {
        match route.profile {
            MountIoProfile::Sequential => {
                if let Some(ref rings) = self.rotary_in_flight {
                    rings[route.worker_index].contains(route.path_hash)
                } else {
                    false
                }
            }
            MountIoProfile::Parallel => {
                self.parallel_in_flight[route.worker_index].contains(route.path_hash)
            }
        }
    }

    /// Clears the in-flight ring for the worker in `route` after an ordering sync.
    pub fn clear_in_flight(&mut self, route: &Route) {
        match route.profile {
            MountIoProfile::Sequential => {
                if let Some(ref mut rings) = self.rotary_in_flight {
                    rings[route.worker_index].clear();
                }
            }
            MountIoProfile::Parallel => {
                self.parallel_in_flight[route.worker_index].clear();
            }
        }
    }

    /// Flushes the worker responsible for `route`, ensuring all previously queued tasks complete.
    pub fn sync_for(&self, route: &Route) -> Result<()> {
        let tx = self.sender(route);
        let (ack_tx, ack_rx) = bounded(1);
        tx.send(ExtractTask::Sync(ack_tx))
            .map_err(|_| self.resolve(Error::WorkerDisconnected))?;
        ack_rx
            .recv()
            .map_err(|_| self.resolve(Error::WorkerDisconnected))?;
        Ok(())
    }

    /// Drops senders and drains all worker threads to completion, returning per-worker statistics and the first error if any.
    pub fn finish(mut self) -> Result<Vec<WorkerStats>> {
        self.parallel_txs.clear();
        self.rotary_txs = None;

        let mut reports = Vec::new();
        // If the parallel pool fails, the rotary pool is joined by Drop and its error is discarded.
        if let Some(pool) = self.parallel_pool.take() {
            reports.extend(pool.drain()?);
        }
        if let Some(pool) = self.rotary_pool.take() {
            reports.extend(pool.drain()?);
        }
        Ok(reports)
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.parallel_txs.clear();
        self.rotary_txs = None;

        if let Some(pool) = self.parallel_pool.take() {
            let _ = pool.drain();
        }
        if let Some(pool) = self.rotary_pool.take() {
            let _ = pool.drain();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::FileMetadata;
    use crate::task::TaskPayload;
    use crate::timestamp::Timestamp;
    use std::collections::HashMap;
    use tempfile::tempdir;

    #[test]
    fn test_route_for_directory_affinity() {
        let dir = tempdir().unwrap();
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let ops = Arc::new(OpCounters::default());
        let budget = MemoryBudget::from_budget_bytes(32 * 1024 * 1024);
        let plan = WorkerPlan {
            parallel: 4,
            rotary: 0,
        };
        let workers = Workers::spawn(
            &plan,
            &budget,
            &root,
            &ops,
            crate::cli::IoUringExperiment::Auto,
            crate::cli::FanoutExperiment::One,
        );

        let r1 = workers.route_for(MountIoProfile::Parallel, Path::new("usr/bin/cat"));
        let r2 = workers.route_for(MountIoProfile::Parallel, Path::new("usr/bin/ls"));
        assert_eq!(
            r1.worker_index, r2.worker_index,
            "files in same parent must share worker index"
        );
        assert_ne!(
            r1.path_hash, r2.path_hash,
            "distinct files must have distinct path hashes"
        );
    }

    #[test]
    fn test_fanout_distribution_and_invariance() {
        let dir = tempdir().unwrap();
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let ops = Arc::new(OpCounters::default());
        let budget = MemoryBudget::from_budget_bytes(32 * 1024 * 1024);
        let plan = WorkerPlan {
            parallel: 4,
            rotary: 0,
        };

        // 1. Invariance: same path always gives exact same worker regardless of fanout mode
        for &fanout in &[
            crate::cli::FanoutExperiment::One,
            crate::cli::FanoutExperiment::Two,
            crate::cli::FanoutExperiment::Four,
            crate::cli::FanoutExperiment::All,
        ] {
            let workers = Workers::spawn(
                &plan,
                &budget,
                &root,
                &ops,
                crate::cli::IoUringExperiment::Auto,
                fanout,
            );
            let path = Path::new("some/nested/file.txt");
            let r1 = workers.route_for(MountIoProfile::Parallel, path);
            let r2 = workers.route_for(MountIoProfile::Parallel, path);
            assert_eq!(r1.worker_index, r2.worker_index);
            assert_eq!(r1.path_hash, r2.path_hash);
        }

        // 2. fanout=1 gives identical worker to all files in the same parent
        let w_one = Workers::spawn(
            &plan,
            &budget,
            &root,
            &ops,
            crate::cli::IoUringExperiment::Auto,
            crate::cli::FanoutExperiment::One,
        );
        let w0 = w_one
            .route_for(MountIoProfile::Parallel, Path::new("flat/f_0.txt"))
            .worker_index;
        for i in 1..100 {
            let p = format!("flat/f_{i}.txt");
            assert_eq!(
                w_one
                    .route_for(MountIoProfile::Parallel, Path::new(&p))
                    .worker_index,
                w0
            );
        }

        // 3. fanout=all spreads a 1000-file flat directory across all 4 workers with imbalance < 1.3
        let w_all = Workers::spawn(
            &plan,
            &budget,
            &root,
            &ops,
            crate::cli::IoUringExperiment::Auto,
            crate::cli::FanoutExperiment::All,
        );
        let mut counts = [0usize; 4];
        for i in 0..1000 {
            let p = format!("huge_flat/f_{i}.txt");
            let idx = w_all
                .route_for(MountIoProfile::Parallel, Path::new(&p))
                .worker_index;
            counts[idx] += 1;
        }
        let max_c = *counts.iter().max().unwrap() as f64;
        let mean_c = 1000.0 / 4.0;
        let imbalance = max_c / mean_c;
        assert!(
            imbalance < 1.3,
            "fanout=all imbalance was {imbalance:.2} (counts: {counts:?})"
        );
    }

    #[test]
    fn test_workers_resolve_and_senders() {
        let dir = tempdir().unwrap();
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let ops = Arc::new(OpCounters::default());
        let budget = MemoryBudget::from_budget_bytes(32 * 1024 * 1024);

        let plan = WorkerPlan {
            parallel: 2,
            rotary: 1,
        };
        let workers = Workers::spawn(
            &plan,
            &budget,
            &root,
            &ops,
            crate::cli::IoUringExperiment::Auto,
            crate::cli::FanoutExperiment::One,
        );

        // big_file_sender index is 0
        let par_big = workers.big_file_sender(MountIoProfile::Parallel);
        assert!(par_big.same_channel(&workers.parallel_txs[0]));

        let seq_big = workers.big_file_sender(MountIoProfile::Sequential);
        assert!(seq_big.same_channel(&workers.rotary_txs.as_ref().unwrap()[0]));

        // sender picks rotary for Sequential and parallel for Parallel
        let r_seq = workers.route_for(MountIoProfile::Sequential, Path::new("a/b.txt"));
        let s_seq = workers.sender(&r_seq);
        assert!(workers
            .rotary_txs
            .as_ref()
            .unwrap()
            .iter()
            .any(|tx| tx.same_channel(s_seq)));

        let r_par = workers.route_for(MountIoProfile::Parallel, Path::new("a/b.txt"));
        let s_par = workers.sender(&r_par);
        assert!(workers.parallel_txs.iter().any(|tx| tx.same_channel(s_par)));

        // resolve returns untouched error for non-disconnected errors
        let io_err = Error::io("test", None, std::io::Error::other("foo"));
        let resolved = workers.resolve(io_err);
        assert_eq!(resolved.to_string(), "test: foo");

        // resolve returns WorkerDisconnected when no worker has recorded an error
        let disc = Error::WorkerDisconnected;
        assert!(matches!(workers.resolve(disc), Error::WorkerDisconnected));

        workers.finish().unwrap();
    }

    #[test]
    fn test_workers_recorded_error_prefers_parallel() {
        let dir = tempdir().unwrap();
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let ops = Arc::new(OpCounters::default());
        let budget = MemoryBudget::from_budget_bytes(32 * 1024 * 1024);

        let plan = WorkerPlan {
            parallel: 1,
            rotary: 1,
        };
        let workers = Workers::spawn(
            &plan,
            &budget,
            &root,
            &ops,
            crate::cli::IoUringExperiment::Auto,
            crate::cli::FanoutExperiment::One,
        );

        // Trigger failure in both parallel and rotary workers
        let blocker1 = dir.path().join("blocker_par");
        std::fs::write(&blocker1, b"par").unwrap();
        let bad_par = ExtractTask::SmallFile {
            dest_path: blocker1.join("child.txt"),
            payload: TaskPayload::Empty,
            metadata: FileMetadata {
                uid: 0,
                gid: 0,
                mode: 0o644,
                mtime: Timestamp::from_secs(0),
                xattrs: HashMap::new(),
                policy: Default::default(),
            },
        };
        workers.parallel_txs[0].send(bad_par).unwrap();

        let blocker2 = dir.path().join("blocker_rot");
        std::fs::write(&blocker2, b"rot").unwrap();
        let bad_rot = ExtractTask::SmallFile {
            dest_path: blocker2.join("child.txt"),
            payload: TaskPayload::Empty,
            metadata: FileMetadata {
                uid: 0,
                gid: 0,
                mode: 0o644,
                mtime: Timestamp::from_secs(0),
                xattrs: HashMap::new(),
                policy: Default::default(),
            },
        };
        workers.rotary_txs.as_ref().unwrap()[0]
            .send(bad_rot)
            .unwrap();

        // Give workers time to process and record with a 5-second deadline
        let deadline = std::time::Instant::now();
        while !workers.parallel_pool.as_ref().unwrap().has_failed()
            || !workers.rotary_pool.as_ref().unwrap().has_failed()
        {
            if deadline.elapsed() > std::time::Duration::from_secs(5) {
                panic!("timed out waiting for worker pools to report failure");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // Parallel error is returned first (preferred over rotary)
        let rec = workers.recorded_error().expect("must record error");
        assert!(rec.to_string().contains("blocker_par"));
        assert_eq!(rec.raw_os_error(), Some(libc::ENOTDIR));

        // Next call yields the rotary error
        let rec2 = workers.recorded_error().expect("must record rotary error");
        assert!(rec2.to_string().contains("blocker_rot"));
        assert_eq!(rec2.raw_os_error(), Some(libc::ENOTDIR));

        // When both are consumed, resolve falls back to the original WorkerDisconnected
        assert!(matches!(
            workers.resolve(Error::WorkerDisconnected),
            Error::WorkerDisconnected
        ));
    }
}
