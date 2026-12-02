use std::{
    ffi::c_void,
    mem::size_of,
    os::windows::ffi::OsStringExt as _,
    path::{Path, PathBuf},
    ptr,
};

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetFinalPathNameByHandleW,
        GetVolumeInformationByHandleW, OPEN_EXISTING, OpenFileById, SYNCHRONIZE,
    },
    System::IO::DeviceIoControl,
};

use crate::{UsnDeltaBatch, UsnError, UsnJournalState};

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;
const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00BB;

const ERROR_JOURNAL_NOT_ACTIVE: u32 = 1179;
const ERROR_JOURNAL_DELETE_IN_PROGRESS: u32 = 1178;
const ERROR_JOURNAL_ENTRY_DELETED: u32 = 1181;
const ERROR_HANDLE_EOF: u32 = 38;

/// USN reasons that can change file/directory presence, names, or sizes.
const USN_REASON_MASK_TRACKED: u32 = 0x0000_0001 // DATA_OVERWRITE
    | 0x0000_0002 // DATA_EXTEND
    | 0x0000_0004 // DATA_TRUNCATION
    | 0x0000_0100 // FILE_CREATE
    | 0x0000_0200 // FILE_DELETE
    | 0x0000_1000 // RENAME_OLD_NAME
    | 0x0000_2000 // RENAME_NEW_NAME
    | 0x8000_0000; // CLOSE

const USN_BUF_U64S: usize = 8192; // 64 KiB aligned buffer
const USN_BUF_BYTES: usize = USN_BUF_U64S * size_of::<u64>();

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UsnJournalDataV0 {
    usn_journal_id: u64,
    first_usn: i64,
    next_usn: i64,
    lowest_valid_usn: i64,
    max_usn: i64,
    maximum_size: u64,
    allocation_delta: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ReadUsnJournalDataV0 {
    start_usn: i64,
    reason_mask: u32,
    return_only_on_close: u32,
    timeout: u64,
    bytes_to_wait_for: u64,
    usn_journal_id: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UsnRecordV2Header {
    record_length: u32,
    major_version: u16,
    minor_version: u16,
    file_reference_number: u64,
    parent_file_reference_number: u64,
    usn: i64,
    timestamp: i64,
    reason: u32,
    source_info: u32,
    security_id: u32,
    file_attributes: u32,
    file_name_length: u16,
    file_name_offset: u16,
}

const USN_RECORD_V2_PREFIX_LEN: usize = 60;

const _: () = assert!(size_of::<UsnJournalDataV0>() == 56);
const _: () = assert!(size_of::<ReadUsnJournalDataV0>() == 40);
const _: () =
    assert!(std::mem::offset_of!(UsnRecordV2Header, file_name_offset) + 2 == USN_RECORD_V2_PREFIX_LEN);

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an owned Win32 handle opened via `CreateFileW` or `OpenFileById`.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn volume_device_wide(path: &Path) -> Option<Vec<u16>> {
    let s = path.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let mut chars = stripped.chars();
    let drive = chars.next()?;
    if !drive.is_ascii_alphabetic() || chars.next() != Some(':') {
        return None;
    }
    let dev = format!(r"\\.\{}:", drive.to_ascii_uppercase());
    let mut wide: Vec<u16> = dev.encode_utf16().collect();
    wide.push(0);
    Some(wide)
}

fn open_volume_handle(path: &Path, desired_access: u32) -> Result<OwnedHandle, UsnError> {
    let Some(wide) = volume_device_wide(path) else {
        return Err(UsnError::Unsupported);
    };
    // SAFETY: `wide` is NUL-terminated UTF-16 representing `\\.\X:`.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        // SAFETY: `GetLastError` is thread-local and valid immediately after Win32 failure.
        let code = unsafe { GetLastError() };
        return if code == ERROR_ACCESS_DENIED {
            Err(UsnError::PermissionDenied)
        } else {
            Err(UsnError::IoError)
        };
    }
    Ok(OwnedHandle(raw))
}

fn query_volume_serial(handle: HANDLE) -> u64 {
    let mut serial = 0u32;
    // SAFETY: `handle` is an open volume handle; null output pointers are documented optional.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            handle,
            ptr::null_mut(),
            0,
            &raw mut serial,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            0,
        )
    };
    if ok == 0 { 0 } else { u64::from(serial) }
}

pub(crate) fn query_usn_journal(volume_root: &Path) -> Result<UsnJournalState, UsnError> {
    let handle = open_volume_handle(volume_root, FILE_READ_ATTRIBUTES | SYNCHRONIZE)?;
    let mut data = UsnJournalDataV0::default();
    let mut bytes_returned = 0u32;

    // SAFETY: `handle.0` is an open volume handle and `data` has exact size 56 bytes.
    let ok = unsafe {
        DeviceIoControl(
            handle.0,
            FSCTL_QUERY_USN_JOURNAL,
            ptr::null(),
            0,
            (&raw mut data).cast::<c_void>(),
            size_of::<UsnJournalDataV0>() as u32,
            &raw mut bytes_returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        // SAFETY: Valid immediately after `DeviceIoControl` returns 0.
        let code = unsafe { GetLastError() };
        return Err(match code {
            ERROR_ACCESS_DENIED => UsnError::PermissionDenied,
            ERROR_JOURNAL_NOT_ACTIVE | ERROR_JOURNAL_DELETE_IN_PROGRESS => {
                UsnError::JournalNotActive
            }
            _ => UsnError::IoError,
        });
    }

    Ok(UsnJournalState {
        volume_serial: query_volume_serial(handle.0),
        usn_journal_id: data.usn_journal_id,
        first_usn: data.first_usn,
        next_usn: data.next_usn,
        lowest_valid_usn: data.lowest_valid_usn,
    })
}

pub(crate) fn read_usn_delta(
    volume_root: &Path,
    journal_id: u64,
    start_usn: i64,
    max_records: usize,
) -> Result<UsnDeltaBatch, UsnError> {
    // Reading the USN journal requires GENERIC_READ (`0x8000_0000`) on the volume handle.
    let handle = open_volume_handle(volume_root, 0x8000_0000 | SYNCHRONIZE)?;

    let mut buffer = Box::new([0u64; USN_BUF_U64S]);
    let mut cursor_usn = start_usn;
    let mut records_read = 0usize;
    let mut changed_parent_refs: Vec<u64> = Vec::new();
    let mut changed_dir_refs: Vec<u64> = Vec::new();

    loop {
        let req = ReadUsnJournalDataV0 {
            start_usn: cursor_usn,
            reason_mask: USN_REASON_MASK_TRACKED,
            return_only_on_close: 0,
            timeout: 0,
            bytes_to_wait_for: 0,
            usn_journal_id: journal_id,
        };
        let mut bytes_returned = 0u32;

        // SAFETY: `req` is valid for 40 bytes and `buffer` is 64 KiB writable 8-byte aligned memory.
        let ok = unsafe {
            DeviceIoControl(
                handle.0,
                FSCTL_READ_USN_JOURNAL,
                (&raw const req).cast::<c_void>(),
                size_of::<ReadUsnJournalDataV0>() as u32,
                buffer.as_mut_ptr().cast::<c_void>(),
                USN_BUF_BYTES as u32,
                &raw mut bytes_returned,
                ptr::null_mut(),
            )
        };

        if ok == 0 {
            // SAFETY: Valid immediately after `DeviceIoControl` returns 0.
            let code = unsafe { GetLastError() };
            return match code {
                ERROR_HANDLE_EOF => break,
                ERROR_ACCESS_DENIED => Err(UsnError::PermissionDenied),
                ERROR_JOURNAL_ENTRY_DELETED => Err(UsnError::JournalWrapped),
                ERROR_JOURNAL_NOT_ACTIVE | ERROR_JOURNAL_DELETE_IN_PROGRESS => {
                    Err(UsnError::JournalNotActive)
                }
                _ => Err(UsnError::IoError),
            };
        }

        let total_bytes = (bytes_returned as usize).min(USN_BUF_BYTES);
        if total_bytes < 8 {
            break;
        }

        // SAFETY: `total_bytes <= USN_BUF_BYTES` of initialized memory.
        let slice = unsafe {
            std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), total_bytes)
        };
        let next_usn = i64::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]);
        if total_bytes == 8 {
            cursor_usn = next_usn;
            break;
        }

        let mut offset = 8usize;
        while offset
            .checked_add(USN_RECORD_V2_PREFIX_LEN)
            .is_some_and(|end| end <= total_bytes)
        {
            // SAFETY: Bounds checked for the 60-byte USN_RECORD_V2 prefix; unaligned loads
            // avoid reading past `total_bytes` into Rust's 4-byte struct tail padding.
            let (rec_len_u32, major_version, file_ref, parent_ref, file_attributes) = unsafe {
                let base = slice.as_ptr().add(offset);
                (
                    ptr::read_unaligned(base.add(0).cast::<u32>()),
                    ptr::read_unaligned(base.add(4).cast::<u16>()),
                    ptr::read_unaligned(base.add(8).cast::<u64>()),
                    ptr::read_unaligned(base.add(16).cast::<u64>()),
                    ptr::read_unaligned(base.add(52).cast::<u32>()),
                )
            };
            let rec_len = rec_len_u32 as usize;
            if rec_len < USN_RECORD_V2_PREFIX_LEN
                || offset.checked_add(rec_len).is_none_or(|end| end > total_bytes)
            {
                break;
            }
            if major_version == 2 {
                records_read += 1;
                if records_read > max_records {
                    return Err(UsnError::TooManyChanges);
                }
                if parent_ref != 0 {
                    changed_parent_refs.push(parent_ref);
                }
                if (file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 && file_ref != 0 {
                    changed_dir_refs.push(file_ref);
                }
            }
            offset += rec_len;
        }

        if next_usn <= cursor_usn {
            break;
        }
        cursor_usn = next_usn;
    }

    changed_parent_refs.sort_unstable();
    changed_parent_refs.dedup();
    changed_dir_refs.sort_unstable();
    changed_dir_refs.dedup();

    Ok(UsnDeltaBatch {
        next_usn: cursor_usn,
        changed_parent_refs,
        changed_dir_refs,
        records_read,
    })
}

/// Resolves a 64-bit NTFS File Reference Number on `volume_root` to its current filesystem path.
pub(crate) fn resolve_file_id_to_path(volume_root: &Path, file_reference: u64) -> Option<PathBuf> {
    let vol_handle = open_volume_handle(volume_root, FILE_READ_ATTRIBUTES | SYNCHRONIZE).ok()?;
    let desc = FILE_ID_DESCRIPTOR {
        dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: 0, // FileIdType (64-bit FileId)
        Anonymous: FILE_ID_DESCRIPTOR_0 {
            FileId: file_reference.cast_signed(),
        },
    };

    // SAFETY: `vol_handle.0` is an open volume handle and `desc` has exact `dwSize`.
    let raw = unsafe {
        OpenFileById(
            vol_handle.0,
            &raw const desc,
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS,
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return None;
    }
    let file_handle = OwnedHandle(raw);

    let mut path_buf = vec![0u16; 512];
    // SAFETY: `file_handle.0` is a valid open handle and `path_buf` has capacity 512 UTF-16 units.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file_handle.0,
            path_buf.as_mut_ptr(),
            path_buf.len() as u32,
            0,
        )
    } as usize;
    if len == 0 {
        return None;
    }
    if len >= path_buf.len() {
        path_buf.resize(len + 1, 0);
        // SAFETY: `path_buf` resized to accommodate `len + 1` UTF-16 units.
        let len2 = unsafe {
            GetFinalPathNameByHandleW(
                file_handle.0,
                path_buf.as_mut_ptr(),
                path_buf.len() as u32,
                0,
            )
        } as usize;
        if len2 == 0 || len2 >= path_buf.len() {
            return None;
        }
        path_buf.truncate(len2);
    } else {
        path_buf.truncate(len);
    }

    let os = std::ffi::OsString::from_wide(&path_buf);
    let text = os.to_string_lossy();
    let cleaned = text.strip_prefix(r"\\?\").unwrap_or(&text);
    Some(PathBuf::from(cleaned))
}
