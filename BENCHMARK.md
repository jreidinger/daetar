# Daetar Benchmark & Telemetry Analysis

This document records empirical benchmarks, latency characteristics, and pipeline telemetry for Daetar across architectural iterations.

---

## 1. Directory-Heavy Synthetic Benchmark

### Benchmark Purpose
To evaluate directory traversal overhead, reader-thread lock contention, and the impact of entry-ordering barriers on archives with large directory counts (e.g. Linux package trees, `rpm2cpio` payloads, container root filesystems).

### Test Archive Specifications
- **Archive Structure:** 20,000 directories, each containing 5 small files (100,000 files total).
- **Archive Size:** 108 MB uncompressed `tar` stream.
- **Variants:**
  1. **Clean Archive (`synthetic_clean.tar`):** Strictly hierarchical layout without duplicate or replaced paths.
  2. **Replacement Archive (`synthetic_dir_heavy.tar`):** Contains path replacements at the end of the stream (a file replaced by a directory with children, and a directory replaced by a file).

### Comparative Results (3 Runs Each, Release Build)

| Configuration | Description | Clean 20k Dirs (Run 1 / 2 / 3) | Clean Mean | Replacement Archive Result |
|---|---|---|---|---|
| **Baseline (`320999b`)** | Safe `rustix`/`std` migration; no path replacement barrier | 24.79s / 24.92s / 25.09s | **24.93s** | **FAILED** (`ENOTDIR`: worker overwrote dir) |
| **Previous Round** | Unconditional barrier on every directory entry | 32.03s / 31.93s / 31.71s | **31.89s** *(+27.9%)* | **31.70s** *(20,000 barriers)* |
| **Current Round** | Per-worker selective in-flight ring buffer | 25.49s / 25.59s / 25.51s | **25.53s** *(+2.4%)* | **25.61s** *(1 barrier issued)* |

### Key Findings
1. **Barrier Regression Elimination:**
   - The previous round introduced an unconditional barrier on every directory entry (`ExtractSession::handle_dir`) to serialize workers before directory creation. On a 20,000-directory archive, this added **6.96 seconds of stall latency** (+27.9% wall-clock overhead).
   - The current round replaces the unconditional barrier with a per-worker bounded ring buffer tracking the last `channel_depth + 1` queued path hashes. In a clean archive, `is_in_flight()` returns `false` on all directory lookups, issuing **0 barriers** and reducing extraction time from 31.89s to **25.53s** (a **6.36-second / 20.0% speedup**).
2. **Correctness on Path Replacements:**
   - The baseline commit fails on archives where a directory replaces a file of the same name: the background worker executes the queued `SmallFile` task *after* the reader thread creates the directory, causing `open_in_root` to fail with `ENOTDIR` for subsequent child files.
   - The selective in-flight ring buffer detects when a directory or special node targets a path currently queued to its owner worker. It issues a targeted `ExtractTask::Sync` barrier to that specific worker only, guaranteeing strict FIFO per-directory ordering without stalling unrelated workers.

---

## 2. Telemetry and Pipeline Instrumentation (`--stats`)

Daetar's `--stats` flag provides detailed, real-time pipeline telemetry. All reported durations are wall-clock `Instant` measurements around blocking calls and phases, worker ring outcomes, and atomic counters (call counters count attempts).

### Sample Telemetry Output

Below is an authentic telemetry report captured from a release build (`daetar --target <dir> --stats`):

```text
=== Daetar Extraction Statistics ===
Target Root:            /tmp/real_smoke2_target
Active Mounts:          2 (/tmp: [virtiofs, Parallel], /: [virtiofs, Parallel])
Memory Budget:          1168.4 MB (Big Buffer: 16.0 MB, Chunk Pool: 32.0 MB [512 chunks])
Worker Threads:         2 Parallel, 0 Rotary

Phase Durations:
  Discovery & Setup:    537.798µs
  Stream Ingestion:     2.116263ms
  Worker Pool Drain:    7.090396ms
  Deferred FAT Copies:  360ns
  Directory Metadata:   156.929µs
  Total Elapsed:        10.075296ms

Payload Breakdown:
  Small Files (< 16.0MB):  7 files (0.01 MB, 100.0%)
  Large Files (>= 16.0MB): 0 files (0.00 MB, 0.0 MB/s, 0.0%)
  Directories:          1 created
  Symlinks:             1 created (0 resolved to FAT)
  Total Extracted:      0.01 MB (0.7 MB/s effective)

Pipeline Diagnostics:
  Waiting for input:    3.99µs (0.2% of stream time - upstream / pipe)
  Waiting for storage:  0ns (0.0% of stream time - backpressure)

Worker Concurrency & Distribution:
  Files per Worker:     min 1, median 6, max 6 (imbalance: 1.71x)
  Write Backend:        0 io_uring, 7 POSIX (single-chunk files always use POSIX)
  Parent Dir Cache:     Reader: 5 hits / 3 misses; Workers: 4 hits / 3 misses

Ordering Synchronization:
  Ordering Barriers:    1 (364.699µs)

Operation & Syscall Counters (attempted):
  Files Created:        7 (7 direct O_CREAT|O_EXCL, 0 retried)
  Write Operations:     7
  fchown Attempted:     7 (0 skipped for root:root)
  fchmod Attempted:     7 (0 skipped for standard modes)
  fsetxattr Attempted:  0
  futimens Attempted:   7
  Hard Links Created:   0
====================================
```

### Telemetry Field Breakdown

#### Phase Durations
- **Discovery & Setup:** Mount topology discovery via `/proc/mounts`, rotational device detection (`/sys/block`), and directory jail opening.
- **Stream Ingestion:** Total wall-clock time spent in Phase 1 (reading tar headers, checking out chunks, dispatching tasks).
- **Worker Pool Drain:** Phase 2 time spent awaiting worker completion after closing task channels.
- **Deferred FAT Copies:** Phase 3 time spent resolving deferred symlink chains and copying payloads to FAT partitions.
- **Directory Metadata:** Phase 4 time spent applying deferred directory metadata in reverse depth order.

#### Pipeline Diagnostics
- **Waiting for input:** Cumulative wall-clock time the main reader thread was blocked inside `read()` syscalls on `stdin` via `MeteredReader`. Measures upstream pipe / decompressor bottleneck.
- **Waiting for storage:** Cumulative wall-clock time the main reader thread was blocked waiting for free chunks in `ChunkPool::timed_checkout()` or available slots in worker channels via `target_tx.try_send()`. Measures downstream storage write backpressure.
- **Ordering Synchronization:** Displays the count (`ordering_syncs`) and duration (`ordering_sync_duration`) of ordering barriers issued when an archive entry replaces a currently in-flight path.

#### Worker Concurrency & Distribution
- **Files per Worker:** Min, median, and max file counts across worker threads, plus the imbalance ratio (`max / mean`).
- **Write Backend:** Exact breakdown of `io_uring` vs `POSIX` write paths. `Single` payload files and fallback writes are accounted strictly under POSIX; `io_uring` reflects only completed asynchronous kernel ring operations.
- **Parent Dir Cache:** Cache hits vs misses for parent directory file descriptors on both the reader thread (`ensure_parent_once`) and worker threads (`create_file_cached`).

#### Operation & Syscall Counters (Attempted)
- **Files Created:** Total files created, distinguishing direct `O_CREAT | O_EXCL` successes from retried replacements.
- **Write Operations:** Successful payload write operations.
- **fchown / fchmod Attempted:** Total ownership and permission syscalls issued vs skipped (e.g. redundant `0:0` ownership calls).
- **fsetxattr / futimens Attempted:** Total extended attribute and timestamp restorations attempted.

---

## 3. External Root Benchmark Protocol (`tests/benchmark.sh`)

Standard end-to-end performance benchmarks comparing Daetar against GNU `tar` require cold Linux page cache flushes (`/proc/sys/vm/drop_caches`), which necessitate root privileges (`EUID == 0`).

### Reproducing Outside Container (openSUSE Tumbleweed / Linux)

```bash
# 1. Build release binary
cargo build --release

# 2. Run benchmark script with sudo
sudo ./tests/benchmark.sh \
    --tarball ./tmp/tensorflow-22.05.tar.zst \
    --target /mnt/bench-target \
    --bin ./target/release/daetar
```

### Script Execution Flow
1. Drops Linux page caches via `sync; echo 3 > /proc/sys/vm/drop_caches`.
2. Measures GNU `tar` extraction under cold cache using `/usr/bin/time -v`.
3. Drops page caches again.
4. Measures Daetar extraction pipeline (`decompressor | daetar --target ... --stats`) under identical cold-cache conditions.
5. Prints comparison table of elapsed wall-clock time, CPU utilization, and peak resident set size (RSS).

---

## 4. Controlled A/B Benchmark & Overhead Analysis (7 Interleaved Runs)

To evaluate whether the selective in-flight ring buffer introduced any per-file overhead on clean archives, a controlled 7-run interleaved A/B benchmark was conducted comparing the baseline binary (`320999b`) against the current build on both RAM (`/dev/shm`, tmpfs) and the host container mount (`/tmp`, virtiofs) using the 20,000-directory clean archive (100,000 files, 108 MB).

Measurements were gathered using the Linux kernel's `getrusage(2)` (`RUSAGE_CHILDREN`) and high-resolution wall-clock timers.

### A/B Benchmark Results (7 Interleaved Runs Each)

#### RAM (`/dev/shm`, tmpfs — isolating pure execution CPU time)

| Metric | Baseline (`320999b`) | Current Build | Difference |
|---|---|---|---|
| **Wall Clock (min / median / max)** | 0.78s / 0.78s / 0.84s | 0.77s / 0.79s / 0.80s | -0.01s / +0.01s / -0.04s |
| **Wall Clock Mean** | **0.80s** | **0.79s** | **-0.01s (-1.2%)** |
| **User CPU Mean** | **0.41s** | **0.43s** | **+0.02s** |
| **System CPU Mean** | **1.11s** | **1.12s** | **+0.01s** |

#### Container Filesystem (`/tmp`, virtiofs — subject to host file cache drift)

| Metric | Baseline (`320999b`) | Current Build | Difference |
|---|---|---|---|
| **Wall Clock (min / median / max)** | 1.44s / 4.64s / 13.98s | 1.22s / 3.61s / 11.60s | -0.22s / -1.03s / -2.38s |
| **Wall Clock Mean** | **5.95s** | **4.79s** | **-1.16s** |
| **User CPU Mean** | **0.32s** | **0.27s** | **-0.05s** |
| **System CPU Mean** | **1.44s** | **1.22s** | **-0.22s** |

### Interpretation
1. **Measured CPU and Wall Times on tmpfs:** On RAM (`/dev/shm`), the wall time is the same within noise (0.80 s versus 0.79 s mean) and user CPU time is +0.02 s per 100,000 files (about 200 ns per file), consistent with the extra path hashing and ring-buffer tracking.
2. **Virtiofs Run-to-Run Variance:** On virtiofs, run times span a wide spread from 1.44 s to 13.98 s for baseline and 1.22 s to 11.60 s for the current build as host caches warm up; the runs are too noisy to draw comparative performance conclusions.
3. **Earlier Batch Comparison:** The earlier +2.4% figure came from sequential batches whose absolute times (~25 s) are not comparable with the interleaved runs (~5 s); the interleaved tmpfs result shows no wall-clock difference, but the earlier batch difference is not explained.

---

## 5. Performance Validation (to be filled with measurements)

This section reserves structured results tables and decision criteria for the maintainer's bare-metal evaluation across real NVMe/XFS and rotational storage devices using the test harness in `tests/perf/`.

### Fixed Decision Rules

All architectural decisions are evaluated strictly against the following pre-agreed criteria:
1. **Primary Metric:** Median wall-clock time compared against the first configuration (baseline) per workload. For large streaming files (Q3), durable time (`wall + sync`) is evaluated alongside wall time.
2. **Per-Workload Verdict:**
   - **`better`:** Median is at least 3% lower **and** min..max ranges do not overlap (`test_max < base_min`).
   - **`worse`:** Median is at least 3% higher **and** min..max ranges do not overlap (`test_min > base_max`).
   - **`noise`:** Differences within 3% or with overlapping min..max ranges.
3. **Adoption Criteria:** A non-baseline variant is adopted **only** if:
   - It achieves a `better` verdict on at least **two** workloads;
   - The result repeats in a second independent matrix run; and
   - No other workload exhibits a slowdown greater than **2%**.
4. **Tie Breaking (Ties go to simpler code):**
   - **Q1:** The security jail remains unconditionally; `reader_ensure_parent=off` is adopted only if `better`.
   - **Q2:** Drop `io_uring` (simplifying build and removing `unsafe`) unless `default` is `better`.
   - **Q3:** Retain `sync` streaming; drop `fadvise` only if `no-fadvise` is not worse.
   - **Q4:** Retain `fanout=1` (strict directory affinity) unless a fanout variant satisfies adoption.

### Host Environment Information Template

```text
=== Environment Information ===
Date:             YYYY-MM-DD
Host OS:          Linux (openSUSE Tumbleweed)
Kernel:           Linux 6.x
Architecture:     x86_64
CPU Model:        AMD EPYC / Intel Xeon / Core i7
CPU Cores:        N cores (M threads)
Total RAM:        X GB
Target Filesystem: XFS on NVMe (e.g. nvme0n1p2)
Daetar Commit:    <git-rev>
===============================
```

### Q1: Jail Resolution Cost & Reader Parent Walk

* **Question:** What is the isolated cost of `openat2(RESOLVE_IN_ROOT)` vs standard `openat`, and does skipping the reader-side `ensure_parent_once` for small files improve CPU time on metadata-heavy archives?
* **Configurations Tested:** `prejail` vs `head` vs `head-nopar` (`reader_ensure_parent=off`) on W1, W3, and W6 (7 interleaved runs, cold cache).

| Config | N | Wall Median (s) | Min..Max (s) | IQR (s) | Diff vs Base | Verdict | User (s) | Sys (s) | Sync (s) | Imbalance | io_uring / POSIX |
|---|---|---|---|---|---|---|---|---|---|---|---|
| `prejail` (W1) | 7 | *pending* | *pending* | *pending* | 0.0% | baseline | *pending* | *pending* | *pending* | *pending* | *pending* |
| `head` (W1) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |
| `head-nopar` (W1) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |
| `prejail` (W6) | 7 | *pending* | *pending* | *pending* | 0.0% | baseline | *pending* | *pending* | *pending* | *pending* | *pending* |
| `head` (W6) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |
| `head-nopar` (W6) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |

### Q2: io_uring Retention vs POSIX-Only Simplification

* **Question:** Does `io_uring` provide a measurable wall-clock or CPU throughput advantage on multi-chunk small files (64 KiB – 2 MiB) on NVMe/XFS compared to plain POSIX writes?
* **Configurations Tested:** `default` vs `io_uring_off` (on W4 multi-chunk workload, 7 interleaved runs, cold cache).

| Config | N | Wall Median (s) | Min..Max (s) | IQR (s) | Diff vs Base | Verdict | User (s) | Sys (s) | Sync (s) | Imbalance | io_uring / POSIX |
|---|---|---|---|---|---|---|---|---|---|---|---|
| `default` (W4) | 7 | *pending* | *pending* | *pending* | 0.0% | baseline | *pending* | *pending* | *pending* | *pending* | *pending* |
| `io_uring_off` (W4) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |

### Q3: Large-File Streaming Strategy

* **Question:** Which streaming path maximizes throughput for large multi-megabyte files (16 MB – 256 MB): synchronous streaming (`sync`), omitting cache eviction (`no-fadvise`), writeback hint (`sync-range`), or double-buffered streaming (`double`)?
* **Configurations Tested:** `large_sync` vs `large_no_fadvise` vs `large_sync_range` vs `large_double` (on W5 large files, 7 interleaved runs, cold cache).

| Config | N | Wall Median (s) | Min..Max (s) | IQR (s) | Diff vs Base | Verdict | User (s) | Sys (s) | Sync (s) | Imbalance | io_uring / POSIX |
|---|---|---|---|---|---|---|---|---|---|---|---|
| `large_sync` (W5) | 7 | *pending* | *pending* | *pending* | 0.0% | baseline | *pending* | *pending* | *pending* | *pending* | *pending* |
| `large_no_fadvise` (W5) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |
| `large_sync_range` (W5) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |
| `large_double` (W5) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |

### Q4: Directory-Affinity Fanout on Flat Directories

* **Question:** Does relaxing strict directory affinity ($k=1$) to fanout over $k=2$, $k=4$, or $k=\text{all}$ workers resolve worker load imbalance on flat directories with tens of thousands of files without causing VFS lock contention?
* **Configurations Tested:** `default` ($k=1$) vs `fanout_2` ($k=2$) vs `fanout_4` ($k=4$) vs `fanout_all` ($k=\text{all}$) (on W2 flat directory workload, 7 interleaved runs, cold cache).

| Config | N | Wall Median (s) | Min..Max (s) | IQR (s) | Diff vs Base | Verdict | User (s) | Sys (s) | Sync (s) | Imbalance | io_uring / POSIX |
|---|---|---|---|---|---|---|---|---|---|---|---|
| `default` ($k=1$, W2) | 7 | *pending* | *pending* | *pending* | 0.0% | baseline | *pending* | *pending* | *pending* | *pending* | *pending* |
| `fanout_2` ($k=2$, W2) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |
| `fanout_4` ($k=4$, W2) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |
| `fanout_all` ($k=N$, W2) | 7 | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* | *pending* |

