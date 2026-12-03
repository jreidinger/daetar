use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::header::{read_attrs, EntryAttrs};
use crate::metadata::PermissionPolicy;
use crate::pax::PaxRecords;
use crate::profiler::{MountEntry, MountTable};
use crate::rootfs::NodeKind;
use crate::security::sanitize_archive_path;
use crate::timestamp::Timestamp;

/// Maps a tar entry type to the special file it describes, if any.
pub fn special_node_kind(entry_type: tar::EntryType) -> Option<NodeKind> {
    match entry_type {
        t if t.is_fifo() => Some(NodeKind::Fifo),
        t if t.is_character_special() => Some(NodeKind::CharDevice),
        t if t.is_block_special() => Some(NodeKind::BlockDevice),
        _ => None,
    }
}

pub struct EntryContext<'a> {
    pub entry_type: tar::EntryType,
    pub size: u64,
    pub dest_path: PathBuf,
    pub uid: u64,
    pub gid: u64,
    pub mode: u32,
    pub mtime: Timestamp,
    pub xattrs: HashMap<String, Vec<u8>>,
    pub policy: PermissionPolicy,
    pub target_mount: &'a MountEntry,
}

/// Parses the entry header, handles volume labels and PAX headers, resolves metadata,
/// and validates the archive path. Returns `Ok(None)` for entries that carry no filesystem
/// object of their own (tape labels, PAX headers, long name extensions).
pub fn next_context<'a, R: Read>(
    entry_res: std::io::Result<tar::Entry<'a, R>>,
    target_root: &Path,
    mount_table: &'a MountTable,
    global_pax: &mut PaxRecords,
) -> Result<Option<(tar::Entry<'a, R>, EntryContext<'a>)>> {
    let mut entry = entry_res.map_err(Error::Archive)?;
    let entry_type = entry.header().entry_type();

    // GNU volume label ('V'): a tape label, not a file. GNU tar ignores it on extraction.
    if entry_type.as_byte() == b'V' {
        return Ok(None);
    }

    // A global PAX header changes the defaults for every entry that follows.
    if entry_type.is_pax_global_extensions() {
        let records = PaxRecords::from_entry(&mut entry, Path::new("<global PAX header>"))?;
        global_pax.merge_global(records);
        return Ok(None);
    }

    // PAX/GNU extension records describe other entries and carry no file of their own
    // (the tar crate has already applied the per-entry ones).
    if entry_type.is_pax_local_extensions()
        || entry_type.is_gnu_longname()
        || entry_type.is_gnu_longlink()
    {
        return Ok(None);
    }

    // The real size: for sparse entries the header holds only the stored size.
    let size = entry.size();
    let raw_path = entry.path().map_err(Error::Archive)?.to_path_buf();

    // Header fields, overridden by global then local PAX records (GNU tar precedence).
    let header_attrs = read_attrs(entry.header(), &raw_path)?;
    let local_pax = PaxRecords::from_entry(&mut entry, &raw_path)?;
    let (
        EntryAttrs {
            uid,
            gid,
            mode,
            mtime,
        },
        xattrs,
    ) = global_pax.resolve(local_pax, header_attrs);
    let dest_path = sanitize_archive_path(target_root, &raw_path)?;

    // Longest-Prefix Mount Route Lookup
    let target_mount = mount_table.route(&dest_path);
    let policy = PermissionPolicy::for_mount(target_mount.supports_ownership);

    Ok(Some((
        entry,
        EntryContext {
            entry_type,
            size,
            dest_path,
            uid,
            gid,
            mode,
            mtime,
            xattrs,
            policy,
            target_mount,
        },
    )))
}
