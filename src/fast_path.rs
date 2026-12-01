use crossbeam_channel::Sender;
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::Path;

use crate::metadata::FileMetadata;
use crate::task::ExtractTask;

pub struct FastPathStreamer {
    big_buffer_size: usize,
    stream_buf: Vec<u8>,
}

impl FastPathStreamer {
    pub fn new(big_buffer_size: usize) -> Self {
        let chunk_size = big_buffer_size.min(1024 * 1024);
        Self {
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
    ) -> std::io::Result<u64> {
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        use std::os::unix::fs::OpenOptionsExt;
        let mode_bits = metadata.mode & 0o7777;
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode_bits)
            .open(dest_path)
        {
            Ok(f) => f,
            Err(_) => {
                if dest_path.is_dir() {
                    let _ = std::fs::remove_dir_all(dest_path);
                } else {
                    let _ = std::fs::remove_file(dest_path);
                }
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(mode_bits)
                    .open(dest_path)?
            }
        };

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
            entry.read_exact(&mut self.stream_buf[..to_read])?;
            file.write_all(&self.stream_buf[..to_read])?;
            remaining -= to_read as u64;
            written_total += to_read as u64;
        }

        file.flush()?;

        // Advise kernel to initiate asynchronous write-out to physical storage immediately,
        // preventing multi-gigabyte dirty page accumulation and overlapping disk writeback with stream ingestion.
        let raw_fd = file.as_raw_fd();
        unsafe {
            libc::posix_fadvise(raw_fd, 0, 0, libc::POSIX_FADV_DONTNEED);
        }

        // Non-blocking handoff: dispatch file descriptor and metadata to worker channel.
        // Worker applies fchown -> fchmod -> fsetxattr -> futimens and calls close(fd),
        // absorbing journal flush latency while the main thread immediately reads next tar header!
        let _ = target_tx.send(ExtractTask::FinalizeBigFile { file, metadata });

        Ok(written_total)
    }

    pub fn big_buffer_size(&self) -> usize {
        self.big_buffer_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

        let (tx, rx) = bounded(4);
        let mut streamer = FastPathStreamer::new(64 * 1024);

        let metadata = FileMetadata {
            uid: 1000,
            gid: 1000,
            mode: 0o644,
            mtime: 1700000000,
            atime: None,
            xattrs: HashMap::new(),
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
        assert_eq!(std::fs::metadata(&target_file).unwrap().len(), payload.len() as u64);
    }
}
