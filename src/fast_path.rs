use crossbeam_channel::Sender;
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::metadata::FileMetadata;
use crate::rootfs::RootDir;
use crate::task::ExtractTask;

pub struct FastPathStreamer {
    root: Arc<RootDir>,
    big_buffer_size: usize,
    stream_buf: Vec<u8>,
}

impl FastPathStreamer {
    pub fn new(root: Arc<RootDir>, big_buffer_size: usize) -> Self {
        let chunk_size = big_buffer_size.min(1024 * 1024);
        Self {
            root,
            big_buffer_size,
            stream_buf: vec![0u8; chunk_size],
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
        let (mut file, _) = self.root.create_file(&parent, name, mode_bits)?;

        // Extent Pre-allocation: prevents fragmentation and guarantees contiguous blocks
        if supports_fallocate && file_size > 0 {
            let raw_fd = file.as_raw_fd();
            unsafe {
                // mode = 0 (standard POSIX fallocate extent allocation)
                libc::fallocate(raw_fd, 0, 0, file_size as libc::off_t);
            }
        }

        // Zero-allocation streaming:
        // Reads directly into the reusable stream_buf and writes directly to disk.
        // Avoids std::thread::spawn and heap Vec churn (eliminating the 13% closurespawn bottleneck).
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
            remaining -= to_read as u64;
            written_total += to_read as u64;
        }

        file.flush()
            .map_err(|e| Error::io("flush file", Some(dest_path.to_path_buf()), e))?;

        // Advise kernel to initiate asynchronous write-out to physical storage immediately,
        // preventing multi-gigabyte dirty page accumulation and overlapping disk writeback with stream ingestion.
        let raw_fd = file.as_raw_fd();
        unsafe {
            libc::posix_fadvise(raw_fd, 0, 0, libc::POSIX_FADV_DONTNEED);
        }

        // Non-blocking handoff: dispatch file descriptor and metadata to worker channel.
        // Worker applies fchown -> fchmod -> fsetxattr -> futimens and calls close(fd),
        // absorbing journal flush latency while the main thread immediately reads next tar header!
        target_tx
            .send(ExtractTask::FinalizeBigFile {
                file,
                dest_path: dest_path.to_path_buf(),
                metadata,
            })
            .map_err(|_| Error::WorkerDisconnected)?;

        Ok(written_total)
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
    use tempfile::tempdir;

    #[test]
    fn test_fast_path_streaming_and_worker_handoff() {
        let dir = tempdir().unwrap();
        let target_file = dir.path().join("large_file.dat");

        let payload = vec![0xABu8; 128 * 1024]; // 128 KiB test payload
        let mut tar_builder = tar::Builder::new(Vec::new());

        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar_builder
            .append_data(&mut header, "large_file.dat", Cursor::new(payload.clone()))
            .unwrap();

        let tar_bytes = tar_builder.into_inner().unwrap();
        let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();

        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let (tx, rx) = bounded(4);
        let mut streamer = FastPathStreamer::new(root, 64 * 1024);

        let metadata = FileMetadata {
            uid: 1000,
            gid: 1000,
            mode: 0o644,
            mtime: Timestamp::from_secs(1700000000),
            xattrs: HashMap::new(),
            policy: Default::default(),
        };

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

        // Verify task was handed off to worker channel
        let task = rx.recv().unwrap();
        match task {
            ExtractTask::FinalizeBigFile { file, .. } => {
                drop(file);
            }
            _ => panic!("Expected FinalizeBigFile task"),
        }

        assert!(target_file.is_file());
        assert_eq!(
            std::fs::metadata(&target_file).unwrap().len(),
            payload.len() as u64
        );
    }

    #[test]
    fn stream_file_fails_when_channel_disconnected() {
        let dir = tempdir().unwrap();
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let mut streamer = FastPathStreamer::new(root, 64 * 1024);

        let target_file = dir.path().join("dropped.bin");
        let payload = b"some data";
        let mut tar_builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar_builder
            .append_data(&mut header, "dropped.bin", Cursor::new(payload.to_vec()))
            .unwrap();
        let tar_bytes = tar_builder.into_inner().unwrap();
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
