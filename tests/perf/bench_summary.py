#!/usr/bin/env python3
"""Statistical summarizer and report generator for Daetar deployment benchmarks."""

import argparse
import csv
import os
import statistics
import sys
from collections import defaultdict


def compute_stats(values):
    """Computes median, min, max, and IQR from a list of floats."""
    if not values:
        return 0.0, 0.0, 0.0, 0.0
    sorted_v = sorted(values)
    n = len(sorted_v)
    med = statistics.median(sorted_v)
    vmin = sorted_v[0]
    vmax = sorted_v[-1]
    if n >= 4:
        q1 = statistics.median(sorted_v[: n // 2])
        q3 = statistics.median(sorted_v[(n + 1) // 2 :])
        iqr = q3 - q1
    else:
        iqr = vmax - vmin
    return med, vmin, vmax, iqr


def evaluate_diff_verdict(test_med, test_min, test_max, base_med, base_min, base_max, n_valid):
    """Evaluates percentage difference and decision verdict vs baseline.

    - Requires N >= 3 to judge.
    - 'better': median at least 3% lower AND test_max < base_min (no overlap).
    - 'worse':  median at least 3% higher AND test_min > base_max (no overlap).
    - 'noise': otherwise.
    """
    if base_med <= 0:
        return 0.0, "noise"
    pct = ((test_med - base_med) / base_med) * 100.0

    if n_valid < 3:
        return pct, "insufficient data"

    if pct <= -3.0 and test_max < base_min:
        return pct, "better"
    elif pct >= 3.0 and test_min > base_max:
        return pct, "worse"
    else:
        return pct, "noise"


def parse_bench_csv(csv_path):
    """Parses benchmark CSV records grouped by (tarball, target) and tool."""
    data = defaultdict(lambda: defaultdict(list))
    excluded = defaultdict(lambda: defaultdict(int))
    manifests = defaultdict(lambda: defaultdict(set))
    pair_meta = {}

    with open(csv_path, "r", encoding="utf-8") as f:
        reader = csv.DictReader(f)
        for row in reader:
            tarball = row.get("tarball", "unknown")
            target = row.get("target", "unknown")
            tool = row.get("tool", "unknown")
            pair_key = (tarball, target)

            if pair_key not in pair_meta:
                pair_meta[pair_key] = {
                    "tarball_mb": row.get("tarball_mb", ""),
                    "target_fs": row.get("target_fs", ""),
                    "archive_cache": row.get("archive_cache", "cold"),
                }

            exit_code = int(row.get("exit_code", 0) or 0)
            if exit_code != 0:
                excluded[pair_key][tool] += 1
                continue

            ready_sec = float(row.get("ready_sec", 0.0) or 0.0)
            sync_sec = float(row.get("sync_sec", 0.0) or 0.0)
            durable_sec = float(row.get("durable_sec", 0.0) or (ready_sec + sync_sec))
            user_sec = float(row.get("user_sec", 0.0) or 0.0)
            sys_sec = float(row.get("sys_sec", 0.0) or 0.0)
            max_rss_kb = float(row.get("max_rss_kb", 0.0) or 0.0)
            dirty_mb = float(row.get("dirty_mb_at_exit", 0.0) or 0.0)
            wb_mb = float(row.get("writeback_mb_at_exit", 0.0) or 0.0)
            pos = int(row.get("position", 0) or 0)
            m_hash = row.get("manifest_hash", "").strip()

            if m_hash:
                manifests[pair_key][tool].add(m_hash)

            data[pair_key][tool].append({
                "ready_sec": ready_sec,
                "sync_sec": sync_sec,
                "durable_sec": durable_sec,
                "user_sec": user_sec,
                "sys_sec": sys_sec,
                "cpu_sec": user_sec + sys_sec,
                "max_rss_kb": max_rss_kb,
                "dirty_mb": dirty_mb,
                "wb_mb": wb_mb,
                "position": pos,
                "manifest_hash": m_hash,
            })

    return data, excluded, manifests, pair_meta


def summarize_benchmarks(data, excluded, manifests, pair_meta, baseline_tool=None, markdown=False):
    lines = []

    def p(text=""):
        lines.append(text)

    if not markdown:
        p("=" * 115)
        p("DAETAR REAL-WORLD DEPLOYMENT BENCHMARK REPORT")
        p("=" * 115)
        p("Timings:")
        p("  - ready:   Extractor process exit. All files visible in page cache (post-deploy actions may start).")
        p("  - durable: ready + syncfs. All dirty data flushed to non-volatile storage (power-loss safe).")
        p("  - sync tail: Time kernel spent flushing dirty pages remaining at process exit.")
        p("=" * 115)

    has_manifest_mismatch = False

    for pair_key, tools_data in data.items():
        tarball, target = pair_key
        meta = pair_meta.get(pair_key, {})
        tb_mb = meta.get("tarball_mb", "")
        tgt_fs = meta.get("target_fs", "")
        cache_mode = meta.get("archive_cache", "cold")

        p(f"\n### Benchmark Pair: {os.path.basename(tarball)} -> {target}")
        p(f"  Archive Size: {tb_mb} MB | Target FS: {tgt_fs} | Archive Cache: {cache_mode}")

        # Report exclusions if any
        if pair_key in excluded and any(excluded[pair_key].values()):
            ex_strs = [f"{t}: {c} failed run(s)" for t, c in excluded[pair_key].items() if c > 0]
            p(f"  Excluded Runs: {', '.join(ex_strs)}")

        # Manifest Verification Check
        pair_manifests = manifests.get(pair_key, {})
        all_hashes = set()
        for t_hashes in pair_manifests.values():
            all_hashes.update(t_hashes)

        if len(all_hashes) == 1:
            m_hash = next(iter(all_hashes))
            p(f"  Extraction Verification: OK (all tools produced identical manifest {m_hash[:16]}...)")
        elif len(all_hashes) > 1:
            has_manifest_mismatch = True
            p("  [ALERT] Extraction Verification: MISMATCH across tools!")
            for t, hashes in pair_manifests.items():
                p(f"    - {t}: {', '.join(h[:16] for h in hashes)}")

        # Determine baseline tool
        if baseline_tool and baseline_tool in tools_data:
            base_t = baseline_tool
        elif "gnutar-pipe" in tools_data:
            base_t = "gnutar-pipe"
        elif "gnutar-int" in tools_data:
            base_t = "gnutar-int"
        elif "gnutar" in tools_data:
            base_t = "gnutar"
        else:
            base_t = list(tools_data.keys())[0]

        base_runs = tools_data.get(base_t, [])
        base_ready_med, base_ready_min, base_ready_max, _ = compute_stats([r["ready_sec"] for r in base_runs])
        base_dur_med, base_dur_min, base_dur_max, _ = compute_stats([r["durable_sec"] for r in base_runs])

        # Order tools: baseline first, then others
        tool_order = [base_t] + [t for t in tools_data.keys() if t != base_t]

        headers = [
            "Tool", "N", "Ready Med (s)", "Ready Range (s)", "Ready vs Base",
            "Sync Tail Med (s)", "Durable Med (s)", "Durable Range (s)", "Durable vs Base",
            "CPU (u+s)", "Peak RSS (MB)", "Dirty@Exit"
        ]

        rows = []
        for t in tool_order:
            runs = tools_data[t]
            n = len(runs)
            ready_vals = [r["ready_sec"] for r in runs]
            dur_vals = [r["durable_sec"] for r in runs]
            tail_vals = [r["durable_sec"] - r["ready_sec"] for r in runs]
            cpu_vals = [r["cpu_sec"] for r in runs]
            rss_vals = [r["max_rss_kb"] / 1024.0 for r in runs]
            dirty_vals = [r["dirty_mb"] for r in runs]

            r_med, r_min, r_max, _ = compute_stats(ready_vals)
            d_med, d_min, d_max, _ = compute_stats(dur_vals)
            t_med, _, _, _ = compute_stats(tail_vals)
            cpu_med, _, _, _ = compute_stats(cpu_vals)
            rss_med, _, _, _ = compute_stats(rss_vals)
            dirty_med = statistics.median(dirty_vals) if dirty_vals else 0.0

            if t == base_t:
                ready_diff_str = "baseline"
                dur_diff_str = "baseline"
            else:
                r_pct, r_verdict = evaluate_diff_verdict(r_med, r_min, r_max, base_ready_med, base_ready_min, base_ready_max, n)
                d_pct, d_verdict = evaluate_diff_verdict(d_med, d_min, d_max, base_dur_med, base_dur_min, base_dur_max, n)

                r_flag = f" ({r_verdict})" if r_verdict != "better" else ""
                d_flag = f" ({d_verdict})" if d_verdict != "better" else ""
                ready_diff_str = f"{r_pct:+.1f}%{r_flag}"
                dur_diff_str = f"{d_pct:+.1f}%{d_flag}"

            rows.append([
                t,
                str(n),
                f"{r_med:.3f}",
                f"{r_min:.3f}..{r_max:.3f}",
                ready_diff_str,
                f"{t_med:.3f}",
                f"{d_med:.3f}",
                f"{d_min:.3f}..{d_max:.3f}",
                dur_diff_str,
                f"{cpu_med:.2f}s",
                f"{rss_med:.1f}",
                f"{dirty_med:.1f} MB",
            ])

        header_line = "| " + " | ".join(headers) + " |"
        sep_line = "| " + " | ".join(["---"] * len(headers)) + " |"
        p("")
        p(header_line)
        p(sep_line)
        for r in rows:
            p("| " + " | ".join(r) + " |")

    if not markdown:
        p("\n" + "=" * 115)
        p("INTERPRETATION GUIDE")
        p("=" * 115)
        p("* Ready Time:   Measures pipeline throughput from start to extractor process exit. All files are")
        p("                accessible in the page cache; post-deployment tasks may begin immediately (not power-loss safe).")
        p("* Durable Time: Includes explicit post-extraction filesystem sync. Protects data against power loss.")
        p("* Sync Tail:    Duration of kernel background writeback remaining at extractor process exit.")
        p("* Note:         A win on durable time is not automatically a win on ready time and vice versa.")
        p("=" * 115)

    return "\n".join(lines), has_manifest_mismatch


def main():
    parser = argparse.ArgumentParser(description="Summarize Daetar deployment benchmark results")
    parser.add_argument("--csv", required=True, help="Path to results.csv")
    parser.add_argument("--baseline", help="Override baseline tool (default: gnutar-pipe or gnutar-int)")
    parser.add_argument("--markdown", action="store_true", help="Format output as pure Markdown")

    args = parser.parse_args()
    if not os.path.isfile(args.csv):
        sys.exit(f"Error: {args.csv} not found.")

    data, excluded, manifests, pair_meta = parse_bench_csv(args.csv)
    report, has_mismatch = summarize_benchmarks(
        data,
        excluded,
        manifests,
        pair_meta,
        baseline_tool=args.baseline,
        markdown=args.markdown,
    )
    print(report)
    if has_mismatch:
        sys.exit(2)


if __name__ == "__main__":
    main()
