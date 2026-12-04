use std::io::IsTerminal;
use std::os::fd::AsFd;
use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;

use daetar::cli::Cli;
use daetar::extractor::Extractor;
use daetar::memory::MemoryBudget;
use daetar::stats::ExtractionStats;

fn main() -> ExitCode {
    // Clear process umask so O_CREAT mode bits are applied exactly as specified in the archive
    rustix::process::umask(rustix::fs::Mode::empty());

    // Expand stdin pipe capacity from the 64 KiB kernel default to 1 MiB.
    // This allows upstream multi-threaded decompressors (e.g. zstd -d -T0) to burst write
    // up to 1 MiB without stalling, reducing kernel scheduling context-switch overhead by 16x.
    // Ignored if stdin is not a pipe (best-effort hint).
    let _ = rustix::pipe::fcntl_setpipe_size(std::io::stdin().as_fd(), 1024 * 1024);

    // Detect once at startup whether the process is running as root (geteuid() == 0)
    // to avoid redundant geteuid() and fchown(0, 0) syscalls during extraction.
    daetar::metadata::init_process_privileges();

    let mut cli = Cli::parse();
    let mut stats = ExtractionStats::new();
    stats.experiment_desc = cli.experiment.to_string_non_default();
    let meter = std::sync::Arc::new(daetar::stats::InputMeter::new());
    stats.input_meter = Some(std::sync::Arc::clone(&meter));

    let setup_start = Instant::now();

    // Verify target directory exists or can be created
    if let Err(e) = std::fs::create_dir_all(&cli.target) {
        eprintln!(
            "daetar: failed to create target directory '{}': {}",
            cli.target.display(),
            e
        );
        return ExitCode::FAILURE;
    }

    // Canonicalize target to ensure longest-prefix mount matching works for relative paths (e.g. ./tmp)
    if let Ok(canonical) = cli.target.canonicalize() {
        cli.target = canonical;
    }

    // Compute memory budget
    let budget = match MemoryBudget::compute(&cli.memory_limit) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("daetar: invalid memory configuration: {}", e);
            return ExitCode::from(2);
        }
    };

    // Discover mount topology
    let mount_table = match daetar::profiler::MountTable::discover(&cli.target, cli.io_profile) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("daetar: mount topology discovery failed: {}", e);
            return ExitCode::FAILURE;
        }
    };

    stats.discovery_duration = setup_start.elapsed();

    // Warn if stdin is connected to an interactive terminal instead of a pipe
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprintln!("daetar: reading tar archive from stdin (press Ctrl-D to end, or pipe an archive: 'cat archive.tar | daetar --target /mnt')...");
    }

    let metered_stdin = daetar::stats::MeteredReader::new(stdin.lock(), meter);
    let buffered_stdin = std::io::BufReader::with_capacity(2 * 1024 * 1024, metered_stdin);
    let extractor = Extractor::new(&cli, &budget, &mount_table, stats);
    match extractor.extract(buffered_stdin) {
        Ok(final_stats) => {
            for warning in &final_stats.warnings {
                eprintln!("{warning}");
            }

            if cli.stats {
                let limit_desc = format!(
                    "{:.1} MB (Big Buffer: {:.1} MB, Chunk Pool: {:.1} MB [{} chunks])",
                    budget.total_budget_bytes as f64 / (1024.0 * 1024.0),
                    budget.big_buffer_size as f64 / (1024.0 * 1024.0),
                    budget.chunk_pool_bytes as f64 / (1024.0 * 1024.0),
                    budget.chunk_count,
                );

                let workers_desc = final_stats.workers.to_string();

                let mounts_desc = if mount_table.entries.is_empty() {
                    format!(
                        "1 ({} [{}, {:?}])",
                        cli.target.display(),
                        mount_table.default_entry.fstype,
                        mount_table.default_entry.io_profile
                    )
                } else {
                    let summary: Vec<String> = mount_table
                        .entries
                        .iter()
                        .map(|e| {
                            format!(
                                "{}: [{}, {:?}]",
                                e.mount_point.display(),
                                e.fstype,
                                e.io_profile
                            )
                        })
                        .collect();
                    format!("{} ({})", mount_table.entries.len(), summary.join(", "))
                };

                eprint!(
                    "{}",
                    final_stats.format_summary(
                        &cli.target,
                        &limit_desc,
                        budget.big_buffer_size as f64 / (1024.0 * 1024.0),
                        &mounts_desc,
                        &workers_desc,
                    )
                );
            }
            ExitCode::SUCCESS
        }
        Err(failure) => {
            for warning in &failure.warnings {
                eprintln!("{warning}");
            }
            eprintln!("daetar: {}", failure.error);
            ExitCode::FAILURE
        }
    }
}
