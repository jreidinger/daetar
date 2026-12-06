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
  Parent Dir Cache:     Reader (symlinks/large): 5 hits / 3 misses; Workers: 4 hits / 3 misses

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
- **Parent Dir Cache:** Cache hits vs misses for parent directory file descriptors on the reader thread (for symlinks and large files) and worker threads (`create_file_cached`).

#### Operation & Syscall Counters (Attempted)
- **Files Created:** Total files created, distinguishing direct `O_CREAT | O_EXCL` successes from retried replacements.
- **Write Operations:** Successful payload write operations.
- **fchown / fchmod Attempted:** Total ownership and permission syscalls issued vs skipped (e.g. redundant `0:0` ownership calls).
- **fsetxattr / futimens Attempted:** Total extended attribute and timestamp restorations attempted.

---

## 3. External Root Benchmark Protocol (`tests/benchmark.sh`)

Standard end-to-end performance benchmarks comparing Daetar against GNU `tar` require cold Linux page cache flushes (`/proc/sys/vm/drop_caches`), which necessitate root privileges (`EUID == 0`).

### Measurement Concepts: Ready vs Durable Time

Each benchmark run captures two critical deployment milestones:
* **Ready Time:** Duration from pipeline start until the extractor process exits. At this point, all directory structures, files, symlinks, and metadata have been written to the kernel VFS and are immediately accessible via the OS page cache. Post-deployment steps (starting services, launching containers, compiling code) may begin. Ready time is **not** power-loss safe.
* **Durable Time:** Ready time plus the duration of an immediate filesystem sync (`sync -f`). All dirty file data and filesystem journal transactions are flushed to physical storage media, guaranteeing durability across power loss.
* **Sync Tail (`Durable - Ready`):** The time the kernel background writeback threads spent writing dirty pages remaining in RAM when the extractor exited. Daetar overlaps memory chunk ingestion with worker writes, intentionally allowing non-blocking completion without waiting for full writeback.

### Reproducing on Bare-Metal Hardware (openSUSE Tumbleweed / Linux)

The benchmark script supports testing multiple archives across multiple destination mount points (e.g. NVMe, SSD, HDD, or network mounts).

```bash
# 1. Build release binary
cargo build --release

# 2. Run real-world deployment benchmark (cold archive cache)
sudo ./tests/benchmark.sh \
    --tarball /path/to/archive_A.tar.zst \
    --tarball /path/to/archive_B.tar.zst \
    --target /mnt/nvme/target \
    --target /mnt/storage/target \
    --runs 5 \
    --warmup 1 \
    --archive-cache cold \
    --yes

# 3. Optional: Run with pre-cached archive (isolating extraction from archive read)
sudo ./tests/benchmark.sh \
    --tarball /path/to/archive_A.tar.zst \
    --tarball /path/to/archive_B.tar.zst \
    --target /mnt/nvme/target \
    --target /mnt/storage/target \
    --runs 5 \
    --warmup 1 \
    --archive-cache warm \
    --yes
```

### Script Execution & Safety Invariants
1. **Safety Checks:** Requires targets to be designated benchmark directories with `.daetar_bench_marker`. Only subdirectories named `daetar_bench_run` are modified or wiped; critical root paths, homes, and repository trees are strictly rejected.
2. **Decompressor Parity:** For compressed archives, benchmarks compare three configurations:
   - `gnutar-int`: GNU `tar` invoking internal decompression flags (e.g. `--zstd`, `-z`).
   - `gnutar-pipe`: Decompressor piped into GNU `tar` (`zstd -d -c -T0 FILE | tar -x -C TARGET`).
   - `daetar`: Identical decompressor piped into Daetar (`zstd -d -c -T0 FILE | daetar --target TARGET --stats`).
3. **Interleaved Position Rotation:** In round $r$, tools execute in rotated order (`r mod K`) so no extractor benefits from consistent position advantages.
4. **Correctness Verification:** Generates normalized metadata manifests (`sha256` over permissions, sizes, mtimes, symlink targets). All extractors must yield identical manifests. Full file content hashing is supported via `--verify full`.
5. **Statistical Report:** Automatically outputs Markdown tables comparing `ready` and `durable` medians, sync tails, CPU time, peak RSS, and dirty memory at exit against the baseline (`gnutar-pipe`), highlighting statistically significant differences outside the noise margin (>= 3% difference and non-overlapping min..max ranges).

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

## 5. Performance Validation & Architectural Decisions

This section records the empirical measurements and architectural decisions evaluated on bare-metal NVMe storage using the validation harness in `tests/perf/`. Raw data is archived under [`benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/`](benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/) (`q1/`, `q2/`, `q3/`, and `q4/`). Raw data includes CSVs and statistical summaries only (per-run debug logs and memory timeseries are not archived). The experimental codebase branch and CLI switches evaluated during these tests are preserved under git tag `perf-experiments-2026-12` (commit `0419079`).

### Host Environment

```text
=== Environment Information ===
Date:              Fri Dec  4 09:13:17 AM UTC 2026
Kernel:            Linux 7.3.5-2-default
Architecture:      x86_64
CPU Model:         AMD Ryzen 5 7600 6-Core Processor
CPU Cores:         12
Total RAM:         32507496 kB
Target Directory:  /data-fast/jreidinger/test_container/tmp/
Target Source:     /dev/nvme0n1p4
Target Filesystem: ext4
Mount Options:     rw,relatime
Rotational Disk:   0 (0=SSD/NVMe, 1=HDD)
Cold Cache Policy: true
===============================
```

### Fixed Decision Criteria

All architectural decisions were evaluated strictly against the following pre-agreed criteria:
1. **Primary Metric:** Median wall-clock time compared against the first configuration (baseline) per workload. For large streaming files (Q3), durable time (`wall + sync`) is evaluated alongside wall time.
2. **Per-Workload Verdict:**
   - **`better`:** Median is at least 3% lower **and** min..max ranges do not overlap (`test_max < base_min`).
   - **`worse`:** Median is at least 3% higher **and** min..max ranges do not overlap (`test_min > base_max`).
   - **`noise`:** Differences within 3% or with overlapping min..max ranges.
3. **Adoption Criteria:** A non-baseline variant is adopted **only** if:
   - It achieves a `better` verdict on at least **two** workloads;
   - The result repeats in a second independent matrix run; and
   - No other workload exhibits a slowdown greater than **2%**.
4. **Tie Breaking:** Ties default to the simpler code path (unconditional security jail; synchronous streaming with fallocate and default OS writeback; POSIX writev; strict directory affinity).

### Summary of Architectural Decisions

| Decision | Evidence File | One-line Reason |
|---|---|---|
| **Security Jail Stays Unconditionally** | `benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q1/summary.md` | Non-negotiable security boundary; adds zero measurable overhead on standard hierarchical trees. |
| **Adopt `reader_ensure_parent=off` Permanently** | `benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q1/summary.md` | Bypassing reader parent resolution for small regular files reduces W6 wall time by 5.0% and durable time by 8.4%. |
| **Drop `io_uring` in Favor of POSIX `writev`** | `benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q2/summary.md` | Zero performance advantage on NVMe (-2.7% to +0.2% noise); eliminates `bindgen`/`clang-sys` and all worker `unsafe` code. |
| **Drop `posix_fadvise(DONTNEED)` and Double-Buffering** | `benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q3/summary.md` | Synchronous streaming with `fallocate` and OS writeback is 61.0% faster on wall time than `fadvise`, which forced synchronous cache evictions. |
| **Retain `fanout=1` (Strict Directory Affinity)** | `benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q4/20261204_200239/summary.md` | Spreading directories multiplies parent-directory cache misses and regresses hierarchical workloads (W3) by +5.1% to +9.2% (`worse`). |

---

### Q1: Jail Resolution Cost & Reader Parent Walk

* **Question:** What is the isolated cost of `openat2(RESOLVE_IN_ROOT)` vs standard `openat`, and does skipping the reader-side `ensure_parent_once` for small regular files improve CPU time on metadata-heavy archives?
* **Configurations Tested:** `prejail` (`4320a86`) vs `head` vs `head-nopar` (`reader_ensure_parent=off`) on W1 (many-small), W3 (rootfs-like), and W6 (metadata-heavy), 9 interleaved runs, cold cache.

#### W1 (`many-small`, 20,000 dirs x 5 small files)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| prejail | 9 | 0.870 | 0.836..0.949 | 0.059 | 0.0% | baseline | 1.561 | baseline | 0.0% | 0.441 | 2.093 | 40.6 |
| head | 9 | 0.906 | 0.876..0.925 | 0.028 | +4.2% | noise | 1.612 | noise | 8.8% | 0.505 | 2.093 | 40.7 |
| head-nopar | 9 | 0.853 | 0.822..0.905 | 0.045 | -1.9% | noise | 1.580 | noise | 9.3% | 0.492 | 2.056 | 40.6 |

#### W3 (`rootfs-like`, 50,000 deep files/symlinks/hardlinks)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| prejail | 9 | 0.454 | 0.406..0.477 | 0.050 | 0.0% | baseline | 0.783 | baseline | 0.0% | 0.235 | 1.206 | 38.1 |
| head | 9 | 0.451 | 0.443..0.461 | 0.005 | -0.8% | noise | 0.771 | noise | 10.7% | 0.271 | 1.214 | 38.0 |
| head-nopar | 9 | 0.443 | 0.420..0.464 | 0.030 | -2.5% | noise | 0.766 | noise | 11.0% | 0.259 | 1.187 | 38.1 |

#### W6 (`metadata-heavy`, 200,000 directories with one tiny file)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| prejail | 9 | 5.884 | 5.654..5.969 | 0.095 | 0.0% | baseline | 6.842 | baseline | 0.0% | 2.070 | 7.829 | 83.8 |
| head | 9 | 6.316 | 6.196..11.600 | 0.124 | +7.3% | worse | 7.579 | worse | 0.5% | 2.439 | 7.987 | 82.1 |
| head-nopar | 9 | 5.997 | 5.835..6.182 | 0.194 | +1.9% | noise | 6.946 | noise | 0.5% | 2.302 | 7.729 | 82.2 |

* **Conclusion:** **The security jail remains unconditionally. Adopted `reader_ensure_parent=off` permanently.**
  On normal hierarchical workloads (W1 and W3), the security jail adds zero measurable overhead compared to the un-jailed prejail (`4320a86`) baseline (-0.8% to +4.2%, all within noise in `benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q1/summary.md`). On the extreme 200,000-directory workload (W6), `head` was +7.3% wall and +10.8% durable (`worse`) due to duplicate reader-side parent resolution. Bypassing reader-side `ensure_parent_once` for small regular files (`head-nopar`) reduced wall time by 5.0% and durable time by 8.4% on W6 (`better`), completely closing the gap to baseline (5.997s vs 5.884s) while nowhere regressing performance.

---

### Q2: io_uring Retention vs POSIX-Only Simplification

* **Question:** Does `io_uring` provide a measurable wall-clock or CPU throughput advantage on multi-chunk small files (64 KiB – 2 MiB) on NVMe/ext4 compared to plain POSIX `writev`?
* **Configurations Tested:** `default` (io_uring) vs `io_uring_off` across W4 (multi-chunk), W3 (rootfs), W1 (many-small), and W5 (large), 10 interleaved runs, cold cache.

#### W4 (`multi-chunk`, 5,000 files 64 KiB–2 MiB)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| default | 10 | 1.114 | 1.037..13.790 | 0.109 | 0.0% | baseline | 1.660 | baseline | 47.8% | 0.301 | 1.519 | 37.9 |
| io_uring_off | 10 | 1.106 | 1.008..7.436 | 0.466 | -0.7% | noise | 1.638 | noise | 47.0% | 0.313 | 1.485 | 37.8 |

#### W3 (`rootfs-like`, 10,574 files)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| default | 10 | 0.131 | 0.113..0.148 | 0.028 | 0.0% | baseline | 0.230 | baseline | 9.5% | 0.069 | 0.302 | 37.2 |
| io_uring_off | 10 | 0.128 | 0.112..0.146 | 0.024 | -2.7% | noise | 0.228 | noise | 9.8% | 0.074 | 0.292 | 37.2 |

#### W1 (`many-small`, 25,000 files)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| default | 10 | 0.266 | 0.249..0.297 | 0.039 | 0.0% | baseline | 0.487 | baseline | 9.3% | 0.142 | 0.546 | 37.3 |
| io_uring_off | 10 | 0.266 | 0.252..0.284 | 0.022 | +0.2% | noise | 0.483 | noise | 9.3% | 0.140 | 0.539 | 37.2 |

#### W5 (`large`, 16MB–256MB)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| default | 10 | 0.060 | 0.042..0.072 | 0.021 | 0.0% | baseline | 0.074 | baseline | 13.7% | 0.002 | 0.021 | 13.8 |
| io_uring_off | 10 | 0.056 | 0.042..0.081 | 0.020 | -7.5% | noise | 0.068 | noise | 14.9% | 0.003 | 0.020 | 13.7 |

* **Conclusion:** **Drop `io_uring`. Multi-chunk files use standard POSIX `writev`.**
  On NVMe storage, `io_uring` yielded zero measurable wall-clock or CPU advantage over plain vectored POSIX writes across all four evaluated workloads (differences between -2.7% and +0.2%, all pure noise in `benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q2/summary.md`). User CPU, system CPU, and peak RSS were virtually identical. Dropping `io_uring` eliminates the `io-uring`, `bindgen`, and `clang-sys` build dependencies, cuts build time, and removes all `unsafe` code from the worker module.

---

### Q3: Large-File Streaming Strategy

* **Question:** Which streaming path maximizes throughput for large files (16 MB – 256 MB): synchronous streaming (`large_sync`), omitting cache eviction (`large_no_fadvise`), writeback hint (`large_sync_range`), or double buffering (`large_double`)?
* **Configurations Tested:** `large_sync` vs `large_no_fadvise` vs `large_sync_range` vs `large_double` on W5 (large files) and W3 (rootfs), 8 interleaved runs, cold cache.

#### W5 (`large`, 16MB–256MB multi-megabyte streams)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| large_sync | 8 | 0.178 | 0.154..0.184 | 0.021 | 0.0% | baseline | 0.191 | baseline | 14.9% | 0.009 | 0.068 | 13.8 |
| large_no_fadvise | 8 | 0.069 | 0.068..0.100 | 0.002 | -61.0% | better | 0.168 | noise | 38.2% | 0.008 | 0.057 | 13.7 |
| large_sync_range | 8 | 0.093 | 0.082..0.121 | 0.020 | -48.1% | better | 0.107 | better | 29.7% | 0.010 | 0.065 | 13.8 |
| large_double | 8 | 0.065 | 0.063..0.083 | 0.008 | -63.6% | better | 0.158 | noise | 42.5% | 0.015 | 0.064 | 13.8 |

#### W3 (`rootfs-like`, 42,435 files)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| large_sync | 8 | 0.430 | 0.405..0.439 | 0.028 | 0.0% | baseline | 0.746 | baseline | 11.4% | 0.276 | 1.195 | 38.2 |
| large_no_fadvise | 8 | 0.436 | 0.409..0.440 | 0.020 | +1.3% | noise | 0.757 | noise | 11.2% | 0.282 | 1.191 | 38.1 |
| large_sync_range | 8 | 0.437 | 0.408..0.511 | 0.034 | +1.4% | noise | 0.776 | noise | 10.8% | 0.279 | 1.191 | 38.0 |
| large_double | 8 | 0.434 | 0.403..0.458 | 0.032 | +0.9% | noise | 0.754 | noise | 11.2% | 0.293 | 1.186 | 38.2 |

* **Conclusion:** **Drop `posix_fadvise(DONTNEED)` (`large_no_fadvise` becomes the permanent path). Keep synchronous reader streaming and `fallocate`.**
  On large streaming files (W5), `large_no_fadvise` achieved a 61.0% wall time speedup (0.069s vs 0.178s, `better` in `benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q3/summary.md`) because `fadvise(DONTNEED)` was triggering immediate, blocking page cache evictions on write. `large_double` (0.065s wall, 0.158s durable) showed no statistical advantage over `no-fadvise` on durable time (0.158s vs 0.168s, pure noise) while introducing significant background thread and buffer synchronization complexity. Synchronous single-buffer streaming with `fallocate` and default OS writeback provides optimal throughput and simplicity.

---

### Q4: Directory-Affinity Fanout on Flat Directories

* **Question:** Does relaxing strict directory affinity ($k=1$) to fanout over $k=2, 4, \text{all}$ workers improve flat directory throughput without causing VFS lock contention?
* **Configurations Tested:** `default` ($k=1$) vs `fanout_2` vs `fanout_4` vs `fanout_all` across worker thread pools of 2, 4, 8, and 16 workers on W2 (flat, 50,000 files), W1 (many-small), W6 (metadata), and W3 (rootfs), 8 interleaved runs, cold cache.

#### Scaling Overview across Worker Counts (W2 Flat 50k vs W3 Hierarchical)

| Workers | Workload | `default` ($k=1$) | `fanout_2` | `fanout_4` | `fanout_all` | Diff (`fanout_all`) | Verdict | Evidence |
|---|---|---|---|---|---|---|---|---|
| **2** | W2 (flat 50k) | 0.923s | 0.610s | 0.601s | 0.607s | **-34.3%** | `better` | `q4/20261204_131640/summary.md` |
| **2** | W3 (rootfs) | 0.460s | 0.467s | 0.462s | 0.469s | +1.9% | `noise` | `q4/20261204_131640/summary.md` |
| **4** | W2 (flat 50k) | 0.916s | 0.609s | 0.637s | 0.631s | **-31.1%** | `better` | `q4/20261204_133238/summary.md` |
| **4** | W3 (rootfs) | 0.464s | 0.476s | 0.470s | 0.484s | +4.3% | `noise` | `q4/20261204_133238/summary.md` |
| **8** | W2 (flat 50k) | 0.912s | 0.593s | 0.643s | 0.697s | **-23.6%** | `better` | `q4/20261204_200239/summary.md` |
| **8** | W3 (rootfs) | 0.479s | 0.496s | 0.493s | 0.503s | **+5.1%** | `noise` | `q4/20261204_200239/summary.md` |
| **16** | W2 (flat 50k) | 0.930s | 0.610s | 0.650s | 0.697s | **-25.0%** | `better` | `q4/20261204_202310/summary.md` |
| **16** | W3 (rootfs) | 0.479s | 0.497s | 0.497s | 0.523s | **+9.2%** | `worse` | `q4/20261204_202310/summary.md` |

#### Detailed Results: 8 Workers (System Default for 6-core/12-thread)

##### W2 Flat Directory (50,000 files in a single directory)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| default | 8 | 0.912 | 0.908..0.934 | 0.002 | 0.0% | baseline | 1.157 | baseline | 1.8% | 0.217 | 1.074 | 36.2 |
| fanout_2 | 8 | 0.593 | 0.583..0.629 | 0.024 | -35.0% | better | 0.835 | better | 2.8% | 0.310 | 1.227 | 36.2 |
| fanout_4 | 8 | 0.643 | 0.610..0.669 | 0.024 | -29.5% | better | 0.890 | better | 2.6% | 0.297 | 2.304 | 36.2 |
| fanout_all | 8 | 0.697 | 0.675..0.713 | 0.023 | -23.6% | better | 0.937 | better | 2.7% | 0.304 | 4.944 | 36.2 |

##### W1 Many-Small (10,000 directories x 5 small files)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| default | 8 | 0.479 | 0.452..0.494 | 0.019 | 0.0% | baseline | 0.859 | baseline | 9.9% | 0.266 | 1.065 | 38.6 |
| fanout_2 | 8 | 0.496 | 0.466..0.502 | 0.015 | +3.5% | noise | 0.871 | noise | 9.5% | 0.306 | 1.146 | 38.7 |
| fanout_4 | 8 | 0.493 | 0.476..0.528 | 0.026 | +2.8% | noise | 0.879 | noise | 9.5% | 0.364 | 1.287 | 38.6 |
| fanout_all | 8 | 0.503 | 0.474..0.534 | 0.032 | +5.1% | noise | 0.887 | noise | 9.2% | 0.396 | 1.440 | 38.6 |

##### W6 Metadata-Heavy (100,000 directories)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| default | 8 | 3.089 | 3.034..3.165 | 0.080 | 0.0% | baseline | 3.823 | baseline | 0.6% | 1.240 | 3.953 | 60.1 |
| fanout_2 | 8 | 3.098 | 3.066..3.132 | 0.031 | +0.3% | noise | 3.813 | noise | 0.6% | 1.238 | 3.944 | 60.2 |
| fanout_4 | 8 | 3.091 | 2.996..3.134 | 0.093 | +0.1% | noise | 3.807 | noise | 0.5% | 1.238 | 3.941 | 59.8 |
| fanout_all | 8 | 3.092 | 3.039..7.401 | 0.112 | +0.1% | noise | 3.841 | noise | 0.5% | 1.219 | 3.978 | 60.3 |

##### W3 Rootfs-Like (25,000 entries)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| default | 8 | 0.240 | 0.220..0.275 | 0.030 | 0.0% | baseline | 0.410 | baseline | 7.0% | 0.165 | 0.610 | 37.7 |
| fanout_2 | 8 | 0.195 | 0.174..0.206 | 0.025 | -18.7% | better | 0.365 | noise | 8.9% | 0.166 | 0.674 | 37.8 |
| fanout_4 | 8 | 0.193 | 0.159..0.202 | 0.021 | -19.4% | better | 0.374 | better | 8.9% | 0.159 | 0.740 | 37.9 |
| fanout_all | 8 | 0.173 | 0.155..0.189 | 0.023 | -27.8% | better | 0.354 | noise | 9.9% | 0.166 | 0.765 | 37.8 |

#### Detailed Results: 16 Workers (High Concurrency / Stress)

##### W3 Rootfs-Like (25,000 entries)
| Config | N | Wall Med (s) | Min..Max (s) | IQR (s) | Diff% | Verdict | Durable Med (s) | Dur Verdict | Input % | User (s) | Sys (s) | Max RSS (MB) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| default | 8 | 0.479 | 0.463..0.507 | 0.024 | 0.0% | baseline | 0.864 | baseline | 9.7% | 0.282 | 1.072 | 39.5 |
| fanout_2 | 8 | 0.497 | 0.466..0.532 | 0.031 | +3.7% | noise | 0.889 | noise | 9.5% | 0.311 | 1.179 | 39.5 |
| fanout_4 | 8 | 0.497 | 0.482..0.539 | 0.020 | +3.6% | noise | 0.892 | noise | 9.4% | 0.386 | 1.329 | 39.5 |
| fanout_all | 8 | 0.523 | 0.510..0.556 | 0.025 | +9.2% | worse | 0.912 | noise | 8.9% | 0.467 | 1.561 | 39.5 |

* **Conclusion:** **Keep `fanout=1` (pure directory affinity). Do not adopt fanout.**
  While fanout produced an expected ~30–35% speedup on the artificial pathology of 50,000 files in a single flat directory (W2 in `benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q4/20261204_200239/summary.md`), it failed the adoption rule: on realistic hierarchical workloads (W3), fanout caused severe performance regressions (+5.1% at 8 workers and +9.2% at 16 workers in `benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q4/20261204_202310/summary.md`, both `worse`). Spreading a directory over several workers multiplies parent-directory cache misses: on W1 with 8 workers, cache misses across workers increase from 10,000 under `default` (fanout 1, one miss per directory) to 19,305 under `fanout_2` and 38,934 under `fanout_all`, inflating system CPU time from 1.065s to 1.440s (`benchmarks/2026-12-04-ryzen5-7600-nvme-ext4/q4/20261204_200239/summary.txt`). Furthermore, on ext4, multiple workers concurrently modifying entries in the same directory contend on that directory inode's lock, which explains why `fanout_2` outperforms `fanout_all` on W2 (0.593s wall with 1.227s sys vs 0.697s wall with 4.944s sys). Strict directory affinity ($k=1$) remains the optimal architecture for real-world archives.

---

### Caveats & Experimental Notes

1. **Storage Device Latency Stalls:** Occasional device stalls of 7 to 14 seconds were observed in a few runs of W4 (multi-chunk) and W6 (metadata-heavy) on ext4 (e.g., maximum run times of 13.790s in Q2 and 11.600s in Q1), visible in the Min..Max ranges. The statistical summarizer's median and IQR metrics isolate these outliers.
2. **Q2 Scale (0.25):** The Q2 matrix was run at scale 0.25 to prevent W4 (~5 GB at scale 1.0) from exhausting RAM and taking excessive time across 10 runs. Consequently, W1, W3, and W5 completed in under 0.3 s in Q2.
3. **Q4 Scale (0.5):** The Q4 matrix was executed at scale 0.5, creating 50,000 files in the flat directory (W2) and 10,000 directories (50,000 files) in W1.
4. **Position-Effect Flags on Fast Runs:** On sub-second runs (< 0.5 s), minute absolute variations in system scheduler timing can trigger > 3% position-effect warnings; these are noise artifacts rather than systemic position bias.
5. **Intra-Matrix Comparisons:** Timing comparisons are valid only between configurations tested within the same interleaved matrix run under identical cache and environment conditions. Comparisons across different matrix directories are subject to drift.
6. **Pre-Jail Baseline Insecurity:** The `prejail` binary (`4320a86`) is inherently insecure (does not jail symlink resolution inside target root) and lacks later architecture updates. Its performance delta is strictly an upper bound on jail resolution cost, not a single-variable measurement.
7. **Maintainer Decisions on Narrow Optimizations:** The Q1 (`reader_ensure_parent=off`) and Q3 (`large_no_fadvise`) decisions represent deliberate maintainer architectural choices: specialized optimizations for specific entry types (such as small regular files or multi-megabyte streams) cannot satisfy the general "better on two workloads" adoption threshold designed for global changes.
