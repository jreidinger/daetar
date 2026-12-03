use crossbeam_channel::Sender;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::memory::MemoryBudget;
use crate::profiler::MountIoProfile;
use crate::rootfs::RootDir;
use crate::stats::OpCounters;
use crate::task::ExtractTask;
use crate::worker::WorkerPool;
use crate::worker_plan::WorkerPlan;

pub fn hash_directory(parent: &Path, num_workers: usize) -> usize {
    if num_workers <= 1 {
        return 0;
    }
    let mut hasher = DefaultHasher::new();
    parent.hash(&mut hasher);
    (hasher.finish() as usize) % num_workers
}

pub struct Workers {
    parallel_pool: Option<WorkerPool>,
    rotary_pool: Option<WorkerPool>,
    pub parallel_txs: Vec<Sender<ExtractTask>>,
    pub rotary_txs: Option<Vec<Sender<ExtractTask>>>,
}

impl Workers {
    /// Spawns the parallel worker pool (with io_uring enabled) and optional rotary pool (standard POSIX).
    pub fn spawn(
        plan: &WorkerPlan,
        budget: &MemoryBudget,
        root: &Arc<RootDir>,
        ops: &Arc<OpCounters>,
    ) -> Self {
        let (parallel_pool, parallel_txs) = WorkerPool::spawn(
            plan.parallel,
            budget.parallel_channel_depth,
            Arc::clone(root),
            true, // io_uring with fallback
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

        Self {
            parallel_pool: Some(parallel_pool),
            rotary_pool,
            parallel_txs,
            rotary_txs,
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

    /// Selects a worker channel based on mount profile and directory-affinity hashing.
    pub fn sender_for(&self, profile: MountIoProfile, dest_path: &Path) -> &Sender<ExtractTask> {
        match profile {
            MountIoProfile::Sequential => {
                let txs = self.rotary_txs.as_ref().unwrap_or(&self.parallel_txs);
                let parent = dest_path.parent().unwrap_or(dest_path);
                let idx = hash_directory(parent, txs.len());
                &txs[idx]
            }
            MountIoProfile::Parallel => {
                let parent = dest_path.parent().unwrap_or(dest_path);
                let idx = hash_directory(parent, self.parallel_txs.len());
                &self.parallel_txs[idx]
            }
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

    /// Drops senders and drains all worker threads to completion, returning the first error if any.
    pub fn finish(mut self) -> Result<()> {
        self.parallel_txs.clear();
        self.rotary_txs = None;

        // If the parallel pool fails, the rotary pool is joined by Drop and its error is discarded.
        if let Some(pool) = self.parallel_pool.take() {
            pool.drain()?;
        }
        if let Some(pool) = self.rotary_pool.take() {
            pool.drain()?;
        }
        Ok(())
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
    fn test_hash_directory() {
        assert_eq!(hash_directory(Path::new("usr/bin"), 1), 0);
        let h1 = hash_directory(Path::new("usr/bin"), 4);
        let h2 = hash_directory(Path::new("usr/bin"), 4);
        assert_eq!(h1, h2);
        assert!(h1 < 4);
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
        let workers = Workers::spawn(&plan, &budget, &root, &ops);

        // big_file_sender index is 0
        let par_big = workers.big_file_sender(MountIoProfile::Parallel);
        assert!(par_big.same_channel(&workers.parallel_txs[0]));

        let seq_big = workers.big_file_sender(MountIoProfile::Sequential);
        assert!(seq_big.same_channel(&workers.rotary_txs.as_ref().unwrap()[0]));

        // sender_for picks rotary for Sequential and parallel for Parallel
        let s_seq = workers.sender_for(MountIoProfile::Sequential, Path::new("a/b.txt"));
        assert!(workers
            .rotary_txs
            .as_ref()
            .unwrap()
            .iter()
            .any(|tx| tx.same_channel(s_seq)));

        let s_par = workers.sender_for(MountIoProfile::Parallel, Path::new("a/b.txt"));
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
        let workers = Workers::spawn(&plan, &budget, &root, &ops);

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
