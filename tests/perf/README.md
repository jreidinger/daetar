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
*Note: Commit `4320a86` is **insecure** (follows symlinks out of the root), has a different CLI without experiments, and lacks later bug fixes. A performance delta between `prejail` and `head` is an upper bound on jail cost, not an isolated single-variable measurement. The historical test code is preserved under tag `perf-experiments-2026-12`.*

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
   - **Q1:** The security jail remains unconditionally; reader parent walk bypass is adopted only if `better`.
   - **Q2:** Standard POSIX writes preferred (simplifying build and removing `unsafe`) unless async kernel ring is `better`.
   - **Q3:** Retain `sync` streaming; drop cache evictions only if omitting them is not worse.
   - **Q4:** Retain strict directory affinity ($k=1$) unless directory splitting satisfies adoption.

---

## 5. Comparing Two Builds

To evaluate performance changes between two binaries (e.g. comparing a feature branch against HEAD or an older release):

```bash
# Store archives on tmpfs (/dev/shm/perf) to ensure reads exceed 10 GB/s and drop_caches only clears target block caches:
sudo ./tests/perf/run_matrix.sh \
    --config baseline=/path/to/baseline_binary \
    --config candidate=/path/to/candidate_binary \
    --workloads "W1 W2 W3 W5" \
    --runs 6 \
    --warmup 1 \
    --cold \
    --perf-dir /dev/shm/perf \
    --target-root /mnt/target
```

*Note on Historical Decisions:*
The complete Q1–Q4 matrix results and architectural conclusions are documented in [`BENCHMARK.md`](../../BENCHMARK.md).

---

## 6. Analysis, Baselines & Drift Detection

```bash
# Generate summary with explicit baseline override:
python3 ./tests/perf/summarize.py --dir /dev/shm/perf/results/<timestamp> --baseline baseline

# Generate clean Markdown tables suitable for documentation:
python3 ./tests/perf/summarize.py --dir /dev/shm/perf/results/<timestamp> --markdown

# Compare two or more runs to detect environmental drift across runs:
python3 ./tests/perf/summarize.py --compare /dev/shm/perf/results/run1 /dev/shm/perf/results/run2
```
