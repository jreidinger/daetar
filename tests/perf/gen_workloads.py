#!/usr/bin/env python3
"""Deterministic workload generator and verifier for Daetar performance validation."""

import argparse
import hashlib
import io
import json
import math
import os
import random
import sys
import tarfile

SEED = 0xDAE7A8


def get_prng(workload: str, scale: float) -> random.Random:
    prng = random.Random()
    prng.seed(f"{SEED}_{workload}_{scale}")
    return prng


def make_payload(prng: random.Random, size: int) -> bytes:
    pattern = bytes([prng.randint(0, 255) for _ in range(min(size, 64))])
    if size <= 64:
        return pattern[:size]
    repeats = (size // len(pattern)) + 1
    return (pattern * repeats)[:size]


class WorkloadRecorder:
    def __init__(self, tar):
        self.tar = tar
        self.entries = {}
        self.total_extracted_bytes = 0

    def add_dir(self, name, mode=0o755, mtime=1700000000):
        rel = os.path.normpath(name).lstrip("./")
        t = tarfile.TarInfo(name=name)
        t.type = tarfile.DIRTYPE
        t.mode = mode
        t.mtime = mtime
        self.tar.addfile(t)
        self.entries[rel] = {
            "kind": "dir",
            "size": 0,
            "mode": mode & 0o7777,
            "symlink_target": "",
            "content_sha256": "",
        }

    def add_file(self, name, data, mode=0o644, mtime=1700000000):
        rel = os.path.normpath(name).lstrip("./")
        t = tarfile.TarInfo(name=name)
        t.type = tarfile.REGTYPE
        t.size = len(data)
        t.mode = mode
        t.mtime = mtime
        self.tar.addfile(t, io.BytesIO(data))
        h = hashlib.sha256(data).hexdigest()
        self.entries[rel] = {
            "kind": "file",
            "size": len(data),
            "mode": mode & 0o7777,
            "symlink_target": "",
            "content_sha256": h,
        }
        self.total_extracted_bytes += len(data)

    def add_stream_file(self, name, size, seed_val, mode=0o644, mtime=1700000000):
        rel = os.path.normpath(name).lstrip("./")
        t = tarfile.TarInfo(name=name)
        t.type = tarfile.REGTYPE
        t.size = size
        t.mode = mode
        t.mtime = mtime

        chunk = bytes([seed_val & 0xFF] * min(size, 1024 * 1024))
        hasher = hashlib.sha256()

        class ChunkStream(io.RawIOBase):
            def __init__(self, total_size, chunk_data):
                self.remaining = total_size
                self.chunk_data = chunk_data

            def readinto(self, b):
                if self.remaining <= 0:
                    return 0
                to_read = min(len(b), len(self.chunk_data), self.remaining)
                b[:to_read] = self.chunk_data[:to_read]
                hasher.update(b[:to_read])
                self.remaining -= to_read
                return to_read

        self.tar.addfile(t, ChunkStream(size, chunk))
        self.entries[rel] = {
            "kind": "file",
            "size": size,
            "mode": mode & 0o7777,
            "symlink_target": "",
            "content_sha256": hasher.hexdigest(),
        }
        self.total_extracted_bytes += size

    def add_symlink(self, name, linkname, mode=0o777, mtime=1700000000):
        rel = os.path.normpath(name).lstrip("./")
        t = tarfile.TarInfo(name=name)
        t.type = tarfile.SYMTYPE
        t.linkname = linkname
        t.mode = mode
        t.mtime = mtime
        self.tar.addfile(t)
        self.entries[rel] = {
            "kind": "symlink",
            "size": 0,
            "mode": mode & 0o7777,
            "symlink_target": linkname,
            "content_sha256": "",
        }

    def add_hardlink(self, name, target, mode=0o644, mtime=1700000000):
        rel = os.path.normpath(name).lstrip("./")
        t = tarfile.TarInfo(name=name)
        t.type = tarfile.LNKTYPE
        t.linkname = target
        t.mode = mode
        t.mtime = mtime
        self.tar.addfile(t)

        target_rel = os.path.normpath(target).lstrip("./")
        target_info = self.entries.get(target_rel, {
            "kind": "file",
            "size": 0,
            "mode": mode & 0o7777,
            "symlink_target": "",
            "content_sha256": hashlib.sha256(b"").hexdigest(),
        })

        self.entries[rel] = {
            "kind": "file",
            "size": target_info["size"],
            "mode": target_info["mode"],
            "symlink_target": "",
            "content_sha256": target_info["content_sha256"],
        }
        self.total_extracted_bytes += target_info["size"]

    def compute_digest(self):
        sorted_keys = sorted(self.entries.keys())
        hasher = hashlib.sha256()
        for k in sorted_keys:
            e = self.entries[k]
            row = f"{k}\t{e['kind']}\t{e['size']}\t{e['mode']:o}\t{e['symlink_target']}\t{e['content_sha256']}\n"
            hasher.update(row.encode("utf-8"))
        return hasher.hexdigest()


def generate_w1(rec: WorkloadRecorder, scale: float, prng: random.Random):
    num_dirs = max(1, int(20000 * scale))
    files_per_dir = 5
    for d in range(num_dirs):
        dname = f"d_{d:05d}"
        rec.add_dir(dname, mode=0o755)
        for f in range(files_per_dir):
            fname = f"{dname}/f_{f}.txt"
            size = prng.randint(1024, 16384)
            data = make_payload(prng, size)
            rec.add_file(fname, data, mode=0o644)


def generate_w2(rec: WorkloadRecorder, scale: float, prng: random.Random):
    total_files = max(10, int(100000 * scale))
    rec.add_dir("flat", mode=0o755)
    for i in range(total_files):
        fname = f"flat/file_{i:06d}.dat"
        size = prng.randint(512, 4096)
        data = make_payload(prng, size)
        rec.add_file(fname, data, mode=0o644)


def generate_w3(rec: WorkloadRecorder, scale: float, prng: random.Random):
    total_entries = max(20, int(50000 * scale))
    dirs = ["bin", "etc", "lib64", "usr", "usr/bin", "usr/lib64", "usr/share", "var", "var/log"]
    for d in dirs:
        rec.add_dir(d, mode=0o755)

    created_files = []
    for i in range(total_entries):
        parent = prng.choice(dirs)
        fname = f"{parent}/node_{i}"
        r = prng.random()

        if r < 0.10 and created_files:
            target = prng.choice(created_files)
            rel_target = os.path.relpath(target, parent)
            rec.add_symlink(fname, rel_target, mode=0o777)
        elif r < 0.15 and created_files:
            target = prng.choice(created_files)
            rec.add_hardlink(fname, target, mode=0o644)
        else:
            size = int(math.exp(prng.gauss(8.3, 1.2)))
            size = max(10, min(size, 4 * 1024 * 1024))
            data = make_payload(prng, size)
            mode = 0o755 if "bin" in parent else 0o644
            rec.add_file(fname, data, mode=mode)
            created_files.append(fname)


def generate_w4(rec: WorkloadRecorder, scale: float, prng: random.Random):
    total_files = max(4, int(20000 * scale))
    for i in range(total_files):
        d_idx = i % 100
        dname = f"chunks_{d_idx:02d}"
        if i < 100:
            rec.add_dir(dname, mode=0o755)

        fname = f"{dname}/chunked_{i}.bin"
        size = prng.randint(65 * 1024, 2 * 1024 * 1024)
        data = make_payload(prng, size)
        rec.add_file(fname, data, mode=0o644)


def generate_w5(rec: WorkloadRecorder, scale: float, prng: random.Random):
    sizes = [
        int(16 * 1024 * 1024 * scale),
        int(64 * 1024 * 1024 * scale),
        int(256 * 1024 * 1024 * scale),
    ]
    for idx, s in enumerate(sizes):
        if s <= 0:
            s = 64 * 1024
        fname = f"large_{idx}_{s//(1024*1024)}MB.dat"
        rec.add_stream_file(fname, s, prng.randint(0, 255), mode=0o644)


def generate_w6(rec: WorkloadRecorder, scale: float, prng: random.Random):
    num_dirs = max(5, int(200000 * scale))
    for d in range(num_dirs):
        dname = f"meta_{d:06d}"
        rec.add_dir(dname, mode=0o755)
        fname = f"{dname}/t.dat"
        rec.add_file(fname, b"tiny_data\n", mode=0o644)


WORKLOADS = {
    "W1": generate_w1,
    "W2": generate_w2,
    "W3": generate_w3,
    "W4": generate_w4,
    "W5": generate_w5,
    "W6": generate_w6,
}


def cmd_generate(args):
    wl = args.workload.upper()
    if wl not in WORKLOADS:
        sys.exit(f"Unknown workload: {wl}. Available: {list(WORKLOADS.keys())}")

    prng = get_prng(wl, args.scale)
    out_path = args.output
    expected_path = out_path + ".expected"

    print(f"Generating {wl} (scale={args.scale}) to {out_path}...")
    with tarfile.open(out_path, "w") as tar:
        rec = WorkloadRecorder(tar)
        WORKLOADS[wl](rec, args.scale, prng)

    tree_digest = rec.compute_digest()
    expected_data = {
        "workload": wl,
        "scale": args.scale,
        "tree_digest": tree_digest,
        "total_extracted_bytes": rec.total_extracted_bytes,
        "item_count": len(rec.entries),
        "entries": rec.entries,
    }

    with open(expected_path, "w", encoding="utf-8") as ef:
        json.dump(expected_data, ef, indent=2)

    size_mb = os.path.getsize(out_path) / (1024 * 1024)
    extracted_mb = rec.total_extracted_bytes / (1024 * 1024)
    print(f"Generated {out_path}: {size_mb:.2f} MB (extracted: {extracted_mb:.2f} MB across {len(rec.entries)} items)")
    print(f"Wrote canonical tree expected digest to {expected_path} (digest: {tree_digest[:16]}...)")


def collect_actual_tree(target_dir):
    actual = {}
    total_bytes = 0
    for root, dirs, files in os.walk(target_dir):
        for d in dirs:
            abs_d = os.path.join(root, d)
            rel = os.path.relpath(abs_d, target_dir)
            st = os.lstat(abs_d)
            actual[rel] = {
                "kind": "dir",
                "size": 0,
                "mode": st.st_mode & 0o7777,
                "symlink_target": "",
                "content_sha256": "",
            }
        for f in files:
            abs_f = os.path.join(root, f)
            rel = os.path.relpath(abs_f, target_dir)
            st = os.lstat(abs_f)
            if os.path.islink(abs_f):
                actual[rel] = {
                    "kind": "symlink",
                    "size": 0,
                    "mode": st.st_mode & 0o7777,
                    "symlink_target": os.readlink(abs_f),
                    "content_sha256": "",
                }
            else:
                h = hashlib.sha256()
                with open(abs_f, "rb") as fp:
                    while chunk := fp.read(65536):
                        h.update(chunk)
                actual[rel] = {
                    "kind": "file",
                    "size": st.st_size,
                    "mode": st.st_mode & 0o7777,
                    "symlink_target": "",
                    "content_sha256": h.hexdigest(),
                }
                total_bytes += st.st_size
    return actual, total_bytes


def cmd_verify(args):
    target = args.dir
    if not os.path.isdir(target):
        sys.exit(f"Target directory does not exist: {target}")

    actual_entries, total_bytes = collect_actual_tree(target)

    # Compute actual digest
    sorted_keys = sorted(actual_entries.keys())
    hasher = hashlib.sha256()
    for k in sorted_keys:
        e = actual_entries[k]
        row = f"{k}\t{e['kind']}\t{e['size']}\t{e['mode']:o}\t{e['symlink_target']}\t{e['content_sha256']}\n"
        hasher.update(row.encode("utf-8"))
    actual_digest = hasher.hexdigest()

    if not args.expected:
        print(f"Computed tree digest for {target}: {actual_digest} ({len(actual_entries)} items, no --expected specified)")
        sys.exit(0)

    if not os.path.isfile(args.expected):
        sys.exit(f"Expected file not found: {args.expected}")

    with open(args.expected, "r", encoding="utf-8") as ef:
        expected_meta = json.load(ef)

    expected_digest = expected_meta["tree_digest"]
    expected_entries = expected_meta.get("entries", {})

    if actual_digest == expected_digest:
        print(f"Verification OK: tree digest matches expected {expected_digest[:16]}... ({len(actual_entries)} items)")
        sys.exit(0)

    # Digest mismatch: print diff summary
    print("\n" + "!" * 70)
    print(f"VERIFICATION FAILURE: digest mismatch on {target}")
    print(f"Expected: {expected_digest}")
    print(f"Actual:   {actual_digest}")
    print("!" * 70)

    expected_set = set(expected_entries.keys())
    actual_set = set(actual_entries.keys())

    missing = sorted(list(expected_set - actual_set))
    extra = sorted(list(actual_set - expected_set))

    print(f"Missing items: {len(missing)}")
    for m in missing[:10]:
        print(f"  - missing: {m} ({expected_entries[m]})")
    if len(missing) > 10:
        print(f"  ... and {len(missing) - 10} more missing")

    print(f"Extra items:   {len(extra)}")
    for x in extra[:10]:
        print(f"  + extra:   {x} ({actual_entries[x]})")
    if len(extra) > 10:
        print(f"  ... and {len(extra) - 10} more extra")

    common = expected_set & actual_set
    mismatches = []
    for k in common:
        exp = expected_entries[k]
        act = actual_entries[k]
        diffs = []
        if exp["kind"] != act["kind"]:
            diffs.append(f"kind expected {exp['kind']} != actual {act['kind']}")
        if exp["size"] != act["size"]:
            diffs.append(f"size expected {exp['size']} != actual {act['size']}")
        if exp["mode"] != act["mode"]:
            diffs.append(f"mode expected {exp['mode']:o} != actual {act['mode']:o}")
        if exp["symlink_target"] != act["symlink_target"]:
            diffs.append(f"symlink_target expected {exp['symlink_target']} != actual {act['symlink_target']}")
        if exp["content_sha256"] != act["content_sha256"]:
            diffs.append(f"content sha256 mismatch")
        if diffs:
            mismatches.append((k, diffs))

    print(f"Attribute/content mismatches: {len(mismatches)}")
    for k, diffs in mismatches[:10]:
        print(f"  * {k}: {', '.join(diffs)}")
    if len(mismatches) > 10:
        print(f"  ... and {len(mismatches) - 10} more mismatches")

    sys.exit(1)


def main():
    parser = argparse.ArgumentParser(description="Daetar Workload Generator & Verifier")
    subparsers = parser.add_subparsers(dest="command", required=True)

    gen_p = subparsers.add_parser("generate", help="Generate a workload tarball and expected digest")
    gen_p.add_argument("--workload", required=True, choices=["W1", "W2", "W3", "W4", "W5", "W6"])
    gen_p.add_argument("--output", required=True, help="Path to output uncompressed tar")
    gen_p.add_argument("--scale", type=float, default=1.0, help="Scaling factor (default: 1.0)")

    ver_p = subparsers.add_parser("verify", help="Compute canonical verification hash of extracted directory")
    ver_p.add_argument("--dir", required=True, help="Path to extracted directory")
    ver_p.add_argument("--expected", help="Path to .expected metadata file generated during workload creation")

    args = parser.parse_args()
    if args.command == "generate":
        cmd_generate(args)
    elif args.command == "verify":
        cmd_verify(args)


if __name__ == "__main__":
    main()
