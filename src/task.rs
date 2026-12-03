use smallvec::SmallVec;
use std::fs::File;
use std::path::PathBuf;

use crate::buffer_pool::Chunk;
use crate::metadata::{FileMetadata, NodeMetadata};

#[derive(Debug)]
pub enum TaskPayload {
    /// Zero-byte empty files: zero heap allocations, zero slab checkout, zero write syscalls
    Empty,

    /// Covers ~92-95% of files in rootfs (<= chunk size, e.g. 64 KiB).
    /// Zero heap allocation: resides entirely on the channel/stack.
    Single(Chunk),

    /// Files spanning multiple chunks up to the Big Buffer threshold.
    /// Uses SmallVec to inline up to 4 chunks (256 KiB) directly inside
    /// the descriptor without heap allocation, spilling to heap only for
    /// the rare 1-2% of files between 256 KiB and the Big Buffer threshold.
    Multi(SmallVec<[Chunk; 4]>),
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
        dest_path: PathBuf,
        metadata: FileMetadata,
    },
    /// Symlink creation and metadata in directory FIFO order
    Symlink {
        dest_path: PathBuf,
        target: PathBuf,
        metadata: NodeMetadata,
    },
    /// Synchronization barrier to drain a worker before replacing an entry with a directory, special node, or large file
    Sync(crossbeam_channel::Sender<()>),
}
