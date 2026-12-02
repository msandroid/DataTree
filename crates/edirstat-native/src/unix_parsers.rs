//! Platform-independent, panic-free binary record decoders for Linux
//! `getdents64` and macOS `getattrlistbulk(2)` kernel buffers.
//!
//! Kept outside `#[cfg(target_os = ...)]` so the parsers and their edge-case
//! unit tests compile and execute on every CI/developer host (including Windows).

use compact_str::CompactString;

use crate::BulkDirEntry;

/// POSIX `d_type` constants shared across Linux `getdents64`.
#[allow(dead_code)]
pub(crate) const DT_UNKNOWN: u8 = 0;
#[allow(dead_code)]
pub(crate) const DT_FIFO: u8 = 1;
#[allow(dead_code)]
pub(crate) const DT_CHR: u8 = 2;
#[allow(dead_code)]
pub(crate) const DT_DIR: u8 = 4;
#[allow(dead_code)]
pub(crate) const DT_BLK: u8 = 6;
#[allow(dead_code)]
pub(crate) const DT_REG: u8 = 8;
#[allow(dead_code)]
pub(crate) const DT_LNK: u8 = 10;
#[allow(dead_code)]
pub(crate) const DT_SOCK: u8 = 12;

/// One decoded entry from a Linux `getdents64` kernel buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct RawLinuxDirent<'a> {
    pub ino: u64,
    pub d_type: u8,
    /// Raw entry name bytes without the trailing NUL terminator.
    pub name_bytes: &'a [u8],
}

/// Minimum size of `struct linux_dirent64` before `d_name`:
/// `d_ino (8) + d_off (8) + d_reclen (2) + d_type (1) = 19`.
const LINUX_DIRENT64_HEADER_BYTES: usize = 19;

/// Parses a `getdents64` byte buffer, skipping `.` and `..` and stopping safely
/// on truncated or malformed records.
#[allow(dead_code)]
pub(crate) fn parse_linux_dirent64_buffer<'a, F>(buf: &'a [u8], mut on_entry: F)
where
    F: FnMut(RawLinuxDirent<'a>),
{
    let mut offset = 0usize;
    while let Some(header_end) = offset.checked_add(LINUX_DIRENT64_HEADER_BYTES) {
        if header_end > buf.len() {
            break;
        }
        let ino = read_u64_le(buf, offset).unwrap_or(0);
        let reclen = read_u16_le(buf, offset + 16).unwrap_or(0) as usize;
        if reclen < LINUX_DIRENT64_HEADER_BYTES {
            break;
        }
        let Some(rec_end) = offset.checked_add(reclen) else {
            break;
        };
        if rec_end > buf.len() {
            break;
        }
        let d_type = buf[offset + 18];
        let name_field = &buf[header_end..rec_end];
        let nul_pos = name_field
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name_field.len());
        let name_bytes = &name_field[..nul_pos];
        if !name_bytes.is_empty() && name_bytes != b"." && name_bytes != b".." {
            on_entry(RawLinuxDirent {
                ino,
                d_type,
                name_bytes,
            });
        }
        offset = rec_end;
    }
}

/// macOS `getattrlistbulk(2)` attribute bit constants (from `<sys/attr.h>`).
#[allow(dead_code)]
pub(crate) mod macos_attr {
    pub const ATTR_CMN_NAME: u32 = 0x0000_0001;
    pub const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    pub const ATTR_CMN_CRTIME: u32 = 0x0000_0200;
    pub const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    pub const ATTR_CMN_FLAGS: u32 = 0x0000_2000;
    pub const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    pub const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;

    pub const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
    pub const ATTR_FILE_TOTALSIZE: u32 = 0x0000_0002;
    pub const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
    pub const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;

    /// Requested commonattr mask (packed in ascending bit order by XNU).
    pub const REQUESTED_COMMONATTR: u32 = ATTR_CMN_RETURNED_ATTRS
        | ATTR_CMN_NAME
        | ATTR_CMN_OBJTYPE
        | ATTR_CMN_CRTIME
        | ATTR_CMN_MODTIME
        | ATTR_CMN_FLAGS
        | ATTR_CMN_FILEID;

    /// Requested fileattr mask (packed only for non-directory vnodes).
    pub const REQUESTED_FILEATTR: u32 =
        ATTR_FILE_LINKCOUNT | ATTR_FILE_TOTALSIZE | ATTR_FILE_ALLOCSIZE | ATTR_FILE_DATALENGTH;

    /// `fsobj_type_t` values (`<sys/vnode.h>`).
    pub const VREG: u32 = 1;
    pub const VDIR: u32 = 2;
    pub const VBLK: u32 = 3;
    pub const VCHR: u32 = 4;
    pub const VLNK: u32 = 5;
    pub const VSOCK: u32 = 6;
    pub const VFIFO: u32 = 7;

    /// `SF_DATALESS` flag (`<sys/stat.h>`) marking iCloud / FileProvider dataless files.
    pub const SF_DATALESS: u32 = 0x4000_0000;
}

/// Parses a macOS `getattrlistbulk(2)` output buffer packed with
/// `REQUESTED_COMMONATTR` and `REQUESTED_FILEATTR`.
///
/// Layout per entry (XNU packs returned attributes in ascending bit order,
/// preceded by a 4-byte `uint32_t length` and the 20-byte `attribute_set_t`
/// when `ATTR_CMN_RETURNED_ATTRS` is set):
/// - `u32 entry_len`
/// - `attribute_set_t { commonattr, volattr, dirattr, fileattr, forkattr }` (5 * u32)
/// - `attrreference_t name { attr_dataoffset: i32, attr_length: u32 }` (if `ATTR_CMN_NAME`)
/// - `u32 obj_type` (if `ATTR_CMN_OBJTYPE`)
/// - `timespec crtime { tv_sec: i64, tv_nsec: i64 }` (if `ATTR_CMN_CRTIME`)
/// - `timespec modtime { tv_sec: i64, tv_nsec: i64 }` (if `ATTR_CMN_MODTIME`)
/// - `u32 flags` (if `ATTR_CMN_FLAGS`)
/// - `u64 file_id` (if `ATTR_CMN_FILEID`)
/// - `u32 link_count` (if `ATTR_FILE_LINKCOUNT`)
/// - `i64 total_size` (if `ATTR_FILE_TOTALSIZE`)
/// - `i64 alloc_size` (if `ATTR_FILE_ALLOCSIZE`)
/// - `i64 data_length` (if `ATTR_FILE_DATALENGTH`)
#[allow(dead_code)]
pub(crate) fn parse_macos_attrlistbulk_buffer<F>(
    buf: &[u8],
    entry_count: usize,
    mut on_entry: F,
) where
    F: FnMut(BulkDirEntry),
{
    use macos_attr as ma;

    let mut offset = 0usize;
    for _ in 0..entry_count {
        let Some(entry_len_u32) = read_u32_le(buf, offset) else {
            break;
        };
        let entry_len = entry_len_u32 as usize;
        // Minimum: 4-byte length + 20-byte attribute_set_t.
        if entry_len < 24 {
            break;
        }
        let Some(entry_end) = offset.checked_add(entry_len) else {
            break;
        };
        if entry_end > buf.len() {
            break;
        }
        let rec = &buf[offset..entry_end];
        let mut cursor = 4usize;

        let Some(commonattr) = read_u32_le(rec, cursor) else {
            break;
        };
        let Some(fileattr) = read_u32_le(rec, cursor + 12) else {
            break;
        };
        cursor += 20;

        let mut name_opt: Option<CompactString> = None;
        if (commonattr & ma::ATTR_CMN_NAME) != 0 {
            let Some(rel_off) = read_i32_le(rec, cursor) else {
                offset = entry_end;
                continue;
            };
            let Some(name_len) = read_u32_le(rec, cursor + 4) else {
                offset = entry_end;
                continue;
            };
            if rel_off >= 0 {
                let name_start = cursor.saturating_add(rel_off as usize);
                if let Some(name_end) = name_start.checked_add(name_len as usize)
                    && name_end <= rec.len()
                {
                    let raw = &rec[name_start..name_end];
                    let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
                    if !trimmed.is_empty() && trimmed != b"." && trimmed != b".." {
                        name_opt = Some(CompactString::from(String::from_utf8_lossy(trimmed)));
                    }
                }
            }
            cursor += 8;
        }

        let mut obj_type = ma::VREG;
        if (commonattr & ma::ATTR_CMN_OBJTYPE) != 0 {
            if let Some(v) = read_u32_le(rec, cursor) {
                obj_type = v;
            }
            cursor += 4;
        }

        let mut created_unix = 0u32;
        if (commonattr & ma::ATTR_CMN_CRTIME) != 0 {
            if let Some(sec) = read_i64_le(rec, cursor)
                && sec > 0
            {
                created_unix = u32::try_from(sec).unwrap_or(u32::MAX);
            }
            cursor += 16;
        }

        let mut modified_unix = 0u32;
        if (commonattr & ma::ATTR_CMN_MODTIME) != 0 {
            if let Some(sec) = read_i64_le(rec, cursor)
                && sec > 0
            {
                modified_unix = u32::try_from(sec).unwrap_or(u32::MAX);
            }
            cursor += 16;
        }

        let mut flags = 0u32;
        if (commonattr & ma::ATTR_CMN_FLAGS) != 0 {
            if let Some(v) = read_u32_le(rec, cursor) {
                flags = v;
            }
            cursor += 4;
        }

        let mut file_id = 0u64;
        if (commonattr & ma::ATTR_CMN_FILEID) != 0 {
            if let Some(v) = read_u64_le(rec, cursor) {
                file_id = v;
            }
            cursor += 8;
        }

        let mut nlink = 0u32;
        if (fileattr & ma::ATTR_FILE_LINKCOUNT) != 0 {
            if let Some(v) = read_u32_le(rec, cursor) {
                nlink = v;
            }
            cursor += 4;
        }

        let mut total_size = 0u64;
        if (fileattr & ma::ATTR_FILE_TOTALSIZE) != 0 {
            if let Some(v) = read_i64_le(rec, cursor)
                && v > 0
            {
                total_size = v.cast_unsigned();
            }
            cursor += 8;
        }

        let mut alloc_size = 0u64;
        if (fileattr & ma::ATTR_FILE_ALLOCSIZE) != 0 {
            if let Some(v) = read_i64_le(rec, cursor)
                && v > 0
            {
                alloc_size = v.cast_unsigned();
            }
            cursor += 8;
        }

        let mut data_length = 0u64;
        if (fileattr & ma::ATTR_FILE_DATALENGTH) != 0
            && let Some(v) = read_i64_le(rec, cursor)
            && v > 0
        {
            data_length = v.cast_unsigned();
        }

        if let Some(name) = name_opt {
            let is_dir = obj_type == ma::VDIR;
            let is_symlink = obj_type == ma::VLNK;
            let is_special = matches!(obj_type, ma::VBLK | ma::VCHR | ma::VSOCK | ma::VFIFO);
            let is_dataless = !is_dir && (flags & ma::SF_DATALESS) != 0;

            let size = if is_dir {
                0
            } else if data_length > 0 {
                data_length
            } else {
                total_size
            };
            let allocated = if is_dir || is_dataless { 0 } else { alloc_size };

            on_entry(BulkDirEntry {
                name,
                size,
                allocated,
                file_id,
                nlink,
                modified_unix,
                created_unix,
                is_dir,
                is_symlink,
                is_reparse_point: false,
                is_dataless,
                is_special,
            });
        }

        offset = entry_end;
    }
}

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(off..off.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

#[inline]
fn read_i32_le(buf: &[u8], off: usize) -> Option<i32> {
    let bytes: [u8; 4] = buf.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(i32::from_le_bytes(bytes))
}

#[inline]
fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    let bytes: [u8; 8] = buf.get(off..off.checked_add(8)?)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

#[inline]
fn read_i64_le(buf: &[u8], off: usize) -> Option<i64> {
    let bytes: [u8; 8] = buf.get(off..off.checked_add(8)?)?.try_into().ok()?;
    Some(i64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_linux_dirent(buf: &mut Vec<u8>, ino: u64, d_type: u8, name: &[u8]) {
        let raw_len = LINUX_DIRENT64_HEADER_BYTES + name.len() + 1;
        let reclen = (raw_len + 7) & !7;
        buf.extend_from_slice(&ino.to_le_bytes());
        buf.extend_from_slice(&0i64.to_le_bytes());
        buf.extend_from_slice(&(reclen as u16).to_le_bytes());
        buf.push(d_type);
        buf.extend_from_slice(name);
        buf.push(0);
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }
    }

    #[test]
    fn linux_dirent64_parses_entries_and_skips_dots() {
        let mut buf = Vec::new();
        push_linux_dirent(&mut buf, 1, DT_DIR, b".");
        push_linux_dirent(&mut buf, 2, DT_DIR, b"..");
        push_linux_dirent(&mut buf, 100, DT_REG, b"Cargo.toml");
        push_linux_dirent(&mut buf, 200, DT_DIR, b"src");
        push_linux_dirent(&mut buf, 300, DT_LNK, b"latest");

        let mut entries = Vec::new();
        parse_linux_dirent64_buffer(&buf, |e| entries.push((e.ino, e.d_type, e.name_bytes.to_vec())));

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0], (100, DT_REG, b"Cargo.toml".to_vec()));
        assert_eq!(entries[1], (200, DT_DIR, b"src".to_vec()));
        assert_eq!(entries[2], (300, DT_LNK, b"latest".to_vec()));
    }

    #[test]
    fn linux_dirent64_handles_malformed_and_truncated_buffers_without_panic() {
        // Zero reclen must terminate immediately.
        let zero_buf = vec![0u8; 64];
        let mut count = 0usize;
        parse_linux_dirent64_buffer(&zero_buf, |_| count += 1);
        assert_eq!(count, 0);

        // Truncated record where reclen exceeds buffer length.
        let mut trunc = Vec::new();
        push_linux_dirent(&mut trunc, 42, DT_REG, b"alpha.bin");
        trunc.truncate(trunc.len() - 4);
        parse_linux_dirent64_buffer(&trunc, |_| count += 1);
        assert_eq!(count, 0);
    }

    #[allow(clippy::too_many_arguments)]
    fn build_macos_bulk_record(
        name: &str,
        obj_type: u32,
        crtime: i64,
        modtime: i64,
        flags: u32,
        file_id: u64,
        file_attrs: Option<(u32, i64, i64, i64)>,
    ) -> Vec<u8> {
        use macos_attr as ma;

        let commonattr = ma::REQUESTED_COMMONATTR;
        let fileattr = if file_attrs.is_some() {
            ma::REQUESTED_FILEATTR
        } else {
            0
        };

        let mut rec = Vec::new();
        // Placeholder for u32 length
        rec.extend_from_slice(&0u32.to_le_bytes());
        // attribute_set_t (5 * u32)
        rec.extend_from_slice(&commonattr.to_le_bytes());
        rec.extend_from_slice(&0u32.to_le_bytes());
        rec.extend_from_slice(&0u32.to_le_bytes());
        rec.extend_from_slice(&fileattr.to_le_bytes());
        rec.extend_from_slice(&0u32.to_le_bytes());

        // attrreference_t for name (8 bytes): fill offset after fixed fields
        let name_ref_pos = rec.len();
        rec.extend_from_slice(&0i32.to_le_bytes());
        rec.extend_from_slice(&((name.len() + 1) as u32).to_le_bytes());

        // obj_type (4)
        rec.extend_from_slice(&obj_type.to_le_bytes());
        // crtime (16)
        rec.extend_from_slice(&crtime.to_le_bytes());
        rec.extend_from_slice(&0i64.to_le_bytes());
        // modtime (16)
        rec.extend_from_slice(&modtime.to_le_bytes());
        rec.extend_from_slice(&0i64.to_le_bytes());
        // flags (4)
        rec.extend_from_slice(&flags.to_le_bytes());
        // file_id (8)
        rec.extend_from_slice(&file_id.to_le_bytes());

        if let Some((nlink, total_size, alloc_size, data_len)) = file_attrs {
            rec.extend_from_slice(&nlink.to_le_bytes());
            rec.extend_from_slice(&total_size.to_le_bytes());
            rec.extend_from_slice(&alloc_size.to_le_bytes());
            rec.extend_from_slice(&data_len.to_le_bytes());
        }

        // Variable-length NUL-terminated name payload
        let name_data_pos = rec.len();
        let rel_off = (name_data_pos - name_ref_pos) as i32;
        rec[name_ref_pos..name_ref_pos + 4].copy_from_slice(&rel_off.to_le_bytes());
        rec.extend_from_slice(name.as_bytes());
        rec.push(0);

        while !rec.len().is_multiple_of(4) {
            rec.push(0);
        }
        let total_len = rec.len() as u32;
        rec[0..4].copy_from_slice(&total_len.to_le_bytes());
        rec
    }

    #[test]
    fn macos_getattrlistbulk_parses_file_dir_hardlink_and_dataless() {
        use macos_attr as ma;

        let mut buf = Vec::new();
        buf.extend_from_slice(&build_macos_bulk_record(
            "video.mp4",
            ma::VREG,
            1_700_000_000,
            1_700_000_500,
            0,
            9001,
            Some((2, 10_000, 12_288, 10_000)),
        ));
        buf.extend_from_slice(&build_macos_bulk_record(
            "icloud.bin",
            ma::VREG,
            1_700_000_000,
            1_700_000_600,
            ma::SF_DATALESS,
            9002,
            Some((1, 50_000, 53_248, 50_000)),
        ));
        buf.extend_from_slice(&build_macos_bulk_record(
            "sub",
            ma::VDIR,
            1_700_000_000,
            1_700_000_700,
            0,
            9003,
            None,
        ));

        let mut out = Vec::new();
        parse_macos_attrlistbulk_buffer(&buf, 3, |e| out.push(e));
        assert_eq!(out.len(), 3);

        assert_eq!(out[0].name.as_str(), "video.mp4");
        assert_eq!(out[0].size, 10_000);
        assert_eq!(out[0].allocated, 12_288);
        assert_eq!(out[0].file_id, 9001);
        assert_eq!(out[0].nlink, 2);
        assert!(!out[0].is_dataless);

        assert_eq!(out[1].name.as_str(), "icloud.bin");
        assert_eq!(out[1].size, 50_000);
        assert_eq!(out[1].allocated, 0, "Dataless iCloud files must report 0 allocated bytes");
        assert!(out[1].is_dataless);
        assert_eq!(out[1].nlink, 1);

        assert_eq!(out[2].name.as_str(), "sub");
        assert!(out[2].is_dir);
        assert_eq!(out[2].file_id, 9003);
    }

    #[test]
    fn macos_getattrlistbulk_handles_corrupt_length_safely() {
        let mut bad = vec![0u8; 32];
        // Entry length smaller than header (12 < 24)
        bad[0..4].copy_from_slice(&12u32.to_le_bytes());
        let mut count = 0usize;
        parse_macos_attrlistbulk_buffer(&bad, 5, |_| count += 1);
        assert_eq!(count, 0);
    }
}
