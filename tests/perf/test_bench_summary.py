#!/usr/bin/env python3
"""Unit tests for deployment benchmark summarizer (bench_summary.py)."""

import os
import tempfile
import unittest

from bench_summary import (
    compute_stats,
    evaluate_diff_verdict,
    parse_bench_csv,
    summarize_benchmarks,
)


class TestBenchSummary(unittest.TestCase):
    def test_compute_stats(self):
        self.assertEqual(compute_stats([]), (0.0, 0.0, 0.0, 0.0))
        vals = [1.0, 2.0, 3.0, 4.0, 5.0]
        med, vmin, vmax, iqr = compute_stats(vals)
        self.assertEqual(med, 3.0)
        self.assertEqual(vmin, 1.0)
        self.assertEqual(vmax, 5.0)
        self.assertGreater(iqr, 0.0)

    def test_noise_rule_and_verdicts(self):
        # 1. Faster by 15% and non-overlapping: better
        pct, verdict = evaluate_diff_verdict(0.85, 0.80, 0.90, 1.00, 0.95, 1.05, n_valid=3)
        self.assertEqual(verdict, "better")
        self.assertAlmostEqual(pct, -15.0)

        # 2. Faster by 5% but overlapping: noise
        pct, verdict = evaluate_diff_verdict(0.95, 0.90, 0.98, 1.00, 0.95, 1.05, n_valid=3)
        self.assertEqual(verdict, "noise")

        # 3. Slower by 20% and non-overlapping: worse
        pct, verdict = evaluate_diff_verdict(1.20, 1.10, 1.30, 1.00, 0.95, 1.05, n_valid=3)
        self.assertEqual(verdict, "worse")
        self.assertAlmostEqual(pct, 20.0)

        # 4. Insufficient data (N < 3)
        pct, verdict = evaluate_diff_verdict(0.85, 0.80, 0.90, 1.00, 0.95, 1.05, n_valid=2)
        self.assertEqual(verdict, "insufficient data")

    def test_csv_parsing_and_both_times_reported(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                f.write(
                    "matrix_id,tarball,tarball_mb,target,target_fs,tool,run_idx,position,archive_cache,"
                    "ready_sec,sync_sec,durable_sec,sync_tail_pct,user_sec,sys_sec,max_rss_kb,"
                    "dirty_mb_at_exit,writeback_mb_at_exit,exit_code,manifest_hash\n"
                )
                # 3 runs of gnutar-pipe (baseline)
                for i in range(1, 4):
                    f.write(f"m1,/tmp/test.tar.zst,100,/mnt/t1,ext4,gnutar-pipe,{i},0,cold,10.0{i},2.0,12.0{i},16.6,1.0,2.0,30000,50.0,0.0,0,hash123\n")
                # 3 runs of daetar (faster ready, larger sync tail)
                for i in range(1, 4):
                    f.write(f"m1,/tmp/test.tar.zst,100,/mnt/t1,ext4,daetar,{i},1,cold,6.0{i},4.0,10.0{i},40.0,0.8,1.5,45000,120.0,0.0,0,hash123\n")
                # 1 invalid run (exit_code = 1)
                f.write("m1,/tmp/test.tar.zst,100,/mnt/t1,ext4,daetar,4,1,cold,6.00,4.0,10.00,40.0,0.8,1.5,45000,120.0,0.0,1,hash123\n")

            data, excluded, manifests, pair_meta = parse_bench_csv(csv_path)
            pair_key = ("/tmp/test.tar.zst", "/mnt/t1")

            self.assertEqual(len(data[pair_key]["gnutar-pipe"]), 3)
            self.assertEqual(len(data[pair_key]["daetar"]), 3)
            self.assertEqual(excluded[pair_key]["daetar"], 1)

            report, has_mismatch = summarize_benchmarks(data, excluded, manifests, pair_meta)
            self.assertFalse(has_mismatch)
            self.assertIn("DAETAR REAL-WORLD DEPLOYMENT BENCHMARK REPORT", report)
            self.assertIn("daetar: 1 failed run(s)", report)
            self.assertIn("Extraction Verification: OK", report)
            self.assertIn("| gnutar-pipe | 3 | 10.020 |", report)
            self.assertIn("| daetar | 3 | 6.020 |", report)
            # Both ready and durable reported
            self.assertIn("Ready Med (s)", report)
            self.assertIn("Durable Med (s)", report)
            self.assertIn("Sync Tail Med (s)", report)
            self.assertIn("-39.9%", report)  # Ready vs base
            self.assertIn("-16.6%", report)  # Durable vs base

    def test_two_pairs_in_one_csv(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                f.write(
                    "matrix_id,tarball,tarball_mb,target,target_fs,tool,run_idx,position,archive_cache,"
                    "ready_sec,sync_sec,durable_sec,sync_tail_pct,user_sec,sys_sec,max_rss_kb,"
                    "dirty_mb_at_exit,writeback_mb_at_exit,exit_code,manifest_hash\n"
                )
                # Pair 1: tb1 -> t1
                for i in range(1, 4):
                    f.write(f"m1,/tmp/tb1.tar,50,/mnt/dev1,ext4,daetar,{i},0,cold,5.0{i},1.0,6.0{i},16.6,0.5,1.0,20000,10.0,0.0,0,hash_a\n")
                # Pair 2: tb2 -> t2
                for i in range(1, 4):
                    f.write(f"m1,/tmp/tb2.tar,200,/mnt/dev2,xfs,daetar,{i},0,cold,15.0{i},3.0,18.0{i},16.6,1.5,3.0,25000,20.0,0.0,0,hash_b\n")

            data, excluded, manifests, pair_meta = parse_bench_csv(csv_path)
            self.assertEqual(len(data), 2)
            report, _ = summarize_benchmarks(data, excluded, manifests, pair_meta)
            self.assertIn("Benchmark Pair: tb1.tar -> /mnt/dev1", report)
            self.assertIn("Benchmark Pair: tb2.tar -> /mnt/dev2", report)
            self.assertIn("ext4", report)
            self.assertIn("xfs", report)

    def test_missing_optional_columns(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                # Minimal columns only
                f.write("tarball,target,tool,ready_sec,sync_sec,exit_code\n")
                f.write("/tmp/t.tar,/mnt/t,daetar,2.5,0.5,0\n")

            data, excluded, manifests, pair_meta = parse_bench_csv(csv_path)
            pair_key = ("/tmp/t.tar", "/mnt/t")
            self.assertEqual(len(data[pair_key]["daetar"]), 1)
            self.assertAlmostEqual(data[pair_key]["daetar"][0]["durable_sec"], 3.0)
            report, _ = summarize_benchmarks(data, excluded, manifests, pair_meta)
            self.assertIn("| daetar | 1 | 2.500 |", report)

    def test_manifest_mismatch_detected(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                f.write("tarball,target,tool,ready_sec,sync_sec,exit_code,manifest_hash\n")
                f.write("/tmp/t.tar,/mnt/t,gnutar-pipe,2.0,0.5,0,hash_correct\n")
                f.write("/tmp/t.tar,/mnt/t,daetar,1.5,0.5,0,hash_different\n")

            data, excluded, manifests, pair_meta = parse_bench_csv(csv_path)
            report, has_mismatch = summarize_benchmarks(data, excluded, manifests, pair_meta)
            self.assertTrue(has_mismatch)
            self.assertIn("MISMATCH across tools", report)

    def test_interpretation_guide_neutral_without_tool_claims(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                f.write("tarball,target,tool,ready_sec,sync_sec,exit_code\n")
                f.write("/tmp/t.tar,/mnt/t,gnutar-pipe,2.0,0.5,0\n")

            data, excluded, manifests, pair_meta = parse_bench_csv(csv_path)
            report, _ = summarize_benchmarks(data, excluded, manifests, pair_meta, markdown=False)
            self.assertIn("INTERPRETATION GUIDE", report)
            guide_section = report.split("INTERPRETATION GUIDE")[1]
            self.assertNotIn("Daetar", guide_section)
            self.assertNotIn("daetar", guide_section)
            self.assertNotIn("overlapping", guide_section)
            self.assertIn("Ready Time:", guide_section)
            self.assertIn("Durable Time:", guide_section)
            self.assertIn("Sync Tail:", guide_section)


if __name__ == "__main__":
    unittest.main()
