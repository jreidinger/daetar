use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Instant;

use super::workers::Workers;
use crate::error::Result;
use crate::metadata::{apply_deferred_directory_metadata, DirMetadata};
use crate::rootfs::RootDir;
use crate::stats::ExtractionStats;
use crate::symlink::{resolve_deferred_fat_symlinks, DeferredFatSymlink};

#[derive(Default)]
pub struct Deferred {
    pub dirs: Vec<DirMetadata>,
    pub symlinks: Vec<DeferredFatSymlink>,
    pub hard_links: Vec<(PathBuf, PathBuf)>,
}

/// Completes post-stream pipeline finalization in strict topological order:
/// 1. Drains worker pools and joins threads
/// 2. Resolves deferred hard links (now that all regular files exist on disk)
/// 3. Resolves deferred FAT symlinks
/// 4. Applies directory metadata in reverse depth order
pub fn finalize(
    root: &RootDir,
    workers: Workers,
    deferred: Deferred,
    stats: &mut ExtractionStats,
) -> Result<()> {
    stats.small_files_duration = stats
        .stream_duration
        .saturating_sub(stats.large_files_duration);

    // Phase 2 Finalization: Drain worker pool and join threads
    let drain_start = Instant::now();
    let reports = workers.finish()?;
    stats.drain_duration = drain_start.elapsed();

    stats.bytes_written =
        reports.iter().map(|w| w.bytes_written).sum::<u64>() + stats.large_files_bytes;
    stats.symlinks_count = reports.iter().map(|w| w.symlinks_created).sum::<u64>();
    stats.worker_reports = reports;

    if let Some(ref meter) = stats.input_meter {
        stats.bytes_read = meter.bytes();
        stats.upstream_starvation_duration = meter.wait_duration();
    }

    // Phase 2.5 Finalization: Resolve deferred hard links
    for (link_path, target_path) in deferred.hard_links {
        root.hard_link(&target_path, &link_path)?;
        stats.ops.hard_links_created.fetch_add(1, Ordering::Relaxed);
    }

    // Phase 3 Finalization: Resolve deferred FAT symlinks
    let symlink_start = Instant::now();
    let fat_copies = resolve_deferred_fat_symlinks(root, deferred.symlinks)?;
    stats.fat_symlink_copies_count = fat_copies;
    stats.symlink_duration = symlink_start.elapsed();

    // Phase 4 Finalization: Apply deferred directory metadata in reverse depth order
    let dir_meta_start = Instant::now();
    apply_deferred_directory_metadata(root, deferred.dirs)?;
    stats.dir_meta_duration = dir_meta_start.elapsed();

    Ok(())
}
