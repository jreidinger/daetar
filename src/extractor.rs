use smallvec::SmallVec;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::Path;
use std::time::Instant;

use crate::buffer_pool::{Chunk, ChunkPool};
use crate::cli::Cli;
use crate::error::{Error, Result};
use crate::fast_path::FastPathStreamer;
use crate::header::{read_attrs, EntryAttrs};
use crate::memory::MemoryBudget;
use crate::metadata::{
    apply_deferred_directory_metadata, apply_nofollow_metadata, DirMetadata, FileMetadata,
    NodeMetadata, PermissionPolicy,
};
use crate::pax::PaxRecords;
use crate::profiler::{MountIoProfile, MountTable};
use crate::rootfs::{NodeKind, RootDir};
use crate::security::sanitize_archive_path;
use crate::stats::{ExtractionStats, Warning};
use crate::symlink::{
    handle_symlink_entry, resolve_deferred_fat_symlinks, DeferredFatSymlink, SymlinkOutcome,
};
use crate::task::{ExtractTask, TaskPayload};
use crate::worker::WorkerPool;
use crate::worker_plan::WorkerPlan;

fn hash_directory(parent: &Path, num_workers: usize) -> usize {
    if num_workers <= 1 {
        return 0;
    }
    let mut hasher = DefaultHasher::new();
    parent.hash(&mut hasher);
    (hasher.finish() as usize) % num_workers
}
/// Maps a tar entry type to the special file it describes, if any.
fn special_node_kind(entry_type: tar::EntryType) -> Option<NodeKind> {
    match entry_type {
        t if t.is_fifo() => Some(NodeKind::Fifo),
        t if t.is_character_special() => Some(NodeKind::CharDevice),
        t if t.is_block_special() => Some(NodeKind::BlockDevice),
        _ => None,
    }
}

/// Checks a chunk out of the pool (blocking when it is exhausted) and fills it with `len` bytes
/// from the current tar entry. An error drops the chunk, which returns it to the pool.
fn read_chunk<R: Read>(
    pool: &std::sync::Arc<ChunkPool>,
    entry: &mut R,
    len: usize,
) -> Result<Chunk> {
    let mut chunk = pool.checkout();
    entry
        .read_exact(&mut chunk.as_mut_slice()[..len])
        .map_err(Error::Archive)?;
    chunk.set_len(len);
    Ok(chunk)
}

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
    deferred_dirs: Vec<DirMetadata>,
    deferred_symlinks: Vec<DeferredFatSymlink>,
    deferred_hard_links: Vec<(std::path::PathBuf, std::path::PathBuf)>,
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
            deferred_dirs: Vec::new(),
            deferred_symlinks: Vec::new(),
            deferred_hard_links: Vec::new(),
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

        // 0. Open the jailed extraction root: every filesystem access below resolves inside it
        let root = std::sync::Arc::new(RootDir::open(&self.cli.target)?);

        // 1. Initialize Slab Buffer Pool
        let chunk_pool = ChunkPool::new(self.budget.chunk_count, self.budget.chunk_size);

        // 2. Decide Worker Pool Concurrency (recorded so the report shows what really ran)
        let plan = WorkerPlan::detect(self.cli, self.mount_table);
        self.stats.workers = plan;

        // 3. Spawn Parallel and Rotary Worker Pools with Dedicated Channels
        let (parallel_pool, parallel_txs) = WorkerPool::spawn(
            plan.parallel,
            self.budget.parallel_channel_depth,
            std::sync::Arc::clone(&root),
            true, // enable io_uring with automatic fallback
            std::sync::Arc::clone(&self.stats.ops),
        );

        let (rotary_pool, rotary_txs) = if plan.rotary > 0 {
            let (pool, txs) = WorkerPool::spawn(
                plan.rotary,
                self.budget.rotary_channel_depth,
                std::sync::Arc::clone(&root),
                false, // rotary uses standard sequential POSIX writes
                std::sync::Arc::clone(&self.stats.ops),
            );
            (Some(pool), Some(txs))
        } else {
            (None, None)
        };

        // 4. Initialize Fast-Path Streamer for large files
        let mut fast_path =
            FastPathStreamer::new(std::sync::Arc::clone(&root), self.budget.big_buffer_size);

        let mut archive = tar::Archive::new(reader);
        let entries = archive.entries().map_err(Error::Archive)?;
        let mut last_parent_dir: Option<std::path::PathBuf> = None;
        let mut global_pax = PaxRecords::default();

        for entry_res in entries {
            // Abort promptly once a worker has failed instead of reading the rest of the stream.
            if parallel_pool.has_failed() || rotary_pool.as_ref().is_some_and(|p| p.has_failed()) {
                let err = parallel_pool
                    .take_error()
                    .or_else(|| rotary_pool.as_ref().and_then(|p| p.take_error()));
                drop(parallel_txs);
                drop(rotary_txs);
                let _ = parallel_pool.drain();
                if let Some(pool) = rotary_pool {
                    let _ = pool.drain();
                }
                return Err(err.unwrap_or(Error::WorkerDisconnected));
            }

            let mut entry = entry_res.map_err(Error::Archive)?;
            let entry_type = entry.header().entry_type();

            // GNU volume label ('V'): a tape label, not a file. GNU tar ignores it on extraction.
            if entry_type.as_byte() == b'V' {
                continue;
            }

            // A global PAX header changes the defaults for every entry that follows.
            if entry_type.is_pax_global_extensions() {
                let records = PaxRecords::from_entry(
                    &mut entry,
                    std::path::Path::new("<global PAX header>"),
                )?;
                global_pax.merge_global(records);
                continue;
            }

            // PAX/GNU extension records describe other entries and carry no file of their own
            // (the tar crate has already applied the per-entry ones).
            if entry_type.is_pax_local_extensions()
                || entry_type.is_gnu_longname()
                || entry_type.is_gnu_longlink()
            {
                continue;
            }
            // The real size: for sparse entries the header holds only the stored size.
            let size = entry.size();

            let raw_path = entry.path().map_err(Error::Archive)?.to_path_buf();
            // Header fields, overridden by global then local PAX records (GNU tar precedence).
            let header_attrs = read_attrs(entry.header(), &raw_path)?;
            let local_pax = PaxRecords::from_entry(&mut entry, &raw_path)?;
            let (
                EntryAttrs {
                    uid,
                    gid,
                    mode,
                    mtime,
                },
                xattrs,
            ) = global_pax.resolve(local_pax, header_attrs);
            let dest_path = sanitize_archive_path(&self.cli.target, &raw_path)?;

            // Longest-Prefix Mount Route Lookup
            let target_mount = self.mount_table.route(&dest_path);
            let policy = PermissionPolicy::for_mount(target_mount.supports_ownership);

            // 'D' is a GNU incremental-dump directory; like GNU tar we create the directory and
            // ignore its dump listing (the tar iterator skips the body).
            if entry_type.is_dir() || entry_type.as_byte() == b'D' {
                // Directories: Eagerly create with permissive mode, defer metadata
                root.create_dir(&dest_path)?;
                self.stats.dirs_count += 1;

                self.deferred_dirs.push(DirMetadata {
                    path: dest_path,
                    uid,
                    gid,
                    mode,
                    mtime,
                    xattrs,
                    policy,
                });
            } else if entry_type.is_symlink() {
                if let Some(target) = entry.link_name().map_err(Error::Archive)? {
                    self.stats.symlinks_count += 1;
                    if let Some(parent) = dest_path.parent() {
                        if last_parent_dir.as_deref() != Some(parent) {
                            root.ensure_dir_all(parent)?;
                            last_parent_dir = Some(parent.to_path_buf());
                        }
                    }
                    match handle_symlink_entry(
                        &root,
                        &dest_path,
                        &target,
                        target_mount.supports_symlinks,
                        self.cli.fat_symlinks,
                        &mut self.deferred_symlinks,
                        uid,
                        gid,
                        mode,
                        mtime,
                    )? {
                        SymlinkOutcome::Created => {
                            let meta = NodeMetadata {
                                uid,
                                gid,
                                mode: None,
                                mtime,
                                policy,
                            };
                            apply_nofollow_metadata(&root, &dest_path, &meta)?;
                        }
                        SymlinkOutcome::Skipped { warning } => {
                            if let Some(w) = warning {
                                self.stats.warnings.push(w);
                            }
                        }
                        SymlinkOutcome::Deferred => {}
                    }
                }
            } else if entry_type.is_hard_link() {
                if let Some(target) = entry.link_name().map_err(Error::Archive)? {
                    let target_path = sanitize_archive_path(&self.cli.target, &target)?;
                    self.deferred_hard_links.push((dest_path, target_path));
                }
            } else if let Some(kind) = special_node_kind(entry_type) {
                self.stats.special_nodes_count += 1;
                let major = entry
                    .header()
                    .device_major()
                    .map_err(Error::Archive)?
                    .unwrap_or(0);
                let minor = entry
                    .header()
                    .device_minor()
                    .map_err(Error::Archive)?
                    .unwrap_or(0);
                // Like GNU tar, report and carry on: unprivileged runs cannot create devices.
                match root.mknod(&dest_path, kind, mode, major, minor) {
                    Ok(()) => {
                        let meta = NodeMetadata {
                            uid,
                            gid,
                            mode: Some(mode),
                            mtime,
                            policy,
                        };
                        apply_nofollow_metadata(&root, &dest_path, &meta)?;
                    }
                    Err(e) => {
                        self.stats.special_nodes_failed += 1;
                        self.stats.warnings.push(Warning(format!(
                            "cannot create {} '{}': {}",
                            kind,
                            dest_path.display(),
                            e
                        )));
                    }
                }
            } else {
                // Regular files, plus everything else: POSIX, GNU tar and the tar crate all treat an
                // unrecognized typeflag as a regular file. GNU tar warns about it, and so do we.
                if !matches!(entry_type.as_byte(), b'0' | 0 | b'7' | b'S') {
                    self.stats.warnings.push(Warning(format!(
                        "{}: unknown file type '{}', extracted as normal file",
                        dest_path.display(),
                        entry_type.as_byte().escape_ascii()
                    )));
                }
                if let Some(parent) = dest_path.parent() {
                    if last_parent_dir.as_deref() != Some(parent) {
                        root.ensure_dir_all(parent)?;
                        last_parent_dir = Some(parent.to_path_buf());
                    }
                }

                // Select target worker channel using directory-affinity hashing:
                // Routing all files within the same directory to the same worker thread eliminates
                // Linux kernel directory inode lock (down_write(&dir->i_rwsem)) contention across threads.
                let target_tx = match target_mount.io_profile {
                    MountIoProfile::Sequential => {
                        let txs = rotary_txs.as_ref().unwrap_or(&parallel_txs);
                        let parent = dest_path.parent().unwrap_or(&dest_path);
                        let idx = hash_directory(parent, txs.len());
                        &txs[idx]
                    }
                    MountIoProfile::Parallel => {
                        let parent = dest_path.parent().unwrap_or(&dest_path);
                        let idx = hash_directory(parent, parallel_txs.len());
                        &parallel_txs[idx]
                    }
                };

                let file_meta = FileMetadata {
                    uid,
                    gid,
                    mode,
                    mtime,
                    xattrs,
                    policy,
                };

                if size >= self.budget.big_buffer_size as u64 {
                    // Large File Fast-Path: Double-buffered streaming + fallocate
                    self.stats.large_files_count += 1;
                    self.stats.large_files_bytes += size;
                    self.stats
                        .ops
                        .files_created
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.stats
                        .ops
                        .write_calls
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                    let big_file_tx = match target_mount.io_profile {
                        MountIoProfile::Sequential => {
                            let txs = rotary_txs.as_ref().unwrap_or(&parallel_txs);
                            &txs[0]
                        }
                        MountIoProfile::Parallel => &parallel_txs[0],
                    };

                    let large_start = Instant::now();
                    let written = fast_path
                        .stream_file(
                            &mut entry,
                            size,
                            &dest_path,
                            target_mount.supports_fallocate,
                            big_file_tx,
                            file_meta,
                        )
                        .map_err(|e| {
                            if matches!(e, Error::WorkerDisconnected) {
                                if let Some(err) = parallel_pool.take_error() {
                                    return err;
                                }
                                if let Some(ref pool) = rotary_pool {
                                    if let Some(err) = pool.take_error() {
                                        return err;
                                    }
                                }
                            }
                            e
                        })?;
                    self.stats.large_files_duration += large_start.elapsed();
                    self.stats.bytes_written += written;
                } else {
                    // Small File: Buffer into fixed 64 KiB chunks and dispatch to worker pool
                    self.stats.small_files_count += 1;
                    self.stats.small_files_bytes += size;

                    let chunk_size = chunk_pool.chunk_size() as u64;
                    let payload = if size == 0 {
                        TaskPayload::Empty
                    } else if size <= chunk_size {
                        TaskPayload::Single(read_chunk(&chunk_pool, &mut entry, size as usize)?)
                    } else {
                        let mut chunks = SmallVec::new();
                        let mut remaining = size;
                        while remaining > 0 {
                            let to_read = chunk_size.min(remaining) as usize;
                            chunks.push(read_chunk(&chunk_pool, &mut entry, to_read)?);
                            remaining -= to_read as u64;
                        }
                        TaskPayload::Multi(chunks)
                    };

                    self.stats.bytes_written += size;

                    let task = ExtractTask::SmallFile {
                        dest_path,
                        payload,
                        metadata: file_meta,
                    };

                    target_tx.send(task).map_err(|_| {
                        if let Some(err) = parallel_pool.take_error() {
                            return err;
                        }
                        if let Some(ref pool) = rotary_pool {
                            if let Some(err) = pool.take_error() {
                                return err;
                            }
                        }
                        Error::WorkerDisconnected
                    })?;
                }
            }
        }

        self.stats.stream_duration = stream_start.elapsed();
        self.stats.small_files_duration = self
            .stats
            .stream_duration
            .saturating_sub(self.stats.large_files_duration);

        // Phase 2 Finalization: Drop channel senders so workers exit their receive loops, then drain
        drop(parallel_txs);
        drop(rotary_txs);

        let drain_start = Instant::now();
        parallel_pool.drain()?;
        if let Some(pool) = rotary_pool {
            pool.drain()?;
        }
        self.stats.drain_duration = drain_start.elapsed();

        // Phase 2.5 Finalization: Resolve deferred hard links (now that all regular files are committed to disk)
        for (link_path, target_path) in std::mem::take(&mut self.deferred_hard_links) {
            root.hard_link(&target_path, &link_path)?;
            self.stats
                .ops
                .hard_links_created
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        // Phase 3 Finalization: Resolve deferred FAT symlinks
        let symlink_start = Instant::now();
        let fat_copies =
            resolve_deferred_fat_symlinks(&root, std::mem::take(&mut self.deferred_symlinks))?;
        self.stats.fat_symlink_copies_count = fat_copies;
        self.stats.symlink_duration = symlink_start.elapsed();

        // Phase 4 Finalization: Apply deferred directory metadata in reverse depth order
        let dir_meta_start = Instant::now();
        apply_deferred_directory_metadata(&root, std::mem::take(&mut self.deferred_dirs))?;
        self.stats.dir_meta_duration = dir_meta_start.elapsed();

        Ok(())
    }
}
