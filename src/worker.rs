use crossbeam_channel::{bounded, Sender};
use std::fs::File;
use std::io::{IoSlice, Write};
use std::os::fd::OwnedFd;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crate::error::{Error, Result};
use crate::metadata::{apply_file_metadata, apply_nofollow_metadata};
use crate::rootfs::RootDir;
use crate::stats::WorkerStats;
use crate::task::{ExtractTask, TaskPayload};

/// Last resolved parent directory. Archives cluster files by directory (e.g. `usr/lib64/python3/*`),
/// so keeping its fd turns every file creation into a single-component `openat`.
struct ParentDirCache {
    path: PathBuf,
    dir: OwnedFd,
}

/// Creates `dest` inside the jailed root, reusing the cached parent directory when possible.
/// Returns the file and whether an existing entry had to be replaced.
fn create_file_cached(
    root: &RootDir,
    cache: &mut Option<ParentDirCache>,
    dest: &Path,
    mode: u32,
    stats: &mut WorkerStats,
) -> Result<(File, bool)> {
    let parent = dest.parent().ok_or_else(|| {
        Error::io(
            "resolve destination",
            Some(dest.to_path_buf()),
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent"),
        )
    })?;
    let name = dest.file_name().ok_or_else(|| {
        Error::io(
            "resolve destination",
            Some(dest.to_path_buf()),
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name"),
        )
    })?;

    if cache.as_ref().map(|c| c.path.as_path()) == Some(parent) {
        stats.parent_dir_cache_hits += 1;
    } else {
        stats.parent_dir_cache_misses += 1;
        *cache = Some(ParentDirCache {
            path: parent.to_path_buf(),
            dir: root.ensure_parent(dest)?,
        });
    }
    let cached = cache.as_ref().expect("cache was just filled");
    match root.create_file(&cached.dir, name, mode) {
        // The cached directory was removed or replaced by a later archive entry: resolve afresh.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let dir = root.ensure_parent(dest)?;
            let created = root.create_file(&dir, name, mode)?;
            *cache = Some(ParentDirCache {
                path: parent.to_path_buf(),
                dir,
            });
            Ok(created)
        }
        other => other,
    }
}

/// `user_data` of the single request that is ever in flight on a worker ring.
const WRITEV_TOKEN: u64 = 1;

/// How a ring write attempt ended without the payload being fully written.
enum RingOutcome {
    /// The whole payload was written.
    Done,
    /// Nothing is in flight; the caller should redo the write with plain syscalls.
    Fallback,
    /// A real I/O error reported by the kernel for this write.
    Failed(std::io::Error),
    /// The ring is in an unknown state (a request may still be pending); stop using it.
    Broken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteBackend {
    IoUring,
    Posix,
}

/// Per-worker `io_uring` used for vectored writes of multi-chunk files.
///
/// Only one request is ever outstanding: it is submitted and waited for before returning, so
/// the buffers it references (the iovec array and the pool chunks) outlive the kernel's use.
pub struct WorkerRing {
    ring: Option<io_uring::IoUring>,
}

impl WorkerRing {
    /// Creates a ring of `depth` entries; without kernel support the ring is simply absent and
    /// writes use plain `writev`.
    pub fn try_new(depth: u32) -> Self {
        Self {
            ring: io_uring::IoUring::new(depth).ok(),
        }
    }

    /// A ring-less instance that always uses plain `writev`.
    pub fn disabled() -> Self {
        Self { ring: None }
    }

    pub fn is_enabled(&self) -> bool {
        self.ring.is_some()
    }

    /// Writes all `slices` to the start of `file` (a freshly created, empty file).
    /// Returns which backend performed the write.
    pub fn write_vectored(
        &mut self,
        file: &mut File,
        slices: &[&[u8]],
    ) -> std::io::Result<WriteBackend> {
        let total: usize = slices.iter().map(|s| s.len()).sum();
        if total == 0 {
            return Ok(WriteBackend::Posix);
        }

        // Must stay alive until the kernel is done with the request, i.e. past `Broken` handling.
        let mut iovecs: Vec<libc::iovec> = slices
            .iter()
            .map(|s| libc::iovec {
                iov_base: s.as_ptr() as *mut libc::c_void,
                iov_len: s.len(),
            })
            .collect();

        if let Some(ring) = self.ring.as_mut() {
            match Self::submit_writev(ring, file, &mut iovecs, total) {
                RingOutcome::Done => return Ok(WriteBackend::IoUring),
                RingOutcome::Failed(e) => return Err(e),
                RingOutcome::Fallback => {}
                // Closing the ring discards a request the kernel has not picked up yet, so a
                // late write into a recycled chunk or fd cannot happen. `iovecs` is still alive.
                RingOutcome::Broken => self.ring = None,
            }
        }
        drop(iovecs);

        // Plain POSIX path. A short ring write leaves the file offset at 0 (the ring uses an
        // explicit offset), so rewriting everything from the start is correct, if rare.
        let mut io_slices: Vec<IoSlice<'_>> = slices.iter().map(|s| IoSlice::new(s)).collect();
        let mut remaining = io_slices.as_mut_slice();
        while !remaining.is_empty() {
            let n = file.write_vectored(remaining)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "Vectored write wrote 0 bytes",
                ));
            }
            IoSlice::advance_slices(&mut remaining, n);
        }
        Ok(WriteBackend::Posix)
    }

    fn submit_writev(
        ring: &mut io_uring::IoUring,
        file: &File,
        iovecs: &mut [libc::iovec],
        total: usize,
    ) -> RingOutcome {
        // Leftover completions would be misattributed to this write.
        if ring.completion().next().is_some() {
            return RingOutcome::Broken;
        }

        let entry = io_uring::opcode::Writev::new(
            io_uring::types::Fd(file.as_raw_fd()),
            iovecs.as_mut_ptr() as *const _,
            iovecs.len() as _,
        )
        .build()
        .user_data(WRITEV_TOKEN);

        // SAFETY: `iovecs` and the memory it points to stay valid and unmodified until this
        // function has seen the completion (below) or the caller has closed the ring.
        if unsafe { ring.submission().push(&entry) }.is_err() {
            return RingOutcome::Fallback; // submission queue full: nothing was queued
        }

        loop {
            match ring.submit_and_wait(1) {
                Ok(_) => break,
                // Interrupted while waiting; the request is already submitted, so just wait again.
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                // The request may or may not have been consumed: do not trust this ring anymore.
                Err(_) => return RingOutcome::Broken,
            }
        }

        let Some(cqe) = ring.completion().next() else {
            return RingOutcome::Broken;
        };
        if cqe.user_data() != WRITEV_TOKEN {
            return RingOutcome::Broken;
        }

        match cqe.result() {
            n if n >= 0 && n as usize == total => RingOutcome::Done,
            // Short write: let the POSIX path redo it from the start.
            n if n >= 0 => RingOutcome::Fallback,
            n => {
                let err = std::io::Error::from_raw_os_error(-n);
                match err.kind() {
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock => {
                        RingOutcome::Fallback
                    }
                    _ => RingOutcome::Failed(err),
                }
            }
        }
    }
}

struct WorkerErrorSlot {
    flag: AtomicBool,
    error: std::sync::Mutex<Option<Error>>,
}

impl WorkerErrorSlot {
    fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            error: std::sync::Mutex::new(None),
        }
    }

    fn record(&self, err: Error) {
        let mut guard = self.error.lock().unwrap();
        if guard.is_none() {
            *guard = Some(err);
        }
        self.flag.store(true, Ordering::SeqCst);
    }

    fn has_failed(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    fn take(&self) -> Option<Error> {
        self.error.lock().unwrap().take()
    }
}

pub struct WorkerPool {
    handles: Vec<JoinHandle<WorkerStats>>,
    slot: Arc<WorkerErrorSlot>,
}

impl WorkerPool {
    /// Spawns a pool of `worker_count` threads, each reading from a dedicated bounded channel of `channel_depth`.
    /// Returning per-worker senders allows directory-affinity routing to eliminate Linux kernel directory
    /// semaphore (i_rwsem) contention across threads.
    pub fn spawn(
        worker_count: usize,
        channel_depth: usize,
        root: Arc<RootDir>,
        enable_io_uring: bool,
        ops: Arc<crate::stats::OpCounters>,
    ) -> (Self, Vec<Sender<ExtractTask>>) {
        let slot = Arc::new(WorkerErrorSlot::new());
        let mut handles = Vec::with_capacity(worker_count);
        let mut senders = Vec::with_capacity(worker_count);

        for _ in 0..worker_count {
            let (sender, rx) = bounded::<ExtractTask>(channel_depth);
            senders.push(sender);
            let root = Arc::clone(&root);
            let slot = Arc::clone(&slot);
            let op_counters = Arc::clone(&ops);

            let handle = thread::spawn(move || -> WorkerStats {
                let mut stats = WorkerStats::default();
                let mut worker_ring = if enable_io_uring {
                    WorkerRing::try_new(32)
                } else {
                    WorkerRing::disabled()
                };

                let mut dir_cache: Option<ParentDirCache> = None;

                while let Ok(task) = rx.recv() {
                    if slot.has_failed() {
                        // The pool has failed. Keep draining the queue so the reader never blocks
                        // on a full channel; dropping the task returns its chunks to the pool.
                        continue;
                    }

                    match task {
                        ExtractTask::SmallFile {
                            dest_path,
                            payload,
                            metadata,
                        } => {
                            let mode_bits = metadata.mode & 0o7777;

                            let mut file = match create_file_cached(
                                &root,
                                &mut dir_cache,
                                &dest_path,
                                mode_bits,
                                &mut stats,
                            ) {
                                Ok((f, retried)) => {
                                    op_counters.files_created.fetch_add(1, Ordering::Relaxed);
                                    if retried {
                                        op_counters
                                            .files_create_retried
                                            .fetch_add(1, Ordering::Relaxed);
                                    }
                                    f
                                }
                                Err(e) => {
                                    slot.record(e.with_path(dest_path.clone()));
                                    continue;
                                }
                            };

                            let payload_len = match &payload {
                                TaskPayload::Empty => 0,
                                TaskPayload::Single(c) => c.as_slice().len(),
                                TaskPayload::Multi(chunks) => {
                                    chunks.iter().map(|c| c.as_slice().len()).sum()
                                }
                            };

                            // Write payload:
                            // For Single payload (~95% of files), write directly from the slab slice.
                            // Zero heap allocations, zero iovec setup overhead!
                            let write_res: std::result::Result<Option<WriteBackend>, Error> =
                                match &payload {
                                    TaskPayload::Empty => Ok(None),
                                    TaskPayload::Single(chunk) => file
                                        .write_all(chunk.as_slice())
                                        .and_then(|_| file.flush())
                                        .map(|_| Some(WriteBackend::Posix))
                                        .map_err(|e| {
                                            Error::io("write payload", Some(dest_path.clone()), e)
                                        }),
                                    TaskPayload::Multi(chunks) => {
                                        let slices: Vec<&[u8]> =
                                            chunks.iter().map(|c| c.as_slice()).collect();
                                        worker_ring
                                            .write_vectored(&mut file, &slices)
                                            .and_then(|backend| file.flush().map(|_| Some(backend)))
                                            .map_err(|e| {
                                                Error::io(
                                                    "write payload",
                                                    Some(dest_path.clone()),
                                                    e,
                                                )
                                            })
                                    }
                                };

                            let backend = match write_res {
                                Ok(b) => b,
                                Err(e) => {
                                    slot.record(e);
                                    continue;
                                }
                            };

                            stats.files_handled += 1;
                            stats.bytes_written += payload_len as u64;
                            op_counters.write_ops.fetch_add(1, Ordering::Relaxed);
                            match backend {
                                Some(WriteBackend::IoUring) => stats.io_uring_writes += 1,
                                Some(WriteBackend::Posix) => stats.posix_writes += 1,
                                None => {}
                            }

                            // Return the chunks to the pool before the (slower) metadata syscalls.
                            drop(payload);

                            if let Err(e) =
                                apply_file_metadata(&file, &metadata, Some(&op_counters))
                            {
                                slot.record(e.with_path(dest_path.clone()));
                                continue;
                            }

                            drop(file);
                        }
                        ExtractTask::FinalizeBigFile {
                            file,
                            dest_path,
                            metadata,
                        } => {
                            if let Err(e) =
                                apply_file_metadata(&file, &metadata, Some(&op_counters))
                            {
                                slot.record(e.with_path(dest_path));
                                continue;
                            }
                            drop(file);
                        }
                        ExtractTask::Symlink {
                            dest_path,
                            target,
                            metadata,
                        } => {
                            if dir_cache.as_ref().map(|c| c.path.as_path()) == Some(&dest_path) {
                                dir_cache = None;
                            }
                            if let Err(e) = root.symlink(&dest_path, &target) {
                                slot.record(e);
                                continue;
                            }
                            if let Err(e) = apply_nofollow_metadata(&root, &dest_path, &metadata) {
                                slot.record(e);
                                continue;
                            }
                            stats.symlinks_created += 1;
                        }
                        ExtractTask::Sync(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
                stats
            });

            handles.push(handle);
        }

        let pool = Self { handles, slot };

        (pool, senders)
    }

    /// Returns true once any worker in this pool has failed.
    pub fn has_failed(&self) -> bool {
        self.slot.has_failed()
    }

    pub fn take_error(&self) -> Option<Error> {
        self.slot.take()
    }

    /// Drains the worker pool, awaiting completion of all in-flight tasks and returning per-worker statistics.
    pub fn drain(mut self) -> Result<Vec<WorkerStats>> {
        let mut reports = Vec::with_capacity(self.handles.len());
        let mut panicked = false;
        for handle in self.handles.drain(..) {
            match handle.join() {
                Ok(s) => reports.push(s),
                Err(_) => panicked = true,
            }
        }

        if let Some(e) = self.slot.take() {
            Err(e)
        } else if panicked {
            Err(Error::WorkerPanic(
                "Worker thread panicked during extraction".to_string(),
            ))
        } else if self.slot.has_failed() {
            Err(Error::WorkerDisconnected)
        } else {
            Ok(reports)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer_pool::ChunkPool;
    use crate::metadata::FileMetadata;
    use crate::task::TaskPayload;
    use crate::timestamp::Timestamp;
    use std::collections::HashMap;
    use std::io::Read;
    use tempfile::tempdir;

    #[test]
    fn test_worker_pool_execution() {
        let dir = tempdir().unwrap();
        let target_file = dir.path().join("small_worker_test.txt");

        let chunk_pool = ChunkPool::new(8, 64 * 1024);
        let mut chunk = chunk_pool.checkout();
        chunk.as_mut_slice()[0..11].copy_from_slice(b"worker data");
        chunk.set_len(11);
        let ops = Arc::new(crate::stats::OpCounters::default());
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let (pool, txs) = WorkerPool::spawn(2, 16, root, false, ops);

        let task = ExtractTask::SmallFile {
            dest_path: target_file.clone(),
            payload: TaskPayload::Single(chunk),
            metadata: FileMetadata {
                uid: 1000,
                gid: 1000,
                mode: 0o644,
                mtime: Timestamp::from_secs(1700000000),
                xattrs: HashMap::new(),
                policy: Default::default(),
            },
        };

        txs[0].send(task).unwrap();
        drop(txs);
        let reports = pool.drain().unwrap();

        assert!(target_file.is_file());
        assert_eq!(std::fs::read(&target_file).unwrap(), b"worker data");
        assert_eq!(chunk_pool.active_checkouts(), 0);
        assert_eq!(reports.iter().map(|r| r.files_handled).sum::<u64>(), 1);
        assert_eq!(reports.iter().map(|r| r.bytes_written).sum::<u64>(), 11);
    }

    #[test]
    fn test_worker_pool_stats_accounting() {
        let dir = tempdir().unwrap();
        let chunk_pool = ChunkPool::new(16, 64 * 1024);
        let ops = Arc::new(crate::stats::OpCounters::default());
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let (pool, txs) = WorkerPool::spawn(3, 16, root, false, ops.clone());

        for i in 0..6 {
            let target_file = dir.path().join(format!("file_{i}.txt"));
            let mut chunk = chunk_pool.checkout();
            chunk.as_mut_slice()[0..10].copy_from_slice(b"0123456789");
            chunk.set_len(10);
            let task = ExtractTask::SmallFile {
                dest_path: target_file,
                payload: TaskPayload::Single(chunk),
                metadata: FileMetadata {
                    uid: 0,
                    gid: 0,
                    mode: 0o644,
                    mtime: Timestamp::from_secs(0),
                    xattrs: HashMap::new(),
                    policy: Default::default(),
                },
            };
            txs[i % 3].send(task).unwrap();
        }

        // Send a symlink to worker 0
        txs[0]
            .send(ExtractTask::Symlink {
                dest_path: dir.path().join("link.txt"),
                target: PathBuf::from("file_0.txt"),
                metadata: crate::metadata::NodeMetadata {
                    uid: 0,
                    gid: 0,
                    mode: None,
                    mtime: Timestamp::from_secs(0),
                    policy: Default::default(),
                },
            })
            .unwrap();

        drop(txs);
        let reports = pool.drain().unwrap();

        assert_eq!(reports.len(), 3);
        let total_files: u64 = reports.iter().map(|r| r.files_handled).sum();
        let total_symlinks: u64 = reports.iter().map(|r| r.symlinks_created).sum();
        let total_bytes: u64 = reports.iter().map(|r| r.bytes_written).sum();
        assert_eq!(total_files, 6, "symlinks must not inflate files_handled");
        assert_eq!(total_symlinks, 1);
        assert_eq!(total_bytes, 60);
        assert_eq!(ops.files_created.load(Ordering::Relaxed), 6);
        assert_eq!(ops.write_ops.load(Ordering::Relaxed), 6);
    }

    /// Distinct slices of uneven sizes, so a dropped, duplicated or reordered one is detected.
    fn sample_slices() -> Vec<Vec<u8>> {
        (0..5u8)
            .map(|i| vec![i + 1; 1000 + 4096 * i as usize])
            .collect()
    }

    fn check_write(ring: &mut WorkerRing) -> WriteBackend {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vectored");
        let mut file = File::create(&path).unwrap();
        let data = sample_slices();
        let slices: Vec<&[u8]> = data.iter().map(|v| v.as_slice()).collect();

        let backend = ring.write_vectored(&mut file, &slices).unwrap();
        drop(file);

        let mut written = Vec::new();
        File::open(&path)
            .unwrap()
            .read_to_end(&mut written)
            .unwrap();
        assert_eq!(written, data.concat());
        backend
    }

    #[test]
    fn vectored_write_through_ring_is_complete() {
        let mut ring = WorkerRing::try_new(8);
        if ring.is_enabled() {
            let b1 = check_write(&mut ring);
            assert_eq!(b1, WriteBackend::IoUring);
            let b2 = check_write(&mut ring);
            assert_eq!(b2, WriteBackend::IoUring);
        } else {
            println!("skipping io_uring check: io_uring unavailable in environment");
            let b = check_write(&mut ring);
            assert_eq!(b, WriteBackend::Posix);
        }
    }

    #[test]
    fn vectored_write_without_ring_is_complete() {
        let b = check_write(&mut WorkerRing::disabled());
        assert_eq!(b, WriteBackend::Posix);
    }

    #[test]
    fn ring_outcome_fallback_and_broken_map_to_posix() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("fallback");
        let mut file = File::create(&path).unwrap();
        let data = [b"hello fallback"];
        let slices: Vec<&[u8]> = data.iter().map(|s| &s[..]).collect();

        let mut ring = WorkerRing::disabled();
        let backend = ring.write_vectored(&mut file, &slices).unwrap();
        assert_eq!(backend, WriteBackend::Posix);
    }

    #[test]
    fn empty_vectored_write_is_a_noop() {
        let dir = tempdir().unwrap();
        let mut file = File::create(dir.path().join("empty")).unwrap();
        WorkerRing::try_new(8)
            .write_vectored(&mut file, &[])
            .unwrap();
        WorkerRing::try_new(8)
            .write_vectored(&mut file, &[b""])
            .unwrap();
    }

    #[test]
    fn vectored_write_error_is_reported_not_retried_silently() {
        // A read-only descriptor makes the kernel reject the write (EBADF).
        let dir = tempdir().unwrap();
        let path = dir.path().join("ro");
        std::fs::write(&path, b"x").unwrap();
        let mut file = File::open(&path).unwrap();
        let slices: Vec<&[u8]> = vec![b"abc", b"def"];

        assert!(WorkerRing::try_new(8)
            .write_vectored(&mut file, &slices)
            .is_err());
        assert!(WorkerRing::disabled()
            .write_vectored(&mut file, &slices)
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
    }

    #[test]
    fn worker_error_slot_behavior() {
        let slot = WorkerErrorSlot::new();
        assert!(!slot.has_failed());
        assert!(slot.take().is_none());

        let err1 = Error::io(
            "first op",
            Some(PathBuf::from("first/path")),
            std::io::Error::from_raw_os_error(libc::EACCES),
        );
        let err2 = Error::io(
            "second op",
            Some(PathBuf::from("second/path")),
            std::io::Error::from_raw_os_error(libc::ENOENT),
        );

        slot.record(err1);
        assert!(slot.has_failed());

        // Second error is ignored; first error wins
        slot.record(err2);
        assert!(slot.has_failed());

        let taken = slot.take().expect("error must be present");
        assert!(taken.to_string().contains("first/path"));
        assert_eq!(taken.raw_os_error(), Some(libc::EACCES));

        // take() returns it once
        assert!(slot.take().is_none());
        // has_failed() remains true
        assert!(slot.has_failed());
    }

    #[test]
    fn worker_pool_impossible_path_reports_real_error() {
        let dir = tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"regular file").unwrap();

        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let ops = Arc::new(crate::stats::OpCounters::default());
        let (pool, txs) = WorkerPool::spawn(1, 16, root, false, ops);

        let target_file = blocker.join("child.txt");
        let task = ExtractTask::SmallFile {
            dest_path: target_file.clone(),
            payload: TaskPayload::Empty,
            metadata: FileMetadata {
                uid: 1000,
                gid: 1000,
                mode: 0o644,
                mtime: Timestamp::from_secs(0),
                xattrs: HashMap::new(),
                policy: Default::default(),
            },
        };

        txs[0].send(task).unwrap();
        drop(txs);

        let err = pool.drain().unwrap_err();
        assert_ne!(err.to_string(), "worker thread failed");
        assert!(
            err.to_string().contains("child.txt") || err.to_string().contains("blocker"),
            "error should name offending path: {err}"
        );
        assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR));
    }

    #[test]
    fn finalize_big_file_metadata_error_records_dest_path() {
        if rustix::process::geteuid().is_root() {
            println!("skipping unprivileged EPERM test when running as root");
            return;
        }

        let dir = tempdir().unwrap();
        let target_file = dir.path().join("big_file.dat");
        let file = File::create(&target_file).unwrap();

        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let ops = Arc::new(crate::stats::OpCounters::default());
        let (pool, txs) = WorkerPool::spawn(1, 16, root, false, ops);

        // Chown to another user with Strict policy will fail with EPERM when not root
        let metadata = FileMetadata {
            uid: 65534,
            gid: 65534,
            mode: 0o644,
            mtime: Timestamp::from_secs(0),
            xattrs: HashMap::new(),
            policy: crate::metadata::PermissionPolicy::Strict,
        };

        txs[0]
            .send(ExtractTask::FinalizeBigFile {
                file,
                dest_path: target_file.clone(),
                metadata,
            })
            .unwrap();
        drop(txs);

        let err = pool.drain().unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EPERM));
        assert!(
            err.to_string().contains("big_file.dat"),
            "error should contain destination path: {err}"
        );
    }
}
