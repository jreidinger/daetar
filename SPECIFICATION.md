# Technical Specification: Project Daetar

**Project:** Daetar (**D**isk **A**ware **E**xtractor of **tar**)  
**Language:** Rust (Edition 2021+)  
**Target Platform:** Linux (`x86_64`, `aarch64`, `riscv64`, `s390x`, `ppc64le`)  
**Primary Use Case:** High-throughput deployment of OS rootfs tarballs onto pre-partitioned storage (e.g., future image-based deployment workflows in Agama).

---

## 1. Overview & Goals

Daetar is a streaming archive extractor designed to sit at the end of a Unix pipeline, reading an uncompressed `tar` stream from `stdin` and writing it to a target directory tree (`--target`). Unlike general-purpose archivers optimized for single-threaded POSIX tape/stream portability, Daetar adapts its I/O strategy and memory buffers to the underlying hardware and handles filesystem-specific edge cases required by modern Linux boot specifications.

### Primary Design Goals
1. **Outperform GNU `tar` on Large OS Images:** Minimize wall-clock extraction time on multi-gigabyte rootfs archives by combining parallel worker pools, block pre-allocation, native Linux `io_uring` submission queues (without heavy async runtime overhead), and device-aware I/O tuning.
2. **Multi-Mount & Hardware Awareness:** Inspect all mountpoints beneath `--target` (e.g., `/` on Btrfs/XFS, `/boot` on FAT32, `/var` on a separate volume) and tailor I/O concurrency and buffering per underlying block device.
3. **Configurable FAT Symlink Handling:** Support Boot Loader Specification (BLS) layouts where `/boot` is formatted as FAT by providing configurable symlink fallback policies (`copy`, `skip`, `warn`, `error`) instead of failing unconditionally.
4. **Adaptive & Configurable Memory Footprint:** Dynamically scale buffer pools and queue depths based on total/available system RAM by default (`auto`), while supporting an explicit memory limit (`--memory-limit`) for constrained or shared environments.
5. **Strict Metadata & Security Guarantees:** Prevent path traversal (Tar Slip) and enforce exact Linux POSIX/xattr/SELinux metadata ordering.

---

## 2. CLI Interface & Pipeline Integration

Daetar focuses exclusively on `tar` stream extraction, delegating decompression to specialized multi-threaded tools (`zstd`, `pigz`, `xz`) or container runtimes (`podman`).

### Reference Pipelines
```bash
# Extracting a compressed OS image
zstd -d -T0 os-image.tar.zst | daetar --target /mnt/target --fat-symlinks copy

# Streaming directly from a container image
podman export <container-id> | daetar --target /mnt/target

# Constrained memory deployment on a small edge node
zstd -d -T0 os-image.tar.zst | daetar --target /mnt/target --memory-limit 128M
```

### Command-Line Arguments
| Flag | Values / Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--target <PATH>` | Directory path | *Required* | Root directory of the mounted target filesystem hierarchy. |
| `--fat-symlinks <POLICY>` | `copy`, `skip`, `warn`, `error` | `error` | Behavior when encountering symlinks on filesystems that do not support them (e.g., FAT `/boot`). |
| `--memory-limit <SIZE\|auto>` | `auto` or size (e.g., `128M`, `2G`) | `auto` | Memory budget for buffer pools and queues. Minimum allowed limit is 32 MiB. Explicit values below 32 MiB or invalid formats produce a CLI usage error (exit code 2); `auto` scales dynamically based on host RAM clamped between 32 MiB and 2 GiB. |
| `--workers <N>` | Integer (>= 1) | Auto (CPU/Storage) | Override automatic worker thread pool sizing (excludes main reader thread). Configures parallel NVMe/SSD workers; rotary workers clamp to `clamp(N / 2, 2, 4)`. |
| `--io-profile <MODE>` | `auto`, `parallel`, `sequential` | `auto` | Override hardware-detected I/O profile. |
| `--stats` | Flag (boolean) | `false` | Print detailed phase timings, throughput, and bottleneck diagnostics to `stderr` upon extraction completion. |

*(Note: In the first iteration, the large-file threshold is not user-configurable; it is automatically set to equal the streaming I/O big buffer size determined by the memory budget manager.)*

---

## 3. High-Level Architecture

Because a `tar` stream on `stdin` is inherently sequential, Daetar separates **stream parsing** from **storage I/O** using a staged, multi-threaded pipeline backed by standard OS threads and direct `io_uring` queues (no Tokio runtime):

```text
[ Startup: Mount/Storage Profiler + Memory Budget Calculator (/proc/meminfo) ]
                                     │
                                     ▼
stdin (tar stream) ──► [ 1. Stream Reader & Path Sanitizer ]
                             │
                             ├──► (Directory) ───────► Create immediately; push to Deferred Dir Stack
                             │
                             ├──► (Symlink on FAT) ──► Handle per policy (or push to Deferred Symlink Queue)
                             │
                             ├──► (File < Big Buffer) ──► [ Longest-Prefix Mount Router ]
                             │                                 │
                             │                                 ├──► [ Parallel Channel ] (bounded ~256) ──► N Workers (NVMe/SSD)
                             │                                 │
                             │                                 └──► [ Rotary Channel ]   (bounded ~32)  ──► 2-4 Workers (HDD/NFS)
                             │
                             └──► (File >= Big Buffer) ─► [ Fast-Path Streamer ]
                                                             │ (fallocate + double-buffered writes: io_uring or rotary)
                                                             ▼ (On EOF of file payload)
                                                          Dispatches FD + Metadata to matching Worker Channel
                                     │
                                     ▼ (On Stream EOF)
                       [ 2. Post-Extraction Finalizer ]
                             ├──► Drain Worker Pools & Flush Rings
                             ├──► Resolve Deferred FAT Symlinks (`copy` policy)
                             └──► Apply Deferred Directory Metadata (Reverse depth order)
```

---

## 4. Subsystem Specifications

### 4.1 Mount & Storage Profiler (`profiler.rs`)
In pre-partitioned installations, `--target` typically spans multiple mounted filesystems across one or more block devices (e.g., NVMe root + FAT32 ESP/boot). At startup, the profiler builds a mount topology map:

1. **Mount Discovery:** Parses `/proc/self/mountinfo` (or `findmnt`) to catalog all active mountpoints under `--target`, recording mount path, filesystem type (`vfat`, `btrfs`, `xfs`, `ext4`, `nfs`, etc.), and source device major:minor numbers.
2. **Filesystem Capability Tagging:** Marks each mountpoint with capability flags:
   * `supports_symlinks`: `false` for `vfat`, `msdos`, `fat`; `true` for POSIX filesystems (verified via runtime probe if unknown).
   * `supports_fallocate`: `true` for local extent-based filesystems (`xfs`, `ext4`, `f2fs`, `tmpfs`); `false` for `btrfs` (where `fallocate` pre-allocates uncompressed extents and forces synchronous extent-tree metadata commits, defeating delayed allocation and transparent compression), `vfat`, network mounts, or any mount detected as rotational.
3. **Block Device Inspection:** Resolves major:minor device numbers to `/sys/block/<dev>/queue/` attributes (`rotational`, `nr_requests`, `optimal_io_size`) to assign one of two I/O profiles per mountpoint:
   * **Loop Device Backing Resolution:** For virtual loop devices (`/dev/loopX`), inspects `/sys/block/loopX/loop/backing_file` and inspects the underlying physical host storage device to correctly detect rotational HDDs.
   * **Parallel / High-IOPS Profile (NVMe, SSD, RAID 0):** Tasks are routed to the high-concurrency `ParallelTaskChannel` (serviced by $N_{\text{parallel}} = \text{clamp}(\text{num\_cpus} / 2, \ 2, \ 16)$ workers with thread-local `io_uring` rings). Sizing workers to $\text{num\_cpus} / 2$ leaves half of system CPU cores free for upstream multi-threaded decompressors (`zstd -d -T0`, `pigz`), preventing CPU oversubscription and cache-thrashing. Capping at 16 workers prevents VFS dentry lock contention (`inode->i_rwsem`) during `openat(O_CREAT)` while providing ample parallel CPU capacity for the 7–10 metadata syscalls (`fchown`, `fchmod`, `fsetxattr`, `futimens`) that execute fully in parallel on individual file inodes without holding parent directory locks. Enables `fallocate` pre-allocation, batched `writev`/`open`/`close` operations, and `io_uring`-driven double-buffered streaming for large files.
   * **Sequential / High-Latency Profile (HDD `rotational=1`, RAID 5/6, NFS):** Tasks are routed to an isolated `RotaryTaskChannel` serviced strictly by **1 sequential writer thread**. On mechanical hard drives, writing multiple files concurrently causes severe actuator seek thrashing between cylinder tracks (collapsing throughput from 180 MB/s to < 10 MB/s and causing threads to sleep in `iowait`). A single dedicated sequential writer writes files contiguously down the disk cylinder without seeking, while the stream reader buffers ahead into the memory-budgeted chunk pool.
4. **Longest-Prefix Routing:** Every archive entry path is matched against the mount table via longest-prefix lookup to select its target channel (`ParallelTaskChannel` or `RotaryTaskChannel`).

### 4.2 Memory Budget & Buffer Pool Manager (`memory.rs`)
Instead of relying on a static hardcoded memory ceiling, Daetar computes a memory budget at startup:

* **`auto` Mode (Default):**
  * Reads `MemTotal` and `MemAvailable` from `/proc/meminfo`.
  * Allocates a proportional share of available RAM (15–25% of `MemAvailable`), clamped to a safe minimum floor of 32 MiB (`MIN_MEMORY_FLOOR_BYTES`) on tiny RAM-disk/edge environments and an upper practical cap of 2–4 GB on high-memory servers where additional buffering yields diminishing returns.
* **Explicit Mode (`--memory-limit <SIZE>`):**
  * Enforces the user-supplied byte ceiling strictly. The minimum allowed memory limit is 32 MiB (`MIN_MEMORY_FLOOR_BYTES`). Explicit values below 32 MiB or invalid formats are rejected as CLI usage errors (exit code 2).
* **Derived Parameters:** The calculated memory budget dynamically configures:
  1. **Small-File Chunk Pool Capacity:** Total bytes reserved for in-flight small-file chunks is scaled to approximately **$2\times$ the Big Buffer size** (e.g., 16 MB total for an 8 MB big buffer, yielding ~256 chunks). The pool is divided into pre-allocated, fixed-size chunks of **64 KiB**. A fixed 64 KiB chunk size is an exact integer multiple of standard Linux filesystem block sizes (4 KiB ext4/XFS), FAT cluster sizes (16/32 KiB on `/boot`), and large-page architectures (64 KiB pages on `aarch64`/`ppc64le`), natively avoiding Read-Modify-Write (RMW) overhead. Fixed 64 KiB chunks maximize pool density (preventing internal fragmentation and queue starvation from oversized slabs), while multi-chunk files are merged automatically into contiguous multi-page bio requests by the kernel when submitted via vectored I/O. Chunks are checked out and returned via lock-free slab indexing.
  2. **Bounded Channel Depths:**
     * `ParallelTaskChannel`: Bounded depth (e.g., 256 descriptors, scaled to available RAM).
     * `RotaryTaskChannel`: Bounded depth (strictly capped at 16–32 descriptors to prevent excessive dirty buffer accumulation).
  3. **Streaming I/O Buffer Sizes (Big Buffers) & Large-File Threshold:** Scales large-file fast-path and sequential HDD/NFS write buffers (e.g., from 512 KB on constrained hosts up to 8–16 MB on high-memory hosts). The memory manager allocates two alternating buffers per active stream to enable zero-stall **double buffering** (reading chunk $N+1$ from `stdin` into one buffer while chunk $N$ is actively written to storage via `io_uring` or a background writer thread). In the first iteration, this big buffer size also serves as the non-configurable threshold for classifying large files: files smaller than this size are buffered into worker pools, while files equal to or exceeding this size bypass worker queues to stream directly.

### 4.3 Stream Reader & Size-Aware Dispatcher (`dispatcher.rs`)
The main thread sequentially reads `tar` headers (including GNU long-name and PAX extended headers) from `stdin`. In the first iteration, the threshold separating small and large files is not user-configurable and matches the big buffer (streaming I/O buffer) size computed by the memory manager.

#### Queue & Ring Topology
To eliminate cross-device bottlenecks and avoid ring lock contention, Daetar explicitly partitions userspace channels and kernel rings:

1. **Userspace Task Channels (`crossbeam-channel`):**
   * **`ParallelTaskChannel` (Depth ~256):** MPMC bounded channel feeding $N_{\text{parallel}} = \text{clamp}(\text{num\_cpus} / 2, \ 2, \ 16)$ parallel worker threads. Receives small-file tasks targeting NVMe/SSD mounts as well as large-file metadata/close finalization tasks.
   * **`RotaryTaskChannel` (Depth ~16–32, Conditional):** MPMC bounded channel instantiated only if at least one mount under `--target` is rotational (`rotational=1`) or network-backed. Feeds $N_{\text{rotary}} = \text{clamp}(\text{num\_cpus} / 4, \ 2, \ 4)$ rotary workers to parallelize syscall overhead across CPU cores and absorb directory inode seek delays without inducing directory lock convoys or dirty writeback throttling (`balance_dirty_pages`). If all mounts are NVMe/SSD, this channel is not spawned.
2. **Kernel `io_uring` Rings:**
   * **Main Thread Ring (Depth 2–4):** A private ring used exclusively by the main reader thread for zero-stall double-buffered streaming of large files on Parallel mounts (ping-ponging buffers between `stdin` reads and async SQE writes).
   * **Parallel Worker Local Rings (Depth 32 each):** Every parallel worker thread owns an isolated, private `io_uring` instance for batched/vectored writes (`IORING_OP_WRITEV`) and closes. Eliminates all cross-thread mutex locking and SQ/CQ cache-line bouncing.
   * **Rotary Workers:** Utilize standard blocking POSIX syscalls (`writev`, `fchown`, `fchmod`, `close`), bypassing `io_uring` overhead where the Linux page cache and block elevator schedulers (`mq-deadline`, `bfq`) optimize sequential block ordering.

#### Payload Dispatching Rules

* **Small Files (`< Big Buffer Threshold`):**
  * The reader checks out fixed chunks from the memory-budgeted slab pool and copies the entry payload into them.
  * **Zero-Allocation `TaskPayload` via `SmallVec`:**
    ```rust
    pub struct ChunkHandle {
        pub chunk_id: u16,   // Index into pre-allocated slab
        pub len: u32,        // Used byte length within the chunk
    }

    pub enum TaskPayload {
        /// Covers ~92-95% of files in rootfs (<= 64 KiB).
        /// Zero heap allocation: resides entirely on the channel/stack.
        Single(ChunkHandle),

        /// Files spanning multiple chunks up to the Big Buffer threshold.
        /// Uses SmallVec to inline up to 4 handles (256 KiB) directly inside
        /// the descriptor without heap allocation, spilling to heap only for
        /// the rare 1-2% of files between 256 KiB and the Big Buffer threshold.
        Multi(SmallVec<[ChunkHandle; 4]>),
    }
    ```
  * Resolves target mount via longest-prefix lookup and pushes `ExtractTask` into either `ParallelTaskChannel` or `RotaryTaskChannel`.
  * **Self-Regulating Backpressure:** With pool capacity capped at ~2× Big Buffer, if workers or storage queues lag behind, available chunk tokens deplete and the reader naturally blocks on `stdin`, exerting upstream backpressure on `zstd -d` / `podman export` without exceeding the memory budget.
  * **Single-Pass Worker Execution:**
    * A worker dequeues the task and executes the entire file lifecycle atomically in a single pass:
      1. Writes file payload: direct `write` / `IORING_OP_WRITE` for `Single`, or vectored `writev` / `IORING_OP_WRITEV` across chunk slices for `Multi` (zero payload reassembly or copying).
      2. Immediately applies file metadata (`fchown` → `fchmod` → `fsetxattr` → `futimens`).
      3. Closes the file descriptor (`close(fd)`).
      4. Returns the checked-out chunk handles back to the free slab pool in batch.
* **Large Files (`>= Big Buffer Threshold`, e.g., raw images, container layers, large binaries):**
  * **Double-Buffered Zero-Overhead Fast-Path:** Bypasses worker queues for payload chunks to avoid unnecessary heap buffering.
  * **Extent Pre-allocation:** If `supports_fallocate` is true on the target mount, invokes `fallocate` (`mode = 0`) for the declared header size to reserve contiguous extents and prevent fragmentation.
  * **Double-Buffered Streaming Pipeline:** Alternates between two memory-budgeted big buffers. While buffer $A$ is actively being written to disk (via asynchronous `io_uring` SQEs on high-IOPS mounts, or via standard POSIX `write` on rotary/sequential mounts), the main thread concurrently reads the next chunk into buffer $B$ from `stdin`. This decouples pipe ingestion from storage I/O, preventing the upstream decompression pipeline (`zstd -d`, `pigz`) from stalling on disk write latency.
  * **Offloaded Metadata & Non-Blocking `close()`:** When the final payload chunk is read from `stdin`, the stream reader does not wait for pending I/O flushes or call blocking metadata/close syscalls. Instead, it dispatches the open file descriptor along with its parsed metadata descriptor and completion handle to the target mount's worker channel. The worker awaits write completion, applies all file attributes in the strict kernel sequence, and calls `close(fd)` (absorbing any filesystem journal commit or delayed allocation latency). The stream reader immediately proceeds to the next `tar` header on `stdin`.

### 4.4 FAT Symlink Resolution Engine (`symlink.rs`)
To support BLS boot partitions formatted as FAT, Daetar intercepts symlink entries whose target path resolves to a mountpoint with `supports_symlinks == false`:

* **`error` (Default):** Aborts extraction with exit code `1` and emits `daetar: Symlink '<link>' -> '<target>' not supported on target filesystem (e.g. FAT /boot). Use --fat-symlinks=copy to resolve as regular file copies.`
* **`warn`:** Emits `daetar: warning: skipping symlink '<link>' -> '<target>' on filesystem without symlink support`, skips creating the symlink, and continues without affecting the final exit code (`0`).
* **`skip`:** Silently skips the symlink and continues (`0`).
* **`copy`:**
  * Because a symlink entry in a `tar` archive frequently precedes the actual target file in the stream (e.g., `vmlinuz -> vmlinuz-6.x.y`), Daetar **defers** copy resolution until all regular files have been extracted.
  * During stream ingestion, symlink entries on FAT mounts are pushed to a `DeferredSymlink` queue (`link_path`, `link_target`).
  * After all worker threads finish writing regular files, Daetar resolves each `link_target` strictly within the `--target` root (handling both relative targets like `vmlinuz-6.x` and chroot-absolute targets like `/boot/vmlinuz-6.x`, as well as symlink chains) and performs a regular file copy onto the FAT destination.
  * If a symlink target is dangling (does not exist inside `--target` after extraction), Daetar reports an error and exits non-zero.

### 4.5 Metadata & Security Manager (`metadata.rs`)
Daetar enforces a strict **"Data First, Metadata Last"** discipline and applies Linux file attributes in the exact syscall sequence required by the kernel:

1. **Regular Files:**
   * **Small Files:** Applied directly by worker threads immediately after payload write/flush, before closing the file descriptor.
   * **Large Files:** Offloaded from the stream reader to worker threads upon final stream chunk ingestion. This decouples the `stdin` stream from the latent overhead of `close(fd)` (where filesystems like ext4/XFS/Btrfs commit journal metadata and resolve delayed allocations), preventing pipeline jitter.
   * **Execution Sequence:**
     1. `fchown` (UID/GID) — *Must execute before `chmod` and `xattrs`, as Linux clears `setuid`/`setgid` bits and `security.capability` xattrs upon ownership change.*
     2. `fchmod` (POSIX permission bits, preserving `S_ISUID`/`S_ISGID`/`S_ISVTX`).
     3. `fsetxattr` — Applies PAX-encoded extended attributes, including `security.selinux` contexts and `security.capability`.
     4. `futimens` — Restores original `mtime` and `atime`.
     5. `close(fd)`
2. **Directories (Deferred until stream EOF):**
   * Directories are created on demand during extraction with temporary permissive mode (`0755`) so restricted directory modes (e.g., `0555` or `0700`) do not block subsequent child file creation.
   * Full directory metadata (`PathBuf`, `uid`, `gid`, `mode`, `xattrs`, `mtime`, `atime`) is stored in a `Vec<DirMetadata>`.
   * At the very end of deployment (after worker pools drain and FAT symlinks resolve), Daetar iterates `DirMetadata` in **reverse order** (deepest subdirectories up to `--target`), applying `chown` → `chmod` → `setxattr` → `utimensat` so child writes never overwrite parent directory timestamps.

### 4.6 Performance & Extraction Statistics Engine (`stats.rs`)
When invoked with `--stats`, Daetar tracks high-resolution monotonic timestamps (`Instant`), byte counters, item counts, and pipeline wait states across the entire extraction lifecycle, formatting and printing a structured telemetry summary to `stderr` upon process completion.

#### Metrics Collected
1. **Lifecycle Phase Breakdown & Durations:**
   * **Mount & Block Discovery:** Time spent scanning `/proc/self/mountinfo`, parsing `/sys/block/<dev>/queue` attributes, and calculating the memory budget.
   * **Stream Extraction (Phase 1):** Wall-clock duration from first tar header ingestion to `stdin` EOF (encompasses stream parsing, path sanitization, small-file chunk checkout, and large-file double-buffered streaming).
   * **Worker Drain & Ring Flush (Phase 2):** Time spent draining in-flight `ParallelTaskChannel` and `RotaryTaskChannel` queues and reaping pending `io_uring` completion queues.
   * **Deferred FAT Symlink Copy (Phase 3):** Time spent resolving deferred symlink chains and copying file payloads onto FAT/ESP boot partitions.
   * **Deferred Directory Metadata (Phase 4):** Time spent traversing the directory metadata stack in reverse depth order to apply final `chown` → `chmod` → `setxattr` → `utimensat`.
   * **Total Elapsed Time:** Complete wall-clock runtime from process start to termination.
2. **I/O Volume & Throughput Metrics:**
   * Total bytes read from `stdin` and effective pipeline read throughput (MB/s).
   * Small files breakdown: count, total volume (MB), and percentage of total volume.
   * Large files breakdown: count, total volume (MB), streaming write rate, and percentage of total volume.
   * Item counts: total regular files, directories created, and symlinks resolved (including FAT copies).
3. **Bottleneck & Pipeline Stall Diagnostics:**
   * **Backpressure Stall Time:** Total cumulative time the main reader thread was blocked waiting for free buffer chunks from the slab pool or available slots in worker channels (indicates storage write / worker throughput bottleneck).
   * **Upstream Starvation Time:** Total cumulative time the main reader thread was blocked waiting for input bytes on `read` syscalls from `stdin`.

#### Reference Output Format (`stderr`, illustrative sample)
```text
=== Daetar Extraction Statistics ===
Target Root:            /mnt/target
Active Mounts:          2 (root: nvme0n1p2 [xfs, parallel], boot: nvme0n1p1 [vfat, parallel])
Memory Budget:          256.0 MB (Big Buffer: 8.0 MB, Chunk Pool: 16.0 MB [256 chunks])
Worker Threads:         8 Parallel, 0 Rotary

Phase Durations:
  Discovery & Setup:    1.24 ms
  Stream Ingestion:     4.82 s
  Worker Pool Drain:    112.45 ms
  Deferred FAT Copies:  18.30 ms
  Directory Metadata:   84.12 ms
  Total Elapsed:        5.04 s

Payload Breakdown:
  Small Files (< 8.0MB):   118420 files (1420.00 MB, 50.8%)
  Large Files (>= 8.0MB):  6 files (1376.00 MB, 591.3 MB/s, 49.2%)
  Directories:          14210 created
  Symlinks:             22410 created (12 resolved to FAT)
  Total Extracted:      2796.00 MB (554.8 MB/s effective)

Pipeline Diagnostics:
  Waiting for input:    1.21s (25.1% of stream time - upstream / pipe)
  Waiting for storage:  142.10ms (2.9% of stream time - backpressure)

Worker Concurrency & Distribution:
  Files per Worker:     min 14780, median 14800, max 14825 (imbalance: 1.00x)
  Write Backend:        5920 io_uring, 112500 POSIX (single-chunk files always use POSIX)
  Parent Dir Cache:     Reader: 89400 hits / 14215 misses; Workers: 94100 hits / 24320 misses

Ordering Synchronization:
  Ordering Barriers:    0 (0ns)

Operation & Syscall Counters (attempted):
  Files Created:        118426 (118426 direct O_CREAT|O_EXCL, 0 retried)
  Write Operations:     118426
  fchown Attempted:     180 (118246 skipped for root:root)
  fchmod Attempted:     210 (118216 skipped for standard modes)
  fsetxattr Attempted:  25
  futimens Attempted:   118426
  Hard Links Created:   4210
====================================
```

### 4.7 Archive Entry Handling & Jailed Root (`extractor/`, `rootfs.rs`)

**Reference behavior is GNU `tar -x`.** The `tar` crate is used only to parse the stream; where GNU tar and the crate disagree, GNU tar is followed.

| Entry | Behavior |
| :--- | :--- |
| Regular, `Continuous` (`7`) | Regular file (via the normal small/large-file paths, using `entry.size()`). |
| Unknown typeflag | Regular file plus a GNU-style warning (`unknown file type 'Z', extracted as normal file`). |
| GNU sparse (`S`) | Regular file of the real size; holes are expanded to zeros. Hole preservation is a known limitation. |
| FIFO, char/block device | `mknodat` through `RootDir::mknod`. Failure (typically `EPERM` without `CAP_MKNOD`) is a warning plus `special_nodes_failed` in stats; extraction continues. |
| `D` dumpdir | Directory; listing body ignored. |
| `V` volume label | Skipped. |
| PAX `x`, GNU `L`/`K` | Consumed by the `tar` iterator and applied to the next entry; never extracted as files. |
| PAX `x`/`g` records | `uid`, `gid`, `mtime` (nanoseconds) and xattrs override header fields: local record, then global, then header. See decisions below. |

#### Ordering Synchronization Barrier
When an archive entry replaces a previously extracted path with a different entry type (e.g. a regular file replaced by a directory, special node, or large file) while an earlier task for the same path is still queued on a background worker, Daetar automatically serializes extraction:
- **Detection via In-Flight Ring:** Each worker maintains a bounded ring buffer tracking the destination path hashes of its last `channel_depth + 1` queued tasks.
- **Selective Flush:** On encountering a directory, special node, or large file, Daetar checks the owning worker's ring buffer. If and only if an in-flight match is detected, an `ExtractTask::Sync` barrier is dispatched to that specific worker, waiting for it to finish pending tasks before the reader thread replaces the path.
- **Zero Overhead on Normal Streams:** For ordinary archives without replaced paths, zero barriers are issued (`Ordering Barriers: 0 (0ns)`). False positives (rare 64-bit hash collisions) only cost a single targeted flush.

**Decisions and rationale**

* **Not delegating special entries to `tar::Entry::unpack`.** Verified against tar 0.4.46: it has no `mknod` support and turns FIFO/device entries into empty regular files without an error. `unpack_in` also validates parents by host-side `canonicalize`, which rejects chroot-style absolute links and bypasses the jail. Unknown types follow the crate's (and POSIX's) "treat as regular file" rule through our own file path instead.
* **All filesystem access goes through `RootDir`.** A parent directory is resolved once (one `openat2`), its fd is cached per worker, and each file is created with a single `openat(fd, name, O_CREAT|O_EXCL|O_NOFOLLOW)`, so the jail adds no syscalls per file. Existing entries are replaced (`unlinkat`, recursive for directories, never following symlinks).
* **`openat2` is mandatory; there is no fallback.** A manual component-by-component resolver is exactly the code that hides TOCTOU bugs. `RootDir::open` panics with a "Linux 5.6+ required" message (also when a container seccomp profile blocks `openat2`).
* **Dangling in-root symlinks fail, they do not escape.** `escape -> /host/path` resolves to `<target>/host/path`; if that does not exist, entries below the link error out.
* **Header numeric fields follow GNU tar (`header.rs`).** Verified against GNU tar 1.35: an all-NUL/space `uid`/`gid`/`mode`/`mtime` is 0, garbage is an error. The `tar` crate rejects both, and the old `unwrap_or(0)` hid corruption. We read through the crate and treat a failure as 0 only when the raw field is blank. Garbage aborts with the entry and field named (GNU continues and exits 2; guessing a mode or owner would be a security risk). uid/gid are checked to fit 32 bits instead of being truncated with `as u32`.
* **PAX overlay follows GNU tar (`pax.rs`, `timestamp.rs`).** The `tar` crate applies only a local PAX `uid`/`gid`/`size`; it ignores PAX `mtime` (sub-second times are lost), xattrs and every global header. daetar reads the records itself: `uid`, `gid`, `mtime` (`Timestamp { sec, nsec }`, floored for negative values) and `SCHILY.xattr.*`/`LIBARCHIVE.xattr.*`; later global headers replace earlier values key by key; local beats global beats header. Malformed records are errors naming the entry. `uname`/`gname` are not resolved (numeric ids, like `--numeric-owner`, since the build host's passwd is meaningless on the target), and `atime` is set to `mtime`. `path`/`linkpath`/`size` stay with the `tar` crate.
* **Permission errors are decided per mount (`PermissionPolicy`).** `MountEntry::supports_ownership` is false for FAT-family, iso9660, udf and network filesystems (FAT `chown` fails with `EPERM` even for root; NFS may squash root). `EPERM` is tolerated when not root or on such mounts and is a hard error for root on every other mount; `ENOTSUP`/`EOPNOTSUPP` is always tolerated. The policy travels with each entry's metadata (`FileMetadata`/`DirMetadata`/`NodeMetadata`), so all metadata paths share one rule. Rejected alternative: tolerating `EPERM` unconditionally, which would let a root deployment silently produce wrong ownership on ext4/xfs.
* **Symlinks and special nodes carry their own metadata.** Ownership and mtime are applied to the entry itself via `chownat`/`utimensat(AT_SYMLINK_NOFOLLOW)` through the jailed parent fd, never to the link target; nodes also get their exact mode.
* **Directories are created `0755` and finalized at stream end** in reverse depth order; the process runs with `umask(0)`, so `mkdir` modes are exact.

### 4.8 Errors and Exit Codes

* **Exit `0` (Success):** All entries successfully extracted. Non-fatal warnings (e.g. unprivileged device node creation, unknown typeflags, skipped symlinks under `--fat-symlinks=warn`) do not alter the successful `0` exit code.
* **Exit `1` (Extraction Failure):** Aborts on fatal errors (tar-slip attempts, corrupt headers, unsupported filesystem features, target write failures, or dangling FAT symlink targets). The error is printed to `stderr` formatted as `daetar: <error>`. Any non-fatal warnings encountered prior to the failure are flushed to `stderr` immediately preceding the error message.
* **Exit `2` (CLI Usage Error):** Invalid command-line arguments, syntax errors, or invalid `--memory-limit` specifications (values below the 32 MiB floor or unparseable formats) emitted directly by the CLI argument parser (`clap`) or memory budget manager.
* **Warnings Format:** Emitted to `stderr` as `daetar: warning: <message>`.

---

## 5. Security & Resource Constraints

* **Tar Slip & Path Traversal Protection:** Archive paths are normalized lexically first; a path whose `..` components escape `--target` aborts extraction with a fatal security error. This is only a first line of defense (see 4.7): lexical checks cannot see symlinks created earlier in the same archive.
* **Symlink Jail Enforcement:** All access to the target tree goes through `RootDir` (`rootfs.rs`), which resolves every path with `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)`. `..` and absolute symlinks are clamped to `--target` exactly as in a `chroot`, so legitimate rootfs links (`/bin -> usr/bin`) work and escapes are impossible. This also covers `--fat-symlinks=copy`: link targets are opened through the jail, so an archive symlink to `/etc/shadow` cannot read host files.
* **Bounded & Adaptive Memory Usage:** Enforced via fixed-budget reusable buffer pools for small files and direct streaming for large files (`>= Big Buffer Threshold`), scaling automatically with host RAM (`auto`) or strictly honoring `--memory-limit`.
* **Cross-Architecture Portability:** Avoids x86-only assumptions; builds cleanly on `x86_64`, `aarch64`, `riscv64`, `s390x`, and `ppc64le` (using `io-uring` with `bindgen` support where needed and clean syscall fallbacks).

---

## 6. Recommended Rust Dependencies (`Cargo.toml`)

```toml
[dependencies]
clap = { version = "4.5", features = ["derive"] }
tar = "0.4"
crossbeam-channel = "0.5"
smallvec = { version = "1.13", features = ["union"] }
libc = "0.2"
rustix = { version = "1", features = ["fs", "process", "pipe"] }
io-uring = { version = "0.7", features = ["bindgen"] }
thiserror = "2.0"
```

*(Note: Deliberately excludes `tokio` and heavy async runtimes to keep binary size small, startup instantaneous, and scheduling deterministic across all supported architectures.)*

---

## 7. MVP Milestones & Benchmark Plan

### Implementation Phases
1. **Phase 1 — Core Pipeline, Memory Manager & Security:** CLI parser (`--target`, `--memory-limit`, `--stats`), `/proc/meminfo` memory budgeter, path sanitizer, sequential `tar` extraction, exact file/directory metadata ordering (`chown` → `chmod` → `xattr` → `utimens`), and telemetry/stats reporting.
2. **Phase 2 — Multi-Mount Profiler & FAT Symlinks:** `/proc/self/mountinfo` + `/sys/block` detection, longest-prefix mount routing, and `--fat-symlinks=copy|skip|warn|error` with post-extraction copy resolution.
3. **Phase 3 — Parallel Workers, `io_uring` & Fast-Path:** Memory-budgeted worker pool for small files (`< Big Buffer Threshold`) on high-IOPS mounts, `fallocate` + double-buffered streaming for large files (`>= Big Buffer Threshold`) with `io_uring` or background rotary writer threads, worker-offloaded metadata and `close()` handling, and standalone `io-uring` submission queue optimization.

### Verification & Benchmarking
* **Functional Suite:** Extract a real openSUSE MicroOS / SLES rootfs tarball onto a two-partition loop setup (`/` on Btrfs, `/boot` on `vfat`) with `--fat-symlinks=copy`; verify bootability, SELinux labels (`getfattr -d -m -`), capabilities (`getcap`), directory `mtime` fidelity, and Tar Slip rejection tests.
* **Performance & Memory Scaling Suite:** Measure wall-clock time, CPU utilization, and peak RSS (`/usr/bin/time -v`) against GNU `tar -xf` across a 4 GB+ OS image on both NVMe (`rotational=0`) and HDD (`rotational=1`), as well as under low-RAM (512 MB) and high-RAM (32 GB+) environments.
