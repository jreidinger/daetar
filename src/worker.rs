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
use crate::metadata::apply_file_metadata;
use crate::rootfs::RootDir;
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

    if cache.as_ref().map(|c| c.path.as_path()) != Some(parent) {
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
    pub fn write_vectored(&mut self, file: &mut File, slices: &[&[u8]]) -> std::io::Result<()> {
        let total: usize = slices.iter().map(|s| s.len()).sum();
        if total == 0 {
            return Ok(());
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
                RingOutcome::Done => return Ok(()),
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
        Ok(())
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
    handles: Vec<JoinHandle<()>>,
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

            let handle = thread::spawn(move || {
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

                            // Write payload:
                            // For Single payload (~95% of files), write directly from the slab slice.
                            // Zero heap allocations, zero iovec setup overhead!
                            let write_res = match &payload {
                                TaskPayload::Empty => Ok(()),
                                TaskPayload::Single(chunk) => {
                                    op_counters.write_calls.fetch_add(1, Ordering::Relaxed);
                                    file.write_all(chunk.as_slice())
                                        .and_then(|_| file.flush())
                                        .map_err(|e| {
                                            Error::io("write payload", Some(dest_path.clone()), e)
                                        })
                                }
                                TaskPayload::Multi(chunks) => {
                                    op_counters.write_calls.fetch_add(1, Ordering::Relaxed);
                                    let slices: Vec<&[u8]> =
                                        chunks.iter().map(|c| c.as_slice()).collect();
                                    worker_ring
                                        .write_vectored(&mut file, &slices)
                                        .and_then(|_| file.flush())
                                        .map_err(|e| {
                                            Error::io("write payload", Some(dest_path.clone()), e)
                                        })
                                }
                            };

                            if let Err(e) = write_res {
                                slot.record(e);
                                continue;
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
                    }
                }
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

    /// Drains the worker pool, awaiting completion of all in-flight tasks
    pub fn drain(self) -> Result<()> {
        let mut panicked = false;
        for handle in self.handles {
            if handle.join().is_err() {
                panicked = true;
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
            Ok(())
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
        pool.drain().unwrap();

        assert!(target_file.is_file());
        assert_eq!(std::fs::read(&target_file).unwrap(), b"worker data");
        assert_eq!(chunk_pool.active_checkouts(), 0);
    }

    /// Distinct slices of uneven sizes, so a dropped, duplicated or reordered one is detected.
    fn sample_slices() -> Vec<Vec<u8>> {
        (0..5u8)
            .map(|i| vec![i + 1; 1000 + 4096 * i as usize])
            .collect()
    }

    fn check_write(ring: &mut WorkerRing) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vectored");
        let mut file = File::create(&path).unwrap();
        let data = sample_slices();
        let slices: Vec<&[u8]> = data.iter().map(|v| v.as_slice()).collect();

        ring.write_vectored(&mut file, &slices).unwrap();
        drop(file);

        let mut written = Vec::new();
        File::open(&path)
            .unwrap()
            .read_to_end(&mut written)
            .unwrap();
        assert_eq!(written, data.concat());
    }

    #[test]
    fn vectored_write_through_ring_is_complete() {
        let mut ring = WorkerRing::try_new(8);
        // The ring may be unavailable (old kernel, seccomp); the write must work either way.
        check_write(&mut ring);
        // The ring must stay usable for further writes.
        check_write(&mut ring);
    }

    #[test]
    fn vectored_write_without_ring_is_complete() {
        check_write(&mut WorkerRing::disabled());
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
