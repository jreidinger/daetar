# Daetar

**D**isk-**A**ware **E**xtractor of **tar** — A high-throughput streaming archive extractor written in Rust, optimized for Linux operating system deployments and container image extraction.

Daetar sits at the end of a decompression pipeline (e.g., `zstd -d -T0 | daetar --target /mnt/target` or `podman export | daetar`), dynamically adapting its worker concurrency, buffer pools, and syscall execution to the underlying storage hardware and filesystems.

---

## Key Features

* **Multi-Mount Topology & Longest-Prefix Routing:**
  Automatically inspects `/proc/self/mountinfo` and `/sys/block/<dev>/queue/` attributes to determine filesystem capabilities and storage types across all target mountpoints. Archive entry paths are routed via longest-prefix lookup:
  * **Parallel Profile (NVMe, SSD, RAID 0):** Dispatches small files across a multi-threaded worker pool (`clamp(num_cpus / 2, 2, 16)`) with directory-affinity routing and vectored POSIX writes.
  * **Sequential Profile (Rotary HDD, NFS):** Throttles write concurrency to keep disk writes contiguous, preventing mechanical drive actuator seek thrashing.
* **Pre-allocated 64 KiB Slab Buffer Pool:**
  Buffers in-flight small-file payloads into pre-allocated 64 KiB slabs capped at ~$2\times$ Big Buffer capacity. When worker queues reach capacity, the stream reader naturally blocks on `stdin`, exerting self-regulating upstream backpressure on decompressors without memory blowup.
* **Optimistic Atomic File Creation (`O_CREAT | O_EXCL`):**
  Files are opened directly with their intended POSIX mode bits and `O_EXCL`, completely eliminating kernel `do_truncate` / extent unmapping overhead on clean deployment targets.
* **FAT Symlink Resolution (`--fat-symlinks`):**
  Supports BLS boot partitions formatted as FAT32 (which lack POSIX symlink support). With `--fat-symlinks=copy`, symlinks targeting FAT mounts are deferred until all regular files are extracted, then resolved and copied as regular files with full permission preservation and symlink jail verification.
* **Deferred Hardlink Resolution:**
  Hard links are deferred during stream ingestion and resolved atomically after worker pools drain, eliminating race conditions where hard link targets are still in-flight in worker queues.
* **Strict Linux Metadata Ordering & Directory `mtime` Preservation:**
  * **Files:** Enforces exact kernel syscall ordering: `fchown` $\to$ `fchmod` $\to$ `fsetxattr` $\to$ `futimens` $\to$ `close`. Redundant `fchown` (for `root:root`) and `fchmod` (for standard modes) are safely bypassed when running as root with cleared umask.
  * **Directories:** Creates directories eagerly with permissive permissions (`0755`), deferring metadata application to stream EOF in **reverse depth order** (deepest subdirectories up to root), guaranteeing child writes never overwrite parent directory timestamps.
* **Security & Tar Slip Protection:**
  Archive paths are normalized lexically (a `..` escaping the target is a fatal error), and every filesystem access is then resolved *inside* `--target` with `openat2(RESOLVE_IN_ROOT)`, like a `chroot`. Archive symlinks such as `/bin -> usr/bin` or absolute links work, but can never lead outside the target; a symlink that dangles inside the root makes entries below it fail instead of being written somewhere else. This requires **Linux 5.6+**: without `openat2` daetar aborts at startup with an explanatory message, because a hand-written fallback would be a TOCTOU risk. On real bare-metal hardware, the directory jail introduces no measurable overhead on standard directory trees (as parent directories are cached once per worker and files are created with direct `openat`). Furthermore, the stream reader bypasses parent directory resolution for small regular files, resolving parents only for symlinks and large streaming files.
* **Synchronous Large-File Streaming:**
  Large multi-megabyte files bypass worker chunk queues to stream directly from `stdin` into the target file, pre-allocating contiguous extents with `fallocate` where supported and offloading final metadata application and `close()` to worker 0.
* **Telemetry & Bottleneck Diagnostics (`--stats`):**
  Provides high-resolution phase timers, payload throughput breakdowns (small vs. large files), pipeline stall diagnostics (storage backpressure vs. upstream decompressor starvation), and atomic operation/syscall counters.

---

## Command-Line Arguments

| Flag | Values / Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `-t, --target <PATH>` | Directory path | *Required* | Root directory of the mounted target filesystem hierarchy. |
| `--fat-symlinks <POLICY>` | `copy`, `skip`, `warn`, `error` | `error` | Behavior when encountering symlinks on filesystems without symlink support (e.g., FAT `/boot`). |
| `--memory-limit <SIZE\|auto>` | `auto` or size (e.g., `128M`, `2G`) | `auto` | Memory budget for buffer pools and queues. `auto` scales dynamically based on host RAM. |
| `-w, --workers <N>` | Integer (>= 1) | Auto (CPU/Storage) | Override automatic worker thread pool sizing (excludes main reader thread). Configures parallel NVMe/SSD workers; rotary workers clamp to `clamp(N / 2, 2, 4)`. |
| `--io-profile <MODE>` | `auto`, `parallel`, `sequential` | `auto` | Override hardware-detected I/O profile. |
| `--stats` | Flag (boolean) | `false` | Print detailed phase timings, throughput, and bottleneck diagnostics to `stderr` upon completion. |

---

## Archive Entry Handling

Reference behavior is **GNU `tar -x`**. Where GNU tar and the Rust `tar` crate differ, GNU tar wins; the `tar` crate is only used to parse the stream.

| Entry | Behavior | Why |
| :--- | :--- | :--- |
| Regular, `Continuous` (`7`) | Regular file | All references agree. |
| Unknown typeflag | Regular file, with a warning | POSIX/GNU tar behavior. |
| GNU sparse (`S`) | Regular file of the real size; holes are written as zeros (the result is not sparse) | Simple and correct; a known limitation. |
| FIFO | Created with `mknod` | The `tar` crate would silently create an empty regular file. |
| Character/block device | Created with `mknod`. If that fails (e.g. no `CAP_MKNOD`) a warning is printed, the node is counted in `--stats`, and extraction **continues** | Same as GNU tar; unprivileged runs must not abort. |
| `D` (GNU dumpdir) | Directory; the dump listing is ignored | GNU tar. The `tar` crate would create a file. |
| `V` (volume label) | Ignored, no file | GNU tar. The `tar` crate would create an empty file. |
| PAX `x`, GNU `L`/`K` | Applied to the following entry | All references agree. |
| PAX `x` / global `g` records | `uid`, `gid`, `mtime` (nanosecond precision) and `SCHILY.xattr.*`/`LIBARCHIVE.xattr.*` override the header fields. Precedence is local record, then global, then header (GNU tar). Other keys are ignored | The `tar` crate ignores global headers and sub-second `mtime`. Names (`uname`/`gname`) are not looked up: ids stay numeric, like `tar --numeric-owner`. Access time is set to the modification time. |

An existing file, symlink or directory at an entry's path is replaced (directories recursively, never following symlinks).

**Header numbers** (`uid`, `gid`, `mode`, `mtime`): a blank field is read as 0, as GNU tar does; a malformed one is an error naming the entry and field (GNU tar prints the same complaint but continues and exits with status 2; daetar stops rather than guess a uid or mode). A uid/gid above 32 bits is an error, never truncated.

**Permission errors** (`EPERM` from `chown`/`chmod`/`utimens`/xattrs) depend on the mount an entry lands on: they are ignored when running unprivileged or on mounts that cannot store POSIX ownership (FAT, exFAT, iso9660, udf, network filesystems), and are **fatal when running as root on a filesystem that supports ownership**, where they signal a real problem. `ENOTSUP` (attribute not storable) is always ignored.

---

## Usage Examples

### Standard OS Image Deployment Pipeline
```bash
# Decompress and deploy a rootfs image onto a mounted target hierarchy
zstd -d -c -T0 sles-rootfs.tar.zst | daetar --target /mnt/target --stats

# Multi-partition deployment with FAT32 ESP (/boot) and Btrfs (/)
zstd -d -c -T0 microos.tar.zst | daetar --target /mnt/target --fat-symlinks copy --stats
```

### Container Extraction
```bash
# Extract directly from Podman export
podman export my-container | daetar --target /var/lib/containers/chroot --stats
```

### Command-Line Options
* `--target <PATH>`: Destination directory where the tar archive will be extracted (required).
* `--memory-limit <SIZE>`: Memory ceiling (e.g. `128M`, `1G`, or `auto`). Minimum allowed limit is 32 MiB. Explicit values below 32 MiB or invalid formats produce a CLI usage error (exit code 2); `auto` clamps to the 32 MiB floor.
* `--fat-symlinks <MODE>`: FAT32 symlink emulation policy (`copy`, `warn`, `skip`, or `error`).
* `--workers <N>`: Explicit override of worker thread pool size.
* `--io-profile <MODE>`: Storage I/O concurrency profile (`auto`, `parallel`, or `sequential`).
* `--stats`: Print detailed extraction performance telemetry to `stderr` upon completion.

### Example Telemetry Output (`--stats`, illustrative sample)
```text
=== Daetar Extraction Statistics ===
Target Root:            /mnt/target
Active Mounts:          2 (/boot: [vfat, Parallel], /: [btrfs, Parallel])
Memory Budget:          2048.0 MB (Big Buffer: 16.0 MB, Chunk Pool: 32.0 MB [512 chunks])
Worker Threads:         6 Parallel, 0 Rotary

Phase Durations:
  Discovery & Setup:    232.135µs
  Stream Ingestion:     3.843318356s
  Worker Pool Drain:    1.587938ms
  Deferred FAT Copies:  410ns
  Directory Metadata:   111.545771ms
  Total Elapsed:        4.013495265s

Payload Breakdown:
  Small Files (< 16.0MB):  64972 files (2665.17 MB, 66.1%)
  Large Files (>= 16.0MB): 25 files (1366.16 MB, 1041.0 MB/s, 33.9%)
  Directories:          16049 created
  Symlinks:             24488 created (0 resolved to FAT)
  Total Extracted:      4031.33 MB (1004.4 MB/s effective)

Pipeline Diagnostics:
  Waiting for input:    350.21ms (9.1% of stream time - upstream / pipe)
  Waiting for storage:  12.45ms (0.3% of stream time - backpressure)

Worker Concurrency & Distribution:
  Files per Worker:     min 10750, median 10830, max 10920 (imbalance: 1.01x)
  Parent Dir Cache:     Reader (symlinks/large): 48920 hits / 16052 misses; Workers: 52100 hits / 12872 misses

Ordering Synchronization:
  Ordering Barriers:    0 (0ns)

Operation & Syscall Counters (attempted):
  Files Created:        64997 (64997 direct O_CREAT|O_EXCL, 0 retried)
  Write Operations:     64997
  fchown Attempted:     81 (64916 skipped for root:root)
  fchmod Attempted:     89 (64908 skipped for standard modes)
  fsetxattr Attempted:  5
  futimens Attempted:   64997
  Hard Links Created:   7437
====================================
```

### Ordering Synchronization
When an archive entry replaces a previously extracted path with a different entry type (e.g. a regular file replaced by a directory, special node, or large file) while the earlier task is still in flight on a background worker, Daetar automatically issues an ordering synchronization barrier (`ExtractTask::Sync`) to the specific worker responsible for that directory. This guarantees strict archive sequence ordering. For ordinary archives without replaced paths, zero barriers are issued (`Ordering Barriers: 0 (0ns)`).

---

## Performance Characteristics

* **High-Throughput NVMe Scaling:**
  On NVMe SSDs, Daetar's multi-threaded pipeline and pre-allocated slab architecture consistently saturate high-speed decompressors, exceeding **1.0 GB/s effective extraction throughput** and outperforming standard single-threaded GNU `tar`.
* **Rotary Storage Adaptation:**
  On mechanical hard drives, Daetar throttles concurrent file writers to preserve contiguous physical cylinder allocations and minimize actuator seek thrashing.
* **Syscall Elimination:**
  By leveraging `O_CREAT | O_EXCL` and runtime root privilege detection, Daetar skips redundant `fchown(0, 0)` and `fchmod` syscalls for standard files, eliminating over 100,000 syscalls on typical OS rootfs deployments.

---

## Building and Testing

### Prerequisites
* Rust 1.75+ (Edition 2021)
* Linux 5.6+ (`openat2` is required for the symlink jail)

### Compile Release Binary
```bash
cargo build --release
# Binary produced at: ./target/release/daetar
```

### Run Tests
```bash
cargo test
```

### Benchmarking Suite
A standalone benchmark script is provided under `tests/benchmark.sh` to measure end-to-end deployment time and peak RSS against GNU `tar`:

```bash
# Compare deployment against GNU tar with cold cache drops
sudo ./tests/benchmark.sh --tarball /path/to/image.tar.zst --target /mnt/target

# Run Daetar benchmark only
sudo ./tests/benchmark.sh --daetar-only --tarball /path/to/image.tar.zst --target /mnt/target
```

### Profiling and Flamegraphs
A dedicated profiling profile is configured in `Cargo.toml` that preserves full `opt-level = 3` optimizations while retaining DWARF symbols:

```bash
# Build profiling binary
cargo build --profile profiling

# Generate interactive SVG heatmap with cargo-flamegraph
zstd -d -c -T0 /path/to/image.tar.zst | \
  sudo flamegraph -o heatmap.svg -- ./target/profiling/daetar --target /mnt/target --stats
```

---

## Errors and Exit Codes

* **Exit `0` (Success):** Archive extracted successfully. Non-fatal warnings (unprivileged device node creation, unknown typeflags, skipped symlinks under `--fat-symlinks=warn`) do not affect exit status `0`.
* **Exit `1` (Extraction Failure):** Extraction failed due to an error (tar-slip attempt, corrupted archive header, I/O error, or dangling FAT symlink target). Formatted as `daetar: <error>` on `stderr`. Any warnings collected prior to the failure are printed first.
* **Exit `2` (CLI Usage Error):** Invalid command-line options reported by the argument parser.
* **Warnings:** Formatted as `daetar: warning: <message>` and written to `stderr`.

---

## Known Limitations

* **Single-Worker Directory Affinity:** All entries within a single directory are assigned to the same worker thread (`parent_hash % num_workers`) to eliminate parent-directory lock contention (`i_rwsem`) and maximize parent-directory descriptor cache hits. A directory containing tens of thousands of files is therefore written serially by a single worker. In benchmarks, an artificial flat directory of 50,000 files (W2) took ~0.91 s with strict affinity versus ~0.60 s when spread over two workers (`benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q4`, 8 workers). For typical hierarchical OS images, the effect is estimated at a few percent or less, so this trade-off is accepted to avoid lock contention regressions on realistic directory trees. A hot-directory spillover (spreading entries only after a directory file count exceeds a threshold) is a possible future enhancement.

---

## License

GPL-2.0-or-later. See [LICENSE](LICENSE) for details.
