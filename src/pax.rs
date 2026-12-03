//! PAX extended-header records that change an entry's ownership, time or xattrs.
//!
//! The `tar` crate applies a *local* PAX `uid`/`gid` to the header but ignores `mtime`, xattrs
//! and everything in *global* (`g`) headers. GNU tar honors all of them, with this precedence:
//! the entry's own (local) records, then global records, then the header fields. Names
//! (`uname`/`gname`) are not looked up: ids stay numeric, like `tar --numeric-owner`.

use std::collections::HashMap;
use std::io;
use std::path::Path;

use crate::error::{Error, Result};
use crate::header::EntryAttrs;
use crate::timestamp::Timestamp;

const XATTR_PREFIXES: [&str; 2] = ["SCHILY.xattr.", "LIBARCHIVE.xattr."];

#[derive(Debug, Default, Clone, PartialEq)]
pub struct PaxRecords {
    pub uid: Option<u64>,
    pub gid: Option<u64>,
    pub mtime: Option<Timestamp>,
    pub xattrs: HashMap<String, Vec<u8>>,
}

impl PaxRecords {
    /// Reads the records attached to `entry` (a PAX header's own body for `x`/`g` entries).
    /// `path` is only used in error messages.
    pub fn from_entry<R: io::Read>(entry: &mut tar::Entry<R>, path: &Path) -> Result<Self> {
        let mut records = Self::default();
        let Some(extensions) = entry.pax_extensions().map_err(Error::Archive)? else {
            return Ok(records);
        };
        for extension in extensions {
            let extension = extension.map_err(|e| Error::Pax {
                entry: path.to_path_buf(),
                reason: format!("malformed PAX header record: {e}"),
            })?;
            // Records with non-UTF-8 keys cannot be one of ours.
            let Ok(key) = extension.key() else { continue };
            let bad = |what: &str| Error::Pax {
                entry: path.to_path_buf(),
                reason: format!("invalid PAX {what} record"),
            };
            match key {
                "uid" => records.uid = Some(parse_id(&extension, "uid").ok_or_else(|| bad("uid"))?),
                "gid" => records.gid = Some(parse_id(&extension, "gid").ok_or_else(|| bad("gid"))?),
                "mtime" => {
                    let value = extension.value().map_err(|_| bad("mtime"))?;
                    records.mtime = Some(Timestamp::parse_pax(value).ok_or_else(|| bad("mtime"))?);
                }
                _ => {
                    if let Some(name) = XATTR_PREFIXES.iter().find_map(|p| key.strip_prefix(p)) {
                        if name.contains('\0') {
                            return Err(Error::Pax {
                                entry: path.to_path_buf(),
                                reason: format!("xattr key contains NUL: {name}"),
                            });
                        }
                        records
                            .xattrs
                            .insert(name.to_string(), extension.value_bytes().to_vec());
                    }
                }
            }
        }
        Ok(records)
    }

    /// Folds a later global header into the accumulated global state: its values replace earlier
    /// ones key by key.
    pub fn merge_global(&mut self, newer: PaxRecords) {
        self.uid = newer.uid.or(self.uid);
        self.gid = newer.gid.or(self.gid);
        self.mtime = newer.mtime.or(self.mtime);
        self.xattrs.extend(newer.xattrs);
    }

    /// Final attributes of an entry: `local` records beat `self` (the global state), which beat
    /// the values read from the header. Returns them with the merged xattrs.
    pub fn resolve(
        &self,
        local: PaxRecords,
        header: EntryAttrs,
    ) -> (EntryAttrs, HashMap<String, Vec<u8>>) {
        let attrs = EntryAttrs {
            uid: local.uid.or(self.uid).unwrap_or(header.uid),
            gid: local.gid.or(self.gid).unwrap_or(header.gid),
            mtime: local.mtime.or(self.mtime).unwrap_or(header.mtime),
            mode: header.mode,
        };
        let xattrs = if self.xattrs.is_empty() {
            local.xattrs
        } else {
            let mut merged = self.xattrs.clone();
            merged.extend(local.xattrs);
            merged
        };
        (attrs, xattrs)
    }
}

fn parse_id(extension: &tar::PaxExtension<'_>, _name: &str) -> Option<u64> {
    extension.value().ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> EntryAttrs {
        EntryAttrs {
            uid: 1,
            gid: 2,
            mode: 0o644,
            mtime: Timestamp::from_secs(100),
        }
    }

    fn rec(uid: Option<u64>, mtime: Option<i64>, xattr: Option<(&str, &str)>) -> PaxRecords {
        PaxRecords {
            uid,
            gid: None,
            mtime: mtime.map(Timestamp::from_secs),
            xattrs: xattr
                .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec()))
                .into_iter()
                .collect(),
        }
    }

    #[test]
    fn header_values_are_used_without_records() {
        let (attrs, xattrs) = PaxRecords::default().resolve(PaxRecords::default(), header());
        assert_eq!(attrs, header());
        assert!(xattrs.is_empty());
    }

    #[test]
    fn global_beats_header_and_local_beats_global() {
        let global = rec(Some(10), Some(200), Some(("security.selinux", "global")));

        let (attrs, xattrs) = global.resolve(PaxRecords::default(), header());
        assert_eq!((attrs.uid, attrs.gid, attrs.mtime.sec), (10, 2, 200));
        assert_eq!(xattrs["security.selinux"], b"global");

        let local = rec(Some(20), None, Some(("security.selinux", "local")));
        let (attrs, xattrs) = global.resolve(local, header());
        assert_eq!((attrs.uid, attrs.mtime.sec), (20, 200)); // uid local, mtime still global
        assert_eq!(xattrs["security.selinux"], b"local");
    }

    #[test]
    fn global_xattrs_and_local_xattrs_are_merged() {
        let global = rec(None, None, Some(("user.a", "1")));
        let local = rec(None, None, Some(("user.b", "2")));
        let (_, xattrs) = global.resolve(local, header());
        assert_eq!(xattrs.len(), 2);
    }

    #[test]
    fn later_global_header_replaces_earlier_values_per_key() {
        let mut global = rec(Some(1), Some(100), None);
        global.merge_global(rec(None, Some(300), Some(("user.x", "v"))));
        assert_eq!(global.uid, Some(1)); // not mentioned again: kept
        assert_eq!(global.mtime, Some(Timestamp::from_secs(300)));
        assert_eq!(global.xattrs.len(), 1);
    }

    #[test]
    fn xattr_key_containing_nul_is_rejected() {
        use std::io::Cursor;
        let mut builder = tar::Builder::new(Vec::new());

        let pax_record = b"28 SCHILY.xattr.user.ba\x00d=val\n";
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::XHeader);
        header.set_size(pax_record.len() as u64);
        header.set_cksum();
        builder
            .append_data(&mut header, "pax_head", Cursor::new(pax_record))
            .unwrap();

        let mut file_header = tar::Header::new_gnu();
        file_header.set_entry_type(tar::EntryType::Regular);
        file_header.set_size(0);
        file_header.set_cksum();
        builder
            .append_data(&mut file_header, "target_file", Cursor::new(&[]))
            .unwrap();

        let tar_bytes = builder.into_inner().unwrap();
        let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();

        let err = PaxRecords::from_entry(&mut entry, Path::new("victim")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(matches!(err, Error::Pax { .. }));
        assert!(err.to_string().to_lowercase().contains("pax"));
        assert!(err.to_string().contains("victim"));
    }
}
