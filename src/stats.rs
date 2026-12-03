use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::worker_plan::WorkerPlan;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning(pub String);

impl std::fmt::Display for Warning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "daetar: warning: {}", self.0)
    }
}

#[derive(Debug, Default)]
pub struct OpCounters {
    pub files_created: AtomicU64,
    pub files_create_retried: AtomicU64,
    pub write_calls: AtomicU64,
    pub fchown_calls: AtomicU64,
    pub fchown_skipped: AtomicU64,
    pub fchmod_calls: AtomicU64,
    pub fchmod_skipped: AtomicU64,
    pub fsetxattr_calls: AtomicU64,
    pub futimens_calls: AtomicU64,
    pub hard_links_created: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct ExtractionStats {
    pub start_time: Instant,
    pub discovery_duration: Duration,
    pub stream_duration: Duration,
    pub drain_duration: Duration,
    pub symlink_duration: Duration,
    pub dir_meta_duration: Duration,

    pub bytes_read: u64,
    pub bytes_written: u64,

    pub small_files_count: u64,
    pub small_files_bytes: u64,

    pub large_files_count: u64,
    pub large_files_bytes: u64,
    pub large_files_duration: Duration,
    pub small_files_duration: Duration,

    pub dirs_count: u64,
    pub symlinks_count: u64,
    pub fat_symlink_copies_count: u64,
    /// FIFOs and device nodes created, and how many of them could not be created.
    pub special_nodes_count: u64,
    pub special_nodes_failed: u64,

    pub warnings: Vec<Warning>,

    pub backpressure_stall_duration: Duration,
    pub upstream_starvation_duration: Duration,

    /// Worker threads actually used.
    pub workers: WorkerPlan,

    pub ops: Arc<OpCounters>,
}

impl ExtractionStats {
    pub fn new() -> Self {
        Self {
            start_time: Instant::now(),
            discovery_duration: Duration::ZERO,
            stream_duration: Duration::ZERO,
            drain_duration: Duration::ZERO,
            symlink_duration: Duration::ZERO,
            dir_meta_duration: Duration::ZERO,

            bytes_read: 0,
            bytes_written: 0,

            small_files_count: 0,
            small_files_bytes: 0,

            large_files_count: 0,
            large_files_bytes: 0,
            large_files_duration: Duration::ZERO,
            small_files_duration: Duration::ZERO,

            dirs_count: 0,
            symlinks_count: 0,
            fat_symlink_copies_count: 0,
            special_nodes_count: 0,
            special_nodes_failed: 0,

            warnings: Vec::new(),

            backpressure_stall_duration: Duration::ZERO,
            upstream_starvation_duration: Duration::ZERO,

            workers: WorkerPlan::default(),

            ops: Arc::new(OpCounters::default()),
        }
    }

    pub fn format_summary(
        &self,
        target_root: &std::path::Path,
        memory_limit_desc: &str,
        big_buffer_mb: f64,
        mount_summary: &str,
        workers_summary: &str,
    ) -> String {
        let mut out = String::new();
        let total_duration = self.start_time.elapsed();
        let total_bytes = self.bytes_written;
        let total_mb = total_bytes as f64 / (1024.0 * 1024.0);
        let total_secs = total_duration.as_secs_f64().max(0.001);
        let effective_mb_s = total_mb / total_secs;

        let small_mb = self.small_files_bytes as f64 / (1024.0 * 1024.0);
        let small_secs = self.small_files_duration.as_secs_f64().max(0.001);
        let small_mb_s = small_mb / small_secs;

        let large_mb = self.large_files_bytes as f64 / (1024.0 * 1024.0);
        let large_secs = self.large_files_duration.as_secs_f64().max(0.001);
        let large_mb_s = if self.large_files_bytes > 0 {
            large_mb / large_secs
        } else {
            0.0
        };

        let small_pct = (small_mb / total_mb.max(0.001)) * 100.0;
        let large_pct = (large_mb / total_mb.max(0.001)) * 100.0;

        let _ = writeln!(out, "\n=== Daetar Extraction Statistics ===");
        let _ = writeln!(out, "Target Root:            {}", target_root.display());
        let _ = writeln!(out, "Active Mounts:          {}", mount_summary);
        let _ = writeln!(out, "Memory Budget:          {}", memory_limit_desc);
        let _ = writeln!(out, "Worker Threads:         {}", workers_summary);

        let _ = writeln!(out, "\nPhase Durations:");
        let _ = writeln!(out, "  Discovery & Setup:    {:?}", self.discovery_duration);
        let _ = writeln!(out, "  Stream Ingestion:     {:?}", self.stream_duration);
        let _ = writeln!(out, "  Worker Pool Drain:    {:?}", self.drain_duration);
        let _ = writeln!(out, "  Deferred FAT Copies:  {:?}", self.symlink_duration);
        let _ = writeln!(out, "  Directory Metadata:   {:?}", self.dir_meta_duration);
        let _ = writeln!(out, "  Total Elapsed:        {:?}", total_duration);

        let _ = writeln!(out, "\nPayload Breakdown:");
        let _ = writeln!(
            out,
            "  Small Files (< {:.1}MB):  {} files ({:.2} MB, {:.1} MB/s, {:.1}%)",
            big_buffer_mb, self.small_files_count, small_mb, small_mb_s, small_pct
        );
        let _ = writeln!(
            out,
            "  Large Files (>= {:.1}MB): {} files ({:.2} MB, {:.1} MB/s, {:.1}%)",
            big_buffer_mb, self.large_files_count, large_mb, large_mb_s, large_pct
        );
        let _ = writeln!(out, "  Directories:          {} created", self.dirs_count);
        let _ = writeln!(
            out,
            "  Symlinks:             {} ({} resolved to FAT)",
            self.symlinks_count, self.fat_symlink_copies_count
        );
        if self.special_nodes_count > 0 {
            let _ = writeln!(
                out,
                "  Special Nodes:        {} ({} failed)",
                self.special_nodes_count, self.special_nodes_failed
            );
        }
        let _ = writeln!(
            out,
            "  Total Extracted:      {:.2} MB ({:.1} MB/s effective)",
            total_mb, effective_mb_s
        );

        if self.stream_duration > Duration::ZERO {
            let stream_secs = self.stream_duration.as_secs_f64();
            let stall_pct = (self.backpressure_stall_duration.as_secs_f64() / stream_secs) * 100.0;
            let starve_pct =
                (self.upstream_starvation_duration.as_secs_f64() / stream_secs) * 100.0;

            let _ = writeln!(out, "\nPipeline Diagnostics:");
            let _ = writeln!(
                out,
                "  Backpressure Stall:   {:?} ({:.1}% of stream time - storage limited)",
                self.backpressure_stall_duration, stall_pct
            );
            let _ = writeln!(
                out,
                "  Upstream Starvation:  {:?} ({:.1}% of stream time - decompressor limited)",
                self.upstream_starvation_duration, starve_pct
            );
        }

        let ops = &self.ops;
        let created = ops.files_created.load(Ordering::Relaxed);
        let retried = ops.files_create_retried.load(Ordering::Relaxed);
        let direct = created.saturating_sub(retried);
        let fchown_done = ops.fchown_calls.load(Ordering::Relaxed);
        let fchown_skip = ops.fchown_skipped.load(Ordering::Relaxed);
        let fchmod_done = ops.fchmod_calls.load(Ordering::Relaxed);
        let fchmod_skip = ops.fchmod_skipped.load(Ordering::Relaxed);

        let _ = writeln!(out, "\nOperation & Syscall Counters:");
        let _ = writeln!(
            out,
            "  Files Created:        {} ({} direct O_CREAT|O_EXCL, {} retried)",
            created, direct, retried
        );
        let _ = writeln!(
            out,
            "  Write Calls:          {}",
            ops.write_calls.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "  fchown Calls:         {} ({} skipped for root:root)",
            fchown_done, fchown_skip
        );
        let _ = writeln!(
            out,
            "  fchmod Calls:         {} ({} skipped for standard modes)",
            fchmod_done, fchmod_skip
        );
        let _ = writeln!(
            out,
            "  fsetxattr Calls:      {}",
            ops.fsetxattr_calls.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "  futimens Calls:       {}",
            ops.futimens_calls.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "  Hard Links Created:   {}",
            ops.hard_links_created.load(Ordering::Relaxed)
        );
        let _ = writeln!(out, "====================================\n");
        out
    }
}

impl Default for ExtractionStats {
    fn default() -> Self {
        Self::new()
    }
}
