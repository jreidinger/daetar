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

    let mut tar_builder = tar::Builder::new(Vec::new());

    // Add malicious file with path traversal escaping target root
    let content = b"malicious content";
    let mut file_header = tar::Header::new_gnu();
    file_header.set_entry_type(tar::EntryType::Regular);
    file_header.set_size(content.len() as u64);
    file_header.set_mode(0o644);
    file_header.set_cksum();
    tar_builder
        .append_data(
            &mut file_header,
            "innocent.txt",
            Cursor::new(content.to_vec()),
        )
        .unwrap();

    let mut tar_bytes = tar_builder.into_inner().unwrap();

    // Patch "innocent.txt" to "../evil.txt\0" and update checksum
    if let Some(pos) = tar_bytes.windows(12).position(|w| w == b"innocent.txt") {
        tar_bytes[pos..pos + 12].copy_from_slice(b"../evil.txt\0");
        let header_start = (pos / 512) * 512;
        let mut sum: u32 = 0;
        for i in 0..512 {
            if (148..156).contains(&i) {
                sum += b' ' as u32;
            } else {
                sum += tar_bytes[header_start + i] as u32;
            }
        }
        let cksum_str = format!("{:06o}\0 ", sum);
        tar_bytes[header_start + 148..header_start + 156].copy_from_slice(cksum_str.as_bytes());
    }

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
        major_minor: (0, 0),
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
