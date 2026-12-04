//! High-throughput streaming tar extraction pipeline.
//!
//! ### Pipeline Architecture
//! - `entry`: Parses headers, applies PAX overlays, validates paths, and maps mount policies.
//! - `handlers`: Dispatches normalized entries (dirs, symlinks, special nodes, small/large files).
//! - `workers`: Manages parallel and rotary worker thread pools and channel routing.
//! - `finalize`: Executes post-stream stages (worker drain, deferred links, directory metadata).

mod entry;
mod finalize;
mod handlers;
mod workers;

use std::io::Read;
use std::sync::Arc;
use std::time::Instant;

use crate::buffer_pool::ChunkPool;
use crate::cli::Cli;
use crate::error::{Error, Result};
use crate::memory::MemoryBudget;
use crate::pax::PaxRecords;
use crate::profiler::MountTable;
use crate::rootfs::RootDir;
use crate::stats::{ExtractionStats, Warning};
use crate::worker_plan::WorkerPlan;

use handlers::ExtractSession;
use workers::Workers;

/// Error type returned by [`Extractor::extract`] that preserves any warnings collected before failure.
#[derive(Debug)]
pub struct ExtractionFailure {
    pub error: Error,
    pub warnings: Vec<Warning>,
}

impl std::fmt::Display for ExtractionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for ExtractionFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

impl ExtractionFailure {
    pub fn kind(&self) -> std::io::ErrorKind {
        self.error.kind()
    }

    pub fn raw_os_error(&self) -> Option<i32> {
        self.error.raw_os_error()
    }
}

pub struct Extractor<'a> {
    cli: &'a Cli,
    budget: &'a MemoryBudget,
    mount_table: &'a MountTable,
    stats: ExtractionStats,
}

impl<'a> Extractor<'a> {
    pub fn new(
        cli: &'a Cli,
        budget: &'a MemoryBudget,
        mount_table: &'a MountTable,
        stats: ExtractionStats,
    ) -> Self {
        Self {
            cli,
            budget,
            mount_table,
            stats,
        }
    }

    /// Runs multi-threaded Phase 3 extraction pipeline on an arbitrary tar input stream (typically stdin).
    /// If extraction fails, returns an [`ExtractionFailure`] containing the error and any warnings
    /// collected before the failure occurred.
    pub fn extract<R: Read>(
        mut self,
        reader: R,
    ) -> std::result::Result<ExtractionStats, ExtractionFailure> {
        match self.extract_inner(reader) {
            Ok(()) => Ok(self.stats),
            Err(error) => Err(ExtractionFailure {
                error,
                warnings: self.stats.warnings,
            }),
        }
    }

    fn extract_inner<R: Read>(&mut self, reader: R) -> Result<()> {
        let stream_start = Instant::now();
        let root = Arc::new(RootDir::open(&self.cli.target)?);
        let chunk_pool = ChunkPool::new(self.budget.chunk_count, self.budget.chunk_size);
        let plan = WorkerPlan::detect(self.cli, self.mount_table);
        self.stats.workers = plan;

        let workers = Workers::spawn(
            &plan,
            self.budget,
            &root,
            &self.stats.ops,
            self.cli.experiment.io_uring,
            self.cli.experiment.fanout,
        );
        let mut session = ExtractSession::new(
            self.cli,
            self.budget,
            root,
            &mut self.stats,
            chunk_pool,
            workers,
        );

        let mut archive = tar::Archive::new(reader);
        let entries = archive.entries().map_err(Error::Archive)?;
        let mut global_pax = PaxRecords::default();

        for entry_res in entries {
            if session.workers.has_failed() {
                return Err(session
                    .workers
                    .recorded_error()
                    .unwrap_or(Error::WorkerDisconnected));
            }

            if let Some((mut entry, ctx)) = entry::next_context(
                entry_res,
                &self.cli.target,
                self.mount_table,
                &mut global_pax,
            )? {
                session.dispatch(ctx, &mut entry)?;
            }
        }

        session.stats.stream_duration = stream_start.elapsed();
        session.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tempfile::tempdir;

    #[test]
    fn test_mid_stream_failure_drains_chunk_pool() {
        let target = tempdir().unwrap();
        let content_multi = vec![0xAAu8; 150 * 1024]; // 150 KiB (3 chunks)

        let mut tar_builder = tar::Builder::new(Vec::new());

        let mut h1 = tar::Header::new_gnu();
        h1.set_entry_type(tar::EntryType::Regular);
        h1.set_size(content_multi.len() as u64);
        h1.set_mode(0o644);
        h1.set_cksum();
        tar_builder
            .append_data(&mut h1, "file1.bin", Cursor::new(content_multi.clone()))
            .unwrap();

        // Add a corrupted 512-byte block to trigger an archive error mid-stream
        let mut bad_header = [0u8; 512];
        bad_header[0..7].copy_from_slice(b"corrupt");
        tar_builder.get_mut().extend_from_slice(&bad_header);

        let tar_bytes = tar_builder.into_inner().unwrap();

        let cli = Cli {
            target: target.path().to_path_buf(),
            fat_symlinks: crate::cli::FatSymlinkPolicy::Error,
            memory_limit: "auto".to_string(),
            workers: Some(2),
            io_profile: crate::cli::IoProfileMode::Auto,
            stats: false,
            experiment: crate::cli::Experiment::default(),
        };

        let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
        let chunk_pool = Arc::new(ChunkPool::new(budget.chunk_count, budget.chunk_size));
        let root = Arc::new(RootDir::open(&cli.target).unwrap());
        let mount_table = MountTable::discover(&cli.target, cli.io_profile).unwrap();
        let plan = WorkerPlan::detect(&cli, &mount_table);
        let ops = Arc::new(crate::stats::OpCounters::default());
        let workers = Workers::spawn(
            &plan,
            &budget,
            &root,
            &ops,
            cli.experiment.io_uring,
            cli.experiment.fanout,
        );
        let mut stats = ExtractionStats::new();

        let mut session = ExtractSession::new(
            &cli,
            &budget,
            root.clone(),
            &mut stats,
            Arc::clone(&chunk_pool),
            workers,
        );

        let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
        let mut entries = archive.entries().unwrap();
        let mut global_pax = PaxRecords::default();

        // Process first entry (checks out chunks and sends task)
        let (mut entry, ctx) = entry::next_context(
            entries.next().unwrap(),
            &cli.target,
            &mount_table,
            &mut global_pax,
        )
        .unwrap()
        .unwrap();
        session.dispatch(ctx, &mut entry).unwrap();

        // Second entry encounters corrupt header
        let err = match entry::next_context(
            entries.next().unwrap(),
            &cli.target,
            &mount_table,
            &mut global_pax,
        ) {
            Err(e) => e,
            Ok(_) => panic!("expected archive error"),
        };
        assert!(matches!(err, Error::Archive(_)));

        // Dropping session drops Workers, joining all threads
        drop(session);

        // Active checkouts must be 0
        assert_eq!(
            chunk_pool.active_checkouts(),
            0,
            "all chunks must be returned to pool after mid-stream failure"
        );
    }
}
