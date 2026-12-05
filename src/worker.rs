use crossbeam_channel::{bounded, Sender};
use std::fs::File;
use std::io::{IoSlice, Write};
use std::os::fd::OwnedFd;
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

/// Writes all `slices` using vectored writes, handling short writes by advancing slices.
pub fn write_all_vectored<W: Write>(writer: &mut W, slices: &[&[u8]]) -> std::io::Result<()> {
    let mut io_slices: Vec<IoSlice<'_>> = slices.iter().map(|s| IoSlice::new(s)).collect();
    let mut remaining = io_slices.as_mut_slice();
    while !remaining.is_empty() {
        let n = writer.write_vectored(remaining)?;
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
                            let write_res: std::result::Result<(), Error> = match &payload {
                                TaskPayload::Empty => Ok(()),
                                TaskPayload::Single(chunk) => {
                                    file.write_all(chunk.as_slice()).map_err(|e| {
                                        Error::io("write payload", Some(dest_path.clone()), e)
                                    })
                                }
                                TaskPayload::Multi(chunks) => {
                                    let slices: Vec<&[u8]> =
                                        chunks.iter().map(|c| c.as_slice()).collect();
                                    write_all_vectored(&mut file, &slices).map_err(|e| {
                                        Error::io("write payload", Some(dest_path.clone()), e)
                                    })
                                }
                            };

                            if let Err(e) = write_res {
                                slot.record(e);
                                continue;
                            }

                            stats.files_handled += 1;
                            stats.bytes_written += payload_len as u64;
                            op_counters.write_ops.fetch_add(1, Ordering::Relaxed);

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
    use tempfile::tempdir;

    struct ShortWriter<W> {
        inner: W,
        max_chunk: usize,
    }

    impl<W: Write> Write for ShortWriter<W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.max_chunk);
            self.inner.write(&buf[..n])
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    struct ZeroWriter;

    impl Write for ZeroWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Ok(0)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_write_all_vectored_counter_pattern() {
        let mut buf = Vec::new();
        let slice1 = [1u8, 2, 3];
        let slice2 = [4u8, 5, 6, 7];
        let slice3 = [8u8, 9];
        let slices = [&slice1[..], &slice2[..], &slice3[..]];
        write_all_vectored(&mut buf, &slices).unwrap();
        assert_eq!(buf, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn test_write_all_vectored_short_write_advances() {
        let mut target = Vec::new();
        let mut short = ShortWriter {
            inner: &mut target,
            max_chunk: 3,
        };
        let s1 = b"hello ";
        let s2 = b"world!";
        write_all_vectored(&mut short, &[s1, s2]).unwrap();
        assert_eq!(target, b"hello world!");
    }

    #[test]
    fn test_write_all_vectored_zero_write_errors() {
        let mut w = ZeroWriter;
        let err = write_all_vectored(&mut w, &[b"data"]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
    }

    #[test]
    fn test_worker_pool_multi_chunk_counter_pattern() {
        let dir = tempdir().unwrap();
        let target_file = dir.path().join("multi_chunk_test.bin");
        let chunk_pool = ChunkPool::new(8, 64 * 1024);
        let mut c1 = chunk_pool.checkout();
        c1.as_mut_slice()[..4].copy_from_slice(&1u32.to_le_bytes());
        c1.set_len(4);
        let mut c2 = chunk_pool.checkout();
        c2.as_mut_slice()[..4].copy_from_slice(&2u32.to_le_bytes());
        c2.set_len(4);

        let ops = Arc::new(crate::stats::OpCounters::default());
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let (pool, txs) = WorkerPool::spawn(1, 16, root, ops);

        let task = ExtractTask::SmallFile {
            dest_path: target_file.clone(),
            payload: TaskPayload::Multi(smallvec::smallvec![c1, c2]),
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

        assert_eq!(std::fs::metadata(&target_file).unwrap().len(), 8);
        let bytes = std::fs::read(&target_file).unwrap();
        assert_eq!(&bytes[0..4], &1u32.to_le_bytes());
        assert_eq!(&bytes[4..8], &2u32.to_le_bytes());
    }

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
        let (pool, txs) = WorkerPool::spawn(2, 16, root, ops);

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
        let (pool, txs) = WorkerPool::spawn(3, 16, root, ops.clone());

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

    #[test]
    fn worker_error_slot_behavior() {
        let slot = WorkerErrorSlot::new();
        assert!(!slot.has_failed());
        assert!(slot.take().is_none());

        let err1 = Error::io(
            "first op",
            Some(PathBuf::from("first/path")),
            std::io::Error::from_raw_os_error(rustix::io::Errno::ACCESS.raw_os_error()),
        );
        let err2 = Error::io(
            "second op",
            Some(PathBuf::from("second/path")),
            std::io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error()),
        );

        slot.record(err1);
        assert!(slot.has_failed());

        // Second error is ignored; first error wins
        slot.record(err2);
        assert!(slot.has_failed());

        let taken = slot.take().expect("error must be present");
        assert!(taken.to_string().contains("first/path"));
        assert_eq!(
            taken.raw_os_error(),
            Some(rustix::io::Errno::ACCESS.raw_os_error())
        );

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
        let (pool, txs) = WorkerPool::spawn(1, 16, root, ops);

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
        assert_eq!(
            err.raw_os_error(),
            Some(rustix::io::Errno::NOTDIR.raw_os_error())
        );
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
        let (pool, txs) = WorkerPool::spawn(1, 16, root, ops);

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
        assert_eq!(
            err.raw_os_error(),
            Some(rustix::io::Errno::PERM.raw_os_error())
        );
        assert!(
            err.to_string().contains("big_file.dat"),
            "error should contain destination path: {err}"
        );
    }
}
