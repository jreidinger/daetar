use crossbeam_channel::{bounded, Receiver, Sender};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub const CHUNK_SIZE: usize = 64 * 1024; // 64 KiB

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkHandle {
    pub chunk_id: u16,
    pub len: u32,
}

pub struct ChunkPool {
    slab: Box<[u8]>,
    chunk_count: usize,
    chunk_size: usize,
    free_sender: Sender<u16>,
    free_receiver: Receiver<u16>,
    active_checkouts: AtomicUsize,
}

// Safety: ChunkPool coordinates exclusive chunk access via tokens;
// each checked-out chunk_id is exclusively held by its owner until returned.
unsafe impl Send for ChunkPool {}
unsafe impl Sync for ChunkPool {}

impl ChunkPool {
    /// Allocates a contiguous chunk slab of `chunk_count` blocks of `chunk_size` bytes
    pub fn new(chunk_count: usize, chunk_size: usize) -> Arc<Self> {
        let total_bytes = chunk_count * chunk_size;
        let slab = vec![0u8; total_bytes].into_boxed_slice();
        let (free_sender, free_receiver) = bounded(chunk_count);

        for id in 0..chunk_count {
            let _ = free_sender.send(id as u16);
        }

        Arc::new(Self {
            slab,
            chunk_count,
            chunk_size,
            free_sender,
            free_receiver,
            active_checkouts: AtomicUsize::new(0),
        })
    }

    /// Checks out a chunk token from the free pool.
    /// Blocks if all chunks are in-flight, naturally applying backpressure upstream on stdin!
    pub fn checkout(&self) -> u16 {
        let chunk_id = self
            .free_receiver
            .recv()
            .expect("ChunkPool: free list channel disconnected");
        self.active_checkouts.fetch_add(1, Ordering::Relaxed);
        chunk_id
    }

    /// Attempts to check out a chunk without blocking
    pub fn try_checkout(&self) -> Option<u16> {
        match self.free_receiver.try_recv() {
            Ok(id) => {
                self.active_checkouts.fetch_add(1, Ordering::Relaxed);
                Some(id)
            }
            Err(_) => None,
        }
    }

    /// Returns a chunk token back to the free pool
    pub fn return_chunk(&self, chunk_id: u16) {
        self.active_checkouts.fetch_sub(1, Ordering::Relaxed);
        let _ = self.free_sender.send(chunk_id);
    }

    /// Returns multiple chunk handles back to the free pool in batch
    pub fn return_chunks(&self, handles: &[ChunkHandle]) {
        for handle in handles {
            self.return_chunk(handle.chunk_id);
        }
    }

    /// Returns an immutable slice of a chunk's data
    pub fn get_slice(&self, handle: ChunkHandle) -> &[u8] {
        let start = handle.chunk_id as usize * self.chunk_size;
        let end = start + handle.len as usize;
        assert!(end <= self.slab.len(), "Chunk slice out of bounds");
        &self.slab[start..end]
    }

    /// Returns a mutable slice of a chunk for writing payload from stdin
    ///
    /// # Safety
    /// Caller must guarantee exclusive access to `chunk_id` via checkout token
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn get_slice_mut(&self, chunk_id: u16) -> &mut [u8] {
        let start = chunk_id as usize * self.chunk_size;
        let end = start + self.chunk_size;
        assert!(end <= self.slab.len(), "Chunk slice out of bounds");

        let ptr = self.slab.as_ptr() as *mut u8;
        let slice_ptr = ptr.add(start);
        std::slice::from_raw_parts_mut(slice_ptr, self.chunk_size)
    }

    pub fn chunk_count(&self) -> usize {
        self.chunk_count
    }

    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    pub fn active_checkouts(&self) -> usize {
        self.active_checkouts.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chunk_pool_lifecycle() {
        let pool = ChunkPool::new(4, CHUNK_SIZE);
        assert_eq!(pool.chunk_count(), 4);
        assert_eq!(pool.active_checkouts(), 0);

        let id1 = pool.checkout();
        let id2 = pool.checkout();
        assert_eq!(pool.active_checkouts(), 2);

        // Write data into chunk
        unsafe {
            let slice = pool.get_slice_mut(id1);
            slice[0] = 42;
            slice[1] = 99;
        }

        let handle = ChunkHandle {
            chunk_id: id1,
            len: 2,
        };
        assert_eq!(pool.get_slice(handle), &[42, 99]);

        pool.return_chunk(id1);
        pool.return_chunk(id2);
        assert_eq!(pool.active_checkouts(), 0);
    }
}
