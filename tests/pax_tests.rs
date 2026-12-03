//! PAX extended-header handling: local and global records override header fields (GNU tar).

mod common;

use std::os::unix::fs::MetadataExt;

use common::{extract, TarBuilder};
use tempfile::tempdir;

fn mtime(path: &std::path::Path) -> (i64, i64) {
    let m = std::fs::symlink_metadata(path).unwrap();
    (m.mtime(), m.mtime_nsec())
}

#[test]
fn global_and_local_pax_mtime_override_the_header() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .mtime(5)
        .file("before", b"x", 0o644) // precedes the global header: untouched
        .pax_global(&[("mtime", "1000000000.5")])
        .file("global", b"x", 0o644)
        .pax_local(&[("mtime", "1700000000.25")])
        .file("local", b"x", 0o644)
        .file("after-local", b"x", 0o644) // a local record only describes its own entry
        .build();

    extract(target.path(), tar).unwrap();

    assert_eq!(mtime(&target.path().join("before")), (5, 0));
    assert_eq!(
        mtime(&target.path().join("global")),
        (1_000_000_000, 500_000_000)
    );
    assert_eq!(
        mtime(&target.path().join("local")),
        (1_700_000_000, 250_000_000)
    );
    assert_eq!(
        mtime(&target.path().join("after-local")),
        (1_000_000_000, 500_000_000)
    );
}

#[test]
fn fractional_pax_mtime_applies_to_directories_and_symlinks() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .pax_global(&[("mtime", "1600000000.125")])
        .dir("d/", 0o755)
        .file("d/f", b"x", 0o644)
        .symlink("link", "d/f")
        .build();

    extract(target.path(), tar).unwrap();

    // The directory's time is restored last, so creating `d/f` inside it must not change it.
    assert_eq!(
        mtime(&target.path().join("d")),
        (1_600_000_000, 125_000_000)
    );
    assert_eq!(
        mtime(&target.path().join("link")),
        (1_600_000_000, 125_000_000)
    );
}

#[test]
fn pax_xattrs_global_and_local_are_merged() {
    let target = tempdir().unwrap();
    // Not every filesystem allows user xattrs (e.g. older tmpfs); there is nothing to test then.
    let probe = target.path().join("probe");
    std::fs::write(&probe, b"").unwrap();
    if rustix::fs::setxattr(&probe, "user.probe", b"1", rustix::fs::XattrFlags::empty()).is_err() {
        eprintln!("skipping: filesystem has no user xattr support");
        return;
    }

    let tar = TarBuilder::new()
        .pax_global(&[("SCHILY.xattr.user.default", "g")])
        .pax_local(&[("SCHILY.xattr.user.own", "l")])
        .file("f", b"x", 0o644)
        .build();

    extract(target.path(), tar).unwrap();

    let f = target.path().join("f");
    let mut buf = vec![0u8; 64];
    let len = rustix::fs::getxattr(&f, "user.default", &mut buf).unwrap();
    assert_eq!(&buf[..len], b"g");

    let len = rustix::fs::getxattr(&f, "user.own", &mut buf).unwrap();
    assert_eq!(&buf[..len], b"l");
}

#[test]
fn global_pax_uid_applies_to_entries_that_follow() {
    // Only root can create files owned by another user, so this is checked as root only.
    if !rustix::process::geteuid().is_root() {
        return;
    }
    daetar::metadata::init_process_privileges();
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .file("before", b"x", 0o644)
        .pax_global(&[("uid", "4242"), ("gid", "4343")])
        .file("global", b"x", 0o644)
        .pax_local(&[("uid", "1111")])
        .file("local", b"x", 0o644)
        .build();

    extract(target.path(), tar).unwrap();

    let owner = |n: &str| {
        let m = std::fs::metadata(target.path().join(n)).unwrap();
        (m.uid(), m.gid())
    };
    assert_eq!(owner("before"), (0, 0));
    assert_eq!(owner("global"), (4242, 4343));
    assert_eq!(owner("local"), (1111, 4343));
}

#[test]
fn malformed_pax_values_are_errors_naming_the_entry() {
    let target = tempdir().unwrap();
    let tar = TarBuilder::new()
        .pax_local(&[("mtime", "yesterday")])
        .file("victim.txt", b"x", 0o644)
        .build();

    let err = extract(target.path(), tar).unwrap_err();

    assert!(
        err.to_string().contains("mtime") && err.to_string().contains("victim.txt"),
        "{err}"
    );
    assert!(!target.path().join("victim.txt").exists());
}

#[test]
fn malformed_global_pax_record_is_an_error() {
    let target = tempdir().unwrap();
    // The length prefix (99) does not match the record.
    let tar = TarBuilder::new()
        .typed(
            "pax_global_header",
            tar::EntryType::XGlobalHeader,
            b"99 comment=x\n",
            0o644,
        )
        .file("f", b"x", 0o644)
        .build();

    let err = extract(target.path(), tar).unwrap_err();

    assert!(err.to_string().to_lowercase().contains("pax"), "{err}");
}
