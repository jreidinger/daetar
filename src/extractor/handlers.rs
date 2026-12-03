use smallvec::SmallVec;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use super::entry::{special_node_kind, EntryContext};
use super::finalize::{finalize, Deferred};
use super::workers::Workers;
use crate::buffer_pool::{Chunk, ChunkPool};
use crate::cli::Cli;
use crate::error::{Error, Result};
use crate::fast_path::FastPathStreamer;
use crate::memory::MemoryBudget;
use crate::metadata::{apply_nofollow_metadata, DirMetadata, FileMetadata, NodeMetadata};
use crate::rootfs::{NodeKind, RootDir};
use crate::security::sanitize_archive_path;
use crate::stats::{ExtractionStats, Warning};
use crate::symlink::{handle_symlink_entry, SymlinkOutcome};
use crate::task::{ExtractTask, TaskPayload};

/// Reads a fixed-length slice from `entry` into a freshly checked-out pool chunk.
pub fn read_chunk<R: Read>(pool: &Arc<ChunkPool>, entry: &mut R, len: usize) -> Result<Chunk> {
    let mut chunk = pool.checkout();
    entry
        .read_exact(&mut chunk.as_mut_slice()[..len])
        .map_err(Error::Archive)?;
    chunk.set_len(len);
    Ok(chunk)
}

pub(super) struct ExtractSession<'a> {
    cli: &'a Cli,
    budget: &'a MemoryBudget,
    root: Arc<RootDir>,
    pub(super) stats: &'a mut ExtractionStats,
    chunk_pool: Arc<ChunkPool>,
    fast_path: FastPathStreamer,
    pub(super) workers: Workers,
    deferred: Deferred,
    last_parent_dir: Option<PathBuf>,
}

impl<'a> ExtractSession<'a> {
    pub(super) fn new(
        cli: &'a Cli,
        budget: &'a MemoryBudget,
        root: Arc<RootDir>,
        stats: &'a mut ExtractionStats,
        chunk_pool: Arc<ChunkPool>,
        workers: Workers,
    ) -> Self {
        let fast_path = FastPathStreamer::new(Arc::clone(&root), budget.big_buffer_size);
        Self {
            cli,
            budget,
            root,
            stats,
            chunk_pool,
            fast_path,
            workers,
            deferred: Deferred::default(),
            last_parent_dir: None,
        }
    }

    /// Ensures the parent directory of `dest_path` exists within the root, skipping
    /// redundant syscalls if it matches the previously verified parent directory.
    fn ensure_parent_once(&mut self, dest_path: &Path) -> Result<()> {
        if let Some(parent) = dest_path.parent() {
            if self.last_parent_dir.as_deref() != Some(parent) {
                self.root.ensure_dir_all(parent)?;
                self.last_parent_dir = Some(parent.to_path_buf());
            }
        }
        Ok(())
    }

    /// Handles a directory entry: eagerly creates it with default mode and defers metadata.
    fn handle_dir(&mut self, ctx: EntryContext) -> Result<()> {
        self.root.create_dir(&ctx.dest_path)?;
        self.stats.dirs_count += 1;
        self.deferred.dirs.push(DirMetadata {
            path: ctx.dest_path,
            uid: ctx.uid,
            gid: ctx.gid,
            mode: ctx.mode,
            mtime: ctx.mtime,
            xattrs: ctx.xattrs,
            policy: ctx.policy,
        });
        Ok(())
    }

    /// Handles a symlink entry according to target mount capability and policy.
    fn handle_symlink<R: Read>(
        &mut self,
        ctx: EntryContext,
        entry: &mut tar::Entry<R>,
    ) -> Result<()> {
        if let Some(target) = entry.link_name().map_err(Error::Archive)? {
            self.stats.symlinks_count += 1;
            self.ensure_parent_once(&ctx.dest_path)?;

            match handle_symlink_entry(
                &self.root,
                &ctx.dest_path,
                &target,
                ctx.target_mount.supports_symlinks,
                self.cli.fat_symlinks,
                &mut self.deferred.symlinks,
                ctx.uid,
                ctx.gid,
                ctx.mode,
                ctx.mtime,
            )? {
                SymlinkOutcome::Created => {
                    let meta = NodeMetadata {
                        uid: ctx.uid,
                        gid: ctx.gid,
                        mode: None,
                        mtime: ctx.mtime,
                        policy: ctx.policy,
                    };
                    apply_nofollow_metadata(&self.root, &ctx.dest_path, &meta)?;
                }
                SymlinkOutcome::Skipped { warning } => {
                    if let Some(w) = warning {
                        self.stats.warnings.push(w);
                    }
                }
                SymlinkOutcome::Deferred => {}
            }
        }
        Ok(())
    }

    /// Defers hard link creation until all regular files exist on disk.
    fn handle_hard_link<R: Read>(
        &mut self,
        ctx: EntryContext,
        entry: &mut tar::Entry<R>,
    ) -> Result<()> {
        if let Some(target) = entry.link_name().map_err(Error::Archive)? {
            let target_path = sanitize_archive_path(&self.cli.target, &target)?;
            self.deferred.hard_links.push((ctx.dest_path, target_path));
        }
        Ok(())
    }

    /// Handles FIFOs and character/block device nodes; unprivileged errors warn and continue.
    fn handle_special<R: Read>(
        &mut self,
        ctx: EntryContext,
        entry: &mut tar::Entry<R>,
        kind: NodeKind,
    ) -> Result<()> {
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

        match self
            .root
            .mknod(&ctx.dest_path, kind, ctx.mode, major, minor)
        {
            Ok(()) => {
                let meta = NodeMetadata {
                    uid: ctx.uid,
                    gid: ctx.gid,
                    mode: Some(ctx.mode),
                    mtime: ctx.mtime,
                    policy: ctx.policy,
                };
                apply_nofollow_metadata(&self.root, &ctx.dest_path, &meta)?;
            }
            Err(e) => {
                self.stats.special_nodes_failed += 1;
                self.stats.warnings.push(Warning(format!(
                    "cannot create {} '{}': {}",
                    kind,
                    ctx.dest_path.display(),
                    e
                )));
            }
        }
        Ok(())
    }

    /// Handles regular files and unknown typeflags, choosing between small-file chunking and fast-path streaming.
    fn handle_file<R: Read>(&mut self, ctx: EntryContext, entry: &mut tar::Entry<R>) -> Result<()> {
        if !matches!(ctx.entry_type.as_byte(), b'0' | 0 | b'7' | b'S') {
            self.stats.warnings.push(Warning(format!(
                "{}: unknown file type '{}', extracted as normal file",
                ctx.dest_path.display(),
                ctx.entry_type.as_byte().escape_ascii()
            )));
        }
        self.ensure_parent_once(&ctx.dest_path)?;

        if ctx.size >= self.budget.big_buffer_size as u64 {
            self.handle_large_file(ctx, entry)
        } else {
            self.handle_small_file(ctx, entry)
        }
    }

    /// Large file fast-path: streams content directly and offloads close/metadata to worker.
    fn handle_large_file<R: Read>(
        &mut self,
        ctx: EntryContext,
        entry: &mut tar::Entry<R>,
    ) -> Result<()> {
        self.stats.large_files_count += 1;
        self.stats.large_files_bytes += ctx.size;
        self.stats.ops.files_created.fetch_add(1, Ordering::Relaxed);
        self.stats.ops.write_calls.fetch_add(1, Ordering::Relaxed);

        let big_file_tx = self.workers.big_file_sender(ctx.target_mount.io_profile);
        let file_meta = FileMetadata {
            uid: ctx.uid,
            gid: ctx.gid,
            mode: ctx.mode,
            mtime: ctx.mtime,
            xattrs: ctx.xattrs,
            policy: ctx.policy,
        };

        let large_start = Instant::now();
        let written = self
            .fast_path
            .stream_file(
                entry,
                ctx.size,
                &ctx.dest_path,
                ctx.target_mount.supports_fallocate,
                big_file_tx,
                file_meta,
            )
            .map_err(|e| self.workers.resolve(e))?;

        self.stats.large_files_duration += large_start.elapsed();
        self.stats.bytes_written += written;
        Ok(())
    }

    /// Small file path: reads payload into 64 KiB chunks and dispatches task to directory worker.
    fn handle_small_file<R: Read>(
        &mut self,
        ctx: EntryContext,
        entry: &mut tar::Entry<R>,
    ) -> Result<()> {
        self.stats.small_files_count += 1;
        self.stats.small_files_bytes += ctx.size;

        let chunk_size = self.chunk_pool.chunk_size() as u64;
        let payload = if ctx.size == 0 {
            TaskPayload::Empty
        } else if ctx.size <= chunk_size {
            TaskPayload::Single(read_chunk(&self.chunk_pool, entry, ctx.size as usize)?)
        } else {
            let mut chunks = SmallVec::new();
            let mut remaining = ctx.size;
            while remaining > 0 {
                let to_read = chunk_size.min(remaining) as usize;
                chunks.push(read_chunk(&self.chunk_pool, entry, to_read)?);
                remaining -= to_read as u64;
            }
            TaskPayload::Multi(chunks)
        };

        self.stats.bytes_written += ctx.size;

        let file_meta = FileMetadata {
            uid: ctx.uid,
            gid: ctx.gid,
            mode: ctx.mode,
            mtime: ctx.mtime,
            xattrs: ctx.xattrs,
            policy: ctx.policy,
        };

        let target_tx = self
            .workers
            .sender_for(ctx.target_mount.io_profile, &ctx.dest_path);

        let task = ExtractTask::SmallFile {
            dest_path: ctx.dest_path,
            payload,
            metadata: file_meta,
        };

        target_tx
            .send(task)
            .map_err(|_| self.workers.resolve(Error::WorkerDisconnected))?;
        Ok(())
    }

    /// Dispatches an entry context to the appropriate handler by entry type.
    pub fn dispatch<R: Read>(
        &mut self,
        ctx: EntryContext,
        entry: &mut tar::Entry<R>,
    ) -> Result<()> {
        if ctx.entry_type.is_dir() || ctx.entry_type.as_byte() == b'D' {
            self.handle_dir(ctx)
        } else if ctx.entry_type.is_symlink() {
            self.handle_symlink(ctx, entry)
        } else if ctx.entry_type.is_hard_link() {
            self.handle_hard_link(ctx, entry)
        } else if let Some(kind) = special_node_kind(ctx.entry_type) {
            self.handle_special(ctx, entry, kind)
        } else {
            self.handle_file(ctx, entry)
        }
    }

    /// Finalizes the extraction session, executing post-stream stages.
    pub(super) fn finish(self) -> Result<()> {
        finalize(&self.root, self.workers, self.deferred, self.stats)
    }
}
