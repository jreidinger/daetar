//! Fixed-size chunk pool backing the small-file pipeline.
//!
//! One slab is allocated at startup and carved into equal chunks. The reader thread checks a
//! [`Chunk`] out, fills it from the tar stream and sends it to a worker inside an `ExtractTask`;
//! dropping the chunk, wherever that happens, returns it to the pool. When all chunks are in
//! flight, [`ChunkPool::checkout`] blocks, which is how storage backpressure reaches `stdin`.
//!
//! All `unsafe` code lives in this module. The invariant it relies on: a chunk id is handed out
//! to at most one `Chunk` at a time, so the byte ranges behind live `Chunk`s are disjoint, and
//! mutable access requires `&mut Chunk`.

use crossbeam_channel::{bounded, Receiver, Sender};
use std::fmt;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const CHUNK_SIZE: usize = 64 * 1024; // 64 KiB

/// Chunk ids are stored as `u16` to keep task descriptors small.
const MAX_CHUNKS: usize = u16::MAX as usize + 1;

pub struct ChunkPool {
    /// Start of the slab, obtained from `Box::into_raw` (so it carries write provenance).
    base: NonNull<u8>,
    slab_len: usize,
    chunk_count: usize,
    chunk_size: usize,
    free_sender: Sender<u16>,
    free_receiver: Receiver<u16>,
    active_checkouts: AtomicUsize,
}

// SAFETY: `base` is uniquely owned by the pool. Access to the memory behind it is mediated by
// `Chunk`, and the free list guarantees each chunk id (a disjoint byte range) has one owner.
unsafe impl Send for ChunkPool {}
unsafe impl Sync for ChunkPool {}

impl ChunkPool {
    /// Allocates a contiguous slab of `chunk_count` zeroed chunks of `chunk_size` bytes.
    ///
    /// # Panics
    /// If `chunk_count` is zero or exceeds 65536, or `chunk_size` is zero.
    pub fn new(chunk_count: usize, chunk_size: usize) -> Arc<Self> {
        assert!(
            chunk_count > 0 && chunk_count <= MAX_CHUNKS,
            "chunk_count must be in 1..=65536"
        );
        assert!(chunk_size > 0, "chunk_size must be non-zero");

        let slab_len = chunk_count
            .checked_mul(chunk_size)
            .expect("chunk pool size overflows usize");
        let slab = vec![0u8; slab_len].into_boxed_slice();
        let base = NonNull::new(Box::into_raw(slab) as *mut u8).expect("Box pointers are non-null");

        let (free_sender, free_receiver) = bounded(chunk_count);
        for id in 0..chunk_count {
            free_sender
                .send(id as u16)
                .expect("receiver is alive and capacity is sufficient");
        }

        Arc::new(Self {
            base,
            slab_len,
            chunk_count,
            chunk_size,
            free_sender,
            free_receiver,
            active_checkouts: AtomicUsize::new(0),
        })
    }

    /// Checks out a chunk, blocking until one is free.
    ///
    /// Cannot fail: the pool owns both ends of the free list, so it cannot disconnect while the
    /// caller holds a reference to the pool.
    pub fn checkout(self: &Arc<Self>) -> Chunk {
        let id = self
            .free_receiver
            .recv()
            .expect("free list cannot disconnect while the pool is alive");
        self.active_checkouts.fetch_add(1, Ordering::Relaxed);
        Chunk {
            pool: Arc::clone(self),
            id,
            len: 0,
        }
    }

    /// Attempts to check out a chunk immediately without blocking.
    pub fn try_checkout(self: &Arc<Self>) -> Option<Chunk> {
        let id = self.free_receiver.try_recv().ok()?;
        self.active_checkouts.fetch_add(1, Ordering::Relaxed);
        Some(Chunk {
            pool: Arc::clone(self),
            id,
            len: 0,
        })
    }

    /// Checks out a chunk, timing any wait duration if the free list is exhausted.
    pub fn timed_checkout(self: &Arc<Self>) -> (Chunk, Duration) {
        if let Some(chunk) = self.try_checkout() {
            return (chunk, Duration::ZERO);
        }
        let start = Instant::now();
        let chunk = self.checkout();
        (chunk, start.elapsed())
    }

    pub fn chunk_count(&self) -> usize {
        self.chunk_count
    }

    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    /// Number of chunks currently checked out.
    pub fn active_checkouts(&self) -> usize {
        self.active_checkouts.load(Ordering::Relaxed)
    }

    fn release(&self, id: u16) {
        self.active_checkouts.fetch_sub(1, Ordering::Relaxed);
        // Cannot fail: capacity equals the number of ids and each id is released once.
        let _ = self.free_sender.send(id);
    }

    /// Pointer to the first byte of chunk `id`.
    fn chunk_ptr(&self, id: u16) -> *mut u8 {
        let offset = id as usize * self.chunk_size;
        debug_assert!(offset + self.chunk_size <= self.slab_len);
        // SAFETY: `id < chunk_count` (only ids from the free list exist), so the offset stays
        // inside the slab allocation.
        unsafe { self.base.as_ptr().add(offset) }
    }
}

impl Drop for ChunkPool {
    fn drop(&mut self) {
        // SAFETY: `base`/`slab_len` describe the boxed slice leaked in `new`, and no `Chunk`
        // can outlive the pool because each holds an `Arc<ChunkPool>`.
        unsafe {
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                self.base.as_ptr(),
                self.slab_len,
            )));
        }
    }
}

impl fmt::Debug for ChunkPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChunkPool")
            .field("chunk_count", &self.chunk_count)
            .field("chunk_size", &self.chunk_size)
            .field("active_checkouts", &self.active_checkouts())
            .finish()
    }
}

/// Exclusive ownership of one pool chunk. Returned to the pool when dropped.
pub struct Chunk {
    pool: Arc<ChunkPool>,
    id: u16,
    len: u32,
}

impl Chunk {
    /// The whole chunk, for filling.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: this `Chunk` is the sole owner of the id, so no other reference to these bytes
        // exists, and `&mut self` makes this the only live borrow through it.
        unsafe {
            std::slice::from_raw_parts_mut(self.pool.chunk_ptr(self.id), self.pool.chunk_size)
        }
    }

    /// Declares how many leading bytes hold valid data.
    ///
    /// # Panics
    /// If `len` exceeds the chunk size.
    pub fn set_len(&mut self, len: usize) {
        assert!(len <= self.pool.chunk_size, "length exceeds chunk size");
        self.len = len as u32;
    }

    /// The valid data (`..len`).
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: sole ownership as above; `&self` allows only shared borrows through this chunk.
        unsafe { std::slice::from_raw_parts(self.pool.chunk_ptr(self.id), self.len as usize) }
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        self.pool.release(self.id);
    }
}

impl fmt::Debug for Chunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Chunk")
            .field("id", &self.id)
            .field("len", &self.len)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_fill_and_drop_returns_chunk() {
        let pool = ChunkPool::new(4, CHUNK_SIZE);
        assert_eq!(pool.chunk_count(), 4);
        assert_eq!(pool.active_checkouts(), 0);

        let mut a = pool.checkout();
        let b = pool.checkout();
        assert_eq!(pool.active_checkouts(), 2);

        a.as_mut_slice()[..2].copy_from_slice(&[42, 99]);
        a.set_len(2);
        assert_eq!(a.as_slice(), &[42, 99]);
        assert_eq!((a.len(), b.len()), (2, 0));
        assert!(b.is_empty());

        drop(a);
        assert_eq!(pool.active_checkouts(), 1);
        drop(b);
        assert_eq!(pool.active_checkouts(), 0);
    }

    #[test]
    fn dropped_chunks_are_reusable() {
        let pool = ChunkPool::new(2, 16);
        for _ in 0..10 {
            let _a = pool.checkout();
            let _b = pool.checkout();
        }
        assert_eq!(pool.active_checkouts(), 0);
    }

    #[test]
    fn chunks_are_disjoint() {
        let pool = ChunkPool::new(8, 32);
        let mut chunks: Vec<Chunk> = (0..8).map(|_| pool.checkout()).collect();
        for (i, c) in chunks.iter_mut().enumerate() {
            c.as_mut_slice().fill(i as u8);
            c.set_len(32);
        }
        for (i, c) in chunks.iter().enumerate() {
            assert!(
                c.as_slice().iter().all(|&b| b == i as u8),
                "chunk {i} was overwritten"
            );
        }
    }

    #[test]
    fn checkout_blocks_until_a_chunk_is_returned() {
        let pool = ChunkPool::new(1, 16);
        let held = pool.checkout();

        let pool2 = Arc::clone(&pool);
        let waiter = std::thread::spawn(move || {
            let c = pool2.checkout(); // blocks until `held` is dropped
            c.len()
        });

        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !waiter.is_finished(),
            "checkout should block while the pool is exhausted"
        );
        drop(held);
        assert_eq!(waiter.join().unwrap(), 0);
    }

    #[test]
    fn concurrent_fill_and_verify() {
        let pool = ChunkPool::new(16, 256);
        let handles: Vec<_> = (0..8u8)
            .map(|t| {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || {
                    for round in 0..500u32 {
                        let mut c = pool.checkout();
                        let tag = t.wrapping_mul(31).wrapping_add(round as u8);
                        c.as_mut_slice().fill(tag);
                        c.set_len(256);
                        // Another thread writing into our chunk would break this.
                        assert!(c.as_slice().iter().all(|&b| b == tag));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(pool.active_checkouts(), 0);
    }

    #[test]
    #[should_panic(expected = "length exceeds chunk size")]
    fn set_len_beyond_chunk_panics() {
        let pool = ChunkPool::new(1, 16);
        pool.checkout().set_len(17);
    }

    #[test]
    #[should_panic(expected = "chunk_count must be in 1..=65536")]
    fn too_many_chunks_is_rejected() {
        ChunkPool::new(65537, 1);
    }

    #[test]
    fn timed_checkout_non_blocking_reports_zero() {
        let pool = ChunkPool::new(2, 64);
        let (_chunk, wait) = pool.timed_checkout();
        assert_eq!(wait, Duration::ZERO);
    }

    #[test]
    fn timed_checkout_blocks_and_measures_duration() {
        let pool = ChunkPool::new(1, 64);
        let held = pool.checkout();

        let pool_clone = Arc::clone(&pool);
        let helper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(held);
        });

        let (_chunk, wait) = pool_clone.timed_checkout();
        helper.join().unwrap();
        assert!(
            wait >= Duration::from_millis(40),
            "timed checkout should measure blocked time, got {wait:?}"
        );
    }
}
