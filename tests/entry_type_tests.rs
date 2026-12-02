//! Handling of tar entry types beyond plain files, directories and links.

mod common;

use std::os::unix::fs::FileTypeExt;

use common::{extract, TarBuilder};
use tar::EntryType;
use tempfile::tempdir;

#[test]
fn fifo_is_created_as_a_fifo() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new().special("run/pipe", EntryType::Fifo, 0o600, 0, 0).build();

    let stats = extract(target.path(), tar).unwrap();

    let ft = std::fs::symlink_metadata(target.path().join("run/pipe")).unwrap().file_type();
    assert!(ft.is_fifo(), "FIFO entry must not become a regular file");
    assert_eq!((stats.special_nodes_count, stats.special_nodes_failed), (1, 0));
}

#[test]
fn device_node_failure_warns_and_extraction_continues() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .special("dev/null", EntryType::Char, 0o666, 1, 3)
        .special("dev/sda", EntryType::Block, 0o660, 8, 0)
        .file("after.txt", b"still extracted", 0o644)
        .build();

    let stats = extract(target.path(), tar).expect("device failures must not abort extraction");

    assert_eq!(std::fs::read(target.path().join("after.txt")).unwrap(), b"still extracted");
    assert_eq!(stats.special_nodes_count, 2);
    if nix::unistd::geteuid().is_root() {
        assert_eq!(stats.special_nodes_failed, 0);
        let ft = std::fs::symlink_metadata(target.path().join("dev/null")).unwrap().file_type();
        assert!(ft.is_char_device());
    } else {
        assert_eq!(stats.special_nodes_failed, 2);
        // A failed device must not leave a bogus regular file behind.
        assert!(!target.path().join("dev/null").exists());
    }
}

#[test]
fn continuous_and_unknown_typeflags_are_regular_files() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .typed("contiguous", EntryType::Continuous, b"contiguous data", 0o644)
        .typed("mystery", EntryType::new(b'Z'), b"unknown type data", 0o600)
        .build();

    extract(target.path(), tar).unwrap();

    assert_eq!(std::fs::read(target.path().join("contiguous")).unwrap(), b"contiguous data");
    assert_eq!(std::fs::read(target.path().join("mystery")).unwrap(), b"unknown type data");
}

#[test]
fn pax_global_header_is_not_extracted_as_a_file() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .typed("pax_global_header", EntryType::XGlobalHeader, b"20 comment=hello\n\0\0\0", 0o644)
        .file("real.txt", b"data", 0o644)
        .build();

    extract(target.path(), tar).unwrap();

    assert!(!target.path().join("pax_global_header").exists());
    assert_eq!(std::fs::read(target.path().join("real.txt")).unwrap(), b"data");
}

#[test]
fn volume_label_creates_no_file() {
    // GNU tar ignores 'V' (volume label) entries on extraction.
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .typed("backup-label", EntryType::new(b'V'), b"", 0o644)
        .file("real.txt", b"data", 0o644)
        .build();

    extract(target.path(), tar).unwrap();

    assert!(!target.path().join("backup-label").exists());
    assert_eq!(std::fs::read(target.path().join("real.txt")).unwrap(), b"data");
}

#[test]
fn gnu_dumpdir_is_a_directory() {
    // GNU incremental archives mark directories with 'D' and put a listing in the body.
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .typed("var/", EntryType::new(b'D'), b"Yfile1\0Yfile2\0\0", 0o755)
        .file("var/file1", b"x", 0o644)
        .build();

    extract(target.path(), tar).unwrap();

    assert!(target.path().join("var").is_dir());
    assert_eq!(std::fs::read(target.path().join("var/file1")).unwrap(), b"x");
    // The listing must not leak out as a file or entry.
    assert!(!target.path().join("var/file2").exists());
}

#[test]
fn symlink_keeps_its_own_mtime_and_leaves_target_alone() {
    use std::os::unix::fs::MetadataExt;
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .mtime(1_000_000_000)
        .file("data.txt", b"payload", 0o644)
        .mtime(1_700_000_000)
        .symlink("link", "data.txt")
        .build();

    extract(target.path(), tar).unwrap();

    assert_eq!(std::fs::symlink_metadata(target.path().join("link")).unwrap().mtime(), 1_700_000_000);
    assert_eq!(std::fs::metadata(target.path().join("data.txt")).unwrap().mtime(), 1_000_000_000);
}

#[test]
fn fifo_gets_mode_and_mtime() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .mtime(1_700_000_000)
        .special("pipe", EntryType::Fifo, 0o666, 0, 0)
        .build();

    extract(target.path(), tar).unwrap();

    // 0o666 survives regardless of the process umask because the mode is applied explicitly.
    let st = std::fs::symlink_metadata(target.path().join("pipe")).unwrap();
    assert_eq!(st.permissions().mode() & 0o7777, 0o666);
    assert_eq!(st.mtime(), 1_700_000_000);
}
