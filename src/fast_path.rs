use crossbeam_channel::{bounded, Receiver, Sender};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

use crate::cli::LargeFileExperiment;
use crate::error::{Error, Result};
use crate::metadata::FileMetadata;
use crate::rootfs::RootDir;
use crate::task::ExtractTask;

enum WriterTask {
    Write {
        buf: Vec<u8>,
        len: usize,
        file: Arc<File>,
    },
    Shutdown,
}

enum WriterReply {
    Buffer(Vec<u8>),
    Error { buf: Vec<u8>, error: std::io::Error },
}

struct DoubleWriter {
    task_tx: Sender<WriterTask>,
    reply_rx: Receiver<WriterReply>,
    handle: Option<std::thread::JoinHandle<()>>,
    reader_buf: Option<Vec<u8>>,
    free_buffer: Option<Vec<u8>>,
    in_flight: bool,
}

impl DoubleWriter {
    fn spawn(chunk_size: usize) -> Self {
        let (task_tx, task_rx) = bounded::<WriterTask>(1);
        let (reply_tx, reply_rx) = bounded::<WriterReply>(1);

        let handle = std::thread::spawn(move || {
            while let Ok(task) = task_rx.recv() {
                match task {
                    WriterTask::Write { buf, len, file } => {
                        let res = (&*file).write_all(&buf[..len]);
                        if let Err(e) = res {
                            let _ = reply_tx.send(WriterReply::Error { buf, error: e });
                        } else {
                            let _ = reply_tx.send(WriterReply::Buffer(buf));
                        }
                    }
                    WriterTask::Shutdown => break,
                }
            }
        });

        Self {
            task_tx,
            reply_rx,
            handle: Some(handle),
            reader_buf: Some(vec![0u8; chunk_size]),
            free_buffer: Some(vec![0u8; chunk_size]),
            in_flight: false,
        }
    }

    /// Awaits the currently in-flight chunk write if one is pending, restoring the returned buffer.
    fn drain_in_flight(&mut self, dest_path: &Path) -> Result<()> {
        if !self.in_flight {
            return Ok(());
        }
        self.in_flight = false;
        match self.reply_rx.recv() {
            Ok(WriterReply::Buffer(buf)) => {
                self.free_buffer = Some(buf);
                Ok(())
            }
            Ok(WriterReply::Error { buf, error }) => {
                self.free_buffer = Some(buf);
                Err(Error::io(
                    "write payload",
                    Some(dest_path.to_path_buf()),
                    error,
                ))
            }
            Err(_) => Err(Error::WorkerDisconnected),
        }
    }
}

impl Drop for DoubleWriter {
    fn drop(&mut self) {
        let _ = self.task_tx.send(WriterTask::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn sync_file_range_write(file: &File, offset: u64, nbytes: u64) {
    use std::os::fd::AsRawFd;
    // SAFETY: sync_file_range with SYNC_FILE_RANGE_WRITE is a non-blocking asynchronous
    // writeback hint that initiates page cache flushes without waiting for completion.
    // The file descriptor is open and valid for the duration of the call.
    unsafe {
        libc::sync_file_range(
            file.as_raw_fd(),
            offset as libc::off_t,
            nbytes as libc::off_t,
            libc::SYNC_FILE_RANGE_WRITE,
        );
    }
}

pub struct FastPathStreamer {
    root: Arc<RootDir>,
    big_buffer_size: usize,
    large_mode: LargeFileExperiment,
    stream_buf: Vec<u8>,
    double_writer: Option<DoubleWriter>,
}

impl FastPathStreamer {
    pub fn new(
        root: Arc<RootDir>,
        big_buffer_size: usize,
        large_mode: LargeFileExperiment,
    ) -> Self {
        let (stream_buf, double_writer) = if large_mode == LargeFileExperiment::Double {
            let chunk_size = (big_buffer_size / 2).clamp(64 * 1024, 512 * 1024);
            (Vec::new(), Some(DoubleWriter::spawn(chunk_size)))
        } else {
            let chunk_size = big_buffer_size.min(1024 * 1024);
            (vec![0u8; chunk_size], None)
        };
        Self {
            root,
            big_buffer_size,
            large_mode,
            stream_buf,
            double_writer,
        }
    }

    /// Streams a large file payload directly from stdin without spawning per-file OS threads
    /// or allocating intermediate heap buffers, performs fallocate if supported, and offloads
    /// metadata and close(fd) to a background worker to avoid blocking stdin.
    pub fn stream_file<R: Read>(
        &mut self,
        entry: &mut tar::Entry<R>,
        file_size: u64,
        dest_path: &Path,
        supports_fallocate: bool,
        target_tx: &Sender<ExtractTask>,
        metadata: FileMetadata,
    ) -> Result<u64> {
        let mode_bits = metadata.mode & 0o7777;
        let name = dest_path.file_name().ok_or_else(|| {
            Error::io(
                "resolve destination",
                Some(dest_path.to_path_buf()),
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name"),
            )
        })?;
        let parent = self.root.ensure_parent(dest_path)?;
        let (file, _) = self.root.create_file(&parent, name, mode_bits)?;

        // Extent Pre-allocation: prevents fragmentation (best-effort hint, ignore failures)
        if supports_fallocate && file_size > 0 {
            let _ = rustix::fs::fallocate(&file, rustix::fs::FallocateFlags::empty(), 0, file_size);
        }

        if self.large_mode == LargeFileExperiment::Double {
            self.stream_file_double(entry, file_size, dest_path, file, target_tx, metadata)
        } else {
            self.stream_file_sync(entry, file_size, dest_path, file, target_tx, metadata)
        }
    }

    fn stream_file_sync<R: Read>(
        &mut self,
        entry: &mut tar::Entry<R>,
        file_size: u64,
        dest_path: &Path,
        mut file: File,
        target_tx: &Sender<ExtractTask>,
        metadata: FileMetadata,
    ) -> Result<u64> {
        let chunk_size = self.stream_buf.len();
        let mut remaining = file_size;
        let mut written_total = 0u64;

        while remaining > 0 {
            let to_read = (chunk_size as u64).min(remaining) as usize;
            entry
                .read_exact(&mut self.stream_buf[..to_read])
                .map_err(Error::Archive)?;
            file.write_all(&self.stream_buf[..to_read])
                .map_err(|e| Error::io("write payload", Some(dest_path.to_path_buf()), e))?;

            if self.large_mode == LargeFileExperiment::SyncRange {
                sync_file_range_write(&file, written_total, to_read as u64);
            }

            remaining -= to_read as u64;
            written_total += to_read as u64;
        }

        if self.large_mode == LargeFileExperiment::Sync {
            let _ = rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed);
        }

        target_tx
            .send(ExtractTask::FinalizeBigFile {
                file,
                dest_path: dest_path.to_path_buf(),
                metadata,
            })
            .map_err(|_| Error::WorkerDisconnected)?;

        Ok(written_total)
    }

    fn stream_file_double<R: Read>(
        &mut self,
        entry: &mut tar::Entry<R>,
        file_size: u64,
        dest_path: &Path,
        file: File,
        target_tx: &Sender<ExtractTask>,
        metadata: FileMetadata,
    ) -> Result<u64> {
        let double = self
            .double_writer
            .as_mut()
            .expect("double writer must be initialized");

        let mut reader_buf = double
            .reader_buf
            .take()
            .expect("reader_buf must be pre-allocated");
        let chunk_size = reader_buf.len();

        let file_arc = Arc::new(file);
        let mut remaining = file_size;
        let mut written_total = 0u64;

        let res: Result<()> = (|| {
            while remaining > 0 {
                let to_read = (chunk_size as u64).min(remaining) as usize;
                if let Err(e) = entry.read_exact(&mut reader_buf[..to_read]) {
                    return Err(Error::Archive(e));
                }
                remaining -= to_read as u64;
                written_total += to_read as u64;

                if double.in_flight {
                    double.drain_in_flight(dest_path)?;
                    let next_free = double.free_buffer.take().expect("free_buffer returned");
                    let buf_to_write = std::mem::replace(&mut reader_buf, next_free);
                    let task = WriterTask::Write {
                        buf: buf_to_write,
                        len: to_read,
                        file: Arc::clone(&file_arc),
                    };
                    if double.task_tx.send(task).is_err() {
                        return Err(Error::WorkerDisconnected);
                    }
                    double.in_flight = true;
                } else {
                    let next_buf = double
                        .free_buffer
                        .take()
                        .expect("free_buffer must be pre-allocated");
                    let buf_to_write = std::mem::replace(&mut reader_buf, next_buf);
                    let task = WriterTask::Write {
                        buf: buf_to_write,
                        len: to_read,
                        file: Arc::clone(&file_arc),
                    };
                    if double.task_tx.send(task).is_err() {
                        return Err(Error::WorkerDisconnected);
                    }
                    double.in_flight = true;
                }
            }

            double.drain_in_flight(dest_path)?;
            Ok(())
        })();

        // Unconditional cleanup: if an error aborted the loop while a write was in flight,
        // drain the writer thread so no Arc<File> or buffer is left orphaned.
        if double.in_flight {
            let drain_res = double.drain_in_flight(dest_path);
            double.reader_buf = Some(reader_buf);
            res?;
            drain_res?;
        } else {
            double.reader_buf = Some(reader_buf);
            res?;
        }

        let file = Arc::into_inner(file_arc).expect("writer thread dropped all references");
        target_tx
            .send(ExtractTask::FinalizeBigFile {
                file,
                dest_path: dest_path.to_path_buf(),
                metadata,
            })
            .map_err(|_| Error::WorkerDisconnected)?;

        Ok(written_total)
    }

    #[cfg(test)]
    pub fn stream_file_with_custom_file<R: Read>(
        &mut self,
        entry: &mut tar::Entry<R>,
        file_size: u64,
        dest_path: &Path,
        file: File,
        target_tx: &Sender<ExtractTask>,
        metadata: FileMetadata,
    ) -> Result<u64> {
        if self.large_mode == LargeFileExperiment::Double {
            self.stream_file_double(entry, file_size, dest_path, file, target_tx, metadata)
        } else {
            self.stream_file_sync(entry, file_size, dest_path, file, target_tx, metadata)
        }
    }

    pub fn big_buffer_size(&self) -> usize {
        self.big_buffer_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timestamp::Timestamp;
    use crossbeam_channel::bounded;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn build_test_entry(payload: &[u8]) -> (Vec<u8>, PathBuf) {
        let mut tar_builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar_builder
            .append_data(&mut header, "large_file.dat", Cursor::new(payload.to_vec()))
            .unwrap();
        (
            tar_builder.into_inner().unwrap(),
            PathBuf::from("large_file.dat"),
        )
    }

    #[test]
    fn test_fast_path_all_modes_write_correctly() {
        let modes = [
            LargeFileExperiment::Sync,
            LargeFileExperiment::NoFadvise,
            LargeFileExperiment::SyncRange,
            LargeFileExperiment::Double,
        ];

        let payload_sizes = [64 * 1024, 64 * 1024 + 13, 3 * 1024 * 1024 + 512 + 7];

        for &mode in &modes {
            for &size in &payload_sizes {
                let dir = tempdir().unwrap();
                let root = Arc::new(RootDir::open(dir.path()).unwrap());
                let mut streamer = FastPathStreamer::new(root, 64 * 1024, mode);

                let payload = vec![0xABu8; size];
                let (tar_bytes, entry_name) = build_test_entry(&payload);
                let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
                let mut entries = archive.entries().unwrap();
                let mut entry = entries.next().unwrap().unwrap();

                let (tx, rx) = bounded(4);
                let metadata = FileMetadata {
                    uid: 1000,
                    gid: 1000,
                    mode: 0o644,
                    mtime: Timestamp::from_secs(1700000000),
                    xattrs: HashMap::new(),
                    policy: Default::default(),
                };

                let target_file = dir.path().join(&entry_name);
                let written = streamer
                    .stream_file(
                        &mut entry,
                        payload.len() as u64,
                        &target_file,
                        true,
                        &tx,
                        metadata,
                    )
                    .unwrap();

                assert_eq!(written, payload.len() as u64);
                let task = rx.recv().unwrap();
                match task {
                    ExtractTask::FinalizeBigFile { file, .. } => drop(file),
                    _ => panic!("Expected FinalizeBigFile task"),
                }

                assert!(target_file.is_file());
                assert_eq!(std::fs::metadata(&target_file).unwrap().len(), size as u64);
                assert_eq!(std::fs::read(&target_file).unwrap(), payload);
            }
        }
    }

    #[test]
    fn test_double_writer_error_drain_and_reuse() {
        let dir = tempdir().unwrap();
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let mut streamer = FastPathStreamer::new(root, 64 * 1024, LargeFileExperiment::Double);

        let payload = vec![0xCCu8; 128 * 1024];
        let (tar_bytes, _) = build_test_entry(&payload);
        let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();

        let (tx, rx) = bounded(4);
        let metadata = FileMetadata {
            uid: 1000,
            gid: 1000,
            mode: 0o644,
            mtime: Timestamp::from_secs(1700000000),
            xattrs: HashMap::new(),
            policy: Default::default(),
        };

        // 1. Create a read-only file descriptor to deliberately trigger EBADF in writer thread
        let bad_file_path = dir.path().join("readonly.dat");
        std::fs::write(&bad_file_path, b"initial").unwrap();
        let ro_file = File::open(&bad_file_path).unwrap(); // opened read-only!

        let err = streamer
            .stream_file_with_custom_file(
                &mut entry,
                payload.len() as u64,
                &bad_file_path,
                ro_file,
                &tx,
                metadata.clone(),
            )
            .unwrap_err();

        // Must return Error::Io with path and not hang
        assert!(matches!(&err, Error::Io { path: Some(p), .. } if p == &bad_file_path));

        // 2. Next file extracted with the SAME streamer must succeed cleanly (proves buffers and thread recovered)
        let good_payload = vec![0xEEu8; 128 * 1024];
        let (good_tar_bytes, good_name) = build_test_entry(&good_payload);
        let mut good_archive = tar::Archive::new(Cursor::new(good_tar_bytes));
        let mut good_entries = good_archive.entries().unwrap();
        let mut good_entry = good_entries.next().unwrap().unwrap();
        let good_file_path = dir.path().join(&good_name);

        let written = streamer
            .stream_file(
                &mut good_entry,
                good_payload.len() as u64,
                &good_file_path,
                true,
                &tx,
                metadata,
            )
            .unwrap();

        assert_eq!(written, good_payload.len() as u64);
        let task = rx.recv().unwrap();
        match task {
            ExtractTask::FinalizeBigFile { file, .. } => drop(file),
            _ => panic!("Expected FinalizeBigFile task"),
        }
        assert_eq!(std::fs::read(&good_file_path).unwrap(), good_payload);

        // 3. Dropping streamer joins thread without hanging
        drop(streamer);
    }

    #[test]
    fn stream_file_fails_when_channel_disconnected() {
        let dir = tempdir().unwrap();
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let mut streamer = FastPathStreamer::new(root, 64 * 1024, LargeFileExperiment::Sync);

        let target_file = dir.path().join("dropped.bin");
        let payload = b"some data";
        let (tar_bytes, _) = build_test_entry(payload);
        let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();

        let metadata = FileMetadata {
            uid: 0,
            gid: 0,
            mode: 0o644,
            mtime: Timestamp::from_secs(1700000000),
            xattrs: HashMap::new(),
            policy: Default::default(),
        };

        let (tx, rx) = bounded(1);
        drop(rx); // Receiver dropped

        let err = streamer
            .stream_file(
                &mut entry,
                payload.len() as u64,
                &target_file,
                true,
                &tx,
                metadata,
            )
            .unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(matches!(err, Error::WorkerDisconnected));
    }
}
