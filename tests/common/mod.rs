//! Shared helpers for integration tests.
#![allow(dead_code)]

use std::io::Cursor;
use std::path::Path;

use daetar::cli::{Cli, FatSymlinkPolicy, IoProfileMode};
use daetar::extractor::{ExtractionFailure, Extractor};
use daetar::memory::MemoryBudget;
use daetar::profiler::MountTable;
use daetar::stats::ExtractionStats;

/// Minimal in-memory tar archive builder.
pub struct TarBuilder {
    inner: tar::Builder<Vec<u8>>,
    mtime: u64,
}

impl TarBuilder {
    pub fn new() -> Self {
        Self {
            inner: tar::Builder::new(Vec::new()),
            mtime: 0,
        }
    }

    /// Modification time given to every entry added from now on.
    pub fn mtime(mut self, mtime: u64) -> Self {
        self.mtime = mtime;
        self
    }

    pub fn dir(mut self, path: &str, mode: u32) -> Self {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(0);
        h.set_mode(mode);
        h.set_mtime(self.mtime);
        h.set_cksum();
        self.inner
            .append_data(&mut h, path, Cursor::new(Vec::new()))
            .unwrap();
        self
    }

    pub fn dir_with_mtime(mut self, path: &str, mode: u32, mtime: u64) -> Self {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(0);
        h.set_mode(mode);
        h.set_mtime(mtime);
        h.set_cksum();
        self.inner
            .append_data(&mut h, path, Cursor::new(Vec::new()))
            .unwrap();
        self
    }

    pub fn file(mut self, path: &str, content: &[u8], mode: u32) -> Self {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(content.len() as u64);
        h.set_mode(mode);
        h.set_mtime(self.mtime);
        h.set_cksum();
        self.inner
            .append_data(&mut h, path, Cursor::new(content.to_vec()))
            .unwrap();
        self
    }

    /// Adds a regular file whose header name is written as verbatim bytes (e.g. containing `..`),
    /// bypassing standard path normalization in `tar::Header::set_path`.
    pub fn raw_path_file(mut self, raw_name: &[u8], content: &[u8], mode: u32) -> Self {
        let placeholder = "raw_path_placeholder_for_tar_builder";
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(content.len() as u64);
        h.set_mode(mode);
        h.set_mtime(self.mtime);
        h.set_cksum();
        self.inner
            .append_data(&mut h, placeholder, Cursor::new(content.to_vec()))
            .unwrap();

        let bytes = self.inner.get_mut();
        if let Some(pos) = bytes
            .windows(placeholder.len())
            .position(|w| w == placeholder.as_bytes())
        {
            let header_start = (pos / 512) * 512;
            let name_field = &mut bytes[header_start..header_start + 100];
            name_field.fill(0);
            let len = raw_name.len().min(100);
            name_field[..len].copy_from_slice(&raw_name[..len]);

            // Recompute checksum over the 512-byte header block (bytes 148..156 treated as spaces)
            let mut sum: u32 = 0;
            for i in 0..512 {
                if (148..156).contains(&i) {
                    sum += b' ' as u32;
                } else {
                    sum += bytes[header_start + i] as u32;
                }
            }
            let cksum_str = format!("{:06o}\0 ", sum);
            bytes[header_start + 148..header_start + 156].copy_from_slice(cksum_str.as_bytes());
        }
        self
    }

    pub fn symlink(mut self, path: &str, target: &str) -> Self {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        h.set_link_name(target).unwrap();
        h.set_mtime(self.mtime);
        h.set_cksum();
        self.inner
            .append_data(&mut h, path, Cursor::new(Vec::new()))
            .unwrap();
        self
    }

    pub fn hard_link(mut self, path: &str, target: &str) -> Self {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Link);
        h.set_size(0);
        h.set_mode(0o644);
        h.set_link_name(target).unwrap();
        h.set_mtime(self.mtime);
        h.set_cksum();
        self.inner
            .append_data(&mut h, path, Cursor::new(Vec::new()))
            .unwrap();
        self
    }

    /// Entry of an arbitrary type with a payload (e.g. `Continuous`, or unknown typeflags).
    pub fn typed(mut self, path: &str, kind: tar::EntryType, content: &[u8], mode: u32) -> Self {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(content.len() as u64);
        h.set_mode(mode);
        h.set_mtime(self.mtime);
        h.set_cksum();
        self.inner
            .append_data(&mut h, path, Cursor::new(content.to_vec()))
            .unwrap();
        self
    }

    /// FIFO or device entry (`major`/`minor` are ignored for FIFOs).
    pub fn special(
        mut self,
        path: &str,
        kind: tar::EntryType,
        mode: u32,
        major: u32,
        minor: u32,
    ) -> Self {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(0);
        h.set_mode(mode);
        h.set_device_major(major).unwrap();
        h.set_device_minor(minor).unwrap();
        h.set_mtime(self.mtime);
        h.set_cksum();
        self.inner
            .append_data(&mut h, path, Cursor::new(Vec::new()))
            .unwrap();
        self
    }

    /// Global PAX header (`g`): defaults for every entry that follows.
    pub fn pax_global(self, records: &[(&str, &str)]) -> Self {
        self.typed(
            "pax_global_header",
            tar::EntryType::XGlobalHeader,
            &pax_body(records),
            0o644,
        )
    }

    /// Local PAX header (`x`) describing only the next entry.
    pub fn pax_local(mut self, records: &[(&str, &str)]) -> Self {
        self.inner
            .append_pax_extensions(records.iter().map(|(k, v)| (*k, v.as_bytes())))
            .unwrap();
        self
    }

    pub fn build(self) -> Vec<u8> {
        self.inner.into_inner().unwrap()
    }
}

pub fn test_cli(target: &Path) -> Cli {
    Cli {
        target: target.to_path_buf(),
        fat_symlinks: FatSymlinkPolicy::Error,
        memory_limit: "auto".to_string(),
        workers: None,
        io_profile: IoProfileMode::Auto,
        stats: false,
        experiment: Default::default(),
    }
}

/// Runs the extractor over `tar_bytes` into `target`.
pub fn extract(
    target: &Path,
    tar_bytes: Vec<u8>,
) -> std::result::Result<ExtractionStats, ExtractionFailure> {
    let cli = test_cli(target);
    let budget = MemoryBudget::compute(&cli.memory_limit).unwrap();
    let mounts = MountTable::discover(&cli.target, cli.io_profile).unwrap();
    Extractor::new(&cli, &budget, &mounts, ExtractionStats::new()).extract(Cursor::new(tar_bytes))
}

/// Encodes PAX records, `"<len> <key>=<value>\n"` where `len` counts the whole record.
pub fn pax_body(records: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (key, value) in records {
        let rest = format!(" {key}={value}\n");
        let mut len = rest.len() + 1;
        while format!("{len}{rest}").len() != len {
            len = format!("{len}{rest}").len();
        }
        out.extend_from_slice(format!("{len}{rest}").as_bytes());
    }
    out
}
