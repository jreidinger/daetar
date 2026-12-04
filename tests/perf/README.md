# Daetar Performance Validation Suite

This directory contains the test harness, workload generators, runner, and statistical summarizer for empirically answering Daetar's four architectural performance questions on bare-metal hardware.

---

## 1. Experimental Methodology & Bias Mitigations

### 1.1 Position Rotation
In sequential benchmark loops, run order introduces systematic position bias: the previous run's directory teardown and filesystem writeback linger into the next run. To eliminate order bias, `run_matrix.sh` rotates configuration order each round (round $r$ starts at index $(r-1) \bmod n$). When `--runs` is a multiple of the configuration count, every configuration appears in every position equally often.

### 1.2 Inter-Run Settle & Writeback Stabilization
Before each run, the runner syncs and polls `/proc/meminfo` until kernel `Dirty` and `Writeback` page counts both fall below 4 MiB (with a 120-second timeout), followed by an additional `--settle-sec` stabilization sleep (default 2s). Settle occurs **before** dropping caches, preventing deletion writeback from bleeding into the next measurement.

### 1.3 Input-Bound Run Detection & Verdict Suppression
If the archive source is slow, extraction becomes bottlenecked on upstream decompression or pipe reads (`Waiting for input` $\ge 50\%$ of wall time). In input-bound runs, worker write backends are starved and cannot demonstrate true efficiency.
- **Pre-flight Check:** Measures sequential archive read throughput; warns loudly if $< 1500$ MB/s.
- **Verdict Suppression:** `summarize.py` computes `Input %` (median of `input_wait_ms / (wall_sec * 1000)`). If either the test or baseline configuration has `Input %` $\ge 50\%$, the verdict is suppressed (`input-bound (no verdict)`) and excluded from cross-workload adoption counts.

### 1.4 Target Directory Safety Guard
`run_matrix.sh` never deletes the directory passed to `--target-root`. It executes inside a dedicated sub-directory `"$TARGET_ROOT/daetar_perf_run"`, maintaining a safety marker `.daetar_perf`. If the marker is missing, cleanup aborts immediately.

---

## 2. Resource Estimates & Data Directory

- **Data Directory:** Store workloads and results on tmpfs using `--perf-dir /dev/shm/perf` (default: `./tmp/perf`, git-ignored). Nothing is written inside `tests/perf/`.
- **Tmpfs Storage:** Dropping page caches (`--cold`) does not evict tmpfs, allowing archives to be read at RAM speeds (> 10 GB/s) while keeping cold cache extraction valid on target block devices.

### Workload Size & Disk Estimates

| Workload | Focus / Description | Tar Size (Est.) | Extracted Size (Est.) | Item Count |
|---|---|---|---|---|
| **W1** (`many-small`) | 20,000 dirs $\times$ 5 small files (1–16 KiB) | ~980 MB | ~880 MB | ~120,000 |
| **W2** (`flat-dir`) | 100,000 files in a single flat directory | ~275 MB | ~195 MB | ~101,000 |
| **W3** (`rootfs-like`) | Depth 8, log-normal sizes, 10% symlinks, 5% hard links | ~350 MB | ~310 MB | ~60,000 |
| **W4** (`multi-chunk`) | 20,000 files between 64 KiB and 2 MiB (scale 1.0 = ~20 GB, **scale 0.25 = ~5 GB**) | ~5 GB (@0.25) | ~5 GB (@0.25) | ~10,000 |
| **W5** (`large`) | Multi-megabyte files (16 MB, 64 MB, 256 MB) | ~340 MB | ~336 MB | ~3,000 |
| **W6** (`metadata-heavy`) | 200,000 directories with one tiny file each | ~300 MB | ~2 MB | ~400,000 |
| **W7** (`real`) | Production Linux rootfs (e.g. openSUSE Tumbleweed container) | *user provided* | *user provided* | *variable* |

---

## 3. Building the Binaries

### Current HEAD
```bash
cargo build --release
```

### Pre-Jail Baseline Binary (`4320a86`)
To evaluate the upper bound of the security jail's overhead:
```bash
git worktree add ./tmp/daetar-prejail 4320a86
(cd ./tmp/daetar-prejail && cargo build --release)
# Binary available at: ./tmp/daetar-prejail/target/release/daetar
```
*Note: Commit `4320a86` is **insecure** (follows symlinks out of the root), has a different CLI without `--experiment`, and lacks later bug fixes. A performance delta between `prejail` and `head` is an upper bound on jail cost, not an isolated single-variable measurement.*

---

## 4. Fixed Decision Rules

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

---

## 5. Exact Recommended Reproduction Commands

*Execute on bare-metal hardware (e.g. openSUSE Tumbleweed with NVMe/XFS).*
*Store workloads on tmpfs (`--perf-dir /dev/shm/perf`) to guarantee memory-speed input streaming (> 10 GB/s).*

### Q1: Jail Resolution Cost & Reader Parent Walk
```bash
# 1. Microbenchmark comparing openat, openat2, and cached dir fd:
cargo run --release --example jail_bench -- 200000 /dev/shm

# 2. Macro benchmark on W1, W3, and W6 (3 configs -> 9 runs + 1 warmup):
sudo ./tests/perf/run_matrix.sh \
    --config prejail=./tmp/daetar-prejail/target/release/daetar \
    --config head=./target/release/daetar \
    --config head-nopar=./target/release/daetar:reader_ensure_parent=off \
    --workloads "W1 W3 W6" \
    --runs 9 \
    --warmup 1 \
    --cold \
    --perf-dir /dev/shm/perf \
    --target-root /mnt/target
```

### Q2: io_uring Retention vs POSIX Simplification
```bash
# 2 configs -> 10 runs + 1 warmup. Scale 0.25 for W4 (~5 GB fits in RAM):
sudo ./tests/perf/run_matrix.sh \
    --config default=./target/release/daetar \
    --config io_uring_off=./target/release/daetar:io_uring=off \
    --workloads "W4 W3 W1 W5" \
    --scale 0.25 \
    --runs 10 \
    --warmup 1 \
    --cold \
    --perf-dir /dev/shm/perf \
    --target-root /mnt/target
```

### Q3: Large-File Streaming Strategy
```bash
# 4 configs -> 8 runs + 1 warmup:
sudo ./tests/perf/run_matrix.sh \
    --config large_sync=./target/release/daetar:large=sync \
    --config large_no_fadvise=./target/release/daetar:large=no-fadvise \
    --config large_sync_range=./target/release/daetar:large=sync-range \
    --config large_double=./target/release/daetar:large=double \
    --workloads "W5 W3" \
    --runs 8 \
    --warmup 1 \
    --cold \
    --perf-dir /dev/shm/perf \
    --target-root /mnt/target
```

### Q4: Directory-Affinity Fanout on Flat Directories
```bash
# 4 configs -> 8 runs + 1 warmup across worker thread counts:
for w in 2 4 8 12; do
    echo "=== Benchmarking Fanout with ${w} workers ==="
    sudo ./tests/perf/run_matrix.sh \
        --config default=./target/release/daetar:fanout=1 \
        --config fanout_2=./target/release/daetar:fanout=2 \
        --config fanout_4=./target/release/daetar:fanout=4 \
        --config fanout_all=./target/release/daetar:fanout=all \
        --workers "${w}" \
        --workloads "W2 W1 W6 W3" \
        --runs 8 \
        --warmup 1 \
        --cold \
        --perf-dir /dev/shm/perf \
        --target-root /mnt/target
done
```

---

## 6. Analysis, Baselines & Drift Detection

```bash
# Generate summary with explicit baseline override:
python3 ./tests/perf/summarize.py --dir /dev/shm/perf/results/<timestamp> --baseline head

# Generate clean Markdown tables suitable for pasting into BENCHMARK.md:
python3 ./tests/perf/summarize.py --dir /dev/shm/perf/results/<timestamp> --markdown

# Compare two or more runs to detect environmental drift across runs:
python3 ./tests/perf/summarize.py --compare /dev/shm/perf/results/run1 /dev/shm/perf/results/run2
```
