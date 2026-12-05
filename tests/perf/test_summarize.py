#!/usr/bin/env python3
"""Unit tests for performance validation summarizer, verdict logic, drift comparison, and duration parser."""

import io
import os
import sys
import tempfile
import unittest
from unittest.mock import patch

from runner_helper import parse_duration_ms
from summarize import (
    compare_directories,
    compute_stats,
    evaluate_verdict,
    parse_results_csv,
    summarize,
)


class TestDurationParser(unittest.TestCase):
    def test_duration_parsing(self):
        # 1. Zero values
        self.assertEqual(parse_duration_ms("0"), 0.0)
        self.assertEqual(parse_duration_ms("0ns"), 0.0)
        self.assertEqual(parse_duration_ms("0ms"), 0.0)
        self.assertEqual(parse_duration_ms("0s"), 0.0)
        self.assertEqual(parse_duration_ms(""), 0.0)
        self.assertEqual(parse_duration_ms(None), 0.0)

        # 2. Nanoseconds -> ms
        self.assertAlmostEqual(parse_duration_ms("500ns"), 0.0005)
        self.assertAlmostEqual(parse_duration_ms("1000000ns"), 1.0)

        # 3. Microseconds (µs and us) -> ms
        self.assertAlmostEqual(parse_duration_ms("250µs"), 0.25)
        self.assertAlmostEqual(parse_duration_ms("250us"), 0.25)
        self.assertAlmostEqual(parse_duration_ms("1000µs"), 1.0)

        # 4. Milliseconds
        self.assertAlmostEqual(parse_duration_ms("12.5ms"), 12.5)
        self.assertAlmostEqual(parse_duration_ms("0.5ms"), 0.5)

        # 5. Seconds -> ms
        self.assertAlmostEqual(parse_duration_ms("1.25s"), 1250.0)
        self.assertAlmostEqual(parse_duration_ms("0.01s"), 10.0)


class TestComputeStats(unittest.TestCase):
    def test_compute_stats_empty_and_single(self):
        self.assertEqual(compute_stats([]), (0.0, 0.0, 0.0, 0.0))
        self.assertEqual(compute_stats([5.0]), (5.0, 5.0, 5.0, 0.0))

    def test_compute_stats_five_elements(self):
        vals = [1.0, 2.0, 3.0, 4.0, 5.0]
        med, vmin, vmax, iqr = compute_stats(vals)
        self.assertEqual(med, 3.0)
        self.assertEqual(vmin, 1.0)
        self.assertEqual(vmax, 5.0)
        self.assertGreater(iqr, 0.0)


class TestVerdictLogic(unittest.TestCase):
    def test_insufficient_data(self):
        verdict, diff = evaluate_verdict(1.0, 0.9, 1.1, 1.2, 1.1, 1.3, n_valid=4)
        self.assertEqual(verdict, "insufficient data (N < 5)")

    def test_better_verdict(self):
        # Base: med=1.00, min=0.95, max=1.05
        # Test: med=0.85 (-15%), min=0.80, max=0.90 (test_max < base_min)
        verdict, pct = evaluate_verdict(0.85, 0.80, 0.90, 1.00, 0.95, 1.05, n_valid=5)
        self.assertEqual(verdict, "better")
        self.assertAlmostEqual(pct, -15.0)

    def test_worse_verdict(self):
        # Base: med=1.00, min=0.95, max=1.05
        # Test: med=1.20 (+20%), min=1.10, max=1.30 (test_min > base_max)
        verdict, pct = evaluate_verdict(1.20, 1.10, 1.30, 1.00, 0.95, 1.05, n_valid=5)
        self.assertEqual(verdict, "worse")
        self.assertAlmostEqual(pct, 20.0)

    def test_noise_overlapping_range(self):
        # Faster median (-5%), but ranges overlap (test_max 0.98 >= base_min 0.95)
        verdict, pct = evaluate_verdict(0.95, 0.90, 0.98, 1.00, 0.95, 1.05, n_valid=5)
        self.assertEqual(verdict, "noise")

    def test_noise_small_difference(self):
        # Only -1% faster -> noise
        verdict, pct = evaluate_verdict(0.99, 0.90, 0.92, 1.00, 0.95, 1.05, n_valid=5)
        self.assertEqual(verdict, "noise")

    def test_input_bound_suppression_and_real_diff(self):
        # At 85% input_share (< 0.90), verdict is NOT suppressed
        verdict, pct = evaluate_verdict(0.85, 0.80, 0.90, 1.00, 0.95, 1.05, n_valid=5, test_in_share=0.85)
        self.assertEqual(verdict, "better")

        # At 92% input_share (>= 0.90), verdict IS suppressed but real diff % is returned
        verdict, pct = evaluate_verdict(0.85, 0.80, 0.90, 1.00, 0.95, 1.05, n_valid=5, test_in_share=0.92)
        self.assertEqual(verdict, "input-bound (no verdict)")
        self.assertAlmostEqual(pct, -15.0)

        # Baseline input_share >= 0.90 also suppresses verdict with real diff %
        verdict, pct = evaluate_verdict(0.85, 0.80, 0.90, 1.00, 0.95, 1.05, n_valid=5, base_in_share=0.95)
        self.assertEqual(verdict, "input-bound (no verdict)")
        self.assertAlmostEqual(pct, -15.0)


class TestParseAndSummarize(unittest.TestCase):
    def test_parse_csv_with_exclusions_and_warmup(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                f.write(
                    "config,config_desc,commit,workload,scale,workers,position,warmup,run_idx,exit_code,"
                    "wall_sec,user_sec,sys_sec,max_rss_kb,sync_sec,imbalance,ordering_syncs,"
                    "storage_wait_ms,input_wait_ms,input_share,settle_sec,settle_timeout,"
                    "archive_mb_s,archive_fs,target_fs,matrix_id,verified\n"
                )
                # 1 warm-up run (should be silently excluded)
                f.write("base,default,c0,W1,1.0,auto,0,true,warmup_1,0,1.50,0.2,0.3,50000,0.01,1.0,0,0.1,0.2,0.05,2.0,false,2000,tmpfs,tmpfs,m1,true\n")
                # 5 valid baseline runs (with input_share = 0.20)
                for i in range(1, 6):
                    pos = (i - 1) % 2
                    f.write(f"base,default,c0,W1,1.0,auto,{pos},false,{i},0,1.0{i},0.2,0.3,50000,0.01,1.0,0,0.1,0.2,0.20,2.0,false,2000,tmpfs,tmpfs,m1,true\n")
                # 5 valid test runs (better)
                for i in range(1, 6):
                    pos = i % 2
                    f.write(f"test_better,exp,c1,W1,1.0,auto,{pos},false,{i},0,0.8{i},0.15,0.25,48000,0.01,1.0,0,0.1,0.2,0.05,2.0,false,2000,tmpfs,tmpfs,m1,true\n")
                # 1 invalid run (verified=false)
                f.write("test_better,exp,c1,W1,1.0,auto,0,false,6,0,0.80,0.15,0.25,48000,0.01,1.0,0,0.1,0.2,0.05,2.0,false,2000,tmpfs,tmpfs,m1,false\n")
                # 1 invalid run (exit_code=1)
                f.write("test_better,exp,c1,W1,1.0,auto,0,false,7,1,0.80,0.15,0.25,48000,0.01,1.0,0,0.1,0.2,0.05,2.0,false,2000,tmpfs,tmpfs,m1,true\n")

            data, excluded, first_configs, has_pos = parse_results_csv(csv_path)

            self.assertEqual(len(data["W1"]["base"]), 5)
            self.assertEqual(len(data["W1"]["test_better"]), 5)
            self.assertEqual(excluded["W1"]["test_better"], 2)
            self.assertTrue(has_pos)

            report = summarize(data, excluded, first_configs, has_position_col=has_pos, markdown=False)
            self.assertIn("DAETAR PERFORMANCE VALIDATION SUMMARY", report)
            self.assertIn("better", report)
            self.assertIn("Excluded runs due to failure", report)
            self.assertIn("2 run(s) excluded", report)
            # Item 7: Baseline input share shows real value (20.0%), not 0.0%
            self.assertIn("| base | 5 | 1.030 |", report)
            self.assertIn("20.0%", report)
            self.assertIn("Worst slowdown vs base: n/a", report)

    def test_worst_slowdown_na_when_no_value(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                f.write("config,workload,wall_sec,sync_sec,verified,exit_code\n")
                # Config with only 1 run (< 5 valid runs -> insufficient data -> w_pct not recorded)
                f.write("base,W1,1.00,0.01,true,0\n")
                f.write("test_few,W1,0.80,0.01,true,0\n")

            data, excluded, first_configs, has_pos = parse_results_csv(csv_path)
            report = summarize(data, excluded, first_configs, has_position_col=has_pos)
            # When no valid percentage was recorded, prints n/a instead of -999.0%
            self.assertIn("Worst slowdown vs base: n/a", report)

    def test_worst_slowdown_shows_slowdown_percentage(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                f.write("config,workload,wall_sec,sync_sec,verified,exit_code\n")
                for i in range(1, 6):
                    f.write(f"base,W1,1.00,0.01,true,0\n")
                    f.write(f"test_slower,W1,1.15,0.01,true,0\n")

            data, excluded, first_configs, has_pos = parse_results_csv(csv_path)
            report = summarize(data, excluded, first_configs, has_position_col=has_pos)
            self.assertIn("Worst slowdown vs base: +15.0%", report)

    def test_baseline_row_listed_first(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                f.write("config,workload,wall_sec,sync_sec,user_sec,sys_sec,max_rss_kb,verified,exit_code\n")
                # Insert zzz first in file, but specify baseline=zzz or baseline=aaa
                for i in range(1, 6):
                    f.write(f"zzz,W1,1.0{i},0.01,0.1,0.1,1000,true,0\n")
                    f.write(f"aaa,W1,0.8{i},0.01,0.1,0.1,1000,true,0\n")

            data, excluded, first_configs, has_pos = parse_results_csv(csv_path)
            # Override baseline to aaa: aaa MUST be the first row in table
            report = summarize(data, excluded, first_configs, has_position_col=has_pos, baseline_override="aaa")
            lines = [l for l in report.splitlines() if l.startswith("| aaa |") or l.startswith("| zzz |")]
            self.assertEqual(len(lines), 2)
            self.assertTrue(lines[0].startswith("| aaa |"))
            self.assertTrue(lines[1].startswith("| zzz |"))

    def test_missing_input_share_derived_and_position_na(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                # CSV without position and without input_share
                f.write("config,workload,wall_sec,input_wait_ms,sync_sec,user_sec,sys_sec,max_rss_kb,verified,exit_code\n")
                for i in range(1, 6):
                    # wall = 1.0s, input_wait = 500ms -> input_share = 0.50
                    f.write(f"base,W1,1.0,500.0,0.01,0.1,0.1,1000,true,0\n")

            data, excluded, first_configs, has_pos = parse_results_csv(csv_path)
            self.assertFalse(has_pos)
            self.assertAlmostEqual(data["W1"]["base"][0]["input_share"], 0.50)

            report = summarize(data, excluded, first_configs, has_position_col=has_pos)
            # Item 6: position effect: n/a when no position column
            self.assertIn("Position-Effect: n/a (no position column in CSV)", report)
            # Item 7: input percentage shows 50.0%
            self.assertIn("50.0%", report)

    def test_input_bound_verdict_suppression_at_90_percent(self):
        with tempfile.TemporaryDirectory() as td:
            csv_path = os.path.join(td, "results.csv")
            with open(csv_path, "w", encoding="utf-8") as f:
                f.write(
                    "config,workload,wall_sec,sync_sec,user_sec,sys_sec,max_rss_kb,input_share,verified,exit_code\n"
                )
                for i in range(1, 6):
                    f.write(f"base,W4,10.0,0.01,0.1,0.1,50000,0.05,true,0\n")
                # 95% input bound
                for i in range(1, 6):
                    f.write(f"slow_source,W4,9.0,0.01,0.1,0.1,50000,0.95,true,0\n")

            data, excluded, first_configs, has_pos = parse_results_csv(csv_path)
            report = summarize(data, excluded, first_configs, has_position_col=has_pos)
            self.assertIn("input-bound (no verdict)", report)
            self.assertIn("-10.0%", report)  # Item 5: real diff % printed even when verdict suppressed
            self.assertIn("Verdict suppressed on input-bound runs", report)

    def test_archived_csv_loading_from_fixture(self):
        # Item 8: Load real archived CSV containing historical columns
        # (archived-CSV columns that summarize.py tolerates: io_uring_writes, posix_writes)
        fixture_dir = os.path.join(os.path.dirname(__file__), "fixtures")
        fixture_csv = os.path.join(fixture_dir, "results.csv")
        self.assertTrue(os.path.isfile(fixture_csv), f"Fixture not found at {fixture_csv}")

        data, excluded, first_configs, has_pos = parse_results_csv(fixture_csv)
        self.assertTrue(has_pos)
        self.assertIn("W1", data)
        self.assertEqual(len(data["W1"]["prejail"]), 5)
        self.assertEqual(len(data["W1"]["head"]), 5)
        self.assertEqual(len(data["W1"]["head-nopar"]), 5)

        # Ensure summarize generates complete report without tracebacks
        report = summarize(data, excluded, first_configs, has_position_col=has_pos)
        self.assertIn("DAETAR PERFORMANCE VALIDATION SUMMARY", report)
        self.assertIn("| prejail | 5 |", report)
        self.assertIn("| head | 5 |", report)
        self.assertIn("| head-nopar | 5 |", report)


class TestCompareDirectories(unittest.TestCase):
    def test_compare_directories_drift_detection(self):
        with tempfile.TemporaryDirectory() as td:
            d1 = os.path.join(td, "dir1")
            d2 = os.path.join(td, "dir2")
            os.makedirs(d1)
            os.makedirs(d2)

            with open(os.path.join(d1, "results.csv"), "w", encoding="utf-8") as f:
                f.write("config,workload,wall_sec,sync_sec,verified,exit_code\n")
                for _ in range(5):
                    f.write("head,W1,1.00,0.01,true,0\n")
            with open(os.path.join(d2, "results.csv"), "w", encoding="utf-8") as f:
                f.write("config,workload,wall_sec,sync_sec,verified,exit_code\n")
                for _ in range(5):
                    f.write("head,W1,1.20,0.01,true,0\n")

            captured = io.StringIO()
            with patch("sys.stdout", captured):
                compare_directories([d1, d2])

            out = captured.getvalue()
            self.assertIn("drift (> 5%)", out)
            self.assertIn("20.0%", out)


if __name__ == "__main__":
    unittest.main()
