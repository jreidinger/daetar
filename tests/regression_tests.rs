//! Regression tests for security and robustness defects found in the code review.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{extract, test_cli, TarBuilder};
use daetar::buffer_pool::ChunkPool;
use daetar::cli::{Cli, FatSymlinkPolicy, IoProfileMode};
use daetar::extractor::Extractor;
use daetar::memory::MemoryBudget;
use daetar::metadata::FileMetadata;
use daetar::profiler::MountTable;
use daetar::stats::{ExtractionStats, OpCounters};
use daetar::task::{ExtractTask, TaskPayload};
use daetar::timestamp::Timestamp;
use daetar::worker::WorkerPool;
use tempfile::tempdir;

/// An archive symlink pointing outside `--target` must never let a later entry write there.
fn assert_symlink_escape_blocked(link_target: &str, outside: &std::path::Path) {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .symlink("escape", link_target)
        .file("escape/pwned.txt", b"owned", 0o644)
        .build();

    // Extraction may either fail or confine the write inside the root; it must not escape.
    let _ = extract(target.path(), tar);

    assert!(
        !outside.join("pwned.txt").exists(),
        "file was written outside --target through symlink -> {link_target}"
    );
}

#[test]
fn symlinked_parent_with_absolute_target_does_not_escape() {
    let outside = tempdir().unwrap();
    assert_symlink_escape_blocked(outside.path().to_str().unwrap(), outside.path());
}

#[test]
fn symlinked_parent_with_relative_target_does_not_escape() {
    let outside = tempdir().unwrap();
    let target = tempdir().unwrap();
    // Relative link from <target>/escape to the outside dir, expressed via a shared ancestor.
    let rel = pathdiff(outside.path(), target.path());
    let tar = TarBuilder::new()
        .symlink("escape", &rel)
        .file("escape/pwned.txt", b"owned", 0o644)
        .build();
    let _ = extract(target.path(), tar);
    assert!(!outside.path().join("pwned.txt").exists());
}

/// `outside` expressed relative to `base`, e.g. `../../tmp/xyz`.
fn pathdiff(outside: &std::path::Path, base: &std::path::Path) -> String {
    let ups = base.components().count();
    let mut s = "../".repeat(ups);
    s.push_str(outside.strip_prefix("/").unwrap().to_str().unwrap());
    s
}

/// When a worker fails, every chunk still queued for it must be returned to the pool.
/// Otherwise the reader thread deadlocks in `ChunkPool::checkout`.
#[test]
fn failed_worker_returns_queued_chunks() {
    let dir = tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, b"i am a file, not a directory").unwrap();

    let pool = ChunkPool::new(16, 64 * 1024);
    let root = Arc::new(daetar::rootfs::RootDir::open(dir.path()).unwrap());
    let ops = Arc::new(OpCounters::default());
    let (workers, txs) = WorkerPool::spawn(1, 16, root, ops);

    let meta = || FileMetadata {
        uid: 0,
        gid: 0,
        mode: 0o644,
        mtime: Timestamp::from_secs(0),
        xattrs: HashMap::new(),
        policy: Default::default(),
    };
    // Every destination lives below a regular file, so the first creation fails.
    for i in 0..8 {
        let mut chunk = pool.checkout();
        chunk.set_len(1);
        txs[0]
            .send(ExtractTask::SmallFile {
                dest_path: blocker.join(format!("child{i}")),
                payload: TaskPayload::Single(chunk),
                metadata: meta(),
            })
            .ok();
    }
    drop(txs);

    assert!(workers.drain().is_err());
    assert_eq!(
        pool.active_checkouts(),
        0,
        "chunks leaked after worker failure"
    );
}

#[test]
fn failed_worker_surfaces_real_error_through_extractor() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .file("blocker", b"i am a regular file", 0o644)
        .file("blocker/child.txt", b"cannot be created", 0o644)
        .build();

    let target_path = target.path().to_path_buf();
    let handle = std::thread::spawn(move || {
        let mut cli = test_cli(&target_path);
        cli.workers = Some(1);
        let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
        let mounts = MountTable::discover(&cli.target, cli.io_profile).unwrap();
        Extractor::new(&cli, &budget, &mounts, ExtractionStats::new())
            .extract(std::io::Cursor::new(tar))
    });

    let res = handle.join().expect("extraction thread must not panic");
    let failure = res.unwrap_err();
    let msg = failure.to_string();

    assert_ne!(msg, "worker thread failed");
    assert!(
        msg.contains("blocker") || msg.contains("child.txt"),
        "error message should name the offending path: {msg}"
    );
    assert_eq!(
        failure.raw_os_error(),
        Some(rustix::io::Errno::NOTDIR.raw_os_error())
    );
}

#[test]
fn mid_stream_failure_cleans_up_workers_and_chunks() {
    let target = tempdir().unwrap();
    let content1 = vec![0x11u8; 1024];
    let content_multi = vec![0x22u8; 150 * 1024]; // 150 KiB (> 64 KiB, multi-chunk)
    let content2 = vec![0x33u8; 2048];
    let content3 = vec![0x44u8; 512];

    let tar = TarBuilder::new()
        .file("file1.txt", &content1, 0o644)
        .file("multi_chunk.bin", &content_multi, 0o644)
        .file("file2.txt", &content2, 0o644)
        .file("file3.txt", &content3, 0o644)
        .raw_path_file(b"../evil.txt", b"evil", 0o644)
        .file("never_reached.txt", b"never", 0o644)
        .build();

    let failure = extract(target.path(), tar).unwrap_err();
    assert_eq!(failure.kind(), std::io::ErrorKind::PermissionDenied);

    // After failure return, workers are joined and every file queued before the failure
    // was completely written to disk.
    assert_eq!(
        std::fs::read(target.path().join("file1.txt")).unwrap(),
        content1
    );
    assert_eq!(
        std::fs::read(target.path().join("multi_chunk.bin")).unwrap(),
        content_multi
    );
    assert_eq!(
        std::fs::read(target.path().join("file2.txt")).unwrap(),
        content2
    );
    assert_eq!(
        std::fs::read(target.path().join("file3.txt")).unwrap(),
        content3
    );

    // Entries at and after the error were not written
    let outside_path = target.path().parent().unwrap().join("evil.txt");
    assert!(!outside_path.exists());
    assert!(!target.path().join("never_reached.txt").exists());
}

#[test]
fn test_invalid_checksum_header_field_is_rejected() {
    let target = tempdir().unwrap();
    let mut tar = TarBuilder::new()
        .file("first.txt", b"ok", 0o644)
        .file("corrupt.txt", b"payload", 0o644)
        .build();

    // Corrupt checksum of corrupt.txt
    if let Some(pos) = tar.windows(11).position(|w| w == b"corrupt.txt") {
        let header_start = (pos / 512) * 512;
        tar[header_start + 148..header_start + 156].copy_from_slice(b"999999\0 ");
    }

    let err = extract(target.path(), tar).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    let msg = err.to_string();
    assert!(
        msg.contains("corrupt.txt") || msg.contains("checksum") || msg.contains("header"),
        "error should name entry or indicate header error: {msg}"
    );
    assert!(target.path().join("first.txt").exists());
    assert!(!target.path().join("corrupt.txt").exists());
}

#[test]
fn test_truncated_archives_fail_cleanly() {
    // 1. Truncated halfway through a small file
    let target1 = tempdir().unwrap();
    let tar1 = TarBuilder::new()
        .file("good.txt", b"good content", 0o644)
        .file("truncated.txt", &[0xAAu8; 1024], 0o644)
        .file("unreached.txt", b"unreached", 0o644)
        .build();
    // Cut 500 bytes into truncated.txt payload
    let cut_pos = 512 + 512 + 500; // 512 (good header) + 512 (good body) + 512 (trunc header) + 500
    let truncated_tar = tar1[..cut_pos].to_vec();
    let err1 = extract(target1.path(), truncated_tar).unwrap_err();
    assert!(
        matches!(
            err1.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
        ),
        "kind was {:?}",
        err1.kind()
    );
    assert!(target1.path().join("good.txt").exists());
    assert!(!target1.path().join("unreached.txt").exists());

    // 2. Truncated halfway through a 512-byte header block
    let target2 = tempdir().unwrap();
    let tar2 = TarBuilder::new()
        .file("good.txt", b"good", 0o644)
        .file("bad.txt", b"bad", 0o644)
        .build();
    let cut_header = 512 + 512 + 250; // halfway through bad.txt header
    let err2 = extract(target2.path(), tar2[..cut_header].to_vec()).unwrap_err();
    assert!(
        matches!(
            err2.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
        ),
        "kind was {:?}",
        err2.kind()
    );
    assert!(target2.path().join("good.txt").exists());
    assert!(!target2.path().join("bad.txt").exists());
}

#[test]
fn test_declared_size_exceeding_stream_eof() {
    let target = tempdir().unwrap();
    let mut builder = tar::Builder::new(Vec::new());

    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Regular);
    h.set_size(10 * 1024 * 1024); // Declared: 10 MiB
    h.set_mode(0o644);
    h.set_cksum();
    // Only write 64 KiB of data instead of 10 MiB
    let short_data = vec![0x55u8; 64 * 1024];
    builder
        .append_data(&mut h, "declared_big.bin", std::io::Cursor::new(short_data))
        .unwrap();

    let tar_bytes = builder.into_inner().unwrap();
    let err = extract(target.path(), tar_bytes).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[test]
fn test_random_garbage_at_front_rejected() {
    let target = tempdir().unwrap();
    let garbage = vec![0xFEu8; 512];
    let err = extract(target.path(), garbage).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    let msg = err.to_string();
    assert!(
        msg.len() <= 300,
        "error message should remain bounded: {msg}"
    );
}

#[test]
fn test_clean_trailing_zero_blocks_vs_abrupt_eof() {
    let content = b"file content without trailing zero blocks";

    // 1. Clean archive with trailing 1024 zero bytes
    let target_clean = tempdir().unwrap();
    let tar_clean = TarBuilder::new().file("clean.txt", content, 0o644).build();
    let stats_clean = extract(target_clean.path(), tar_clean).unwrap();
    assert_eq!(stats_clean.small_files_count, 1);
    assert_eq!(
        std::fs::read(target_clean.path().join("clean.txt")).unwrap(),
        content
    );

    // 2. Abrupt archive ending immediately after file data block (no trailing zeros)
    let target_abrupt = tempdir().unwrap();
    let tar_abrupt = TarBuilder::new().file("abrupt.txt", content, 0o644).build()[..1024].to_vec(); // 512 header + 512 padded data
    let stats_abrupt = extract(target_abrupt.path(), tar_abrupt).unwrap();
    assert_eq!(stats_abrupt.small_files_count, 1);
    assert_eq!(
        std::fs::read(target_abrupt.path().join("abrupt.txt")).unwrap(),
        content
    );
}

#[test]
fn test_archive_fuzz_mutation() {
    fn xorshift(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    let base_tar = TarBuilder::new()
        .file("f1.txt", b"hello world 1", 0o644)
        .file("f2.txt", &[0x42; 2048], 0o644)
        .dir("sub", 0o755)
        .file("sub/f3.txt", b"nested", 0o644)
        .build();

    let mut seed: u64 = 0x1234_5678_9ABC_DEF0;

    for iter in 0..200 {
        let mut mutated = base_tar.clone();
        let flips = (xorshift(&mut seed) % 5) + 1;
        for _ in 0..flips {
            let pos = (xorshift(&mut seed) as usize) % mutated.len();
            let val = (xorshift(&mut seed) & 0xFF) as u8;
            mutated[pos] ^= val;
        }

        let target = tempdir().unwrap();
        let target_path = target.path().to_path_buf();
        let current_seed = seed;

        let handle = std::thread::spawn(move || extract(&target_path, mutated));

        // Join with timeout to ensure no hangs
        let start = std::time::Instant::now();
        while !handle.is_finished() {
            if start.elapsed() > std::time::Duration::from_secs(2) {
                panic!("mutation test timed out at iteration {iter} with seed {current_seed:#x}");
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        let res = handle.join().expect("extraction thread must not panic");
        // Must never escape root
        let outside_file = target.path().parent().unwrap().join("escaped.txt");
        assert!(!outside_file.exists());
        let _ = res;
    }
}

#[test]
fn test_stress_many_files_in_directories() {
    let mut builder = TarBuilder::new();
    for d in 0..50 {
        let dir_name = format!("stress_dir_{d:02}");
        builder = builder.dir(&dir_name, 0o755);
        for f in 0..40 {
            let content = format!("content_{d}_{f}\n").into_bytes();
            builder = builder.file(&format!("{dir_name}/f_{f}.txt"), &content, 0o644);
        }
    }
    let tar_bytes = builder.build();

    // Test with 8 workers and 1 worker, repeated into fresh targets
    for &workers in &[Some(8), Some(1)] {
        for repeat in 0..2 {
            let target = tempdir().unwrap();
            let cli = Cli {
                target: target.path().to_path_buf(),
                fat_symlinks: FatSymlinkPolicy::Error,
                memory_limit: "auto".to_string(),
                workers,
                io_profile: IoProfileMode::Auto,
                stats: false,
            };
            let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
            let mounts = MountTable::discover(&cli.target, cli.io_profile).unwrap();
            let stats = Extractor::new(&cli, &budget, &mounts, ExtractionStats::new())
                .extract(std::io::Cursor::new(tar_bytes.clone()))
                .unwrap();

            assert_eq!(
                stats.small_files_count, 2000,
                "all 2000 files extracted on repeat {repeat}"
            );
            assert_eq!(
                std::fs::read(target.path().join("stress_dir_00/f_0.txt")).unwrap(),
                b"content_0_0\n"
            );
            assert_eq!(
                std::fs::read(target.path().join("stress_dir_49/f_39.txt")).unwrap(),
                b"content_49_39\n"
            );
        }
    }
}

#[test]
fn test_nested_small_files_without_directory_entries() {
    let tar_bytes = TarBuilder::new()
        .file("a/b/c/f.txt", b"nested payload\n", 0o644)
        .file("x/y/z/w/f2.txt", b"deeper payload\n", 0o644)
        .build();

    let target = tempdir().unwrap();
    let cli = Cli {
        target: target.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: Some(2),
        io_profile: IoProfileMode::Auto,
        stats: false,
    };
    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mounts = MountTable::discover(&cli.target, cli.io_profile).unwrap();
    Extractor::new(&cli, &budget, &mounts, ExtractionStats::new())
        .extract(std::io::Cursor::new(tar_bytes))
        .unwrap();

    assert_eq!(
        std::fs::read(target.path().join("a/b/c/f.txt")).unwrap(),
        b"nested payload\n"
    );
    assert_eq!(
        std::fs::read(target.path().join("x/y/z/w/f2.txt")).unwrap(),
        b"deeper payload\n"
    );
}

#[test]
fn test_small_file_blocked_parent_fails_cleanly() {
    let tar_bytes = TarBuilder::new()
        .file("blocked", b"regular file blocking directory\n", 0o644)
        .file("blocked/child.txt", b"should fail\n", 0o644)
        .build();

    let target = tempdir().unwrap();
    let cli = Cli {
        target: target.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: Some(2),
        io_profile: IoProfileMode::Auto,
        stats: false,
    };
    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mounts = MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let res = Extractor::new(&cli, &budget, &mounts, ExtractionStats::new())
        .extract(std::io::Cursor::new(tar_bytes));

    let err = res.unwrap_err();
    let err_str = err.to_string();
    assert!(
        err_str.contains("blocked/child.txt") || err_str.contains("blocked"),
        "error must carry offending path: {err_str}"
    );
}

#[test]
fn test_small_file_replaced_paths_file_then_dir_and_reverse() {
    let tar_bytes = TarBuilder::new()
        // File replaced by directory
        .file("file_to_dir", b"initial file\n", 0o644)
        .dir("file_to_dir", 0o755)
        .file("file_to_dir/sub.txt", b"subfile\n", 0o644)
        // Directory replaced by file
        .dir("dir_to_file", 0o755)
        .file("dir_to_file", b"new file replacing dir\n", 0o644)
        .build();

    let target = tempdir().unwrap();
    let cli = Cli {
        target: target.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: Some(2),
        io_profile: IoProfileMode::Auto,
        stats: false,
    };
    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mounts = MountTable::discover(&cli.target, cli.io_profile).unwrap();
    Extractor::new(&cli, &budget, &mounts, ExtractionStats::new())
        .extract(std::io::Cursor::new(tar_bytes))
        .unwrap();

    assert!(target.path().join("file_to_dir").is_dir());
    assert_eq!(
        std::fs::read(target.path().join("file_to_dir/sub.txt")).unwrap(),
        b"subfile\n"
    );
    assert!(target.path().join("dir_to_file").is_file());
    assert_eq!(
        std::fs::read(target.path().join("dir_to_file")).unwrap(),
        b"new file replacing dir\n"
    );
}

#[test]
fn test_symlink_and_large_file_nested_without_directory_entries() {
    let budget = MemoryBudget::compute("32M").unwrap();
    let large_size = budget.big_buffer_size + 1024;
    let large_payload = vec![0x99u8; large_size];

    let tar_bytes = TarBuilder::new()
        .symlink("nested/sym/target.txt", "nonexistent_target")
        .file("nested/large/big.bin", &large_payload, 0o644)
        .build();

    let target = tempdir().unwrap();
    let cli = Cli {
        target: target.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "32M".to_string(),
        workers: Some(2),
        io_profile: IoProfileMode::Auto,
        stats: false,
    };
    let mounts = MountTable::discover(&cli.target, cli.io_profile).unwrap();
    Extractor::new(&cli, &budget, &mounts, ExtractionStats::new())
        .extract(std::io::Cursor::new(tar_bytes))
        .unwrap();

    let sym_path = target.path().join("nested/sym/target.txt");
    assert!(sym_path.is_symlink());
    assert_eq!(
        std::fs::read_link(&sym_path).unwrap(),
        std::path::PathBuf::from("nonexistent_target")
    );

    let large_path = target.path().join("nested/large/big.bin");
    assert!(large_path.is_file());
    assert_eq!(
        std::fs::metadata(&large_path).unwrap().len(),
        large_size as u64
    );
    assert_eq!(std::fs::read(&large_path).unwrap(), large_payload);
}
