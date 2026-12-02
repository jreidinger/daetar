//! Numeric tar header fields with GNU tar semantics.
//!
//! The `tar` crate rejects a blank numeric field (all NUL/space) as "not a number", but GNU tar
//! reads it as 0 and some tools do write them. Garbage, on the other hand, means a corrupt
//! archive: guessing a uid or mode could create files with wrong permissions, so it is an error
//! that names the entry and the field.

use std::io;
use std::ops::Range;
use std::path::Path;

use crate::timestamp::Timestamp;

// Byte ranges of the numeric fields inside the 512-byte header block (POSIX ustar layout,
// shared by the GNU and V7 formats).
const MODE: Range<usize> = 100..108;
const UID: Range<usize> = 108..116;
const GID: Range<usize> = 116..124;
const MTIME: Range<usize> = 136..148;

/// Ownership, permission bits and modification time of an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryAttrs {
    pub uid: u64,
    pub gid: u64,
    pub mode: u32,
    pub mtime: Timestamp,
}

/// Reads the numeric attributes of `header` (the entry at `path`, used for error messages).
pub fn read_attrs(header: &tar::Header, path: &Path) -> io::Result<EntryAttrs> {
    let raw = header.as_bytes();
    let mtime = field(header.mtime(), &raw[MTIME], "mtime", path)?;
    Ok(EntryAttrs {
        uid: field(header.uid(), &raw[UID], "uid", path)?,
        gid: field(header.gid(), &raw[GID], "gid", path)?,
        mode: field(header.mode().map(u64::from), &raw[MODE], "mode", path)? as u32,
        mtime: Timestamp::from_secs(i64::try_from(mtime).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("mtime {mtime} of '{}' is out of range", path.display()),
            )
        })?),
    })
}

fn field(parsed: io::Result<u64>, raw: &[u8], name: &str, path: &Path) -> io::Result<u64> {
    match parsed {
        Ok(v) => Ok(v),
        Err(_) if raw.iter().all(|&b| b == 0 || b == b' ') => Ok(0),
        Err(e) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid {name} in tar header of '{}': {e}", path.display()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_with(patch: impl FnOnce(&mut [u8])) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        h.set_uid(1234);
        h.set_gid(5678);
        h.set_mode(0o4755);
        h.set_mtime(1_700_000_000);
        patch(h.as_mut_bytes());
        h
    }

    #[test]
    fn well_formed_fields_are_read() {
        let a = read_attrs(&header_with(|_| {}), Path::new("f")).unwrap();
        assert_eq!(
            a,
            EntryAttrs {
                uid: 1234,
                gid: 5678,
                mode: 0o4755,
                mtime: Timestamp::from_secs(1_700_000_000)
            }
        );
    }

    #[test]
    fn blank_fields_are_zero_like_gnu_tar() {
        for fill in [0u8, b' '] {
            let h = header_with(|b| {
                for r in [MODE, UID, GID, MTIME] {
                    b[r].fill(fill);
                }
            });
            let a = read_attrs(&h, Path::new("f")).unwrap();
            assert_eq!(
                a,
                EntryAttrs {
                    uid: 0,
                    gid: 0,
                    mode: 0,
                    mtime: Timestamp::from_secs(0)
                }
            );
        }
    }

    #[test]
    fn garbage_is_an_error_naming_entry_and_field() {
        for (range, name) in [(UID, "uid"), (GID, "gid"), (MODE, "mode"), (MTIME, "mtime")] {
            let h = header_with(|b| b[range.clone()].fill(b'z'));
            let err = read_attrs(&h, Path::new("etc/passwd")).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            let msg = err.to_string();
            assert!(msg.contains(name) && msg.contains("etc/passwd"), "{msg}");
        }
    }

    #[test]
    fn one_blank_field_does_not_hide_a_bad_one() {
        let h = header_with(|b| {
            b[UID].fill(0);
            b[GID].copy_from_slice(b"zzzzzzz\0");
        });
        assert!(read_attrs(&h, Path::new("f"))
            .unwrap_err()
            .to_string()
            .contains("gid"));
    }

    #[test]
    fn mtime_beyond_i64_is_an_error() {
        // GNU base-256 encoding (high bit set in the first byte) of 2^63.
        let h = header_with(|b| {
            b[MTIME].fill(0);
            b[MTIME.start] = 0x80;
            b[MTIME.start + 4] = 0x80;
        });
        let err = read_attrs(&h, Path::new("f")).unwrap_err();
        assert!(err.to_string().contains("out of range"), "{err}");
    }
}
