mod common;

use std::io::Cursor;
use tempfile::tempdir;

use daetar::cli::{Cli, FatSymlinkPolicy, IoProfileMode};
use daetar::extractor::Extractor;
use daetar::memory::MemoryBudget;
use daetar::stats::ExtractionStats;

#[test]
fn test_end_to_end_extraction() {
    let target_dir = tempdir().unwrap();
    let target_path = target_dir.path().to_path_buf();

    // Create an in-memory tar archive
    let mut tar_builder = tar::Builder::new(Vec::new());

    // 1. Add directory 'etc'
    let mut dir_header = tar::Header::new_gnu();
    dir_header.set_entry_type(tar::EntryType::Directory);
    dir_header.set_size(0);
    dir_header.set_mode(0o750);
    dir_header.set_mtime(1700000000);
    dir_header.set_cksum();
    tar_builder
        .append_data(&mut dir_header, "etc/", Cursor::new(Vec::new()))
        .unwrap();

    // 2. Add file 'etc/config.txt'
    let content = b"hello daetar extraction engine\n";
    let mut file_header = tar::Header::new_gnu();
    file_header.set_entry_type(tar::EntryType::Regular);
    file_header.set_size(content.len() as u64);
    file_header.set_mode(0o640);
    file_header.set_mtime(1700000010);
    file_header.set_cksum();
    tar_builder
        .append_data(
            &mut file_header,
            "etc/config.txt",
            Cursor::new(content.to_vec()),
        )
        .unwrap();

    // 3. Add symlink 'etc/current_config' -> 'config.txt'
    let mut sym_header = tar::Header::new_gnu();
    sym_header.set_entry_type(tar::EntryType::Symlink);
    sym_header.set_size(0);
    sym_header.set_mode(0o777);
    sym_header.set_cksum();
    sym_header.set_link_name("config.txt").unwrap();
    tar_builder
        .append_data(
            &mut sym_header,
            "etc/current_config",
            Cursor::new(Vec::new()),
        )
        .unwrap();

    let tar_bytes = tar_builder.into_inner().unwrap();

    // Run extractor
    let cli = Cli {
        target: target_path.clone(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: true,
    };

    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mount_table = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let stats = ExtractionStats::new();

    let extractor = Extractor::new(&cli, &budget, &mount_table, stats);
    let final_stats = extractor.extract(Cursor::new(tar_bytes)).unwrap();

    // Verify extraction stats
    assert_eq!(final_stats.dirs_count, 1);
    assert_eq!(final_stats.small_files_count, 1);
    assert_eq!(final_stats.symlinks_count, 1);
    assert_eq!(final_stats.bytes_written, content.len() as u64);

    // Verify file content
    let extracted_file = target_path.join("etc/config.txt");
    assert!(extracted_file.is_file());
    let read_content = std::fs::read(&extracted_file).unwrap();
    assert_eq!(read_content, content);

    // Verify symlink
    let extracted_symlink = target_path.join("etc/current_config");
    assert!(extracted_symlink.is_symlink());
    let target = std::fs::read_link(&extracted_symlink).unwrap();
    assert_eq!(target.to_str().unwrap(), "config.txt");
}

#[test]
fn test_tar_slip_rejection_in_extractor() {
    let target_dir = tempdir().unwrap();
    let target_path = target_dir.path().to_path_buf();

    let tar_bytes = common::TarBuilder::new()
        .raw_path_file(b"../evil.txt", b"malicious content", 0o644)
        .build();

    let cli = Cli {
        target: target_path.clone(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: false,
    };

    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mount_table = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let stats = ExtractionStats::new();

    let extractor = Extractor::new(&cli, &budget, &mount_table, stats);
    let result = extractor.extract(Cursor::new(tar_bytes));

    let err = result.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(matches!(
        &err.error,
        daetar::error::Error::Security(daetar::security::SecurityError::PathTraversal(_))
    ));

    // Verify that escaped file was never written
    let outside_path = target_path.parent().unwrap().join("escaped.txt");
    assert!(!outside_path.exists());
}

#[test]
fn test_fat_symlink_copy_policy_integration() {
    let target_dir = tempdir().unwrap();
    let target_path = target_dir.path().to_path_buf();

    // Create tar archive where symlink precedes the actual target file
    let mut tar_builder = tar::Builder::new(Vec::new());

    // 1. Symlink /boot/vmlinuz -> vmlinuz-6.11 (arrives first in stream!)
    let mut sym_header = tar::Header::new_gnu();
    sym_header.set_entry_type(tar::EntryType::Symlink);
    sym_header.set_size(0);
    sym_header.set_mode(0o777);
    sym_header.set_cksum();
    sym_header.set_link_name("vmlinuz-6.11").unwrap();
    tar_builder
        .append_data(&mut sym_header, "boot/vmlinuz", Cursor::new(Vec::new()))
        .unwrap();

    // 2. Regular file /boot/vmlinuz-6.11 (arrives second)
    let kernel_bytes = b"real-kernel-image-binary-payload";
    let mut file_header = tar::Header::new_gnu();
    file_header.set_entry_type(tar::EntryType::Regular);
    file_header.set_size(kernel_bytes.len() as u64);
    file_header.set_mode(0o755);
    file_header.set_cksum();
    tar_builder
        .append_data(
            &mut file_header,
            "boot/vmlinuz-6.11",
            Cursor::new(kernel_bytes.to_vec()),
        )
        .unwrap();

    let tar_bytes = tar_builder.into_inner().unwrap();

    // Mock mount table where /boot does not support symlinks (vfat)
    let mut mount_table =
        daetar::profiler::MountTable::discover(&target_path, IoProfileMode::Auto).unwrap();
    mount_table.entries.push(daetar::profiler::MountEntry {
        mount_point: target_path.join("boot"),
        fstype: "vfat".to_string(),
        supports_symlinks: false,
        supports_ownership: false,
        supports_fallocate: false,
        io_profile: daetar::profiler::MountIoProfile::Parallel,
    });

    let cli = Cli {
        target: target_path.clone(),
        fat_symlinks: FatSymlinkPolicy::Copy,
        memory_limit: "auto".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: true,
    };

    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let stats = ExtractionStats::new();

    let extractor = Extractor::new(&cli, &budget, &mount_table, stats);
    let final_stats = extractor.extract(Cursor::new(tar_bytes.clone())).unwrap();

    assert_eq!(final_stats.fat_symlink_copies_count, 1);

    // Verify /boot/vmlinuz is a regular file copy, NOT a symlink
    let copied_symlink = target_path.join("boot/vmlinuz");
    assert!(copied_symlink.is_file());
    assert!(!copied_symlink.is_symlink());
    assert_eq!(std::fs::read(&copied_symlink).unwrap(), kernel_bytes);

    // Test with FatSymlinkPolicy::Warn -> must succeed with 1 warning and skip creating symlink
    std::fs::remove_file(&copied_symlink).unwrap();
    let cli_warn = Cli {
        target: target_path.clone(),
        fat_symlinks: FatSymlinkPolicy::Warn,
        memory_limit: "auto".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: false,
    };
    let extractor_warn = Extractor::new(&cli_warn, &budget, &mount_table, ExtractionStats::new());
    let warn_stats = extractor_warn
        .extract(Cursor::new(tar_bytes.clone()))
        .unwrap();
    assert_eq!(warn_stats.warnings.len(), 1);
    assert!(warn_stats.warnings[0]
        .to_string()
        .contains("skipping symlink"));
    assert!(!copied_symlink.exists());

    // Test with FatSymlinkPolicy::Skip -> must succeed with 0 warnings and skip creating symlink
    let cli_skip = Cli {
        target: target_path.clone(),
        fat_symlinks: FatSymlinkPolicy::Skip,
        memory_limit: "auto".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: false,
    };
    let extractor_skip = Extractor::new(&cli_skip, &budget, &mount_table, ExtractionStats::new());
    let skip_stats = extractor_skip
        .extract(Cursor::new(tar_bytes.clone()))
        .unwrap();
    assert_eq!(skip_stats.warnings.len(), 0);
    assert!(!copied_symlink.exists());

    // Test with FatSymlinkPolicy::Error -> must fail with Unsupported
    let cli_err = Cli {
        target: target_path.clone(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: false,
    };
    let extractor_err = Extractor::new(&cli_err, &budget, &mount_table, ExtractionStats::new());
    let err_result = extractor_err.extract(Cursor::new(tar_bytes));
    let err = err_result.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    assert!(matches!(
        &err.error,
        daetar::error::Error::Unsupported { .. }
    ));
}

#[test]
fn test_fast_path_large_file_extraction() {
    let target_dir = tempdir().unwrap();
    let target_path = target_dir.path().to_path_buf();

    // Use minimum budget (32 MB) where big buffer is 512 KiB (MIN_BIG_BUFFER_BYTES)
    let cli = Cli {
        target: target_path.clone(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "32M".to_string(),
        workers: Some(2),
        io_profile: IoProfileMode::Parallel,
        stats: true,
    };

    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    assert_eq!(budget.big_buffer_size, 2 * 1024 * 1024);

    // Create payload >= 2 MiB (e.g. 2.5 MiB) to trigger large-file fast-path
    let payload = vec![0xFEu8; (2.5 * 1024.0 * 1024.0) as usize];
    let mut tar_builder = tar::Builder::new(Vec::new());

    let mut file_header = tar::Header::new_gnu();
    file_header.set_entry_type(tar::EntryType::Regular);
    file_header.set_size(payload.len() as u64);
    file_header.set_mode(0o644);
    file_header.set_mtime(1700000000);
    file_header.set_cksum();
    tar_builder
        .append_data(
            &mut file_header,
            "var/lib/large_image.raw",
            Cursor::new(payload.clone()),
        )
        .unwrap();

    let tar_bytes = tar_builder.into_inner().unwrap();
    let mount_table = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let stats = ExtractionStats::new();

    let extractor = Extractor::new(&cli, &budget, &mount_table, stats);
    let final_stats = extractor.extract(Cursor::new(tar_bytes)).unwrap();

    assert_eq!(final_stats.large_files_count, 1);
    assert_eq!(final_stats.large_files_bytes, payload.len() as u64);
    assert_eq!(final_stats.small_files_count, 0);

    let extracted = target_path.join("var/lib/large_image.raw");
    assert!(extracted.is_file());
    assert_eq!(
        std::fs::metadata(&extracted).unwrap().len(),
        payload.len() as u64
    );
    assert_eq!(std::fs::read(&extracted).unwrap(), payload);
}

#[test]
fn test_hard_link_extraction() {
    let target_dir = tempdir().unwrap();
    let target_path = target_dir.path().to_path_buf();

    let mut tar_builder = tar::Builder::new(Vec::new());

    // 1. Regular file
    let content = b"hard link target payload";
    let mut file_header = tar::Header::new_gnu();
    file_header.set_entry_type(tar::EntryType::Regular);
    file_header.set_size(content.len() as u64);
    file_header.set_mode(0o644);
    file_header.set_mtime(1700000000);
    file_header.set_cksum();
    tar_builder
        .append_data(&mut file_header, "orig.txt", Cursor::new(content.to_vec()))
        .unwrap();

    // 2. Hard link to orig.txt
    let mut link_header = tar::Header::new_gnu();
    link_header.set_entry_type(tar::EntryType::Link);
    link_header.set_size(0);
    link_header.set_mode(0o644);
    link_header.set_mtime(1700000000);
    link_header.set_cksum();
    link_header.set_link_name("orig.txt").unwrap();
    tar_builder
        .append_data(&mut link_header, "link.txt", Cursor::new(Vec::new()))
        .unwrap();

    let tar_bytes = tar_builder.into_inner().unwrap();

    let cli = Cli {
        target: target_path.clone(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: false,
    };

    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mount_table = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let stats = ExtractionStats::new();

    let extractor = Extractor::new(&cli, &budget, &mount_table, stats);
    extractor.extract(Cursor::new(tar_bytes)).unwrap();

    let orig = target_path.join("orig.txt");
    let link = target_path.join("link.txt");

    assert!(orig.is_file());
    assert!(link.is_file());
    assert_eq!(std::fs::read(&orig).unwrap(), content);
    assert_eq!(std::fs::read(&link).unwrap(), content);

    // Verify same inode
    use std::os::unix::fs::MetadataExt;
    let orig_ino = std::fs::metadata(&orig).unwrap().ino();
    let link_ino = std::fs::metadata(&link).unwrap().ino();
    assert_eq!(orig_ino, link_ino);
}

#[test]
fn test_zero_byte_file_extraction() {
    let target_dir = tempdir().unwrap();
    let target_path = target_dir.path().to_path_buf();

    let mut tar_builder = tar::Builder::new(Vec::new());

    // 1. Zero-byte file: .system.lock
    let mut lock_header = tar::Header::new_gnu();
    lock_header.set_entry_type(tar::EntryType::Regular);
    lock_header.set_size(0);
    lock_header.set_mode(0o644);
    lock_header.set_mtime(1700000000);
    lock_header.set_cksum();
    tar_builder
        .append_data(
            &mut lock_header,
            "etc/.java/.systemPrefs/.system.lock",
            Cursor::new(Vec::new()),
        )
        .unwrap();

    // 2. Zero-byte file: .systemRootModFile
    let mut mod_header = tar::Header::new_gnu();
    mod_header.set_entry_type(tar::EntryType::Regular);
    mod_header.set_size(0);
    mod_header.set_mode(0o644);
    mod_header.set_mtime(1700000000);
    mod_header.set_cksum();
    tar_builder
        .append_data(
            &mut mod_header,
            "etc/.java/.systemPrefs/.systemRootModFile",
            Cursor::new(Vec::new()),
        )
        .unwrap();

    // 3. Normal file alongside
    let content = b"content";
    let mut file_header = tar::Header::new_gnu();
    file_header.set_entry_type(tar::EntryType::Regular);
    file_header.set_size(content.len() as u64);
    file_header.set_mode(0o644);
    file_header.set_mtime(1700000000);
    file_header.set_cksum();
    tar_builder
        .append_data(
            &mut file_header,
            "etc/.java/config.txt",
            Cursor::new(content.to_vec()),
        )
        .unwrap();

    let tar_bytes = tar_builder.into_inner().unwrap();

    let cli = Cli {
        target: target_path.clone(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: Some(2),
        io_profile: IoProfileMode::Auto,
        stats: true,
    };

    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mount_table = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let stats = ExtractionStats::new();

    let extractor = Extractor::new(&cli, &budget, &mount_table, stats);
    let final_stats = extractor.extract(Cursor::new(tar_bytes)).unwrap();

    assert_eq!(final_stats.small_files_count, 3);

    let lock = target_path.join("etc/.java/.systemPrefs/.system.lock");
    let mod_file = target_path.join("etc/.java/.systemPrefs/.systemRootModFile");
    let config = target_path.join("etc/.java/config.txt");

    assert!(lock.is_file());
    assert_eq!(std::fs::metadata(&lock).unwrap().len(), 0);

    assert!(mod_file.is_file());
    assert_eq!(std::fs::metadata(&mod_file).unwrap().len(), 0);

    assert!(config.is_file());
    assert_eq!(std::fs::read(&config).unwrap(), content);
}

#[test]
fn test_reextraction_over_dirty_target() {
    let target_dir = tempdir().unwrap();
    let target_path = target_dir.path().to_path_buf();

    // Pre-populate target with conflicting files, symlinks, and directories:
    // 1. A directory where the archive has a file
    std::fs::create_dir_all(target_path.join("app/data")).unwrap();
    // 2. A regular file where the archive has a directory
    std::fs::create_dir_all(target_path.join("app/docs")).unwrap();
    std::fs::write(target_path.join("app/docs/sub"), b"stale file blocking dir").unwrap();
    // 3. A stale symlink where the archive has a hard link
    std::os::unix::fs::symlink("nonexistent", target_path.join("app/link")).unwrap();

    // Create tar archive with:
    // - directory 'app/docs/sub' (conflicts with stale file)
    // - regular file 'app/data' (conflicts with stale directory)
    // - regular file 'app/orig'
    // - hard link 'app/link' -> 'app/orig' (conflicts with stale symlink)
    let mut tar_builder = tar::Builder::new(Vec::new());

    let mut dir_header = tar::Header::new_gnu();
    dir_header.set_entry_type(tar::EntryType::Directory);
    dir_header.set_size(0);
    dir_header.set_mode(0o755);
    dir_header.set_cksum();
    tar_builder
        .append_data(&mut dir_header, "app/docs/sub/", Cursor::new(Vec::new()))
        .unwrap();

    let content = b"new file replacing directory\n";
    let mut file_header = tar::Header::new_gnu();
    file_header.set_entry_type(tar::EntryType::Regular);
    file_header.set_size(content.len() as u64);
    file_header.set_mode(0o644);
    file_header.set_cksum();
    tar_builder
        .append_data(&mut file_header, "app/data", Cursor::new(content.to_vec()))
        .unwrap();

    let orig_content = b"original file for hard link\n";
    let mut orig_header = tar::Header::new_gnu();
    orig_header.set_entry_type(tar::EntryType::Regular);
    orig_header.set_size(orig_content.len() as u64);
    orig_header.set_mode(0o644);
    orig_header.set_cksum();
    tar_builder
        .append_data(
            &mut orig_header,
            "app/orig",
            Cursor::new(orig_content.to_vec()),
        )
        .unwrap();

    let mut hard_header = tar::Header::new_gnu();
    hard_header.set_entry_type(tar::EntryType::Link);
    hard_header.set_size(0);
    hard_header.set_mode(0o644);
    hard_header.set_link_name("app/orig").unwrap();
    hard_header.set_cksum();
    tar_builder
        .append_data(&mut hard_header, "app/link", Cursor::new(Vec::new()))
        .unwrap();

    let tar_bytes = tar_builder.into_inner().unwrap();

    let cli = Cli {
        target: target_path.clone(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: Some(2),
        io_profile: IoProfileMode::Auto,
        stats: true,
    };

    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mount_table = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let stats = ExtractionStats::new();

    let extractor = Extractor::new(&cli, &budget, &mount_table, stats);
    let final_stats = extractor.extract(Cursor::new(tar_bytes)).unwrap();

    assert_eq!(final_stats.dirs_count, 1);
    assert_eq!(final_stats.small_files_count, 2);

    assert!(target_path.join("app/docs/sub").is_dir());
    assert!(target_path.join("app/data").is_file());
    assert_eq!(
        std::fs::read(target_path.join("app/data")).unwrap(),
        content
    );
    assert!(target_path.join("app/link").is_file());
    assert_eq!(
        std::fs::read(target_path.join("app/link")).unwrap(),
        orig_content
    );
}

#[test]
fn corrupt_non_tar_input_produces_safe_bounded_message() {
    let target_dir = tempdir().unwrap();
    let target_path = target_dir.path();

    // Deterministic 2048 pseudo-random bytes
    let mut garbage = Vec::with_capacity(2048);
    for i in 0..2048 {
        garbage.push(((i * 31 + 17) ^ 0xAA) as u8);
    }

    let cli = Cli {
        target: target_path.to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: false,
    };

    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mounts = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let res = Extractor::new(&cli, &budget, &mounts, ExtractionStats::new())
        .extract(Cursor::new(garbage));

    let failure = res.unwrap_err();
    assert_eq!(failure.kind(), std::io::ErrorKind::InvalidData);

    let msg = failure.to_string();
    assert!(msg.starts_with("archive error: "));
    // Must contain no control characters
    assert!(
        !msg.chars().any(|c| c.is_control()),
        "message should contain no control chars: {msg}"
    );
    // Must be bounded length (bound 200 + prefix 15 + "..." 3)
    assert!(msg.chars().count() <= 218, "message too long: {msg}");
}

#[test]
fn test_boundary_sizes_and_thresholds() {
    let target = tempdir().unwrap();
    let threshold = 512 * 1024; // 512 KiB default min big buffer

    let sizes = [
        0,
        1,
        65535,
        65536,
        65537,
        threshold - 1,
        threshold,
        threshold + 1,
    ];

    let mut builder = common::TarBuilder::new();
    for (i, &size) in sizes.iter().enumerate() {
        let pattern = (i as u8).wrapping_add(1);
        let data = vec![pattern; size];
        builder = builder.file(&format!("file_{size}.bin"), &data, 0o644);
    }
    let tar_bytes = builder.build();

    let stats = common::extract(target.path(), tar_bytes).unwrap();
    assert_eq!(
        stats.small_files_count + stats.large_files_count,
        sizes.len() as u64
    );
    assert_eq!(
        stats.ordering_syncs, 0,
        "clean archive without replacements must issue 0 ordering syncs"
    );

    for &size in &sizes {
        let path = target.path().join(format!("file_{size}.bin"));
        assert!(path.is_file(), "file of size {size} must exist");
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(
            meta.len(),
            size as u64,
            "file size on disk must match exactly {size}"
        );
    }
}

#[test]
fn test_chunk_pool_exhaustion_backpressure() {
    let target = tempdir().unwrap();
    // Build archive with 20 files of 150 KiB (3 chunks each, 60 chunks total)
    let file_size = 150 * 1024;
    let mut builder = common::TarBuilder::new();
    for i in 0..20 {
        let data = vec![(i as u8) ^ 0x55; file_size];
        builder = builder.file(&format!("batch/file_{i}.bin"), &data, 0o644);
    }
    let tar_bytes = builder.build();

    let cli = Cli {
        target: target.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "32M".to_string(), // minimal allowed floor (small pool)
        workers: Some(2),
        io_profile: IoProfileMode::Auto,
        stats: true,
    };

    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mounts = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let stats = Extractor::new(&cli, &budget, &mounts, ExtractionStats::new())
        .extract(Cursor::new(tar_bytes))
        .unwrap();

    assert_eq!(stats.small_files_count, 20);
    for i in 0..20 {
        let path = target.path().join(format!("batch/file_{i}.bin"));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), file_size as u64);
    }
    // Storage wait duration must be measured without panics
    let _ = stats.backpressure_stall_duration;
}

#[test]
fn test_unicode_and_deep_trees() {
    let target = tempdir().unwrap();
    let unicode_name = "ünicöde/日本語/файл_🦀.txt";
    let deep_path = "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/very_long_component_name_that_pushes_the_total_path_length_far_beyond_two_hundred_and_fifty_five_characters_to_exercise_pax_and_directory_cache.txt";

    let tar_bytes = common::TarBuilder::new()
        .file(unicode_name, b"unicode payload", 0o644)
        .file(deep_path, b"deep payload", 0o644)
        .build();

    common::extract(target.path(), tar_bytes).unwrap();

    assert_eq!(
        std::fs::read(target.path().join(unicode_name)).unwrap(),
        b"unicode payload"
    );
    assert_eq!(
        std::fs::read(target.path().join(deep_path)).unwrap(),
        b"deep payload"
    );
}

#[test]
fn test_entry_replacement_order() {
    let target = tempdir().unwrap();

    // 1. File replaced by directory
    // 2. File replaced by symlink
    // 3. Symlink replaced by file
    // 4. File replaced by FIFO
    let tar_bytes = common::TarBuilder::new()
        .file("replaced_by_dir", b"old file", 0o644)
        .dir("replaced_by_dir", 0o755)
        .file("replaced_by_dir/child.txt", b"child content", 0o644)
        .file("replaced_by_link", b"old file", 0o644)
        .symlink("replaced_by_link", "target.txt")
        .symlink("replaced_by_file", "nowhere")
        .file("replaced_by_file", b"new content", 0o644)
        .file("replaced_by_fifo", b"old file", 0o644)
        .special("replaced_by_fifo", tar::EntryType::Fifo, 0o644, 0, 0)
        .build();

    let stats = common::extract(target.path(), tar_bytes).unwrap();
    assert!(
        stats.ordering_syncs >= 1,
        "ordering barriers should be triggered for in-flight replaced paths: {}",
        stats.ordering_syncs
    );

    // Verify 1: replaced_by_dir is now a directory containing child.txt
    assert!(target.path().join("replaced_by_dir").is_dir());
    assert_eq!(
        std::fs::read(target.path().join("replaced_by_dir/child.txt")).unwrap(),
        b"child content"
    );

    // Verify 2: replaced_by_link is a symlink
    let meta_link = std::fs::symlink_metadata(target.path().join("replaced_by_link")).unwrap();
    assert!(meta_link.file_type().is_symlink());

    // Verify 3: replaced_by_file is a regular file
    let meta_file = std::fs::symlink_metadata(target.path().join("replaced_by_file")).unwrap();
    assert!(meta_file.file_type().is_file());
    assert_eq!(
        std::fs::read(target.path().join("replaced_by_file")).unwrap(),
        b"new content"
    );

    // Verify 4: replaced_by_fifo is a FIFO
    use std::os::unix::fs::FileTypeExt;
    let meta_fifo = std::fs::symlink_metadata(target.path().join("replaced_by_fifo")).unwrap();
    assert!(meta_fifo.file_type().is_fifo());
}

#[test]
fn test_nanosecond_timestamps_and_deferred_directory_mtime() {
    use std::os::unix::fs::MetadataExt;

    let target = tempdir().unwrap();

    // Archive with a directory that has an ancient mtime (100_000_000), followed by child files
    let tar_bytes = common::TarBuilder::new()
        .dir_with_mtime("old_dir", 0o755, 100_000_000)
        .file("old_dir/a.txt", b"a", 0o644)
        .file("old_dir/b.txt", b"b", 0o644)
        .file("old_dir/sub/c.txt", b"c", 0o644)
        .build();

    common::extract(target.path(), tar_bytes).unwrap();

    // Check directory mtime was preserved after child writes
    let dir_meta = std::fs::metadata(target.path().join("old_dir")).unwrap();
    assert_eq!(
        dir_meta.mtime(),
        100_000_000,
        "deferred directory mtime must not be overwritten by child writes"
    );
}

#[test]
fn test_permission_bits_sticky_preserved() {
    use std::os::unix::fs::PermissionsExt;

    let target = tempdir().unwrap();
    let tar_bytes = common::TarBuilder::new()
        .dir("sticky_dir", 0o1777)
        .file("sticky_file", b"data", 0o1644)
        .build();

    common::extract(target.path(), tar_bytes).unwrap();

    let dir_mode = std::fs::metadata(target.path().join("sticky_dir"))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(
        dir_mode, 0o1777,
        "sticky bit on directory must be preserved"
    );
}

#[test]
fn test_input_meter_and_diagnostics_reporting() {
    struct SlowReader<R> {
        inner: R,
    }

    impl<R: std::io::Read> std::io::Read for SlowReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::thread::sleep(std::time::Duration::from_millis(10));
            self.inner.read(buf)
        }
    }

    let target = tempdir().unwrap();
    let tar_bytes = common::TarBuilder::new()
        .file("slow.txt", b"slow content", 0o644)
        .build();

    let meter = std::sync::Arc::new(daetar::stats::InputMeter::new());
    let slow_reader = SlowReader {
        inner: Cursor::new(tar_bytes),
    };
    let metered = daetar::stats::MeteredReader::new(slow_reader, std::sync::Arc::clone(&meter));

    let cli = Cli {
        target: target.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: true,
    };

    let mut stats = ExtractionStats::new();
    stats.input_meter = Some(std::sync::Arc::clone(&meter));

    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mounts = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let res = Extractor::new(&cli, &budget, &mounts, stats).extract(metered);

    let final_stats = res.unwrap();
    assert!(
        final_stats.upstream_starvation_duration >= std::time::Duration::from_millis(8),
        "upstream starvation should record slow reader wait, got {:?}",
        final_stats.upstream_starvation_duration
    );
    assert!(final_stats.bytes_read >= 512);

    let summary = final_stats.format_summary(target.path(), "32 MB", 0.5, "1 (test)", "2 workers");
    assert!(summary.contains("Pipeline Diagnostics:"));
    assert!(summary.contains("Waiting for input:"));
    assert!(summary.contains("Waiting for storage:"));
}

#[test]
fn test_long_and_non_utf8_names() {
    let target = tempdir().unwrap();

    // 1. Long path > 100 bytes and > 255 bytes
    let deep_dir = "nested/".repeat(30); // 210 chars
    let long_file_path = format!("{deep_dir}long_file_name_exceeding_standard_limits.txt");

    // 2. Component > 255 bytes (Linux limit) should produce an Error, not panic
    let overlong_component = "a".repeat(260);

    // 3. Non-UTF-8 path
    let non_utf8_bytes = b"non_utf8_\xFF\xFE_file.txt";

    let tar_bytes = common::TarBuilder::new()
        .file(&long_file_path, b"long path data", 0o644)
        .raw_path_file(non_utf8_bytes, b"raw bytes data", 0o644)
        .build();

    common::extract(target.path(), tar_bytes).unwrap();
    assert_eq!(
        std::fs::read(target.path().join(&long_file_path)).unwrap(),
        b"long path data"
    );

    use std::os::unix::ffi::OsStrExt;
    let non_utf8_path = target
        .path()
        .join(std::ffi::OsStr::from_bytes(non_utf8_bytes));
    assert!(non_utf8_path.is_file());
    assert_eq!(std::fs::read(non_utf8_path).unwrap(), b"raw bytes data");

    // Verify component > 255 bytes produces clean error
    let bad_tar = common::TarBuilder::new()
        .file(&overlong_component, b"too long", 0o644)
        .build();
    let err = common::extract(target.path(), bad_tar).unwrap_err();
    assert_eq!(
        err.raw_os_error(),
        Some(rustix::io::Errno::NAMETOOLONG.raw_os_error())
    );
}

#[test]
fn test_entry_duplicates_and_hardlink_cases() {
    let target = tempdir().unwrap();

    // 1. Duplicate path: second content must win
    // 2. Hard link to previous file succeeds and shares content
    let mut builder = tar::Builder::new(Vec::new());
    let mut h_orig = tar::Header::new_gnu();
    h_orig.set_entry_type(tar::EntryType::Regular);
    h_orig.set_size(16);
    h_orig.set_mode(0o644);
    h_orig.set_cksum();
    builder
        .append_data(
            &mut h_orig,
            "original.txt",
            Cursor::new(b"original content"),
        )
        .unwrap();

    let mut h_link = tar::Header::new_gnu();
    h_link.set_entry_type(tar::EntryType::Link);
    h_link.set_size(0);
    h_link.set_mode(0o644);
    h_link.set_link_name("original.txt").unwrap();
    h_link.set_cksum();
    builder
        .append_data(&mut h_link, "hardlink.txt", Cursor::new(&[]))
        .unwrap();

    let mut h_dup1 = tar::Header::new_gnu();
    h_dup1.set_entry_type(tar::EntryType::Regular);
    h_dup1.set_size(9);
    h_dup1.set_mode(0o644);
    h_dup1.set_cksum();
    builder
        .append_data(&mut h_dup1, "dup.txt", Cursor::new(b"version 1"))
        .unwrap();

    let mut h_dup2 = tar::Header::new_gnu();
    h_dup2.set_entry_type(tar::EntryType::Regular);
    h_dup2.set_size(9);
    h_dup2.set_mode(0o644);
    h_dup2.set_cksum();
    builder
        .append_data(&mut h_dup2, "dup.txt", Cursor::new(b"version 2"))
        .unwrap();

    let tar_bytes = builder.into_inner().unwrap();
    common::extract(target.path(), tar_bytes).unwrap();

    assert_eq!(
        std::fs::read(target.path().join("dup.txt")).unwrap(),
        b"version 2"
    );
    assert_eq!(
        std::fs::read(target.path().join("hardlink.txt")).unwrap(),
        b"original content"
    );

    // Hard link to missing target must return error
    let mut bad_builder = tar::Builder::new(Vec::new());
    let mut h_bad = tar::Header::new_gnu();
    h_bad.set_entry_type(tar::EntryType::Link);
    h_bad.set_size(0);
    h_bad.set_mode(0o644);
    h_bad.set_link_name("nonexistent.txt").unwrap();
    h_bad.set_cksum();
    bad_builder
        .append_data(&mut h_bad, "bad_link.txt", Cursor::new(&[]))
        .unwrap();

    let bad_tar = bad_builder.into_inner().unwrap();
    let err = common::extract(target.path(), bad_tar).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn test_metadata_fidelity_advanced() {
    use std::os::unix::fs::MetadataExt;
    let target = tempdir().unwrap();

    // 1. Negative mtime (-100 before epoch) and subsecond mtime via PAX
    // 2. Symlink mtime applied to symlink itself, not target
    let tar_bytes = common::TarBuilder::new()
        .pax_local(&[("mtime", "-100")])
        .file("negative_mtime.txt", b"neg", 0o644)
        .pax_local(&[("mtime", "1700000000.5")])
        .file("subsecond_mtime.txt", b"sub", 0o644)
        .mtime(123456789)
        .symlink("symlink_mtime", "negative_mtime.txt")
        .build();

    common::extract(target.path(), tar_bytes).unwrap();

    let neg_meta = std::fs::metadata(target.path().join("negative_mtime.txt")).unwrap();
    assert_eq!(neg_meta.mtime(), -100);

    let sub_meta = std::fs::metadata(target.path().join("subsecond_mtime.txt")).unwrap();
    assert_eq!(sub_meta.mtime(), 1700000000);

    // Symlink mtime must be applied to the symlink itself
    let sym_meta = std::fs::symlink_metadata(target.path().join("symlink_mtime")).unwrap();
    assert_eq!(sym_meta.mtime(), 123456789);
}

#[test]
fn test_large_file_ordering_replacement() {
    let target = tempdir().unwrap();
    let cli = Cli {
        target: target.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "32M".to_string(),
        workers: Some(2),
        io_profile: IoProfileMode::Auto,
        stats: true,
    };
    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();

    let small_content = b"old small content that was queued first";
    let large_size = budget.big_buffer_size;
    let large_content = vec![0xEEu8; large_size];

    let tar_bytes = common::TarBuilder::new()
        .file("target_file.bin", small_content, 0o644)
        .file("target_file.bin", &large_content, 0o644)
        .build();

    let mounts = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let stats = Extractor::new(&cli, &budget, &mounts, ExtractionStats::new())
        .extract(Cursor::new(tar_bytes))
        .unwrap();

    // Verify ordering barrier fired
    assert_eq!(
        stats.ordering_syncs, 1,
        "large file replacing in-flight small file must trigger exactly 1 ordering sync"
    );

    // Final file content on disk must be the large file
    assert_eq!(
        std::fs::read(target.path().join("target_file.bin")).unwrap(),
        large_content
    );
}

#[test]
fn test_large_file_ordering_replacement_reverse() {
    let target = tempdir().unwrap();
    let cli = Cli {
        target: target.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "32M".to_string(),
        workers: Some(2),
        io_profile: IoProfileMode::Auto,
        stats: true,
    };
    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();

    let small_content = b"new small content that arrived second";
    let large_size = budget.big_buffer_size;
    let large_content = vec![0xDDu8; large_size];

    let tar_bytes = common::TarBuilder::new()
        .file("reverse_target.bin", &large_content, 0o644)
        .file("reverse_target.bin", small_content, 0o644)
        .build();

    let mounts = daetar::profiler::MountTable::discover(&cli.target, cli.io_profile).unwrap();
    let _stats = Extractor::new(&cli, &budget, &mounts, ExtractionStats::new())
        .extract(Cursor::new(tar_bytes))
        .unwrap();

    assert_eq!(
        std::fs::read(target.path().join("reverse_target.bin")).unwrap(),
        small_content
    );
}

#[test]
fn test_mixed_archive_extracts_exactly() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    let budget = MemoryBudget::compute("32M").unwrap();
    let large_size = budget.big_buffer_size + 1024; // triggers large file fast-path

    // Non-uniform counter pattern for multi-chunk file
    let mut counter_payload = Vec::with_capacity(150 * 1024);
    for i in 0..(150 * 1024 / 4) {
        counter_payload.extend_from_slice(&(i as u32).to_le_bytes());
    }

    let large_payload = vec![0x77u8; large_size];

    let mut builder = common::TarBuilder::new()
        .dir("etc", 0o755)
        .file("etc/passwd", b"root:x:0:0:root:/root:/bin/sh\n", 0o644)
        .file("etc/group", b"root:x:0:\n", 0o644)
        .file("multi_chunk.bin", &counter_payload, 0o644)
        .file("big_stream.bin", &large_payload, 0o644)
        .symlink("etc/passwd_link", "passwd")
        .file("orig.txt", b"original target", 0o644)
        .hard_link("orig_hard.txt", "orig.txt")
        .file("dup.txt", b"old\n", 0o644)
        .file("dup.txt", b"new\n", 0o644)
        // 1. File replaced by directory with children
        .file("file_to_dir", b"stale file payload\n", 0o644)
        .dir("file_to_dir", 0o755)
        .file("file_to_dir/child.txt", b"child in replaced dir\n", 0o644)
        // 2. Directory replaced by file
        .dir("dir_to_file", 0o755)
        .file("dir_to_file", b"new regular file replacing dir\n", 0o644);

    let mut flat_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for i in 0..200 {
        let fpath = format!("flat_200/f_{i:03}.txt");
        let content = format!("flat_content_{i}\n").into_bytes();
        flat_files.insert(fpath.clone(), content.clone());
        builder = builder.file(&fpath, &content, 0o644);
    }

    let tar_bytes = builder.build();

    // Compute expected tree from builder's own data
    #[derive(Debug, PartialEq, Eq)]
    struct ExpectedEntry {
        kind: &'static str,
        size: u64,
        mode: u32,
        symlink_target: Option<PathBuf>,
        content: Option<Vec<u8>>,
    }

    let mut expected: BTreeMap<PathBuf, ExpectedEntry> = BTreeMap::new();
    expected.insert(
        PathBuf::from("etc"),
        ExpectedEntry {
            kind: "dir",
            size: 0,
            mode: 0o755,
            symlink_target: None,
            content: None,
        },
    );
    expected.insert(
        PathBuf::from("etc/passwd"),
        ExpectedEntry {
            kind: "file",
            size: 30,
            mode: 0o644,
            symlink_target: None,
            content: Some(b"root:x:0:0:root:/root:/bin/sh\n".to_vec()),
        },
    );
    expected.insert(
        PathBuf::from("etc/group"),
        ExpectedEntry {
            kind: "file",
            size: 10,
            mode: 0o644,
            symlink_target: None,
            content: Some(b"root:x:0:\n".to_vec()),
        },
    );
    expected.insert(
        PathBuf::from("multi_chunk.bin"),
        ExpectedEntry {
            kind: "file",
            size: counter_payload.len() as u64,
            mode: 0o644,
            symlink_target: None,
            content: Some(counter_payload.clone()),
        },
    );
    expected.insert(
        PathBuf::from("big_stream.bin"),
        ExpectedEntry {
            kind: "file",
            size: large_size as u64,
            mode: 0o644,
            symlink_target: None,
            content: Some(large_payload.clone()),
        },
    );
    expected.insert(
        PathBuf::from("etc/passwd_link"),
        ExpectedEntry {
            kind: "symlink",
            size: 0,
            mode: 0o777,
            symlink_target: Some(PathBuf::from("passwd")),
            content: None,
        },
    );
    expected.insert(
        PathBuf::from("orig.txt"),
        ExpectedEntry {
            kind: "file",
            size: 15,
            mode: 0o644,
            symlink_target: None,
            content: Some(b"original target".to_vec()),
        },
    );
    expected.insert(
        PathBuf::from("orig_hard.txt"),
        ExpectedEntry {
            kind: "file",
            size: 15,
            mode: 0o644,
            symlink_target: None,
            content: Some(b"original target".to_vec()),
        },
    );
    expected.insert(
        PathBuf::from("dup.txt"),
        ExpectedEntry {
            kind: "file",
            size: 4,
            mode: 0o644,
            symlink_target: None,
            content: Some(b"new\n".to_vec()),
        },
    );
    expected.insert(
        PathBuf::from("file_to_dir"),
        ExpectedEntry {
            kind: "dir",
            size: 0,
            mode: 0o755,
            symlink_target: None,
            content: None,
        },
    );
    expected.insert(
        PathBuf::from("file_to_dir/child.txt"),
        ExpectedEntry {
            kind: "file",
            size: 22,
            mode: 0o644,
            symlink_target: None,
            content: Some(b"child in replaced dir\n".to_vec()),
        },
    );
    expected.insert(
        PathBuf::from("dir_to_file"),
        ExpectedEntry {
            kind: "file",
            size: 31,
            mode: 0o644,
            symlink_target: None,
            content: Some(b"new regular file replacing dir\n".to_vec()),
        },
    );
    expected.insert(
        PathBuf::from("flat_200"),
        ExpectedEntry {
            kind: "dir",
            size: 0,
            mode: 0o755,
            symlink_target: None,
            content: None,
        },
    );
    for (fpath, content) in flat_files {
        expected.insert(
            PathBuf::from(fpath),
            ExpectedEntry {
                kind: "file",
                size: content.len() as u64,
                mode: 0o644,
                symlink_target: None,
                content: Some(content),
            },
        );
    }

    struct ActualEntry {
        kind: &'static str,
        size: u64,
        mode: u32,
        symlink_target: Option<PathBuf>,
        content: Option<Vec<u8>>,
        ino: u64,
    }

    fn collect_actual(base: &Path) -> BTreeMap<PathBuf, ActualEntry> {
        let mut map = BTreeMap::new();
        let mut stack = vec![PathBuf::new()];

        while let Some(rel) = stack.pop() {
            let abs = base.join(&rel);
            let read_dir = match std::fs::read_dir(&abs) {
                Ok(rd) => rd,
                Err(_) => continue,
            };
            for entry in read_dir {
                let entry = entry.unwrap();
                let child_rel = rel.join(entry.file_name());
                let child_abs = base.join(&child_rel);
                let meta = std::fs::symlink_metadata(&child_abs).unwrap();
                let file_type = meta.file_type();

                let (kind, size, symlink_target, bytes) = if file_type.is_symlink() {
                    let target = std::fs::read_link(&child_abs).unwrap();
                    ("symlink", 0, Some(target), None)
                } else if file_type.is_dir() {
                    stack.push(child_rel.clone());
                    ("dir", 0, None, None)
                } else {
                    let content = std::fs::read(&child_abs).unwrap();
                    ("file", meta.len(), None, Some(content))
                };

                map.insert(
                    child_rel,
                    ActualEntry {
                        kind,
                        size,
                        mode: meta.mode() & 0o7777,
                        symlink_target,
                        content: bytes,
                        ino: meta.ino(),
                    },
                );
            }
        }
        map
    }

    fn verify_tree(base: &Path, expected: &BTreeMap<PathBuf, ExpectedEntry>) {
        let actual = collect_actual(base);

        let exp_paths: BTreeSet<_> = expected.keys().cloned().collect();
        let act_paths: BTreeSet<_> = actual.keys().cloned().collect();

        let missing: Vec<_> = exp_paths.difference(&act_paths).collect();
        let extra: Vec<_> = act_paths.difference(&exp_paths).collect();
        if !missing.is_empty() || !extra.is_empty() {
            panic!(
                "Tree mismatch at {}:\n  Missing: {missing:?}\n  Extra: {extra:?}",
                base.display()
            );
        }

        for (path, exp) in expected {
            let act = &actual[path];
            assert_eq!(exp.kind, act.kind, "Type mismatch at {}", path.display());
            assert_eq!(exp.size, act.size, "Size mismatch at {}", path.display());
            assert_eq!(exp.mode, act.mode, "Mode mismatch at {}", path.display());
            assert_eq!(
                exp.symlink_target,
                act.symlink_target,
                "Symlink target mismatch at {}",
                path.display()
            );
            assert_eq!(
                exp.content,
                act.content,
                "Content mismatch at {}",
                path.display()
            );
        }

        // Hard links: orig.txt and orig_hard.txt must share the same inode
        let orig_ino = actual[&PathBuf::from("orig.txt")].ino;
        let hard_ino = actual[&PathBuf::from("orig_hard.txt")].ino;
        assert_eq!(
            orig_ino, hard_ino,
            "orig.txt and orig_hard.txt must share inode"
        );
    }

    // 1. Default configuration (parallel NVMe/SSD, auto workers)
    let target1 = tempdir().unwrap();
    let cli1 = Cli {
        target: target1.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "32M".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: false,
    };
    let mounts1 = daetar::profiler::MountTable::discover(&cli1.target, cli1.io_profile).unwrap();
    Extractor::new(&cli1, &budget, &mounts1, ExtractionStats::new())
        .extract(Cursor::new(tar_bytes.clone()))
        .unwrap();
    verify_tree(target1.path(), &expected);

    // 2. Single-worker configuration (--workers 1)
    let target2 = tempdir().unwrap();
    let cli2 = Cli {
        target: target2.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "32M".to_string(),
        workers: Some(1),
        io_profile: IoProfileMode::Auto,
        stats: false,
    };
    let mounts2 = daetar::profiler::MountTable::discover(&cli2.target, cli2.io_profile).unwrap();
    Extractor::new(&cli2, &budget, &mounts2, ExtractionStats::new())
        .extract(Cursor::new(tar_bytes.clone()))
        .unwrap();
    verify_tree(target2.path(), &expected);

    // 3. Rotary profile (IoProfileMode::Sequential)
    let target3 = tempdir().unwrap();
    let cli3 = Cli {
        target: target3.path().to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "32M".to_string(),
        workers: None,
        io_profile: IoProfileMode::Sequential,
        stats: false,
    };
    let mounts3 = daetar::profiler::MountTable::discover(&cli3.target, cli3.io_profile).unwrap();
    Extractor::new(&cli3, &budget, &mounts3, ExtractionStats::new())
        .extract(Cursor::new(tar_bytes))
        .unwrap();
    verify_tree(target3.path(), &expected);
}
