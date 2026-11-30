use smallvec::SmallVec;
use std::fs::File;
use std::path::PathBuf;

use crate::buffer_pool::ChunkHandle;
use crate::metadata::FileMetadata;

#[derive(Debug)]
pub enum TaskPayload {
    /// Zero-byte empty files: zero heap allocations, zero slab checkout, zero write syscalls
    Empty,

    /// Covers ~92-95% of files in rootfs (<= chunk size, e.g. 64 KiB).
    /// Zero heap allocation: resides entirely on the channel/stack.
    Single(ChunkHandle),

    /// Files spanning multiple chunks up to the Big Buffer threshold.
    /// Uses SmallVec to inline up to 4 handles (256 KiB) directly inside
    /// the descriptor without heap allocation, spilling to heap only for
    /// the rare 1-2% of files between 256 KiB and the Big Buffer threshold.
    Multi(SmallVec<[ChunkHandle; 4]>),
}

impl TaskPayload {
    pub fn handles(&self) -> &[ChunkHandle] {
        match self {
            TaskPayload::Empty => &[],
            TaskPayload::Single(handle) => std::slice::from_ref(handle),
            TaskPayload::Multi(handles) => handles.as_slice(),
        }
    }

    pub fn total_len(&self) -> u64 {
        match self {
            TaskPayload::Empty => 0,
            TaskPayload::Single(h) => h.len as u64,
            TaskPayload::Multi(handles) => handles.iter().map(|h| h.len as u64).sum(),
        }
    }
}

#[derive(Debug)]
pub enum ExtractTask {
    /// Small file payload write, metadata, and close in a single atomic pass
    SmallFile {
        dest_path: PathBuf,
        payload: TaskPayload,
        metadata: FileMetadata,
    },
    /// Offloaded metadata application and close for large files
    FinalizeBigFile {
        file: File,
        metadata: FileMetadata,
    },
}
