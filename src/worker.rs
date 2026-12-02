use crossbeam_channel::{bounded, Sender};
use std::fs::File;
use std::io::{IoSlice, Write};
use std::os::fd::OwnedFd;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crate::buffer_pool::ChunkPool;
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
) -> std::io::Result<(File, bool)> {
    let invalid = |msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg);
    let parent = dest.parent().ok_or_else(|| invalid("path has no parent"))?;
    let name = dest.file_name().ok_or_else(|| invalid("path has no file name"))?;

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
            let created = root.create_file(&dir, name, mode);
            *cache = Some(ParentDirCache { path: parent.to_path_buf(), dir });
            created
        }
        other => other,
    }
}

pub struct WorkerRing {
    ring: Option<io_uring::IoUring>,
}

impl WorkerRing {
    pub fn try_new(depth: u32) -> Self {
        let ring = io_uring::IoUring::new(depth).ok();
        Self { ring }
    }

    pub fn write_vectored(&mut self, file: &mut File, slices: &[&[u8]]) -> std::io::Result<()> {
        let total_expected: usize = slices.iter().map(|s| s.len()).sum();
        if total_expected == 0 {
            return Ok(());
        }

        if let Some(ref mut ring) = self.ring {
            let fd = io_uring::types::Fd(file.as_raw_fd());
            let mut iovecs: Vec<libc::iovec> = slices
                .iter()
                .map(|s| libc::iovec {
                    iov_base: s.as_ptr() as *mut libc::c_void,
                    iov_len: s.len(),
                })
                .collect();
            let writev_e = io_uring::opcode::Writev::new(
                fd,
                iovecs.as_mut_ptr() as *const _,
                iovecs.len() as _,
            )
            .build()
            .user_data(1);

            unsafe {
                if ring.submission().push(&writev_e).is_ok() {
                    let _ = ring.submit_and_wait(1);
                    if let Some(cqe) = ring.completion().next() {
                        let res = cqe.result();
                        if res >= 0 && res as usize == total_expected {
                            return Ok(());
                        }
                    }
                }
            }
        }

        // Standard POSIX fallback
        let mut io_slices: Vec<IoSlice<'_>> = slices.iter().map(|s| IoSlice::new(s)).collect();
        let mut slice_ref = io_slices.as_mut_slice();
        while !slice_ref.is_empty() {
            let n = file.write_vectored(slice_ref)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "Vectored write wrote 0 bytes",
                ));
            }
            IoSlice::advance_slices(&mut slice_ref, n);
        }
        Ok(())
    }
}

pub struct WorkerPool {
    handles: Vec<JoinHandle<std::io::Result<()>>>,
    has_error: Arc<AtomicBool>,
    last_error: Arc<std::sync::Mutex<Option<std::io::Error>>>,
}

impl WorkerPool {
    /// Spawns a pool of `worker_count` threads, each reading from a dedicated bounded channel of `channel_depth`.
    /// Returning per-worker senders allows directory-affinity routing to eliminate Linux kernel directory
    /// semaphore (i_rwsem) contention across threads.
    pub fn spawn(
        worker_count: usize,
        channel_depth: usize,
        chunk_pool: Arc<ChunkPool>,
        root: Arc<RootDir>,
        enable_io_uring: bool,
        ops: Arc<crate::stats::OpCounters>,
    ) -> (Self, Vec<Sender<ExtractTask>>) {
        let has_error = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(std::sync::Mutex::new(None));
        let mut handles = Vec::with_capacity(worker_count);
        let mut senders = Vec::with_capacity(worker_count);

        for _ in 0..worker_count {
            let (sender, rx) = bounded::<ExtractTask>(channel_depth);
            senders.push(sender);
            let pool = Arc::clone(&chunk_pool);
            let root = Arc::clone(&root);
            let err_flag = Arc::clone(&has_error);
            let err_store = Arc::clone(&last_error);
            let op_counters = Arc::clone(&ops);

            let handle = thread::spawn(move || -> std::io::Result<()> {
                let mut worker_ring = if enable_io_uring {
                    WorkerRing::try_new(32)
                } else {
                    WorkerRing { ring: None }
                };

                let mut dir_cache: Option<ParentDirCache> = None;
                let mut failure: Option<std::io::Error> = None;

                while let Ok(task) = rx.recv() {
                    if err_flag.load(Ordering::Relaxed) {
                        // The pool has failed. Keep draining the queue so the reader never blocks
                        // on a full channel, but return the chunks of every discarded task:
                        // leaking them would deadlock the reader in `ChunkPool::checkout`.
                        if let ExtractTask::SmallFile { payload, .. } = &task {
                            pool.return_chunks(payload.handles());
                        }
                        continue;
                    }

                    match task {
                        ExtractTask::SmallFile {
                            dest_path,
                            payload,
                            metadata,
                        } => {
                            let mode_bits = metadata.mode & 0o7777;

                            let mut file = match create_file_cached(&root, &mut dir_cache, &dest_path, mode_bits) {
                                Ok((f, retried)) => {
                                    op_counters.files_created.fetch_add(1, Ordering::Relaxed);
                                    if retried {
                                        op_counters.files_create_retried.fetch_add(1, Ordering::Relaxed);
                                    }
                                    f
                                }
                                Err(e) => {
                                    let err = std::io::Error::new(
                                        e.kind(),
                                        format!("Failed to create file '{:?}': {}", dest_path, e),
                                    );
                                    eprintln!("daetar: {}", err);
                                    pool.return_chunks(payload.handles());
                                    err_flag.store(true, Ordering::SeqCst);
                                    *err_store.lock().unwrap() =
                                        Some(std::io::Error::new(err.kind(), err.to_string()));
                                    failure.get_or_insert(err);
                                    continue;
                                }
                            };

                            // Write payload:
                            // For Single payload (~95% of files), write directly from the slab slice.
                            // Zero heap allocations, zero iovec setup overhead!
                            let write_res = match &payload {
                                TaskPayload::Empty => Ok(()),
                                TaskPayload::Single(handle) => {
                                    op_counters.write_calls.fetch_add(1, Ordering::Relaxed);
                                    let slice = pool.get_slice(*handle);
                                    file.write_all(slice).and_then(|_| file.flush())
                                }
                                TaskPayload::Multi(handles) => {
                                    op_counters.write_calls.fetch_add(1, Ordering::Relaxed);
                                    let slices: Vec<&[u8]> =
                                        handles.iter().map(|&h| pool.get_slice(h)).collect();
                                    worker_ring.write_vectored(&mut file, &slices).and_then(|_| file.flush())
                                }
                            };

                            if let Err(e) = write_res {
                                let err = std::io::Error::new(
                                    e.kind(),
                                    format!("Failed to write payload to '{:?}': {}", dest_path, e),
                                );
                                eprintln!("daetar: {}", err);
                                pool.return_chunks(payload.handles());
                                err_flag.store(true, Ordering::SeqCst);
                                *err_store.lock().unwrap() =
                                    Some(std::io::Error::new(err.kind(), err.to_string()));
                                failure.get_or_insert(err);
                                continue;
                            }

                            if let Err(e) = apply_file_metadata(&file, &metadata, Some(&op_counters)) {
                                let err = std::io::Error::new(
                                    e.kind(),
                                    format!("Failed to apply metadata on '{:?}': {}", dest_path, e),
                                );
                                eprintln!("daetar: {}", err);
                                pool.return_chunks(payload.handles());
                                err_flag.store(true, Ordering::SeqCst);
                                *err_store.lock().unwrap() =
                                    Some(std::io::Error::new(err.kind(), err.to_string()));
                                failure.get_or_insert(err);
                                continue;
                            }

                            drop(file);
                            pool.return_chunks(payload.handles());
                        }
                        ExtractTask::FinalizeBigFile { file, metadata } => {
                            if let Err(e) = apply_file_metadata(&file, &metadata, Some(&op_counters)) {
                                let err = std::io::Error::new(
                                    e.kind(),
                                    format!("Failed to apply metadata on big file: {}", e),
                                );
                                eprintln!("daetar: {}", err);
                                err_flag.store(true, Ordering::SeqCst);
                                *err_store.lock().unwrap() =
                                    Some(std::io::Error::new(err.kind(), err.to_string()));
                                failure.get_or_insert(err);
                                continue;
                            }
                            drop(file);
                        }
                    }
                }
                failure.map_or(Ok(()), Err)
            });

            handles.push(handle);
        }

        let pool = Self {
            handles,
            has_error,
            last_error,
        };

        (pool, senders)
    }

    /// Returns true once any worker in this pool has failed.
    pub fn has_failed(&self) -> bool {
        self.has_error.load(Ordering::SeqCst)
    }

    pub fn take_error(&self) -> Option<std::io::Error> {
        self.last_error.lock().unwrap().take()
    }

    /// Drains the worker pool, awaiting completion of all in-flight tasks
    pub fn drain(self) -> std::io::Result<()> {
        let mut first_err = None;
        for handle in self.handles {
            match handle.join() {
                Ok(res) => {
                    if let Err(e) = res {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
                Err(_) => {
                    if first_err.is_none() {
                        first_err = Some(std::io::Error::other(
                            "Worker thread panicked during extraction",
                        ));
                    }
                }
            }
        }

        if let Some(e) = first_err {
            Err(e)
        } else if let Some(e) = self.last_error.lock().unwrap().take() {
            Err(e)
        } else if self.has_error.load(Ordering::SeqCst) {
            Err(std::io::Error::other("Worker thread encountered an error"))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer_pool::ChunkHandle;
    use crate::metadata::FileMetadata;
    use crate::task::TaskPayload;
    use std::collections::HashMap;
    use tempfile::tempdir;

    #[test]
    fn test_worker_pool_execution() {
        let dir = tempdir().unwrap();
        let target_file = dir.path().join("small_worker_test.txt");

        let chunk_pool = ChunkPool::new(8, 64 * 1024);
        let chunk_id = chunk_pool.checkout();
        unsafe {
            let slice = chunk_pool.get_slice_mut(chunk_id);
            slice[0..11].copy_from_slice(b"worker data");
        }

        let handle = ChunkHandle {
            chunk_id,
            len: 11,
        };
        let ops = Arc::new(crate::stats::OpCounters::default());
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let (pool, txs) = WorkerPool::spawn(2, 16, Arc::clone(&chunk_pool), root, false, ops);

        let task = ExtractTask::SmallFile {
            dest_path: target_file.clone(),
            payload: TaskPayload::Single(handle),
            metadata: FileMetadata {
                uid: 1000,
                gid: 1000,
                mode: 0o644,
                mtime: 1700000000,
                atime: None,
                xattrs: HashMap::new(),
            },
        };

        txs[0].send(task).unwrap();
        drop(txs);
        pool.drain().unwrap();

        assert!(target_file.is_file());
        assert_eq!(std::fs::read(&target_file).unwrap(), b"worker data");
        assert_eq!(chunk_pool.active_checkouts(), 0);
    }
}
