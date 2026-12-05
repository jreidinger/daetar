#!/usr/bin/env python3
"""Statistical summarizer and decision evaluator for Daetar benchmark matrix results."""

import argparse
import csv
import os
import statistics
import sys
from collections import defaultdict


def compute_stats(values):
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


def evaluate_verdict(test_med, test_min, test_max, base_med, base_min, base_max, n_valid, test_in_share=0.0, base_in_share=0.0):
    """Evaluates strict decision rule verdict comparing against baseline.

    - If either test or base has median input_share >= 0.90 (90% input bound), suppresses verdict.
    - Requires N >= 5 valid runs; refuses to judge if N < 5.
    - 'better': median at least 3% lower AND min..max ranges do not overlap (test_max < base_min).
    - 'worse':  median at least 3% higher AND min..max ranges do not overlap (test_min > base_max).
    - 'noise': otherwise.
    """
    pct = ((test_med - base_med) / base_med) * 100.0 if base_med > 0 else 0.0

    if test_in_share >= 0.90 or base_in_share >= 0.90:
        return "input-bound (no verdict)", pct

    if n_valid < 5:
        return "insufficient data (N < 5)", pct

    if base_med <= 0:
        return "noise", pct

    if pct <= -3.0 and test_max < base_min:
        return "better", pct
    elif pct >= 3.0 and test_min > base_max:
        return "worse", pct
    else:
        return "noise", pct


def parse_results_csv(csv_path):
    data = defaultdict(lambda: defaultdict(list))
    excluded = defaultdict(lambda: defaultdict(int))
    first_configs = {}
    has_position_col = False

    with open(csv_path, "r", encoding="utf-8") as f:
        reader = csv.DictReader(f)
        if reader.fieldnames and "position" in reader.fieldnames:
            has_position_col = True

        for row in reader:
            wl = row.get("workload", "W1")
            cfg = row.get("config", "default")

            if wl not in first_configs:
                first_configs[wl] = cfg

            is_warmup = row.get("warmup", "false").lower() == "true"
            verified = row.get("verified", "true").lower() == "true"
            exit_code = int(row.get("exit_code", 0) or 0)

            if is_warmup:
                # Exclude warm-up runs from statistics silently
                continue

            if not verified or exit_code != 0:
                excluded[wl][cfg] += 1
                continue

            wall = float(row.get("wall_sec", 0.0) or 0.0)
            sync_t = float(row.get("sync_sec", 0.0) or 0.0)
            in_share_str = row.get("input_share", "")
            if in_share_str:
                try:
                    in_share = float(in_share_str)
                except ValueError:
                    in_share = 0.0
            else:
                # Derive input_share from input_wait_ms / (wall_sec * 1000) when missing
                in_wait = float(row.get("input_wait_ms", 0.0) or 0.0)
                if wall > 0 and in_wait > 0:
                    in_share = in_wait / (wall * 1000.0)
                else:
                    in_share = 0.0

            pos = int(row.get("position", 0) or 0)

            data[wl][cfg].append({
                "config_desc": row.get("config_desc", ""),
                "commit": row.get("commit", ""),
                "position": pos,
                "wall": wall,
                "durable": wall + sync_t,
                "user": float(row.get("user_sec", 0.0) or 0.0),
                "sys": float(row.get("sys_sec", 0.0) or 0.0),
                "rss": float(row.get("max_rss_kb", 0.0) or 0.0),
                "sync": sync_t,
                "imbalance": float(row.get("imbalance", 1.0) or 1.0),
                "ordering_syncs": int(row.get("ordering_syncs", 0) or 0),
                "storage_wait": float(row.get("storage_wait_ms", 0.0) or 0.0),
                "input_wait": float(row.get("input_wait_ms", 0.0) or 0.0),
                "input_share": in_share,
                "settle_sec": float(row.get("settle_sec", 0.0) or 0.0),
                "settle_timeout": row.get("settle_timeout", "false").lower() == "true",
            })

    return data, excluded, first_configs, has_position_col


def summarize(data, excluded, first_configs, has_position_col=True, baseline_override=None, markdown=False):
    output_lines = []

    def p(text=""):
        output_lines.append(text)

    if not markdown:
        p("=" * 105)
        p("DAETAR PERFORMANCE VALIDATION SUMMARY")
        p("=" * 105)

    cross_workload_better = defaultdict(int)
    cross_workload_max_slowdown = defaultdict(lambda: -999.0)

    for wl, cfgs in data.items():
        if not markdown:
            p(f"\n### Workload: {wl}")

        if wl in excluded and any(excluded[wl].values()) and not markdown:
            p("Excluded runs due to failure or verification mismatch:")
            for c_name, count in excluded[wl].items():
                if count > 0:
                    p(f"  - Config '{c_name}': {count} run(s) excluded")

        # Select baseline configuration
        if baseline_override and baseline_override in cfgs:
            baseline_cfg = baseline_override
        else:
            baseline_cfg = first_configs.get(wl, list(cfgs.keys())[0])

        base_runs = cfgs.get(baseline_cfg, [])
        base_wall_med, base_wall_min, base_wall_max, base_wall_iqr = compute_stats([r["wall"] for r in base_runs])
        base_dur_med, base_dur_min, base_dur_max, _ = compute_stats([r["durable"] for r in base_runs])
        base_in_shares = [r["input_share"] for r in base_runs if r["input_share"] is not None]
        base_in_share_med = statistics.median(base_in_shares) if base_in_shares else 0.0

        headers = [
            "Config", "N", "Wall Med (s)", "Min..Max (s)", "IQR (s)", "Diff%", "Verdict",
            "Durable Med (s)", "Dur Verdict", "Input %", "User (s)", "Sys (s)", "Max RSS (MB)"
        ]

        rows = []
        has_input_bound_verdict = False

        # Baseline row is ALWAYS listed first
        ordered_cfgs = [baseline_cfg] + [c for c in cfgs.keys() if c != baseline_cfg]

        for cfg in ordered_cfgs:
            runs = cfgs[cfg]
            n = len(runs)
            walls = [r["wall"] for r in runs]
            durables = [r["durable"] for r in runs]
            users = [r["user"] for r in runs]
            syss = [r["sys"] for r in runs]
            rsss = [r["rss"] / 1024.0 for r in runs]
            in_shares = [r["input_share"] for r in runs]

            w_med, w_min, w_max, w_iqr = compute_stats(walls)
            d_med, d_min, d_max, _ = compute_stats(durables)
            u_med, _, _, _ = compute_stats(users)
            s_med, _, _, _ = compute_stats(syss)
            rss_med, _, _, _ = compute_stats(rsss)
            in_med = statistics.median(in_shares) if in_shares else 0.0

            # Real input percentage displayed for every configuration including baseline
            in_pct_str = f"{in_med * 100:.1f}%"

            if cfg == baseline_cfg:
                diff_pct_str = "0.0%"
                w_verdict = "baseline"
                d_verdict = "baseline"
            else:
                w_verdict, w_pct = evaluate_verdict(
                    w_med, w_min, w_max, base_wall_med, base_wall_min, base_wall_max, n, in_med, base_in_share_med
                )
                d_verdict, _ = evaluate_verdict(
                    d_med, d_min, d_max, base_dur_med, base_dur_min, base_dur_max, n, in_med, base_in_share_med
                )
                diff_pct_str = f"{w_pct:+.1f}%"

                if "input-bound" in w_verdict:
                    has_input_bound_verdict = True
                else:
                    if w_verdict == "better":
                        cross_workload_better[cfg] += 1
                    if w_pct > cross_workload_max_slowdown[cfg]:
                        cross_workload_max_slowdown[cfg] = w_pct

            rows.append([
                cfg,
                str(n),
                f"{w_med:.3f}",
                f"{w_min:.3f}..{w_max:.3f}",
                f"{w_iqr:.3f}",
                diff_pct_str,
                w_verdict,
                f"{d_med:.3f}",
                d_verdict,
                in_pct_str,
                f"{u_med:.3f}",
                f"{s_med:.3f}",
                f"{rss_med:.1f}",
            ])

        header_line = "| " + " | ".join(headers) + " |"
        sep_line = "| " + " | ".join(["---"] * len(headers)) + " |"
        p("")
        p(header_line)
        p(sep_line)
        for r in rows:
            p("| " + " | ".join(r) + " |")

        if has_input_bound_verdict and not markdown:
            p("Note: Verdict suppressed on input-bound runs (Input % >= 90%). Extraction was limited by upstream I/O.")

        # Position-Effect Check
        if not markdown:
            if not has_position_col:
                p("Position-Effect: n/a (no position column in CSV)")
            else:
                n_configs = len(cfgs)
                if len(base_runs) >= 2 * n_configs:
                    pos_walls = defaultdict(list)
                    for r in base_runs:
                        pos_walls[r["position"]].append(r["wall"])

                    pos_meds = [statistics.median(pos_walls[pos]) for pos in sorted(pos_walls.keys())]
                    if pos_meds and min(pos_meds) > 0:
                        spread = ((max(pos_meds) - min(pos_meds)) / min(pos_meds)) * 100.0
                        pos_summary = ", ".join([f"pos {p}: {m:.3f}s" for p, m in enumerate(pos_meds)])
                        if spread > 3.0:
                            p(f"Position-Effect Flag: Baseline '{baseline_cfg}' wall time varies by {spread:.1f}% across positions ({pos_summary}).")
                        else:
                            p(f"Position-Effect OK: Baseline spread across positions is {spread:.1f}% (<= 3.0%).")

    # Cross-Workload Adoption Summary
    if not markdown:
        p("\n" + "=" * 105)
        p("CROSS-WORKLOAD ADOPTION EVALUATION")
        p("Rule: Adopted only if 'better' on >= 2 workloads, repeated in 2nd run, and no workload > 2% slower.")
        p("=" * 105)

        all_cfgs = set()
        for cfgs in data.values():
            all_cfgs.update(cfgs.keys())

        for cfg in sorted(all_cfgs):
            if any(first_configs.get(wl) == cfg for wl in data.keys()):
                continue
            better_cnt = cross_workload_better[cfg]
            if cfg in cross_workload_max_slowdown and cross_workload_max_slowdown[cfg] > 0.0:
                max_slow_str = f"{cross_workload_max_slowdown[cfg]:+.1f}%"
                max_slow_val = cross_workload_max_slowdown[cfg]
            else:
                max_slow_str = "n/a"
                max_slow_val = cross_workload_max_slowdown.get(cfg, 0.0)

            qualifies = better_cnt >= 2 and max_slow_val <= 2.0
            status = "QUALIFIES (Proceed to repeat run)" if qualifies else "DOES NOT QUALIFY"
            p(f"Config '{cfg}':")
            p(f"  - Workloads 'better':     {better_cnt}")
            p(f"  - Worst slowdown vs base: {max_slow_str}")
            p(f"  - Adoption Verdict:       {status}")

        p("=" * 105)

    return "\n".join(output_lines)


def compare_directories(dir_paths):
    """Compares multiple results directories to detect drift across benchmark matrices."""
    print("=" * 90)
    print("DAETAR MATRIX-TO-MATRIX COMPARISON & DRIFT DETECTION")
    print("=" * 90)

    all_data = {}
    for d in dir_paths:
        csv_file = os.path.join(d, "results.csv")
        if not os.path.isfile(csv_file):
            print(f"Warning: {csv_file} not found. Skipping {d}.", file=sys.stderr)
            continue
        label = os.path.basename(os.path.normpath(d))
        parsed, _, _, _ = parse_results_csv(csv_file)
        all_data[label] = parsed

    if len(all_data) < 2:
        print("Need at least 2 valid results directories to compare.", file=sys.stderr)
        return

    workloads = sorted(list({wl for d in all_data.values() for wl in d.keys()}))
    dir_labels = list(all_data.keys())

    headers = ["Workload", "Config"] + [f"Dir {lbl}" for lbl in dir_labels] + ["Spread %", "Status"]
    rows = []

    for wl in workloads:
        configs = sorted(list({cfg for d in all_data.values() if wl in d for cfg in d[wl].keys()}))
        for cfg in configs:
            meds = []
            row_med_strs = []
            for lbl in dir_labels:
                runs = all_data[lbl].get(wl, {}).get(cfg, [])
                if runs:
                    med = statistics.median([r["wall"] for r in runs])
                    meds.append(med)
                    row_med_strs.append(f"{med:.3f}s")
                else:
                    row_med_strs.append("-")

            if len(meds) >= 2 and min(meds) > 0:
                spread = ((max(meds) - min(meds)) / min(meds)) * 100.0
                status = "drift (> 5%)" if spread > 5.0 else "stable"
                spread_str = f"{spread:.1f}%"
            else:
                spread_str = "-"
                status = "-"

            rows.append([wl, cfg] + row_med_strs + [spread_str, status])

    header_line = "| " + " | ".join(headers) + " |"
    sep_line = "| " + " | ".join(["---"] * len(headers)) + " |"
    print("\n" + header_line)
    print(sep_line)
    for r in rows:
        print("| " + " | ".join(r) + " |")
    print("=" * 90)


def main():
    parser = argparse.ArgumentParser(description="Summarize benchmark matrix results")
    parser.add_argument("--dir", help="Directory containing results.csv")
    parser.add_argument("--baseline", help="Override baseline configuration name for comparison")
    parser.add_argument("--markdown", action="store_true", help="Print only Markdown tables without ASCII banner")
    parser.add_argument("--compare", nargs="+", help="Compare multiple results directories to detect drift")

    args = parser.parse_args()

    if args.compare:
        compare_directories(args.compare)
        return

    if not args.dir:
        parser.error("Either --dir or --compare must be specified.")

    csv_path = os.path.join(args.dir, "results.csv")
    if not os.path.isfile(csv_path):
        sys.exit(f"Error: {csv_path} not found.")

    data, excluded, first_configs, has_position_col = parse_results_csv(csv_path)
    report = summarize(
        data,
        excluded,
        first_configs,
        has_position_col=has_position_col,
        baseline_override=args.baseline,
        markdown=args.markdown,
    )
    print(report)


if __name__ == "__main__":
    main()
