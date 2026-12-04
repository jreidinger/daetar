#!/usr/bin/env python3
"""Execution and telemetry parsing helper for Daetar benchmark runner."""

import argparse
import os
import re
import resource
import subprocess
import sys
import time


def parse_duration_ms(val_str: str) -> float:
    """Parses human-readable duration strings from Daetar telemetry into milliseconds.

    Supports: ns, µs, us, ms, s, and 0.
    """
    if not val_str:
        return 0.0
    val_str = val_str.strip()
    if val_str in ("0", "0ns", "0ms", "0s"):
        return 0.0

    match = re.match(r"^([0-9.]+)\s*(ns|µs|us|ms|s)$", val_str)
    if not match:
        try:
            return float(val_str)
        except ValueError:
            return 0.0

    number = float(match.group(1))
    unit = match.group(2)

    if unit == "ns":
        return number / 1_000_000.0
    elif unit in ("µs", "us"):
        return number / 1_000.0
    elif unit == "ms":
        return number
    elif unit == "s":
        return number * 1_000.0
    return 0.0


def parse_telemetry(stderr_text: str):
    """Extracts telemetry metrics from Daetar --stats output."""
    imbalance = 1.0
    io_uring_writes = 0
    posix_writes = 0
    ordering_syncs = 0
    storage_wait_ms = 0.0
    input_wait_ms = 0.0

    for line in stderr_text.splitlines():
        line = line.strip()
        if "imbalance:" in line:
            m = re.search(r"imbalance:\s*([0-9.]+)x?", line)
            if m:
                imbalance = float(m.group(1))
        elif line.startswith("Write Backend:"):
            # e.g., "Write Backend: 3200 io_uring, 61772 POSIX"
            m = re.search(r"([0-9]+)\s+io_uring,\s+([0-9]+)\s+POSIX", line)
            if m:
                io_uring_writes = int(m.group(1))
                posix_writes = int(m.group(2))
        elif line.startswith("Ordering Barriers:"):
            # e.g., "Ordering Barriers: 0 (0ns)"
            m = re.search(r"Ordering Barriers:\s*([0-9]+)", line)
            if m:
                ordering_syncs = int(m.group(1))
        elif "Waiting for storage:" in line:
            # e.g., "Waiting for storage: 12.45ms"
            m = re.search(r"Waiting for storage:\s*([0-9.]+[a-zA-Zµ]+)", line)
            if m:
                storage_wait_ms = parse_duration_ms(m.group(1))
        elif "Waiting for input:" in line:
            # e.g., "Waiting for input: 350.21ms"
            m = re.search(r"Waiting for input:\s*([0-9.]+[a-zA-Zµ]+)", line)
            if m:
                input_wait_ms = parse_duration_ms(m.group(1))

    return {
        "imbalance": imbalance,
        "io_uring_writes": io_uring_writes,
        "posix_writes": posix_writes,
        "ordering_syncs": ordering_syncs,
        "storage_wait_ms": storage_wait_ms,
        "input_wait_ms": input_wait_ms,
    }


def run_benchmark(bin_path, tarball_path, target_path, log_path, extra_args):
    """Executes the extraction process, capturing exact timings and telemetry."""
    cmd = [bin_path, "--target", target_path] + extra_args

    with open(tarball_path, "rb") as tar_fp:
        u0 = resource.getrusage(resource.RUSAGE_CHILDREN)
        t0 = time.perf_counter()
        proc = subprocess.run(
            cmd,
            stdin=tar_fp,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        t1 = time.perf_counter()
        u1 = resource.getrusage(resource.RUSAGE_CHILDREN)

    # Measure time to durable
    t_sync0 = time.perf_counter()
    os.sync()
    t_sync1 = time.perf_counter()

    wall_sec = t1 - t0
    user_sec = u1.ru_utime - u0.ru_utime
    sys_sec = u1.ru_stime - u0.ru_stime
    max_rss_kb = u1.ru_maxrss
    sync_sec = t_sync1 - t_sync0

    stderr_text = proc.stderr.decode("utf-8", errors="replace")
    with open(log_path, "w", encoding="utf-8") as lf:
        lf.write(stderr_text)

    stats = parse_telemetry(stderr_text)

    has_stats = "Waiting for input:" in stderr_text
    input_share = ""
    if has_stats and wall_sec > 0:
        input_share = f"{(stats['input_wait_ms'] / (wall_sec * 1000.0)):.4f}"

    return {
        "exit_code": proc.returncode,
        "wall_sec": wall_sec,
        "user_sec": user_sec,
        "sys_sec": sys_sec,
        "max_rss_kb": max_rss_kb,
        "sync_sec": sync_sec,
        "input_share": input_share,
        **stats,
    }


def main():
    parser = argparse.ArgumentParser(description="Runner helper")
    parser.add_argument("--bin", required=True)
    parser.add_argument("--tarball", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--log", required=True)

    args, extra_args = parser.parse_known_args()
    res = run_benchmark(args.bin, args.tarball, args.target, args.log, extra_args)

    # Print comma-separated output
    print(
        f"{res['exit_code']},{res['wall_sec']:.6f},{res['user_sec']:.6f},{res['sys_sec']:.6f},"
        f"{res['max_rss_kb']},{res['sync_sec']:.6f},{res['imbalance']:.2f},"
        f"{res['io_uring_writes']},{res['posix_writes']},{res['ordering_syncs']},"
        f"{res['storage_wait_ms']:.3f},{res['input_wait_ms']:.3f},{res['input_share']}"
    )


if __name__ == "__main__":
    main()
