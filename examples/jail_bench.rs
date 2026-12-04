//! Microbenchmark measuring directory open performance across directory depths {1, 4, 8, 16}:
//! (a) Component-wise POSIX `openat` with `O_DIRECTORY | O_NOFOLLOW`
//! (b) `RootDir` jailed resolution via `openat2` (`RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS`)
//! (c) Cached parent directory FD `openat` relative to parent

use std::hint::black_box;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Instant;

use daetar::rootfs::RootDir;
use rustix::fs::{Mode, OFlags};

const DEFAULT_REPETITIONS: usize = 200_000;
const DEPTHS: [usize; 4] = [1, 4, 8, 16];

fn detect_fs(path: &Path) -> String {
    let output = std::process::Command::new("findmnt")
        .args(["-T", path.to_str().unwrap_or("."), "-o", "FSTYPE", "-n"])
        .output();
    if let Ok(out) = output {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    "unknown".to_string()
}

fn bench_component_wise(root_fd: impl AsFd, rel: &Path, count: usize) -> u128 {
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let start = Instant::now();

    for _ in 0..count {
        let mut cur_fd = rustix::fs::openat(root_fd.as_fd(), ".", flags, Mode::empty()).unwrap();
        for component in rel.components() {
            let next_fd =
                rustix::fs::openat(&cur_fd, component.as_os_str(), flags, Mode::empty()).unwrap();
            cur_fd = next_fd;
        }
        black_box(&cur_fd);
        drop(cur_fd);
    }

    start.elapsed().as_nanos()
}

fn bench_jailed_openat2(root: &RootDir, abs_dir: &Path, count: usize) -> u128 {
    let start = Instant::now();

    for _ in 0..count {
        let fd = root.open_dir(abs_dir, false).unwrap();
        black_box(&fd);
        drop(fd);
    }

    start.elapsed().as_nanos()
}

fn bench_cached_parent(parent_fd: impl AsFd, leaf_name: &str, count: usize) -> u128 {
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let start = Instant::now();

    for _ in 0..count {
        let fd = rustix::fs::openat(parent_fd.as_fd(), leaf_name, flags, Mode::empty()).unwrap();
        black_box(&fd);
        drop(fd);
    }

    start.elapsed().as_nanos()
}

fn main() {
    let count: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_REPETITIONS);

    let base_dir: PathBuf = std::env::args()
        .nth(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("TMPDIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/dev/shm"))
        });

    let target_dir = base_dir.join(format!("daetar_jail_bench_{}", std::process::id()));
    std::fs::create_dir_all(&target_dir).unwrap();
    let fs_type = detect_fs(&target_dir);

    println!("=== Daetar Directory Resolution Microbenchmark ===");
    println!("Base Path:        {}", target_dir.display());
    println!("Filesystem:       {fs_type}");
    println!("Repetitions:      {count} per test");
    println!("Depths evaluated: {DEPTHS:?}");
    println!();

    let root = RootDir::open(&target_dir).unwrap();
    let root_file = std::fs::File::open(&target_dir).unwrap();

    println!("| Depth | (a) Component openat | (b) Jailed openat2 | (c) Cached parent fd | Ratio (b / a) | Ratio (c / a) |");
    println!("|---|---|---|---|---|---|");

    for depth in DEPTHS {
        // Construct directory of requested depth
        let mut rel = PathBuf::new();
        for d in 0..depth {
            rel = rel.join(format!("d_{d}"));
        }
        let abs_dir = target_dir.join(&rel);
        std::fs::create_dir_all(&abs_dir).unwrap();

        let parent_abs = abs_dir.parent().unwrap();
        let leaf_name = abs_dir.file_name().unwrap().to_str().unwrap();
        let parent_fd = root.open_dir(parent_abs, false).unwrap();

        let ns_a = bench_component_wise(&root_file, &rel, count);
        let ns_b = bench_jailed_openat2(&root, &abs_dir, count);
        let ns_c = bench_cached_parent(&parent_fd, leaf_name, count);

        let op_a = ns_a as f64 / count as f64;
        let op_b = ns_b as f64 / count as f64;
        let op_c = ns_c as f64 / count as f64;

        let ratio_b = op_b / op_a.max(0.001);
        let ratio_c = op_c / op_a.max(0.001);

        println!(
            "| Depth {depth:2} | {op_a:7.1} ns | {op_b:7.1} ns | {op_c:7.1} ns | {ratio_b:5.2}x | {ratio_c:5.2}x |"
        );
    }

    std::fs::remove_dir_all(&target_dir).unwrap();
    println!();
    println!("Summary:");
    println!("- (a) Component-wise: costs O(depth) syscalls (openat per component).");
    println!("- (b) Jailed openat2: single syscall with RESOLVE_IN_ROOT, independent of depth.");
    println!(
        "- (c) Cached parent: single openat relative to cached fd, zero path traversal overhead."
    );
}
