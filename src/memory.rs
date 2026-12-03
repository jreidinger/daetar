use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use crate::error::{Error, Result};

pub const CHUNK_SIZE_BYTES: usize = 64 * 1024; // 64 KiB
pub const MIN_MEMORY_FLOOR_BYTES: usize = 32 * 1024 * 1024; // 32 MiB
pub const MAX_AUTO_CAP_BYTES: usize = 2 * 1024 * 1024 * 1024; // 2 GiB

pub const MIN_BIG_BUFFER_BYTES: usize = 512 * 1024; // 512 KiB
pub const MAX_BIG_BUFFER_BYTES: usize = 16 * 1024 * 1024; // 16 MiB

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryBudget {
    /// Total calculated or configured memory budget in bytes
    pub total_budget_bytes: usize,
    /// Size of a single big buffer (also serves as the large-file threshold)
    pub big_buffer_size: usize,
    /// Total size reserved for small-file chunk pool (~2x big buffer)
    pub chunk_pool_bytes: usize,
    /// Fixed size of each small buffer chunk (64 KiB)
    pub chunk_size: usize,
    /// Total number of available 64 KiB chunks in the slab pool
    pub chunk_count: usize,
    /// Bounded depth for the parallel task channel
    pub parallel_channel_depth: usize,
    /// Bounded depth for the rotary task channel (if active)
    pub rotary_channel_depth: usize,
}

impl MemoryBudget {
    /// Computes the memory budget from CLI input and host system info
    pub fn compute(cli_limit: &str) -> Result<Self> {
        let budget_bytes = if cli_limit.eq_ignore_ascii_case("auto") {
            Self::detect_auto_budget(Path::new("/proc/meminfo"))?
        } else {
            let bytes = Self::parse_size_str(cli_limit).ok_or_else(|| {
                Error::InvalidArgument(format!(
                    "Invalid memory limit format: '{}'. Examples: '128M', '1G', 'auto'",
                    cli_limit
                ))
            })?;
            if bytes < MIN_MEMORY_FLOOR_BYTES {
                return Err(Error::InvalidArgument(format!(
                    "Memory limit '{}' is below minimum required floor of 32 MiB",
                    cli_limit
                )));
            }
            bytes
        };

        Ok(Self::from_budget_bytes(budget_bytes))
    }

    /// Derives buffer pool sizing and channel depths from a given byte budget
    pub fn from_budget_bytes(budget_bytes: usize) -> Self {
        // Safe minimum clamp
        let budget = budget_bytes.max(MIN_MEMORY_FLOOR_BYTES);

        // Big buffer is scaled proportionally (e.g. ~1/16 of total budget), clamped to [512 KiB, 16 MiB]
        let raw_big_buf = budget / 16;
        let big_buffer_size = raw_big_buf.clamp(MIN_BIG_BUFFER_BYTES, MAX_BIG_BUFFER_BYTES);

        // Small-file chunk pool is ~2x Big Buffer
        let chunk_pool_bytes = big_buffer_size * 2;
        let chunk_count = chunk_pool_bytes / CHUNK_SIZE_BYTES;

        // Channel depth scales with budget, clamped between 64 and 512
        let parallel_channel_depth = (chunk_count).clamp(64, 512);
        let rotary_channel_depth = 32;

        Self {
            total_budget_bytes: budget,
            big_buffer_size,
            chunk_pool_bytes,
            chunk_size: CHUNK_SIZE_BYTES,
            chunk_count,
            parallel_channel_depth,
            rotary_channel_depth,
        }
    }

    /// Parses MemTotal and MemAvailable from /proc/meminfo and allocates ~20% of MemAvailable
    pub fn detect_auto_budget(meminfo_path: &Path) -> Result<usize> {
        let file = match File::open(meminfo_path) {
            Ok(f) => f,
            Err(_) => {
                // Fallback default if /proc/meminfo is inaccessible (e.g. non-Linux test env)
                return Ok(256 * 1024 * 1024); // 256 MiB
            }
        };

        let reader = BufReader::new(file);
        let mut mem_available_kb: Option<usize> = None;
        let mut mem_total_kb: Option<usize> = None;

        for line in reader.lines() {
            let line =
                line.map_err(|e| Error::io("read meminfo", Some(meminfo_path.to_path_buf()), e))?;
            if line.starts_with("MemAvailable:") {
                mem_available_kb = Self::parse_meminfo_line(&line);
            } else if line.starts_with("MemTotal:") {
                mem_total_kb = Self::parse_meminfo_line(&line);
            }
            if mem_available_kb.is_some() && mem_total_kb.is_some() {
                break;
            }
        }

        // Use MemAvailable if present, else fallback to 50% of MemTotal
        let base_kb = mem_available_kb.unwrap_or_else(|| {
            mem_total_kb.map(|t| t / 2).unwrap_or(1024 * 1024) // 1 GiB fallback
        });

        // 20% of available memory
        let budget_bytes = (base_kb * 1024) / 5;

        // Clamp to [32 MiB, 2 GiB]
        Ok(budget_bytes.clamp(MIN_MEMORY_FLOOR_BYTES, MAX_AUTO_CAP_BYTES))
    }

    fn parse_meminfo_line(line: &str) -> Option<usize> {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            parts[1].parse::<usize>().ok()
        } else {
            None
        }
    }

    /// Parses human-readable memory strings: "128M", "128MB", "128MiB", "1G", "512K", etc.
    pub fn parse_size_str(s: &str) -> Option<usize> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }

        let num_end = trimmed
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(trimmed.len());

        let num: usize = trimmed[..num_end].parse().ok()?;
        let suffix = trimmed[num_end..].trim().to_ascii_lowercase();

        match suffix.as_str() {
            "" | "b" => Some(num),
            "k" | "kb" | "kib" => num.checked_mul(1024),
            "m" | "mb" | "mib" => num.checked_mul(1024 * 1024),
            "g" | "gb" | "gib" => num.checked_mul(1024 * 1024 * 1024),
            "t" | "tb" | "tib" => num.checked_mul(1024 * 1024 * 1024 * 1024),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_size_str() {
        assert_eq!(MemoryBudget::parse_size_str("1024"), Some(1024));
        assert_eq!(
            MemoryBudget::parse_size_str("128M"),
            Some(128 * 1024 * 1024)
        );
        assert_eq!(
            MemoryBudget::parse_size_str("256MiB"),
            Some(256 * 1024 * 1024)
        );
        assert_eq!(
            MemoryBudget::parse_size_str("2G"),
            Some(2 * 1024 * 1024 * 1024)
        );
        assert_eq!(
            MemoryBudget::parse_size_str("1GiB"),
            Some(1024 * 1024 * 1024)
        );
        assert_eq!(MemoryBudget::parse_size_str("invalid"), None);
    }

    #[test]
    fn test_budget_derivation() {
        // High RAM budget (1 GiB)
        let b = MemoryBudget::from_budget_bytes(1024 * 1024 * 1024);
        assert!(b.big_buffer_size >= MIN_BIG_BUFFER_BYTES);
        assert!(b.big_buffer_size <= MAX_BIG_BUFFER_BYTES);
        assert_eq!(b.chunk_pool_bytes, b.big_buffer_size * 2);
        assert_eq!(b.chunk_size, 64 * 1024);
        assert_eq!(b.chunk_count, b.chunk_pool_bytes / (64 * 1024));

        // Low RAM budget (16 MiB input -> clamped to 32 MiB floor)
        let b_low = MemoryBudget::from_budget_bytes(16 * 1024 * 1024);
        assert_eq!(b_low.total_budget_bytes, MIN_MEMORY_FLOOR_BYTES);
        assert!(b_low.big_buffer_size >= MIN_BIG_BUFFER_BYTES);
    }
}
