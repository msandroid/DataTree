use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use compact_str::CompactString;
use crossbeam::channel::{Sender, bounded};
use rayon::prelude::*;
use smallvec::SmallVec;

use super::traversal::{DirectScanSnapshot, ScanEvent, TraversalStats};
use crate::{
    arena::{FastStringPoolBuilder, FileArenaSnapshot, FileNode, NO_INDEX, NodeStorage},
    time_utils::nt_time_to_unix,
};

const MFT_RECORD_SIZE: usize = 1024;
const CHUNK_SIZE: usize = 4 * 1024 * 1024; // 4MB Reusable Staging Buffer (4096 records/chunk)
const MAX_PIPELINE_BUFFERS: usize = 16; // Up to 64MB in flight for full multi-core overlap

const FLAG_IS_DIR: u8 = 1 << 0;
const FLAG_IS_SYMLINK: u8 = 1 << 1;
const FLAG_HAS_ATTR_LIST: u8 = 1 << 2;
const FLAG_UNTRUSTED_SIZE: u8 = 1 << 3;
const FLAG_EXTENSION_RECORD: u8 = 1 << 4;
const FLAG_DATALESS: u8 = 1 << 5;
const FLAG_PRESENT: u8 = 1 << 7;

const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
const IO_REPARSE_TAG_CLOUD_MASK: u32 = 0xFFFF_0FFF;
const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
const FILE_ATTRIBUTE_UNPINNED: u32 = 0x0010_0000;

// Windows kernel storage flags for raw sector-aligned direct I/O
#[cfg(target_os = "windows")]
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
#[cfg(target_os = "windows")]
const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;

/// Strictly aligned 4096-byte memory page required to satisfy Windows Direct I/O (DMA) alignment
#[repr(C, align(4096))]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct AlignedPage {
    data: [u8; 4096],
}

/// Compact, zero-initializable MFT entry stored directly in a flat array
/// without `Option` overhead. Presence is indicated by `FLAG_PRESENT`.
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C, align(8))]
struct MftEntry {
    size: u64,
    allocated: u64,
    parent_record_id: u32,
    modified_timestamp: u32,
    created_timestamp: u32,
    name_offset: u32,
    name_chunk: u16,
    name_len: u16,
    name_priority: u8,
    /// Bit flags:
    /// - bit 0 (1): `is_dir`
    /// - bit 1 (2): `is_symlink`
    /// - bit 2 (4): `has_attr_list`
    /// - bit 3 (8): `untrusted_size`
    /// - bit 4 (16): extension record (`parent_record_id` holds base record id)
    /// - bit 7 (128): slot is occupied (`present`)
    flags: u8,
    _padding: [u8; 2],
}

impl MftEntry {
    #[inline]
    const fn is_present(&self) -> bool {
        (self.flags & FLAG_PRESENT) != 0
    }

    #[inline]
    const fn is_dir(&self) -> bool {
        (self.flags & FLAG_IS_DIR) != 0
    }

    #[inline]
    const fn has_name(&self) -> bool {
        self.name_len != 0
    }
}

struct TraversalFrame {
    record_id: u64,
    parent_arena_idx: u32,
}

#[derive(Clone)]
struct DataRun {
    length_clusters: u64,
    lcn: Option<i64>, // None means sparse
}

#[derive(Clone)]
struct ExtractedLink {
    /// Record id for folder that contains the hard link.
    parent_ref: u64,
    /// Record id with metadata.
    record_id: u64,
    /// Record id that contained the extracted name, this might differ from
    /// `record_id` if there are extension records for the file.
    source_id: u64,
    /// Name for the file/folder with `record_id` inside folder with `parent_ref` id.
    name: CompactString,
    /// Priority of this link name, for a single parent only the link with the
    /// highest priority should be kept.
    priority: u8,
}

struct IngestionChunk {
    buffer: Vec<AlignedPage>,
    start_record_id: u64,
    bytes_read: usize,
}

struct RawLink<'a> {
    parent_ref: u64,
    name_raw: &'a [u8],
    priority: u8,
}

/// Decodes a UTF-16LE filename slice directly into a `String` buffer using an
/// ASCII fast path that avoids heap allocations.
#[inline]
fn decode_utf16_into_string(name_raw: &[u8], out: &mut String) -> (u32, u16) {
    let start_offset = out.len() as u32;
    let len = name_raw.len() / 2;
    if len == 0 {
        return (start_offset, 0);
    }

    let chunks = name_raw.as_chunks::<2>().0;
    let mut is_ascii = true;
    for chunk in chunks {
        if (chunk[1] | (chunk[0] & 0x80)) != 0 {
            is_ascii = false;
            break;
        }
    }

    if is_ascii {
        let mut ascii_buf = [0u8; 256];
        let safe_len = len.min(256);
        for (dst, src) in ascii_buf[..safe_len].iter_mut().zip(chunks) {
            *dst = src[0];
        }
        if let Ok(s) = std::str::from_utf8(&ascii_buf[..safe_len]) {
            out.push_str(s);
            return (start_offset, safe_len as u16);
        }
    }

    // Wide / Unicode fallback on stack buffer (NTFS names are <= 255 UTF-16 units)
    let mut u16_buf = [0u16; 256];
    let safe_len = len.min(256);
    for (dst, src) in u16_buf[..safe_len].iter_mut().zip(chunks) {
        *dst = u16::from_le_bytes([src[0], src[1]]);
    }
    for decoded in std::char::decode_utf16(u16_buf[..safe_len].iter().copied()) {
        out.push(decoded.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    let written = (out.len() - start_offset as usize).min(u16::MAX as usize) as u16;
    (start_offset, written)
}

/// Decodes a UTF-16LE filename into a `CompactString` (used for rare secondary hardlinks / extension links).
#[inline]
fn decode_utf16_name_to_compact_string(name_raw: &[u8]) -> CompactString {
    let len = name_raw.len() / 2;
    if len == 0 {
        return CompactString::new("");
    }

    let chunks = name_raw.as_chunks::<2>().0;
    let mut is_ascii = true;
    for chunk in chunks {
        if (chunk[1] | (chunk[0] & 0x80)) != 0 {
            is_ascii = false;
            break;
        }
    }

    if is_ascii {
        let mut ascii_buf = [0u8; 256];
        let safe_len = len.min(256);
        for (dst, src) in ascii_buf[..safe_len].iter_mut().zip(chunks) {
            *dst = src[0];
        }
        if let Ok(s) = std::str::from_utf8(&ascii_buf[..safe_len]) {
            return CompactString::new(s);
        }
    }

    let mut u16_buf = [0u16; 256];
    let safe_len = len.min(256);
    for (dst, src) in u16_buf[..safe_len].iter_mut().zip(chunks) {
        *dst = u16::from_le_bytes([src[0], src[1]]);
    }
    String::from_utf16(&u16_buf[..safe_len])
        .map_or_else(|_| CompactString::new(""), CompactString::new)
}

#[inline]
fn resolve_entry_name<'a>(entry: &MftEntry, name_chunks: &'a [String]) -> Option<&'a str> {
    if entry.name_len == 0 {
        return None;
    }
    let chunk = name_chunks.get(entry.name_chunk as usize)?;
    let start = entry.name_offset as usize;
    let end = start.checked_add(entry.name_len as usize)?;
    chunk.get(start..end)
}

/// Applies the NTFS Sector Update Sequence Array (USA) fixup in-place to guarantee sector integrity.
#[inline]
fn apply_fixup(buffer: &mut [u8]) -> bool {
    if buffer.len() < 24 {
        return false;
    }
    if &buffer[0..4] != b"FILE" && &buffer[0..4] != b"INDX" {
        return false;
    }
    let update_seq_offset = u16::from_le_bytes([buffer[4], buffer[5]]) as usize;
    let update_seq_count = u16::from_le_bytes([buffer[6], buffer[7]]) as usize;

    // Hardened bounds checks to prevent overflows and out-of-bounds indexing
    if update_seq_count == 0 || update_seq_offset + 2 > buffer.len() {
        return false;
    }
    if update_seq_offset + update_seq_count * 2 > buffer.len() {
        return false;
    }

    let usn = [buffer[update_seq_offset], buffer[update_seq_offset + 1]];
    let mut array_pos = update_seq_offset + 2;
    let mut sector_pos = 512 - 2;

    for _ in 1..update_seq_count {
        if sector_pos + 2 > buffer.len() || array_pos + 2 > buffer.len() {
            return false;
        }
        if [buffer[sector_pos], buffer[sector_pos + 1]] != usn {
            return false;
        }
        buffer[sector_pos] = buffer[array_pos];
        buffer[sector_pos + 1] = buffer[array_pos + 1];
        array_pos += 2;
        sector_pos += 512;
    }
    true
}

/// Decodes non-resident data runs mapping the sequential cluster layout.
fn decode_data_runs(mut data_runs_bytes: &[u8]) -> Vec<DataRun> {
    let mut runs = Vec::new();
    let mut previous_lcn = 0i64;

    while !data_runs_bytes.is_empty() {
        let header = data_runs_bytes[0];
        if header == 0 {
            break;
        }
        data_runs_bytes = &data_runs_bytes[1..];

        let len_bytes_count = (header & 0x0F) as usize;
        let offset_bytes_count = ((header & 0xF0) >> 4) as usize;

        // Hardening against integer-overflow on stack allocation sizes
        if len_bytes_count > 8 || offset_bytes_count > 8 {
            break;
        }
        if len_bytes_count == 0 && offset_bytes_count == 0 {
            break; // Avoid infinite loops on malformed run headers
        }

        if data_runs_bytes.len() < len_bytes_count + offset_bytes_count {
            break;
        }

        let mut len_buf = [0u8; 8];
        if let Some(slice) = data_runs_bytes.get(..len_bytes_count) {
            len_buf[..len_bytes_count].copy_from_slice(slice);
        } else {
            break;
        }
        let length_clusters = u64::from_le_bytes(len_buf);
        data_runs_bytes = &data_runs_bytes[len_bytes_count..];

        let lcn = if offset_bytes_count > 0 {
            let mut off_buf = [0u8; 8];
            if let Some(slice) = data_runs_bytes.get(..offset_bytes_count) {
                off_buf[..offset_bytes_count].copy_from_slice(slice);
            } else {
                break;
            }
            let mut offset = i64::from_le_bytes(off_buf);
            let unused_bits = (8 - offset_bytes_count) * 8;
            offset = (offset << unused_bits) >> unused_bits;
            data_runs_bytes = &data_runs_bytes[offset_bytes_count..];

            let current_lcn = previous_lcn.wrapping_add(offset);
            previous_lcn = current_lcn;
            Some(current_lcn)
        } else {
            None
        };

        runs.push(DataRun {
            length_clusters,
            lcn,
        });
    }
    runs
}

/// Extracts the non-resident `$DATA` runs and logical length from `$MFT` Record 0.
fn parse_mft0_data_runs(record_data: &[u8]) -> (Vec<DataRun>, u64) {
    if record_data.len() < 24 {
        return (Vec::new(), 0);
    }
    let mut offset = u16::from_le_bytes([record_data[20], record_data[21]]) as usize;
    while offset + 8 <= record_data.len() {
        let ty = u32::from_le_bytes([
            record_data[offset],
            record_data[offset + 1],
            record_data[offset + 2],
            record_data[offset + 3],
        ]);
        if ty == 0xFFFF_FFFF {
            break;
        }
        let length = u32::from_le_bytes([
            record_data[offset + 4],
            record_data[offset + 5],
            record_data[offset + 6],
            record_data[offset + 7],
        ]) as usize;
        if length < 16 || offset + length > record_data.len() {
            break;
        }

        let is_non_resident = record_data[offset + 8] != 0;
        if ty == 0x80 && is_non_resident && length >= 56 {
            let payload = &record_data[offset..offset + length];
            let data_runs_offset = u16::from_le_bytes([payload[32], payload[33]]) as usize;
            if data_runs_offset < payload.len() {
                let value_length = u64::from_le_bytes([
                    payload[48],
                    payload[49],
                    payload[50],
                    payload[51],
                    payload[52],
                    payload[53],
                    payload[54],
                    payload[55],
                ]);
                let runs = decode_data_runs(&payload[data_runs_offset..]);
                return (runs, value_length);
            }
        }
        offset += length;
    }
    (Vec::new(), 0)
}

/// Extracts standard info timestamps (`created`, `modified`) and DOS file
/// attributes from a resident `$STANDARD_INFORMATION` (`0x10`) attribute.
#[inline]
fn parse_standard_information(payload: &[u8]) -> Option<(u32, u32, u32)> {
    if payload.len() < 24 {
        return None;
    }
    let val_offset = u16::from_le_bytes([payload[20], payload[21]]) as usize;
    if val_offset + 16 <= payload.len() {
        let std_info = &payload[val_offset..];
        let created = nt_time_to_unix(u64::from_le_bytes([
            std_info[0],
            std_info[1],
            std_info[2],
            std_info[3],
            std_info[4],
            std_info[5],
            std_info[6],
            std_info[7],
        ]));
        let modified = nt_time_to_unix(u64::from_le_bytes([
            std_info[8],
            std_info[9],
            std_info[10],
            std_info[11],
            std_info[12],
            std_info[13],
            std_info[14],
            std_info[15],
        ]));
        let dos_attrs = if std_info.len() >= 36 {
            u32::from_le_bytes([std_info[32], std_info[33], std_info[34], std_info[35]])
        } else {
            0
        };
        Some((created, modified, dos_attrs))
    } else {
        None
    }
}

/// Single-pass parser for a single MFT record.
///
/// Avoids intermediate `AttributeHeader` allocations and defers UTF-16 decoding
/// until after per-parent namespace deduplication so DOS 8.3 names are never
/// decoded when a Win32 name exists in the same record.
#[inline]
fn parse_record_single_pass(
    record_buffer: &[u8],
    record_id: usize,
    base_record_id: u64,
    is_dir: bool,
    chunk_idx: u16,
    local_name_buf: &mut String,
    local_links: &mut Vec<ExtractedLink>,
) -> Option<MftEntry> {
    if record_buffer.len() < 24 {
        return None;
    }
    let mut offset = u16::from_le_bytes([record_buffer[20], record_buffer[21]]) as usize;
    if offset >= record_buffer.len() {
        return None;
    }

    let mut raw_links: SmallVec<[RawLink<'_>; 2]> = SmallVec::new();
    let mut unnamed_data_size = None;
    let mut unnamed_allocated = 0u64;
    let mut named_allocated = 0u64;
    let mut has_attr_list = false;
    let mut has_reparse_point = false;
    let mut reparse_tag: Option<u32> = None;
    let mut dos_attrs = 0u32;
    let mut fallback_size = 0u64;
    let mut modified = 0u32;
    let mut created = 0u32;

    while offset + 8 <= record_buffer.len() {
        let ty = u32::from_le_bytes([
            record_buffer[offset],
            record_buffer[offset + 1],
            record_buffer[offset + 2],
            record_buffer[offset + 3],
        ]);
        if ty == 0xFFFF_FFFF {
            break;
        }
        let length = u32::from_le_bytes([
            record_buffer[offset + 4],
            record_buffer[offset + 5],
            record_buffer[offset + 6],
            record_buffer[offset + 7],
        ]) as usize;

        if length < 16 || offset + length > record_buffer.len() {
            break;
        }

        let is_non_resident = record_buffer[offset + 8] != 0;
        let payload = &record_buffer[offset..offset + length];

        match ty {
            0x30 if !is_non_resident && length >= 24 => {
                let val_offset = u16::from_le_bytes([payload[20], payload[21]]) as usize;
                let val_len =
                    u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]])
                        as usize;

                if val_offset + val_len <= length && val_len >= 66 {
                    let val = &payload[val_offset..val_offset + val_len];
                    let parent_ref = u64::from_le_bytes([
                        val[0], val[1], val[2], val[3], val[4], val[5], val[6], val[7],
                    ]) & 0x0000_ffff_ffff_ffff;

                    let namespace = val[65];
                    let priority = match namespace {
                        1 => 3, // Win32
                        3 => 2, // Win32AndDos
                        2 => 1, // Dos
                        _ => 0, // Posix
                    };

                    let name_len = val[64] as usize;
                    if let Some(name_raw) = val.get(66..66 + name_len * 2) {
                        let mut existing_idx = None;
                        for (idx, item) in raw_links.iter().enumerate() {
                            if item.parent_ref == parent_ref {
                                existing_idx = Some(idx);
                                break;
                            }
                        }
                        if let Some(idx) = existing_idx {
                            if priority > raw_links[idx].priority {
                                raw_links[idx].name_raw = name_raw;
                                raw_links[idx].priority = priority;
                            }
                        } else {
                            raw_links.push(RawLink {
                                parent_ref,
                                name_raw,
                                priority,
                            });
                        }
                    }

                    if fallback_size == 0 {
                        fallback_size = u64::from_le_bytes([
                            val[48], val[49], val[50], val[51], val[52], val[53], val[54], val[55],
                        ]);
                    }
                    dos_attrs |= u32::from_le_bytes([val[56], val[57], val[58], val[59]]);
                }
            }
            0x80 => {
                let name_length = payload[9] as usize;
                let value_length = if is_non_resident {
                    if length >= 56 {
                        u64::from_le_bytes([
                            payload[48],
                            payload[49],
                            payload[50],
                            payload[51],
                            payload[52],
                            payload[53],
                            payload[54],
                            payload[55],
                        ])
                    } else {
                        0
                    }
                } else if length >= 20 {
                    u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]) as u64
                } else {
                    0
                };

                let allocated_size = if is_non_resident && length >= 48 {
                    u64::from_le_bytes([
                        payload[40],
                        payload[41],
                        payload[42],
                        payload[43],
                        payload[44],
                        payload[45],
                        payload[46],
                        payload[47],
                    ])
                } else {
                    0
                };

                if name_length == 0 {
                    unnamed_data_size = Some(value_length);
                    unnamed_allocated = unnamed_allocated.max(allocated_size);
                } else {
                    named_allocated =
                        named_allocated.saturating_add(allocated_size.max(value_length));
                }
            }
            0x10 if !is_non_resident => {
                if let Some((cre, mod_t, attrs)) = parse_standard_information(payload) {
                    created = cre;
                    modified = mod_t;
                    dos_attrs |= attrs;
                }
            }
            0x20 => {
                has_attr_list = true;
            }
            0xC0 => {
                has_reparse_point = true;
                if !is_non_resident && length >= 24 {
                    let val_offset = u16::from_le_bytes([payload[20], payload[21]]) as usize;
                    let val_len =
                        u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]])
                            as usize;
                    if val_len >= 4 && val_offset + 4 <= length {
                        reparse_tag = Some(u32::from_le_bytes([
                            payload[val_offset],
                            payload[val_offset + 1],
                            payload[val_offset + 2],
                            payload[val_offset + 3],
                        ]));
                    }
                }
            }
            _ => {}
        }

        offset += length;
    }

    if raw_links.is_empty() && !has_attr_list {
        return None;
    }

    let (actual_size, size_is_trusted) = match unnamed_data_size {
        Some(size) if size > 0 => (size, true),
        Some(0) if fallback_size == 0 && !has_attr_list && !has_reparse_point => (0, true),
        _ => (fallback_size, false),
    };

    let allocated = unnamed_allocated
        .saturating_add(named_allocated)
        .max(if actual_size == 0 {
            0
        } else {
            unnamed_allocated
        });

    let is_symlink = matches!(
        reparse_tag,
        Some(IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_MOUNT_POINT)
    );
    let is_cloud_reparse =
        reparse_tag.is_some_and(|tag| (tag & IO_REPARSE_TAG_CLOUD_MASK) == IO_REPARSE_TAG_CLOUD);
    let is_dataless = crate::fs_utils::is_dataless_windows_attributes(dos_attrs)
        || (is_cloud_reparse
            && ((dos_attrs & (FILE_ATTRIBUTE_UNPINNED | FILE_ATTRIBUTE_OFFLINE)) != 0
                || (unnamed_allocated == 0 && actual_size > 0)));

    let mut entry_flags = FLAG_PRESENT;
    if is_symlink {
        entry_flags |= FLAG_IS_SYMLINK;
    }
    if has_attr_list {
        entry_flags |= FLAG_HAS_ATTR_LIST;
    }
    if base_record_id != 0 {
        entry_flags |= FLAG_EXTENSION_RECORD;
    }

    let size = if is_dir {
        entry_flags |= FLAG_IS_DIR;
        0
    } else {
        if is_dataless {
            entry_flags |= FLAG_DATALESS;
        }
        if !size_is_trusted {
            entry_flags |= FLAG_UNTRUSTED_SIZE;
        }
        actual_size
    };

    let main_record_id = if base_record_id == 0 {
        record_id as u64
    } else {
        base_record_id
    };

    let (parent_record_id, name_offset, name_len, name_priority) = if base_record_id == 0
        && let Some(first) = raw_links.pop()
    {
        let (off, len) = decode_utf16_into_string(first.name_raw, local_name_buf);
        (first.parent_ref as u32, off, len, first.priority)
    } else {
        (base_record_id as u32, 0, 0, 0)
    };

    // Any remaining links (hardlinks or links extracted from extension records)
    for link in raw_links {
        local_links.push(ExtractedLink {
            parent_ref: link.parent_ref,
            record_id: main_record_id,
            source_id: record_id as u64,
            name: decode_utf16_name_to_compact_string(link.name_raw),
            priority: link.priority,
        });
    }

    Some(MftEntry {
        size,
        allocated: if is_dir { 0 } else { allocated },
        parent_record_id,
        modified_timestamp: modified,
        created_timestamp: created,
        name_offset,
        name_chunk: chunk_idx,
        name_len,
        name_priority,
        flags: entry_flags,
        _padding: [0; 2],
    })
}

/// Reconstructs the absolute path of an MFT record purely in-memory by walking up parent references.
fn reconstruct_path(
    mft_entries: &[MftEntry],
    record_id: u64,
    root_record_id: u64,
    root_path: &Path,
    name_chunks: &[String],
) -> PathBuf {
    let mut path = PathBuf::new();
    let mut curr = record_id;

    let mut segments = SmallVec::<[&str; 16]>::new();
    let mut visited = SmallVec::<[u64; 16]>::new();

    while curr != root_record_id {
        if visited.contains(&curr) {
            break;
        }
        visited.push(curr);

        if let Some(entry) = mft_entries.get(curr as usize)
            && entry.is_present()
        {
            if let Some(name) = resolve_entry_name(entry, name_chunks) {
                segments.push(name);
            }
            curr = entry.parent_record_id as u64;
        } else {
            break;
        }
    }

    path.push(root_path);
    for segment in segments.into_iter().rev() {
        path.push(segment);
    }
    path
}

/// Sweeps the in-memory tree starting from the Root record to locate the target directory using flat links.
fn find_target_record_in_memory_flat(
    mft_entries: &[MftEntry],
    first_child: &[u32],
    next_sibling: &[u32],
    root_path: &Path,
    name_chunks: &[String],
) -> u64 {
    let mut current_record = 5u64; // Root folder constant
    let mut components = Vec::new();
    for component in root_path.components() {
        if let std::path::Component::Normal(name) = component {
            components.push(name.to_string_lossy().to_ascii_lowercase());
        }
    }

    for segment in components {
        let mut found = false;
        let mut child_record = first_child[current_record as usize];
        while child_record != NO_INDEX {
            if let Some(entry) = mft_entries.get(child_record as usize)
                && entry.is_present()
                && entry.is_dir()
                && let Some(name_str) = resolve_entry_name(entry, name_chunks)
                && name_str.eq_ignore_ascii_case(&segment)
            {
                current_record = child_record as u64;
                found = true;
                break;
            }
            child_record = next_sibling[child_record as usize];
        }
        if !found {
            return 5; // Fallback to root directory if the nested hierarchy cannot be mapped
        }
    }
    current_record
}

#[inline]
const fn connect_child(
    arena: &mut [FileNode],
    last_child_map: &mut [u32],
    parent_idx: u32,
    child_idx: u32,
) {
    let p_idx = parent_idx as usize;
    let last_child = last_child_map[p_idx];
    if last_child == NO_INDEX {
        arena[p_idx].first_child = child_idx;
    } else {
        arena[last_child as usize].next_sibling = child_idx;
    }
    last_child_map[p_idx] = child_idx;
}

/// Consolidates parallel lock-free ingestion streams, assembles internal hierarchies,
/// and builds the final `FileArenaSnapshot` directly without per-entry channel serialization.
#[expect(clippy::too_many_arguments)]
fn process_mft_chunks(
    filled_rx: &crossbeam::channel::Receiver<IngestionChunk>,
    empty_tx: &crossbeam::channel::Sender<Vec<AlignedPage>>,
    max_records: u64,
    search_root_path: &Path,
    allow_manual_fs_checks: bool,
    scan_cancel: &Arc<AtomicBool>,
    event_tx: &Sender<Vec<ScanEvent>>,
    stats: &TraversalStats,
) {
    const TAKE_RESERVED_NTFS_RECORDS: bool = false;

    let mut mft_entries: Vec<MftEntry> = vec![bytemuck::Zeroable::zeroed(); max_records as usize];

    let estimated_chunks = ((max_records as usize * MFT_RECORD_SIZE).div_ceil(CHUNK_SIZE)).max(1);
    let name_chunks_slot = parking_lot::Mutex::new(Vec::<String>::with_capacity(estimated_chunks));
    let side_channel_links = parking_lot::Mutex::new(Vec::<ExtractedLink>::new());

    // Consume chunks and parse records concurrently using Rayon threads (lock-free string decoding)
    rayon::scope(|scope| {
        let mut remaining_slice = mft_entries.as_mut_slice();
        let mut current_pos = 0usize;
        let mut next_chunk_idx = 0u16;

        while let Ok(chunk) = filled_rx.recv() {
            if scan_cancel.load(Ordering::Relaxed) {
                break;
            }
            let records_count = chunk.bytes_read / MFT_RECORD_SIZE;
            let start_idx = chunk.start_record_id as usize;
            let safe_records_count = records_count.min(max_records as usize - start_idx);

            let gap = start_idx.saturating_sub(current_pos);
            let total_needed = gap + safe_records_count;

            let slice = std::mem::take(&mut remaining_slice);

            if total_needed <= slice.len() {
                let (gap_and_chunk, next_remaining) = slice.split_at_mut(total_needed);
                let target_slice = &mut gap_and_chunk[gap..];

                remaining_slice = next_remaining;
                current_pos = start_idx + safe_records_count;

                let chunk_idx = next_chunk_idx;
                next_chunk_idx = next_chunk_idx.saturating_add(1);

                let side_channel_links = &side_channel_links;
                let name_chunks_slot = &name_chunks_slot;
                let empty_tx = &empty_tx;

                scope.spawn(move |_| {
                    let mut chunk = chunk;
                    let chunk_bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut chunk.buffer);
                    let mut local_links = Vec::new();
                    // Pre-size local string arena (~24 bytes avg filename per active record)
                    let mut local_name_buf = String::with_capacity(safe_records_count * 24);

                    for (i, entry_slot) in target_slice.iter_mut().enumerate() {
                        let record_id = start_idx + i;
                        let offset = i * MFT_RECORD_SIZE;
                        if offset + MFT_RECORD_SIZE > chunk.bytes_read {
                            continue;
                        }
                        let record_buffer = &mut chunk_bytes[offset..offset + MFT_RECORD_SIZE];

                        if !(record_buffer[..4] == *b"FILE" && apply_fixup(record_buffer)) {
                            continue;
                        }
                        let flags = u16::from_le_bytes([record_buffer[22], record_buffer[23]]);
                        if (flags & 1) == 0 {
                            continue;
                        }

                        if !(TAKE_RESERVED_NTFS_RECORDS || record_id >= 16) {
                            continue;
                        }

                        let base_file_ref = u64::from_le_bytes([
                            record_buffer[32],
                            record_buffer[33],
                            record_buffer[34],
                            record_buffer[35],
                            record_buffer[36],
                            record_buffer[37],
                            record_buffer[38],
                            record_buffer[39],
                        ]);
                        let base_record_id = base_file_ref & 0x0000_ffff_ffff_ffff;
                        let is_dir = (flags & 2) != 0;

                        if let Some(entry) = parse_record_single_pass(
                            record_buffer,
                            record_id,
                            base_record_id,
                            is_dir,
                            chunk_idx,
                            &mut local_name_buf,
                            &mut local_links,
                        ) {
                            *entry_slot = entry;
                        }
                    }

                    // Recycle the aligned DMA buffer immediately before acquiring locks
                    let _ = empty_tx.send(chunk.buffer);

                    {
                        let mut chunks_guard = name_chunks_slot.lock();
                        let idx = chunk_idx as usize;
                        if idx >= chunks_guard.len() {
                            chunks_guard.resize_with(idx + 1, String::new);
                        }
                        chunks_guard[idx] = local_name_buf;
                    }

                    if !local_links.is_empty() {
                        side_channel_links.lock().extend(local_links);
                    }
                });
            } else {
                remaining_slice = slice;
            }

            let current_id = start_idx + records_count;
            if current_id.is_multiple_of(20_000) {
                stats.files_scanned.store(current_id, Ordering::Relaxed);
                stats
                    .bytes_scanned
                    .store(current_id * MFT_RECORD_SIZE, Ordering::Relaxed);
            }
        }
    });

    if scan_cancel.load(Ordering::Relaxed) {
        return;
    }

    let mut name_chunks = name_chunks_slot.into_inner();
    let mut side_channel_links = side_channel_links.into_inner();

    // Reserve one extra string chunk for names originating from extension records / hardlinks
    let extra_chunk_idx = name_chunks.len() as u16;
    let mut extra_names = String::with_capacity(side_channel_links.len() * 24);

    // Deterministic ordering based on the record id where a link was found
    side_channel_links.sort_by_key(|link| (link.record_id, link.parent_ref, link.source_id));

    // Extension record processing - deduplicate links in same parent folder
    {
        let mut index = 0;
        let mut names_and_priorities: HashMap<(u64, u64), usize, ahash::RandomState> =
            HashMap::with_hasher(ahash::RandomState::new());
        while let Some(link) = side_channel_links.get(index) {
            if let Some(entry) = mft_entries.get_mut(link.record_id as usize)
                && entry.is_present()
            {
                if !entry.has_name() && entry.parent_record_id == 0 {
                    // First name/link was found in an extension record, move into base record
                    let off = extra_names.len() as u32;
                    extra_names.push_str(link.name.as_str());
                    entry.parent_record_id = link.parent_ref as u32;
                    entry.name_chunk = extra_chunk_idx;
                    entry.name_offset = off;
                    entry.name_len = link.name.len().min(u16::MAX as usize) as u16;
                    entry.name_priority = link.priority;
                } else if entry.parent_record_id as u64 == link.parent_ref {
                    // Base record holds filename for this parent
                    if entry.name_priority < link.priority {
                        let off = extra_names.len() as u32;
                        extra_names.push_str(link.name.as_str());
                        entry.name_chunk = extra_chunk_idx;
                        entry.name_offset = off;
                        entry.name_len = link.name.len().min(u16::MAX as usize) as u16;
                        entry.name_priority = link.priority;
                    }
                } else {
                    // Base record doesn't directly contain a link for this parent folder
                    let prev_link_index = names_and_priorities
                        .entry((link.record_id, link.parent_ref))
                        .or_insert(index);

                    if *prev_link_index == index {
                        index += 1;
                        continue;
                    } else if side_channel_links[*prev_link_index].priority < link.priority {
                        side_channel_links.swap(*prev_link_index, index);
                    }
                }
            }
            side_channel_links.swap_remove(index);
        }
    }

    // Extension record processing - fold metadata from extension records and clear nameless records
    for record_id in 0..mft_entries.len() {
        let entry = mft_entries[record_id];
        if !entry.is_present() {
            continue;
        }
        if (entry.flags & FLAG_EXTENSION_RECORD) == 0 {
            if !entry.has_name() && entry.parent_record_id == 0 {
                mft_entries[record_id].flags = 0;
            }
            continue;
        }
        // Do NOT treat extension records as files (would cause duplicates)
        mft_entries[record_id].flags = 0;

        let Some(parent) = mft_entries.get_mut(entry.parent_record_id as usize) else {
            continue;
        };
        if !parent.is_present() {
            continue;
        }
        let untrusted_size = (entry.flags & FLAG_UNTRUSTED_SIZE) != 0;
        let untrusted_parent_size = (parent.flags & FLAG_UNTRUSTED_SIZE) != 0;
        match (untrusted_size, untrusted_parent_size) {
            (true, false) => {}
            (false, false) if parent.size == entry.size => {}
            (false, true) => {
                parent.size = entry.size;
                parent.allocated = entry.allocated;
                parent.flags &= !FLAG_UNTRUSTED_SIZE;
            }
            _ => {
                if parent.size == 0 {
                    parent.size = entry.size;
                    parent.allocated = entry.allocated;
                }
                parent.flags |= FLAG_UNTRUSTED_SIZE;
            }
        }
    }

    // 1. Compile the total size of our structural mapping array (including secondary hardlinks)
    let total_entries = mft_entries.len() + side_channel_links.len();
    let mut first_child = vec![NO_INDEX; total_entries];
    let mut next_sibling = vec![NO_INDEX; total_entries];

    // 2. Build structural child mappings for base entries
    for (record_id, entry) in mft_entries.iter().enumerate() {
        if entry.is_present() {
            let parent_id = entry.parent_record_id as usize;
            if parent_id < total_entries {
                next_sibling[record_id] = first_child[parent_id];
                first_child[parent_id] = record_id as u32;
            }
        }
    }

    // 3. Append secondary virtual links (hardlinks) and link into siblings
    for link in side_channel_links {
        let virt_id = mft_entries.len();
        let Some(&entry) = mft_entries.get(link.record_id as usize) else {
            continue;
        };
        if !entry.is_present() {
            continue;
        }
        let off = extra_names.len() as u32;
        extra_names.push_str(link.name.as_str());

        mft_entries.push(MftEntry {
            parent_record_id: link.parent_ref as u32,
            name_chunk: extra_chunk_idx,
            name_offset: off,
            name_len: link.name.len().min(u16::MAX as usize) as u16,
            allocated: 0,
            ..entry
        });

        let parent_id = link.parent_ref as usize;
        if parent_id < total_entries {
            next_sibling[virt_id] = first_child[parent_id];
            first_child[parent_id] = virt_id as u32;
        }
    }

    name_chunks.push(extra_names);

    let target_record = find_target_record_in_memory_flat(
        &mft_entries,
        &first_child,
        &next_sibling,
        search_root_path,
        &name_chunks,
    );
    stats.reset();

    // 4. Perform DFS directly into final `FileNode` arena, flat `FastStringPoolBuilder`,
    //    and `ext_map` (zero per-entry channel serialization, zero per-string heap allocs).
    let estimated_nodes = if target_record == 5 {
        mft_entries.len()
    } else {
        8192
    };
    let mut arena = Vec::with_capacity(estimated_nodes);
    let mut last_child_map = Vec::with_capacity(estimated_nodes);
    let mut string_pool = FastStringPoolBuilder::with_capacity(
        estimated_nodes.min(1_048_576),
        estimated_nodes.min(1_048_576).saturating_mul(20),
    );
    let mut ext_map: HashMap<CompactString, (u64, u32), ahash::RandomState> =
        HashMap::with_hasher(ahash::RandomState::new());

    let root_name_str = search_root_path.to_string_lossy();
    let root_name_id = string_pool.intern_str(&root_name_str);
    arena.push(FileNode::new(root_name_id, None, true, false, 0, 0));
    last_child_map.push(NO_INDEX);

    let mut stack = Vec::with_capacity(256);
    stack.push(TraversalFrame {
        record_id: target_record,
        parent_arena_idx: 0,
    });

    // Compact bit-vector (1 bit per entry) for directory cycle prevention
    let mut visited = vec![0u64; mft_entries.len().div_ceil(64)];
    {
        let idx = target_record as usize;
        if idx / 64 < visited.len() {
            visited[idx / 64] |= 1u64 << (idx % 64);
        }
    }

    // Collect files needing filesystem metadata verification (WOF/cloud/etc.) for parallel resolution
    let mut untrusted_files: Vec<(u32, usize)> = Vec::new();

    let mut total_files = 0usize;
    let mut total_dirs = 0usize;
    let mut total_bytes = 0u64;
    let mut local_files = 0usize;
    let mut local_dirs = 0usize;
    let mut local_bytes = 0u64;

    while let Some(frame) = stack.pop() {
        if scan_cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut child_record = first_child[frame.record_id as usize];
        while child_record != NO_INDEX {
            let child_record_idx = child_record as usize;
            if child_record_idx >= mft_entries.len() {
                child_record = next_sibling[child_record_idx];
                continue;
            }

            let entry = &mft_entries[child_record_idx];
            if !entry.is_present() {
                child_record = next_sibling[child_record_idx];
                continue;
            }

            if entry.is_dir() {
                let word_idx = child_record_idx / 64;
                let bit_mask = 1u64 << (child_record_idx % 64);
                if (visited[word_idx] & bit_mask) != 0 {
                    child_record = next_sibling[child_record_idx];
                    continue;
                }
                visited[word_idx] |= bit_mask;

                local_dirs += 1;
                total_dirs += 1;
                if local_dirs >= 512 {
                    stats.dirs_scanned.fetch_add(local_dirs, Ordering::Relaxed);
                    local_dirs = 0;
                }

                if let Some(name_str) = resolve_entry_name(entry, &name_chunks) {
                    let name_id = string_pool.intern_str(name_str);
                    let child_arena_idx = arena.len() as u32;
                    arena.push(FileNode::new(
                        name_id,
                        Some(frame.parent_arena_idx),
                        true,
                        false,
                        entry.modified_timestamp,
                        entry.created_timestamp,
                    ));
                    last_child_map.push(NO_INDEX);
                    connect_child(
                        &mut arena,
                        &mut last_child_map,
                        frame.parent_arena_idx,
                        child_arena_idx,
                    );

                    stack.push(TraversalFrame {
                        record_id: child_record as u64,
                        parent_arena_idx: child_arena_idx,
                    });
                }
            } else if let Some(name_str) = resolve_entry_name(entry, &name_chunks) {
                let name_id = string_pool.intern_str(name_str);
                let file_arena_idx = arena.len() as u32;
                let mut file_node = FileNode::new(
                    name_id,
                    Some(frame.parent_arena_idx),
                    false,
                    (entry.flags & FLAG_IS_SYMLINK) != 0,
                    entry.modified_timestamp,
                    entry.created_timestamp,
                );
                file_node.size = entry.size;
                file_node.allocated = entry.allocated;
                if (entry.flags & FLAG_DATALESS) != 0 {
                    file_node.flags |= FileNode::FLAG_DATALESS;
                }
                arena.push(file_node);
                last_child_map.push(NO_INDEX);
                connect_child(
                    &mut arena,
                    &mut last_child_map,
                    frame.parent_arena_idx,
                    file_arena_idx,
                );

                let ext_slice = crate::arena::get_ext_slice(name_str);
                crate::arena::with_lowercase_ext(ext_slice, |ext_lowercased| {
                    if let Some(ext_entry) = ext_map.get_mut(ext_lowercased) {
                        ext_entry.0 += entry.size;
                        ext_entry.1 += 1;
                    } else {
                        ext_map.insert(CompactString::new(ext_lowercased), (entry.size, 1));
                    }
                });

                if allow_manual_fs_checks && (entry.flags & FLAG_UNTRUSTED_SIZE) != 0 {
                    untrusted_files.push((file_arena_idx, child_record_idx));
                }

                local_files += 1;
                total_files += 1;
                local_bytes += entry.size;
                total_bytes += entry.size;
                if local_files >= 2048 {
                    stats
                        .files_scanned
                        .fetch_add(local_files, Ordering::Relaxed);
                    stats
                        .bytes_scanned
                        .fetch_add(local_bytes as usize, Ordering::Relaxed);
                    local_files = 0;
                    local_bytes = 0;
                }
            }

            child_record = next_sibling[child_record_idx];
        }
    }

    // 5. Resolve untrusted file sizes in parallel (WOF-compressed / cloud / sparse files)
    if !untrusted_files.is_empty() && !scan_cancel.load(Ordering::Relaxed) {
        let resolved: Vec<(u32, usize, u64, u64)> = untrusted_files
            .par_iter()
            .filter_map(|&(arena_idx, record_idx)| {
                if scan_cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let entry = &mft_entries[record_idx];
                let name_str = resolve_entry_name(entry, &name_chunks)?;
                let mut full_path = reconstruct_path(
                    &mft_entries,
                    entry.parent_record_id as u64,
                    target_record,
                    search_root_path,
                    &name_chunks,
                );
                full_path.push(name_str);
                let meta = std::fs::metadata(&full_path).ok()?;
                Some((
                    arena_idx,
                    record_idx,
                    meta.len(),
                    crate::fs_utils::allocated_len(&meta),
                ))
            })
            .collect();

        for (arena_idx, record_idx, new_size, new_allocated) in resolved {
            let node = &mut arena[arena_idx as usize];
            let old_size = node.size;
            node.size = new_size;
            node.allocated = new_allocated;
            if new_size != old_size {
                total_bytes = total_bytes
                    .saturating_sub(old_size)
                    .saturating_add(new_size);
                if let Some(name_str) = resolve_entry_name(&mft_entries[record_idx], &name_chunks) {
                    let ext_slice = crate::arena::get_ext_slice(name_str);
                    crate::arena::with_lowercase_ext(ext_slice, |ext_lowercased| {
                        if let Some(ext_entry) = ext_map.get_mut(ext_lowercased) {
                            ext_entry.0 = ext_entry
                                .0
                                .saturating_sub(old_size)
                                .saturating_add(new_size);
                        }
                    });
                }
            }
        }
    }

    if scan_cancel.load(Ordering::Relaxed) {
        return;
    }

    stats.dirs_scanned.store(total_dirs, Ordering::Relaxed);
    stats.files_scanned.store(total_files, Ordering::Relaxed);
    stats
        .bytes_scanned
        .store(total_bytes as usize, Ordering::Relaxed);

    // 6. Single reverse O(N) sweep for sizes, counts, timestamps, and dir_counts
    let dir_counts = Arc::new(crate::coordinator::propagate_all_sizes_and_dir_counts(
        &mut arena,
    ));

    let mut extension_stats: Vec<(CompactString, u64, u32)> = ext_map
        .into_iter()
        .map(|(ext, (total_size, file_count))| (ext, total_size, file_count))
        .collect();
    extension_stats.sort_by_key(|b| std::cmp::Reverse(b.1));

    let snapshot = FileArenaSnapshot {
        nodes: Arc::new(NodeStorage::Owned(arena)),
        string_pool: Arc::new(string_pool.finish()),
        dir_counts,
    };

    let _ = event_tx.send(vec![ScanEvent::DirectSnapshot(Box::new(
        DirectScanSnapshot {
            snapshot,
            extension_stats,
        },
    ))]);
}

/// Helper function to parse an exported, raw `$MFT` metadata file sequentially on any platform.
///
/// If `search_root_path` is `Some` then it should contain the path to a directory
/// with the same content as the parsed data of the `$MFT` file.
fn scan_mft_file_sequential(
    file_path: &Path,
    search_root_path: Option<&Path>,
    scan_cancel: &Arc<AtomicBool>,
    event_tx: &Sender<Vec<ScanEvent>>,
    stats: &TraversalStats,
) -> Result<(), crate::EdirstatError> {
    let file = File::open(file_path)?;
    let file_len = file.metadata()?.len();
    let max_records = file_len / MFT_RECORD_SIZE as u64;

    if max_records == 0 || max_records > 50_000_000 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "MFT file size descriptor is invalid or excessively large",
        )
        .into());
    }

    let num_buffers = ((file_len as usize).div_ceil(CHUNK_SIZE)).clamp(2, MAX_PIPELINE_BUFFERS);
    let (filled_tx, filled_rx) = bounded::<IngestionChunk>(num_buffers);
    let mut file_clone = file.try_clone()?;
    let pages_per_chunk = CHUNK_SIZE / 4096;

    let (empty_tx, empty_rx) = bounded::<Vec<AlignedPage>>(num_buffers);
    for _ in 0..num_buffers {
        let _ = empty_tx.send(vec![bytemuck::Zeroable::zeroed(); pages_per_chunk]);
    }

    let scan_cancel_clone = scan_cancel.clone();
    std::thread::spawn(move || {
        let mut record_id_counter = 0u64;

        while let Ok(mut chunk_buffer) = empty_rx.recv() {
            if scan_cancel_clone.load(Ordering::Relaxed) {
                break;
            }
            let active_bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut chunk_buffer);
            match file_clone.read(active_bytes) {
                Ok(n) if n > 0 => {
                    let chunk = IngestionChunk {
                        buffer: chunk_buffer,
                        start_record_id: record_id_counter,
                        bytes_read: n,
                    };
                    record_id_counter += (n / MFT_RECORD_SIZE) as u64;
                    if filled_tx.send(chunk).is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
    });

    process_mft_chunks(
        &filled_rx,
        &empty_tx,
        max_records,
        search_root_path.unwrap_or(file_path),
        search_root_path.is_some(),
        scan_cancel,
        event_tx,
        stats,
    );

    Ok(())
}

/// Primary entry point for raw MFT scanning.
/// Parses either the raw drive partition on Windows or a standalone MFT copy on any platform.
pub fn try_scan_mft(
    root_path: &Path,
    scan_cancel: &Arc<AtomicBool>,
    event_tx: &Sender<Vec<ScanEvent>>,
    stats: &TraversalStats,
) -> Result<(), crate::EdirstatError> {
    if root_path
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("$mft"))
    {
        return scan_mft_file_sequential(root_path, None, scan_cancel, event_tx, stats);
    }

    let mut raw_disk = {
        let volume_path = get_volume_path(root_path).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Unable to determine partition drive path from target path",
            )
        });

        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::OpenOptionsExt as _;

            options.share_mode(7);
            // Direct non-buffered sequential I/O
            options.custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_SEQUENTIAL_SCAN);
        }

        let result = volume_path.and_then(|vp| options.open(&vp));

        #[cfg(target_os = "linux")]
        {
            let only_mft = {
                let disks = sysinfo::Disks::new_with_refreshed_list();
                get_disk(root_path, &disks)
                    .is_some_and(|disk| disk.file_system().eq_ignore_ascii_case("fuseblk"))
            };

            if (result.is_err() || only_mft)
                && let Some(mft_path) = find_mft_file_at_mount(root_path)
            {
                return scan_mft_file_sequential(
                    &mft_path,
                    Some(root_path),
                    scan_cancel,
                    event_tx,
                    stats,
                );
            } else if only_mft {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "$MFT file not found in root of disk",
                )
                .into());
            }
        }

        result?
    };

    // 1. Read Boot Sector using the single open aligned handle (4096-byte aligned read)
    let mut aligned_boot_buffer: Vec<AlignedPage> = vec![bytemuck::Zeroable::zeroed(); 1];
    let boot_sector: &mut [u8] = bytemuck::cast_slice_mut(&mut aligned_boot_buffer);
    raw_disk.read_exact(&mut boot_sector[..4096])?;

    if &boot_sector[3..11] != b"NTFS    " || boot_sector[510] != 0x55 || boot_sector[511] != 0xAA {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Volume boot sector is not a valid NTFS partition",
        )
        .into());
    }

    let sector_size =
        u16::from_le_bytes(boot_sector[0x0B..0x0D].try_into().unwrap_or([0; 2])) as u64;
    let sectors_per_cluster = boot_sector[0x0D] as u64;

    let cluster_size = sector_size
        .checked_mul(sectors_per_cluster)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Cluster size calculation overflowed",
            )
        })?;

    let mft_lcn = u64::from_le_bytes(boot_sector[0x30..0x38].try_into().unwrap_or([0; 8]));

    let mft_start_offset = mft_lcn.checked_mul(cluster_size).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "MFT start offset calculation overflowed",
        )
    })?;

    // 2. Read MFT Record 0 ($MFT) using the same 4096-byte aligned direct I/O handle
    let aligned_mft_offset = mft_start_offset & !4095;
    let inner_offset = (mft_start_offset - aligned_mft_offset) as usize;
    let pages_needed = if inner_offset + MFT_RECORD_SIZE > 4096 {
        2
    } else {
        1
    };
    let mut aligned_mft_zero_buffer: Vec<AlignedPage> =
        vec![bytemuck::Zeroable::zeroed(); pages_needed];
    let mft_zero_bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut aligned_mft_zero_buffer);
    raw_disk.seek(SeekFrom::Start(aligned_mft_offset))?;
    raw_disk.read_exact(&mut mft_zero_bytes[..pages_needed * 4096])?;

    let mft_record_zero = &mut mft_zero_bytes[inner_offset..inner_offset + MFT_RECORD_SIZE];
    if !apply_fixup(mft_record_zero) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Failed record fixup for $MFT Record 0",
        )
        .into());
    }

    // 3. Parse Data Runs of $MFT Record 0
    let (mft_runs, mft_allocated_len) = parse_mft0_data_runs(mft_record_zero);

    if mft_runs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Could not resolve $MFT sequential data runs map",
        )
        .into());
    }

    let max_records = mft_allocated_len / MFT_RECORD_SIZE as u64;

    // Hardening: Protect against OOM allocation panics on corrupted volume descriptors
    if max_records == 0 || max_records > 50_000_000 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "MFT allocation length is invalid or excessively large",
        )
        .into());
    }

    // Setup pipelined channels with aligned page slots
    let num_buffers =
        ((mft_allocated_len as usize).div_ceil(CHUNK_SIZE)).clamp(2, MAX_PIPELINE_BUFFERS);
    let (empty_tx, empty_rx) = bounded::<Vec<AlignedPage>>(num_buffers);
    let (filled_tx, filled_rx) = bounded::<IngestionChunk>(num_buffers);

    let pages_per_chunk = CHUNK_SIZE / 4096;
    for _ in 0..num_buffers {
        let _ = empty_tx.send(vec![bytemuck::Zeroable::zeroed(); pages_per_chunk]);
    }

    let raw_disk_clone = raw_disk.try_clone()?;
    let scan_cancel_clone = scan_cancel.clone();

    // Spawns background thread to ingest disk sectors sequentially. On Windows,
    // this utilizes sector-aligned direct unbuffered hardware reads.
    std::thread::spawn(move || {
        let mut raw_disk_clone = raw_disk_clone;
        let mut current_record_id = 0u64;

        for run in mft_runs {
            let length_bytes = run.length_clusters * cluster_size;
            let mut bytes_left = length_bytes;

            if let Some(lcn) = run.lcn {
                let start_byte = lcn as u64 * cluster_size;
                if raw_disk_clone.seek(SeekFrom::Start(start_byte)).is_ok() {
                    while bytes_left > 0 && current_record_id < max_records {
                        if scan_cancel_clone.load(Ordering::Relaxed) {
                            break;
                        }
                        let actual_needed = (bytes_left as usize).min(CHUNK_SIZE);

                        // Windows Direct I/O Safeguard: Round up the read size
                        // to the nearest 4096-byte sector boundary.
                        let sector_aligned_read_size = (actual_needed + 4095) & !4095;

                        let mut chunk_buffer = empty_rx.recv().unwrap_or_else(|_| {
                            vec![bytemuck::Zeroable::zeroed(); pages_per_chunk]
                        });

                        let active_bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut chunk_buffer);

                        if raw_disk_clone
                            .read_exact(&mut active_bytes[..sector_aligned_read_size])
                            .is_err()
                        {
                            break;
                        }

                        let chunk = IngestionChunk {
                            buffer: chunk_buffer,
                            start_record_id: current_record_id,
                            bytes_read: actual_needed,
                        };
                        current_record_id += (actual_needed / MFT_RECORD_SIZE) as u64;

                        if filled_tx.send(chunk).is_err() {
                            break;
                        }

                        bytes_left -= actual_needed as u64;
                    }
                }
            } else {
                let sparse_records = (run.length_clusters * cluster_size) / MFT_RECORD_SIZE as u64;
                current_record_id = current_record_id.saturating_add(sparse_records);
            }
        }
    });

    process_mft_chunks(
        &filled_rx,
        &empty_tx,
        max_records,
        root_path,
        true,
        scan_cancel,
        event_tx,
        stats,
    );

    Ok(())
}

/// Resolves the Windows partition volume path from a standard file path
#[cfg(target_os = "windows")]
#[must_use]
fn get_volume_path(path: &Path) -> Option<String> {
    let path_str = path.to_string_lossy();
    let trimmed = path_str.strip_prefix(r"\\?\").unwrap_or(&path_str);
    let mut chars = trimmed.chars();
    if let Some(drive) = chars.next()
        && chars.next() == Some(':')
        && drive.is_ascii_alphabetic()
    {
        Some(format!("\\\\.\\{}:", drive.to_ascii_uppercase()))
    } else {
        None
    }
}

/// Resolves the partition volume path from a mount file path
#[cfg(target_os = "linux")]
#[must_use]
fn get_volume_path(path: &Path) -> Option<String> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let disk = get_disk(path, &disks)?;
    Some(disk.name().to_str()?.to_owned())
}

/// Resolves partition paths on non-Windows targets.
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
#[allow(clippy::unnecessary_wraps)]
#[must_use]
fn get_volume_path(path: &Path) -> Option<String> {
    Some(path.to_string_lossy().into_owned())
}

/// Probes disk mount points to find an accessible `$MFT` system file.
#[cfg(target_os = "linux")]
fn find_mft_file_at_mount(path: &Path) -> Option<PathBuf> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let disk = get_disk(path, &disks)?;
    crate::fs_utils::find_mft_file(disk.mount_point())
}

/// Find the disk with the most specific match (the longest matching prefix) for the specified path.
fn get_disk<'disk>(path: &Path, disks: &'disk sysinfo::Disks) -> Option<&'disk sysinfo::Disk> {
    let target_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

    #[cfg(windows)]
    let target_path = {
        let target_path_string = target_path.to_string_lossy();
        let cleaned_str = crate::model::arena::clean_unc_path(&target_path_string);
        Path::new(cleaned_str.as_ref()).to_path_buf()
    };

    disks
        .iter()
        .filter(|disk| target_path.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
}

/// Checks the root of the specified directory path to verify if the file system is NTFS.
#[must_use]
pub fn is_ntfs(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    const VALID_FS_TYPES: &[&str] = &["ntfs", "ntfs3", "fuse.ntfs", "fuse.ntfs-3g"];
    #[cfg(target_os = "windows")]
    const VALID_FS_TYPES: &[&str] = &["NTFS"];
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    const VALID_FS_TYPES: &[&str] = &[];

    let disks = sysinfo::Disks::new_with_refreshed_list();
    let Some(disk) = get_disk(path, &disks) else {
        return false;
    };

    #[cfg(target_os = "linux")]
    if disk.file_system().eq_ignore_ascii_case("fuseblk")
        && crate::fs_utils::find_mft_file(disk.mount_point()).is_some()
    {
        return true;
    }

    VALID_FS_TYPES
        .iter()
        .any(|valid| disk.file_system().eq_ignore_ascii_case(valid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nt_time_to_unix_zero_and_pre_epoch() {
        assert_eq!(nt_time_to_unix(0), 0);
        assert_eq!(nt_time_to_unix(11_644_473_600 * 10_000_000), 0);
        assert_eq!(nt_time_to_unix(11_644_473_600 * 10_000_000 - 1), 0);
    }

    #[test]
    fn test_nt_time_to_unix_known_vector_and_saturation() {
        assert_eq!(nt_time_to_unix((11_644_473_600 + 1000) * 10_000_000), 1000);
        assert_eq!(nt_time_to_unix(u64::MAX), u32::MAX);
    }

    /// An empty (0-byte) exported `$MFT` file yields zero records and must error out.
    #[test]
    fn test_try_scan_mft_empty_file_is_invalid_data() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_mft_empty_file");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir)?;

        let mft_path = temp_dir.join("$MFT");
        std::fs::write(&mft_path, b"")?;

        let scan_cancel = Arc::new(AtomicBool::new(false));
        let (event_tx, _event_rx) = crossbeam::channel::unbounded();
        let stats = TraversalStats::default();

        let result = try_scan_mft(&mft_path, &scan_cancel, &event_tx, &stats);
        assert!(
            matches!(result, Err(crate::EdirstatError::Io(ref e)) if e.kind() == std::io::ErrorKind::InvalidData),
            "expected Io/InvalidData error for empty $MFT file, got {result:?}"
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    fn build_synthetic_mft_record(
        is_dir: bool,
        parent_id: u64,
        win32_name: &str,
        dos_name: Option<&str>,
        size: u64,
        allocated: u64,
    ) -> [u8; MFT_RECORD_SIZE] {
        let mut buf = [0u8; MFT_RECORD_SIZE];
        buf[0..4].copy_from_slice(b"FILE");
        buf[4..6].copy_from_slice(&48u16.to_le_bytes()); // USA offset
        buf[6..8].copy_from_slice(&3u16.to_le_bytes()); // USA count (USN + 2 sectors)
        buf[20..22].copy_from_slice(&56u16.to_le_bytes()); // first attr offset
        let flags: u16 = if is_dir { 3 } else { 1 };
        buf[22..24].copy_from_slice(&flags.to_le_bytes());

        let mut pos = 56usize;
        if let Some(short) = dos_name {
            let utf16: Vec<u16> = short.encode_utf16().collect();
            let val_len = 66 + utf16.len() * 2;
            let attr_len = (24 + val_len + 7) & !7;
            buf[pos..pos + 4].copy_from_slice(&0x30u32.to_le_bytes());
            buf[pos + 4..pos + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
            buf[pos + 16..pos + 20].copy_from_slice(&(val_len as u32).to_le_bytes());
            buf[pos + 20..pos + 22].copy_from_slice(&24u16.to_le_bytes());
            let v = pos + 24;
            buf[v..v + 8].copy_from_slice(&parent_id.to_le_bytes());
            buf[v + 64] = utf16.len() as u8;
            buf[v + 65] = 2; // DOS namespace (lower priority)
            for (i, ch) in utf16.iter().enumerate() {
                buf[v + 66 + i * 2..v + 66 + i * 2 + 2].copy_from_slice(&ch.to_le_bytes());
            }
            pos += attr_len;
        }
        {
            let utf16: Vec<u16> = win32_name.encode_utf16().collect();
            let val_len = 66 + utf16.len() * 2;
            let attr_len = (24 + val_len + 7) & !7;
            buf[pos..pos + 4].copy_from_slice(&0x30u32.to_le_bytes());
            buf[pos + 4..pos + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
            buf[pos + 16..pos + 20].copy_from_slice(&(val_len as u32).to_le_bytes());
            buf[pos + 20..pos + 22].copy_from_slice(&24u16.to_le_bytes());
            let v = pos + 24;
            buf[v..v + 8].copy_from_slice(&parent_id.to_le_bytes());
            buf[v + 48..v + 56].copy_from_slice(&size.to_le_bytes());
            buf[v + 64] = utf16.len() as u8;
            buf[v + 65] = 1; // Win32 namespace (highest priority)
            for (i, ch) in utf16.iter().enumerate() {
                buf[v + 66 + i * 2..v + 66 + i * 2 + 2].copy_from_slice(&ch.to_le_bytes());
            }
            pos += attr_len;
        }
        if !is_dir {
            let attr_len: u32 = 64;
            buf[pos..pos + 4].copy_from_slice(&0x80u32.to_le_bytes());
            buf[pos + 4..pos + 8].copy_from_slice(&attr_len.to_le_bytes());
            buf[pos + 8] = 1; // non-resident
            buf[pos + 40..pos + 48].copy_from_slice(&allocated.to_le_bytes());
            buf[pos + 48..pos + 56].copy_from_slice(&size.to_le_bytes());
            pos += attr_len as usize;
        }
        buf[pos..pos + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());

        // Apply USA fixup markers (USN = 0x0001)
        buf[48] = 1;
        buf[49] = 0;
        buf[50] = buf[510];
        buf[51] = buf[511];
        buf[510] = 1;
        buf[511] = 0;
        buf[52] = buf[1022];
        buf[53] = buf[1023];
        buf[1022] = 1;
        buf[1023] = 0;
        buf
    }

    #[test]
    fn test_try_scan_mft_synthetic_direct_snapshot() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_mft_synthetic_direct");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir)?;
        let mft_path = temp_dir.join("$MFT");

        let mut raw = vec![0u8; 20 * MFT_RECORD_SIZE];
        raw[5 * MFT_RECORD_SIZE..6 * MFT_RECORD_SIZE]
            .copy_from_slice(&build_synthetic_mft_record(true, 5, ".", None, 0, 0));
        raw[16 * MFT_RECORD_SIZE..17 * MFT_RECORD_SIZE].copy_from_slice(
            &build_synthetic_mft_record(true, 5, "docs", Some("DOCS~1"), 0, 0),
        );
        raw[17 * MFT_RECORD_SIZE..18 * MFT_RECORD_SIZE].copy_from_slice(
            &build_synthetic_mft_record(false, 16, "readme.TXT", Some("READ~1.TXT"), 1200, 4096),
        );
        raw[18 * MFT_RECORD_SIZE..19 * MFT_RECORD_SIZE].copy_from_slice(
            &build_synthetic_mft_record(false, 16, "日本語.txt", Some("JAPA~1.TXT"), 300, 4096),
        );
        std::fs::write(&mft_path, &raw)?;

        let shared = Arc::new(crate::coordinator::SharedState::new());
        let (tx, rx) = crossbeam::channel::unbounded();
        try_scan_mft(&mft_path, &shared.scan_cancel, &tx, &shared.scan_stats)?;
        drop(tx);

        let mut coordinator = crate::coordinator::Coordinator::new_headless(rx, shared.clone());
        coordinator.run_coordinator_loop(&mft_path.to_string_lossy());

        let snap = shared.current_snapshot.load();
        assert_eq!(snap.nodes.len(), 4);
        assert_eq!(snap.nodes[0].size, 1500);
        assert_eq!(snap.nodes[0].allocated, 8192);
        assert_eq!(snap.nodes[0].file_count, 2);
        assert_eq!(snap.dir_counts[0], 1);
        assert!(
            snap.nodes
                .iter()
                .any(|n| snap.string_pool.get(n.name_id) == Some("readme.TXT"))
        );
        assert!(
            snap.nodes
                .iter()
                .any(|n| snap.string_pool.get(n.name_id) == Some("日本語.txt"))
        );
        let ext_stats = shared.extension_stats.load();
        assert_eq!(ext_stats.len(), 1);
        assert_eq!(ext_stats[0].0.as_str(), "txt");
        assert_eq!(ext_stats[0].1, 1500);
        assert_eq!(ext_stats[0].2, 2);

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_mft_cloud_dataless_and_symlink_flags() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_mft_dataless_symlink");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir)?;
        let mft_path = temp_dir.join("$MFT");

        // Record 16: OneDrive cloud placeholder (recall-on-data-access + cloud reparse tag)
        let mut cloud_rec = build_synthetic_mft_record(false, 5, "onedrive.mp4", None, 50_000, 0);
        // Set FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS (0x0040_0000) in $FILE_NAME DOS attrs (56 + 24 + 56 = 136)
        cloud_rec[136..140].copy_from_slice(&0x0040_0000u32.to_le_bytes());

        // Record 17: Symbolic link ($REPARSE_POINT 0xC0 with IO_REPARSE_TAG_SYMLINK)
        let mut sym_rec = [0u8; MFT_RECORD_SIZE];
        sym_rec[0..4].copy_from_slice(b"FILE");
        sym_rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        sym_rec[6..8].copy_from_slice(&3u16.to_le_bytes());
        sym_rec[20..22].copy_from_slice(&56u16.to_le_bytes());
        sym_rec[22..24].copy_from_slice(&1u16.to_le_bytes());
        let mut pos = 56usize;
        {
            let utf16: Vec<u16> = "shortcut.lnk".encode_utf16().collect();
            let val_len = 66 + utf16.len() * 2;
            let attr_len = (24 + val_len + 7) & !7;
            sym_rec[pos..pos + 4].copy_from_slice(&0x30u32.to_le_bytes());
            sym_rec[pos + 4..pos + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
            sym_rec[pos + 16..pos + 20].copy_from_slice(&(val_len as u32).to_le_bytes());
            sym_rec[pos + 20..pos + 22].copy_from_slice(&24u16.to_le_bytes());
            let v = pos + 24;
            sym_rec[v..v + 8].copy_from_slice(&5u64.to_le_bytes());
            sym_rec[v + 64] = utf16.len() as u8;
            sym_rec[v + 65] = 1;
            for (i, ch) in utf16.iter().enumerate() {
                sym_rec[v + 66 + i * 2..v + 66 + i * 2 + 2].copy_from_slice(&ch.to_le_bytes());
            }
            pos += attr_len;
        }
        {
            // Resident $REPARSE_POINT (0xC0) with IO_REPARSE_TAG_SYMLINK (0xA000_000C)
            let attr_len = 32usize;
            sym_rec[pos..pos + 4].copy_from_slice(&0xC0u32.to_le_bytes());
            sym_rec[pos + 4..pos + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
            sym_rec[pos + 16..pos + 20].copy_from_slice(&8u32.to_le_bytes());
            sym_rec[pos + 20..pos + 22].copy_from_slice(&24u16.to_le_bytes());
            sym_rec[pos + 24..pos + 28].copy_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
            pos += attr_len;
        }
        sym_rec[pos..pos + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        sym_rec[48] = 1;
        sym_rec[50] = sym_rec[510];
        sym_rec[51] = sym_rec[511];
        sym_rec[510] = 1;
        sym_rec[511] = 0;
        sym_rec[52] = sym_rec[1022];
        sym_rec[53] = sym_rec[1023];
        sym_rec[1022] = 1;
        sym_rec[1023] = 0;

        let mut raw = vec![0u8; 20 * MFT_RECORD_SIZE];
        raw[5 * MFT_RECORD_SIZE..6 * MFT_RECORD_SIZE]
            .copy_from_slice(&build_synthetic_mft_record(true, 5, ".", None, 0, 0));
        raw[16 * MFT_RECORD_SIZE..17 * MFT_RECORD_SIZE].copy_from_slice(&cloud_rec);
        raw[17 * MFT_RECORD_SIZE..18 * MFT_RECORD_SIZE].copy_from_slice(&sym_rec);
        std::fs::write(&mft_path, &raw)?;

        let shared = Arc::new(crate::coordinator::SharedState::new());
        let (tx, rx) = crossbeam::channel::unbounded();
        try_scan_mft(&mft_path, &shared.scan_cancel, &tx, &shared.scan_stats)?;
        drop(tx);

        let mut coordinator = crate::coordinator::Coordinator::new_headless(rx, shared.clone());
        coordinator.run_coordinator_loop(&mft_path.to_string_lossy());

        let snap = shared.current_snapshot.load();
        let cloud_node = snap
            .nodes
            .iter()
            .find(|n| snap.string_pool.get(n.name_id) == Some("onedrive.mp4"))
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "cloud missing"))?;
        assert!(cloud_node.is_dataless());
        assert!(!cloud_node.is_symlink());

        let sym_node = snap
            .nodes
            .iter()
            .find(|n| snap.string_pool.get(n.name_id) == Some("shortcut.lnk"))
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "sym missing"))?;
        assert!(sym_node.is_symlink());
        assert!(!sym_node.is_dataless());

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    /// A temp dir on a typical Linux dev filesystem (btrfs/ext4/tmpfs) is not NTFS.
    #[cfg(not(windows))]
    #[test]
    fn test_is_ntfs_temp_dir_is_false() -> Result<(), crate::EdirstatError> {
        let temp_dir = std::env::current_dir()?
            .join("target")
            .join("test_mft_is_ntfs");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir)?;

        assert!(!is_ntfs(&temp_dir));

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }
}
