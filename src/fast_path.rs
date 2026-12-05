use crossbeam_channel::Sender;
use std::fs::File;
use std::io::{Read, Write};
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
        let (file, _) = self.root.create_file(&parent, name, mode_bits)?;

        // Extent Pre-allocation: prevents fragmentation (best-effort hint, ignore failures)
        if supports_fallocate && file_size > 0 {
            let _ = rustix::fs::fallocate(&file, rustix::fs::FallocateFlags::empty(), 0, file_size);
        }

        self.stream_file_to(entry, file_size, dest_path, file, target_tx, metadata)
    }

    pub fn stream_file_to<R: Read>(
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

            remaining -= to_read as u64;
            written_total += to_read as u64;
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
    fn test_fast_path_all_sizes_write_correctly() {
        let payload_sizes = [64 * 1024, 64 * 1024 + 13, 3 * 1024 * 1024 + 512 + 7];

        for &size in &payload_sizes {
            let dir = tempdir().unwrap();
            let root = Arc::new(RootDir::open(dir.path()).unwrap());
            let mut streamer = FastPathStreamer::new(root, 64 * 1024);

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

    #[test]
    fn test_stream_file_failing_write_reports_error_and_allows_next_file() {
        let dir = tempdir().unwrap();
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let mut streamer = FastPathStreamer::new(root, 64 * 1024);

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

        // Pass a read-only descriptor to trigger write error
        let bad_file_path = dir.path().join("readonly.dat");
        std::fs::write(&bad_file_path, b"initial").unwrap();
        let ro_file = File::open(&bad_file_path).unwrap();

        let err = streamer
            .stream_file_to(
                &mut entry,
                payload.len() as u64,
                &bad_file_path,
                ro_file,
                &tx,
                metadata.clone(),
            )
            .unwrap_err();

        assert!(matches!(&err, Error::Io { path: Some(p), .. } if p == &bad_file_path));

        // Next file extracted with the SAME streamer must succeed cleanly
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
    }

    #[test]
    fn stream_file_fails_when_channel_disconnected() {
        let dir = tempdir().unwrap();
        let root = Arc::new(RootDir::open(dir.path()).unwrap());
        let mut streamer = FastPathStreamer::new(root, 64 * 1024);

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
