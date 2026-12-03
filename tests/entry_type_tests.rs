//! Handling of tar entry types beyond plain files, directories and links.

mod common;

use std::os::unix::fs::FileTypeExt;

use common::{extract, TarBuilder};
use tar::EntryType;
use tempfile::tempdir;

#[test]
fn fifo_is_created_as_a_fifo() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .special("run/pipe", EntryType::Fifo, 0o600, 0, 0)
        .build();

    let stats = extract(target.path(), tar).unwrap();

    let ft = std::fs::symlink_metadata(target.path().join("run/pipe"))
        .unwrap()
        .file_type();
    assert!(ft.is_fifo(), "FIFO entry must not become a regular file");
    assert_eq!(
        (stats.special_nodes_count, stats.special_nodes_failed),
        (1, 0)
    );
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

    assert_eq!(
        std::fs::read(target.path().join("after.txt")).unwrap(),
        b"still extracted"
    );
    assert_eq!(stats.special_nodes_count, 2);
    if nix::unistd::geteuid().is_root() {
        assert_eq!(stats.special_nodes_failed, 0);
        let ft = std::fs::symlink_metadata(target.path().join("dev/null"))
            .unwrap()
            .file_type();
        assert!(ft.is_char_device());
    } else {
        assert_eq!(stats.special_nodes_failed, 2);
        assert_eq!(stats.warnings.len(), 2);
        assert!(stats.warnings[0]
            .to_string()
            .contains("cannot create character device"));
        assert!(stats.warnings[0].to_string().contains("dev/null"));
        // A failed device must not leave a bogus regular file behind.
        assert!(!target.path().join("dev/null").exists());
    }
}

#[test]
fn continuous_and_unknown_typeflags_are_regular_files() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .typed(
            "contiguous",
            EntryType::Continuous,
            b"contiguous data",
            0o644,
        )
        .typed("mystery", EntryType::new(b'Z'), b"unknown type data", 0o600)
        .build();

    let stats = extract(target.path(), tar).unwrap();
    assert!(stats
        .warnings
        .iter()
        .any(|w| w.to_string().contains("unknown file type 'Z'")));

    assert_eq!(
        std::fs::read(target.path().join("contiguous")).unwrap(),
        b"contiguous data"
    );
    assert_eq!(
        std::fs::read(target.path().join("mystery")).unwrap(),
        b"unknown type data"
    );
}

#[test]
fn pax_global_header_is_not_extracted_as_a_file() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .pax_global(&[("comment", "hello")])
        .file("real.txt", b"data", 0o644)
        .build();

    extract(target.path(), tar).unwrap();

    assert!(!target.path().join("pax_global_header").exists());
    assert_eq!(
        std::fs::read(target.path().join("real.txt")).unwrap(),
        b"data"
    );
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
    assert_eq!(
        std::fs::read(target.path().join("real.txt")).unwrap(),
        b"data"
    );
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
    assert_eq!(
        std::fs::read(target.path().join("var/file1")).unwrap(),
        b"x"
    );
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

    assert_eq!(
        std::fs::symlink_metadata(target.path().join("link"))
            .unwrap()
            .mtime(),
        1_700_000_000
    );
    assert_eq!(
        std::fs::metadata(target.path().join("data.txt"))
            .unwrap()
            .mtime(),
        1_000_000_000
    );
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

#[test]
fn hard_links_are_not_counted_as_symlinks() {
    use std::io::Cursor;
    let target = tempdir().unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    for (name, kind, link, data) in [
        ("orig", EntryType::Regular, None, &b"data"[..]),
        ("sym", EntryType::Symlink, Some("orig"), &b""[..]),
        ("hard", EntryType::Link, Some("orig"), &b""[..]),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        if let Some(l) = link {
            h.set_link_name(l).unwrap();
        }
        h.set_cksum();
        builder
            .append_data(&mut h, name, Cursor::new(data.to_vec()))
            .unwrap();
    }

    let stats = extract(target.path(), builder.into_inner().unwrap()).unwrap();

    assert_eq!(stats.symlinks_count, 1);
    assert_eq!(
        stats
            .ops
            .hard_links_created
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

#[test]
fn blank_header_numbers_are_zero_but_garbage_is_rejected() {
    // GNU tar reads an all-NUL uid as 0 but refuses garbage; build both by patching the header.
    fn patched(range: std::ops::Range<usize>, fill: u8) -> Vec<u8> {
        let mut bytes = TarBuilder::new().file("f.txt", b"abc", 0o644).build();
        bytes[range].fill(fill);
        bytes[148..156].fill(b' ');
        let sum: u32 = bytes[..512].iter().map(|&b| b as u32).sum();
        bytes[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        bytes
    }

    let blank = tempdir().unwrap();
    extract(blank.path(), patched(108..116, 0)).expect("blank uid is accepted");
    assert_eq!(std::fs::read(blank.path().join("f.txt")).unwrap(), b"abc");

    let garbage = tempdir().unwrap();
    let err = extract(garbage.path(), patched(108..116, b'z')).unwrap_err();
    assert!(
        err.to_string().contains("uid") && err.to_string().contains("f.txt"),
        "{err}"
    );
    assert!(
        !garbage.path().join("f.txt").exists(),
        "nothing may be created from a corrupt header"
    );
}

#[test]
fn warnings_preserved_when_extraction_fails() {
    let target = tempdir().unwrap();
    let mut tar = TarBuilder::new()
        .typed("mystery", EntryType::new(b'Z'), b"unknown type data", 0o600)
        .file("innocent.txt", b"evil", 0o644)
        .build();

    // Patch "innocent.txt" to "../evil.txt\0" and update checksum
    if let Some(pos) = tar.windows(12).position(|w| w == b"innocent.txt") {
        tar[pos..pos + 12].copy_from_slice(b"../evil.txt\0");
        let header_start = (pos / 512) * 512;
        let mut sum: u32 = 0;
        for i in 0..512 {
            if (148..156).contains(&i) {
                sum += b' ' as u32;
            } else {
                sum += tar[header_start + i] as u32;
            }
        }
        let cksum_str = format!("{:06o}\0 ", sum);
        tar[header_start + 148..header_start + 156].copy_from_slice(cksum_str.as_bytes());
    }

    let failure = extract(target.path(), tar).unwrap_err();
    assert_eq!(failure.kind(), std::io::ErrorKind::PermissionDenied);

    // Unconditional assertion: warning is preserved whether running as root or unprivileged
    assert_eq!(failure.warnings.len(), 1);
    assert!(failure.warnings[0]
        .to_string()
        .contains("unknown file type 'Z'"));
}
