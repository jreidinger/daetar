use crossbeam_channel::Sender;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::Path;

use crate::metadata::FileMetadata;
use crate::task::ExtractTask;

pub struct FastPathStreamer {
    big_buffer_size: usize,
}

impl FastPathStreamer {
    pub fn new(big_buffer_size: usize) -> Self {
        Self { big_buffer_size }
    }

    /// Streams a large file payload directly from stdin using double buffering,
    /// performs fallocate extent pre-allocation if supported, and offloads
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

        let mut file = File::create(dest_path)?;

        // Extent Pre-allocation: prevents fragmentation and guarantees contiguous blocks
        if supports_fallocate && file_size > 0 {
            let raw_fd = file.as_raw_fd();
            unsafe {
                // mode = 0 (standard POSIX fallocate extent allocation)
                libc::fallocate(raw_fd, 0, 0, file_size as libc::off_t);
            }
        }

        // True double-buffered streaming:
        // Reader thread reads chunk N+1 from stdin while background thread writes chunk N to disk!
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(2);
        let mut writer_file = file.try_clone()?;

        let writer_handle = std::thread::spawn(move || -> std::io::Result<u64> {
            let mut total = 0u64;
            while let Ok(buf) = rx.recv() {
                writer_file.write_all(&buf)?;
                total += buf.len() as u64;
            }
            writer_file.flush()?;
            Ok(total)
        });

        // 1 MiB chunk size ensures decompressor pipe stays saturated and never stalls
        let stream_chunk_size = self.big_buffer_size.min(1024 * 1024);
        let mut remaining = file_size;
        while remaining > 0 {
            let to_read = (stream_chunk_size as u64).min(remaining) as usize;
            let mut buf = vec![0u8; to_read];
            entry.read_exact(&mut buf)?;
            tx.send(buf).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Fast-path writer disconnected")
            })?;
            remaining -= to_read as u64;
        }

        drop(tx); // Signal EOF to background writer thread

        let written_total = writer_handle.join().map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::Other, "Fast-path writer panicked")
        })??;

        file.flush()?;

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
