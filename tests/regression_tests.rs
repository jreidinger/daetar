//! Regression tests for security and robustness defects found in the code review.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{extract, test_cli, TarBuilder};
use daetar::buffer_pool::ChunkPool;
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
    let (workers, txs) = WorkerPool::spawn(1, 16, root, false, ops);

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
    assert_eq!(failure.raw_os_error(), Some(libc::ENOTDIR));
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
