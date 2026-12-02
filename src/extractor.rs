use smallvec::SmallVec;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::Path;
use std::time::Instant;

use crate::buffer_pool::{ChunkHandle, ChunkPool, CHUNK_SIZE};
use crate::cli::Cli;
use crate::fast_path::FastPathStreamer;
use crate::memory::MemoryBudget;
use crate::metadata::{
    apply_deferred_directory_metadata, parse_pax_xattrs, DirMetadata, FileMetadata,
};
use crate::profiler::{MountIoProfile, MountTable};
use crate::security::sanitize_archive_path;
use crate::stats::ExtractionStats;
use crate::symlink::{handle_symlink_entry, resolve_deferred_fat_symlinks, DeferredFatSymlink};
use crate::task::{ExtractTask, TaskPayload};
use crate::worker::WorkerPool;

fn hash_directory(parent: &Path, num_workers: usize) -> usize {
    if num_workers <= 1 {
        return 0;
    }
    let mut hasher = DefaultHasher::new();
    parent.hash(&mut hasher);
    (hasher.finish() as usize) % num_workers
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

    /// Runs multi-threaded Phase 3 extraction pipeline on an arbitrary tar input stream (typically stdin)
    pub fn extract<R: Read>(mut self, reader: R) -> std::io::Result<ExtractionStats> {
        let stream_start = Instant::now();

        // 1. Initialize Slab Buffer Pool
        let chunk_pool = ChunkPool::new(self.budget.chunk_count, self.budget.chunk_size);

        // 2. Compute Worker Pool Concurrency
        let cpus = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(4);
        let parallel_workers = self.cli.workers.unwrap_or_else(|| (cpus / 2).clamp(2, 16));
        let rotary_workers = if self.mount_table.has_rotational_mount() {
            self.cli.workers.unwrap_or(2)
        } else {
            0
        };

        // 3. Spawn Parallel and Rotary Worker Pools with Dedicated Channels
        let (parallel_pool, parallel_txs) = WorkerPool::spawn(
            parallel_workers,
            self.budget.parallel_channel_depth,
            std::sync::Arc::clone(&chunk_pool),
            true, // enable io_uring with automatic fallback
            std::sync::Arc::clone(&self.stats.ops),
        );

        let (rotary_pool, rotary_txs) = if rotary_workers > 0 {
            let (pool, txs) = WorkerPool::spawn(
                rotary_workers,
                self.budget.rotary_channel_depth,
                std::sync::Arc::clone(&chunk_pool),
                false, // rotary uses standard sequential POSIX writes
                std::sync::Arc::clone(&self.stats.ops),
            );
            (Some(pool), Some(txs))
        } else {
            (None, None)
        };

        // 4. Initialize Fast-Path Streamer for large files
        let mut fast_path = FastPathStreamer::new(self.budget.big_buffer_size);

        let mut archive = tar::Archive::new(reader);
        let entries = archive.entries()?;
        let mut last_parent_dir: Option<std::path::PathBuf> = None;

        for entry_res in entries {
            // Abort promptly once a worker has failed instead of reading the rest of the stream.
            if parallel_pool.has_failed() || rotary_pool.as_ref().is_some_and(|p| p.has_failed()) {
                drop(parallel_txs);
                drop(rotary_txs);
                parallel_pool.drain()?;
                if let Some(pool) = rotary_pool {
                    pool.drain()?;
                }
                return Err(std::io::Error::other("worker thread failed"));
            }

            let mut entry = entry_res?;
            let entry_type = entry.header().entry_type();
            let uid = entry.header().uid().unwrap_or(0);
            let gid = entry.header().gid().unwrap_or(0);
            let mode = entry.header().mode().unwrap_or(0o644);
            let mtime = entry.header().mtime().unwrap_or(0) as i64;
            let size = entry.header().size().unwrap_or(0);

            let raw_path = entry.path()?.to_path_buf();
            let dest_path = sanitize_archive_path(&self.cli.target, &raw_path).map_err(|e| {
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string())
            })?;

            let xattrs = parse_pax_xattrs(&mut entry);

            // Longest-Prefix Mount Route Lookup
            let target_mount = self.mount_table.route(&dest_path);

            if entry_type.is_dir() {
                // Directories: Eagerly create with permissive mode, defer metadata
                if let Err(e) = std::fs::create_dir(&dest_path) {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        if !dest_path.is_dir() {
                            let _ = std::fs::remove_file(&dest_path);
                            std::fs::create_dir(&dest_path)?;
                        }
                    } else {
                        std::fs::create_dir_all(&dest_path)?;
                    }
                }
                self.stats.dirs_count += 1;

                self.deferred_dirs.push(DirMetadata {
                    path: dest_path,
                    uid,
                    gid,
                    mode,
                    mtime,
                    atime: None,
                    xattrs,
                });
            } else if entry_type.is_symlink() {
                if let Some(target) = entry.link_name()? {
                    self.stats.symlinks_count += 1;
                    if let Some(parent) = dest_path.parent() {
                        if last_parent_dir.as_deref() != Some(parent) {
                            std::fs::create_dir_all(parent)?;
                            last_parent_dir = Some(parent.to_path_buf());
                        }
                    }
                    handle_symlink_entry(
                        &self.cli.target,
                        &dest_path,
                        &target,
                        target_mount.supports_symlinks,
                        self.cli.fat_symlinks,
                        &mut self.deferred_symlinks,
                        uid,
                        gid,
                        mode,
                        mtime,
                    )?;
                }
            } else if entry_type.is_hard_link() {
                if let Some(target) = entry.link_name()? {
                    self.stats.symlinks_count += 1;
                    let target_path = sanitize_archive_path(&self.cli.target, &target).map_err(|e| {
                        std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string())
                    })?;
                    self.deferred_hard_links.push((dest_path, target_path));
                }
            } else if entry_type.is_file() {
                if let Some(parent) = dest_path.parent() {
                    if last_parent_dir.as_deref() != Some(parent) {
                        std::fs::create_dir_all(parent)?;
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
                    atime: None,
                    xattrs,
                };

                if size >= self.budget.big_buffer_size as u64 {
                    // Large File Fast-Path: Double-buffered streaming + fallocate
                    self.stats.large_files_count += 1;
                    self.stats.large_files_bytes += size;
                    self.stats.ops.files_created.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.stats.ops.write_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                    let big_file_tx = match target_mount.io_profile {
                        MountIoProfile::Sequential => {
                            let txs = rotary_txs.as_ref().unwrap_or(&parallel_txs);
                            &txs[0]
                        }
                        MountIoProfile::Parallel => &parallel_txs[0],
                    };

                    let large_start = Instant::now();
                    let written = fast_path.stream_file(
                        &mut entry,
                        size,
                        &dest_path,
                        target_mount.supports_fallocate,
                        big_file_tx,
                        file_meta,
                    )?;
                    self.stats.large_files_duration += large_start.elapsed();
                    self.stats.bytes_written += written;
                } else {
                    // Small File: Buffer into fixed 64 KiB chunks and dispatch to worker pool
                    self.stats.small_files_count += 1;
                    self.stats.small_files_bytes += size;

                    let payload = if size == 0 {
                        TaskPayload::Empty
                    } else if size <= CHUNK_SIZE as u64 {
                        let chunk_id = chunk_pool.checkout();
                        unsafe {
                            let slice = chunk_pool.get_slice_mut(chunk_id);
                            entry.read_exact(&mut slice[..size as usize])?;
                        }
                        TaskPayload::Single(ChunkHandle {
                            chunk_id,
                            len: size as u32,
                        })
                    } else {
                        let mut handles = SmallVec::new();
                        let mut remaining = size;
                        while remaining > 0 {
                            let chunk_id = chunk_pool.checkout();
                            let to_read = (CHUNK_SIZE as u64).min(remaining) as usize;
                            unsafe {
                                let slice = chunk_pool.get_slice_mut(chunk_id);
                                entry.read_exact(&mut slice[..to_read])?;
                            }
                            handles.push(ChunkHandle {
                                chunk_id,
                                len: to_read as u32,
                            });
                            remaining -= to_read as u64;
                        }
                        TaskPayload::Multi(handles)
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
                        std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "Worker thread pool channel disconnected",
                        )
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
        for (link_path, target_path) in self.deferred_hard_links {
            if let Err(e) = std::fs::hard_link(&target_path, &link_path) {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    if link_path.is_dir() {
                        let _ = std::fs::remove_dir_all(&link_path);
                    } else {
                        let _ = std::fs::remove_file(&link_path);
                    }
                    std::fs::hard_link(&target_path, &link_path)?;
                } else if e.kind() == std::io::ErrorKind::NotFound {
                    if let Some(parent) = link_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    std::fs::hard_link(&target_path, &link_path)?;
                } else {
                    return Err(e);
                }
            }
            self.stats.ops.hard_links_created.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        // Phase 3 Finalization: Resolve deferred FAT symlinks
        let symlink_start = Instant::now();
        let fat_copies = resolve_deferred_fat_symlinks(&self.cli.target, self.deferred_symlinks)?;
        self.stats.fat_symlink_copies_count = fat_copies;
        self.stats.symlink_duration = symlink_start.elapsed();

        // Phase 4 Finalization: Apply deferred directory metadata in reverse depth order
        let dir_meta_start = Instant::now();
        apply_deferred_directory_metadata(self.deferred_dirs)?;
        self.stats.dir_meta_duration = dir_meta_start.elapsed();

        Ok(self.stats)
    }
}
