mod common;

use common::TarBuilder;
use std::io::Write;
use std::process::{Command, Stdio};
use tempfile::tempdir;

fn daetar_cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_daetar"))
}

#[test]
fn cli_extracts_valid_tar_from_stdin_exit_zero() {
    let target = tempdir().unwrap();
    let tar_bytes = TarBuilder::new()
        .file("hello.txt", b"hello world", 0o644)
        .build();

    let mut child = daetar_cmd()
        .arg("--target")
        .arg(target.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn daetar");

    child
        .stdin
        .take()
        .unwrap()
        .write_all(&tar_bytes)
        .expect("write to stdin failed");

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        std::fs::read(target.path().join("hello.txt")).unwrap(),
        b"hello world"
    );
}

#[test]
fn cli_corrupt_truncated_tar_exit_one() {
    let target = tempdir().unwrap();
    let tar_bytes = TarBuilder::new()
        .file("huge.txt", &[b'x'; 2048], 0o644)
        .build();

    let truncated = &tar_bytes[..100];

    let mut child = daetar_cmd()
        .arg("--target")
        .arg(target.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let _ = child.stdin.take().unwrap().write_all(truncated);

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("daetar: "),
        "stderr should begin with daetar: prefix: {stderr}"
    );
}

#[test]
fn cli_tar_slip_rejection_exit_one() {
    let target = tempdir().unwrap();
    let tar_bytes = TarBuilder::new()
        .raw_path_file(b"../evil.txt", b"evil content", 0o644)
        .build();

    let mut child = daetar_cmd()
        .arg("--target")
        .arg(target.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    child.stdin.take().unwrap().write_all(&tar_bytes).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "Tar Slip detected: archive path '../evil.txt' attempts to escape target root"
        ),
        "stderr: {stderr}"
    );
    assert!(!target.path().parent().unwrap().join("evil.txt").exists());
}

#[test]
fn cli_unknown_flags_or_missing_target_exit_two() {
    // Unknown flag
    let output1 = daetar_cmd()
        .arg("--bogus-flag-1234")
        .output()
        .expect("spawn failed");
    assert_eq!(output1.status.code(), Some(2));

    // Missing required --target
    let output2 = daetar_cmd().output().expect("spawn failed");
    assert_eq!(output2.status.code(), Some(2));
}

#[test]
fn cli_invalid_memory_limit_exit_two() {
    let target = tempdir().unwrap();

    for bad in &["foo", "0", "1M", "10MB"] {
        let output = daetar_cmd()
            .arg("--target")
            .arg(target.path())
            .arg("--memory-limit")
            .arg(bad)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "bad memory limit '{bad}' should exit 2"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("invalid memory configuration") || stderr.contains("error:"),
            "{stderr}"
        );
    }
}

#[test]
fn cli_target_creation_failure_exit_one_and_displays_path() {
    let temp = tempdir().unwrap();
    let file_blocker = temp.path().join("blocker");
    std::fs::write(&file_blocker, b"not a dir").unwrap();

    let invalid_target = file_blocker.join("sub_target");

    let output = daetar_cmd()
        .arg("--target")
        .arg(&invalid_target)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "failed to create target directory '{}':",
            invalid_target.display()
        )),
        "expected unquoted path display in stderr: {stderr}"
    );
}

#[test]
fn cli_stats_output_contains_pipeline_diagnostics_and_counters() {
    let target = tempdir().unwrap();
    let tar_bytes = TarBuilder::new()
        .file("sample.txt", b"sample content", 0o644)
        .build();

    let mut child = daetar_cmd()
        .arg("--target")
        .arg(target.path())
        .arg("--stats")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    child.stdin.take().unwrap().write_all(&tar_bytes).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("=== Daetar Extraction Statistics ==="));
    assert!(stderr.contains("Pipeline Diagnostics:"));
    assert!(stderr.contains("Waiting for input:"));
    assert!(stderr.contains("Waiting for storage:"));
    assert!(stderr.contains("Ordering Synchronization:"));
    assert!(stderr.contains("Ordering Barriers:    0 (0ns)"));
    assert!(stderr.contains("Operation & Syscall Counters (attempted):"));
    assert!(stderr.contains("Files Created:"));
    assert!(stderr.contains("Write Operations:"));
}
