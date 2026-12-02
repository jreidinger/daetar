use crossbeam_channel::{bounded, Sender};
use std::fs::File;
use std::io::{IoSlice, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crate::buffer_pool::ChunkPool;
use crate::metadata::apply_file_metadata;
use crate::task::{ExtractTask, TaskPayload};

struct ParentDirCache {
    path: PathBuf,
    file: File,
}

fn with_filename_cstr<F, R>(filename: &std::ffi::OsStr, f: F) -> std::io::Result<R>
where
    F: FnOnce(&std::ffi::CStr) -> std::io::Result<R>,
{
    let bytes = filename.as_bytes();
    if bytes.len() < 255 {
        let mut buf = [0u8; 256];
        buf[..bytes.len()].copy_from_slice(bytes);
        buf[bytes.len()] = 0;
        let cstr = unsafe { std::ffi::CStr::from_bytes_with_nul_unchecked(&buf[..=bytes.len()]) };
        f(cstr)
    } else {
        let cstr = std::ffi::CString::new(bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        f(&cstr)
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

                            // Fast Path: openat with cached parent directory file descriptor.
                            // In tar archives, files are heavily clustered by directory (e.g. usr/lib64/python3.10/*).
                            // Caching the parent dir_fd and using openat() reduces Linux VFS path traversal
                            // from 8+ path components to 1 single component, slashing path_openat CPU overhead by up to 8x.
                            let fast_file = if let (Some(parent), Some(filename)) = (dest_path.parent(), dest_path.file_name()) {
                                if dir_cache.as_ref().map(|c| c.path.as_path()) != Some(parent) {
                                    dir_cache = File::open(parent).ok().map(|file| ParentDirCache {
                                        path: parent.to_path_buf(),
                                        file,
                                    });
                                }

                                if let Some(ref cache) = dir_cache {
                                    let dir_fd = cache.file.as_raw_fd();
                                    let flags = libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC;
                                    with_filename_cstr(filename, |cstr| {
                                        let raw_fd = unsafe {
                                            libc::openat(dir_fd, cstr.as_ptr(), flags, mode_bits as libc::mode_t)
                                        };
                                        if raw_fd >= 0 {
                                            Ok(unsafe { File::from_raw_fd(raw_fd) })
                                        } else {
                                            Err(std::io::Error::last_os_error())
                                        }
                                    }).ok()
                                } else {
                                    None
                                }
                            } else {
                                None
                            };

                            let mut file = match fast_file {
                                Some(f) => {
                                    op_counters.files_created.fetch_add(1, Ordering::Relaxed);
                                    f
                                }
                                None => {
                                    // Fallback path: ensure parent directory exists and remove existing stale file/symlink/dir
                                    if let Some(parent) = dest_path.parent() {
                                        let _ = std::fs::create_dir_all(parent);
                                    }
                                    if dest_path.is_dir() {
                                        let _ = std::fs::remove_dir_all(&dest_path);
                                    } else {
                                        let _ = std::fs::remove_file(&dest_path);
                                    }
                                    match std::fs::OpenOptions::new()
                                        .write(true)
                                        .create(true)
                                        .truncate(true)
                                        .mode(mode_bits)
                                        .open(&dest_path)
                                    {
                                        Ok(f) => {
                                            op_counters.files_created.fetch_add(1, Ordering::Relaxed);
                                            op_counters.files_create_retried.fetch_add(1, Ordering::Relaxed);
                                            dir_cache = None;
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
                                    }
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
        let (pool, txs) = WorkerPool::spawn(2, 16, Arc::clone(&chunk_pool), false, ops);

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
