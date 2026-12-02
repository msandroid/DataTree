use std::{
    ffi::c_void,
    mem::size_of,
    os::windows::ffi::OsStrExt as _,
    path::Path,
    ptr,
    sync::OnceLock,
};

use compact_str::CompactString;
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, INVALID_HANDLE_VALUE, NTSTATUS,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, SYNCHRONIZE,
    },
    System::{
        IO::IO_STATUS_BLOCK,
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
    },
};

use crate::{BulkDirEntry, BulkScanError, nt_time_to_unix};

/// 64 KiB aligned buffer (8192 * 8 bytes) reused per worker thread.
const BULK_BUF_U64S: usize = 8192;
const BULK_BUF_BYTES: usize = BULK_BUF_U64S * size_of::<u64>();

/// Windows FILE_INFORMATION_CLASS values.
const FILE_FULL_DIRECTORY_INFORMATION: u32 = 2;
const FILE_ID_FULL_DIRECTORY_INFORMATION: u32 = 38;

/// `NtQueryDirectoryFileEx` query flags.
const SL_RESTART_SCAN: u32 = 0x0000_0001;

/// Common NTSTATUS codes returned by `NtQueryDirectoryFile(Ex)`.
const STATUS_SUCCESS: NTSTATUS = 0x0000_0000_u32 as i32;
const STATUS_NO_MORE_FILES: NTSTATUS = 0x8000_0006_u32 as i32;
const STATUS_NO_SUCH_FILE: NTSTATUS = 0xC000_000F_u32 as i32;
const STATUS_ACCESS_DENIED: NTSTATUS = 0xC000_0022_u32 as i32;
const STATUS_INVALID_INFO_CLASS: NTSTATUS = 0xC000_0003_u32 as i32;
const STATUS_INVALID_PARAMETER: NTSTATUS = 0xC000_000D_u32 as i32;
const STATUS_NOT_SUPPORTED: NTSTATUS = 0xC000_00BB_u32 as i32;

const FILE_ATTRIBUTE_UNPINNED: u32 = 0x0010_0000;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
const IO_REPARSE_TAG_CLOUD_MASK: u32 = 0xFFFF_0FFF;
const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;

/// Fixed prefix of `FILE_ID_FULL_DIR_INFORMATION` (80 bytes before UTF-16 `FileName`).
#[repr(C)]
#[derive(Clone, Copy)]
struct FileIdFullDirInfoHeader {
    next_entry_offset: u32,
    file_index: u32,
    creation_time: i64,
    last_access_time: i64,
    last_write_time: i64,
    change_time: i64,
    end_of_file: i64,
    allocation_size: i64,
    file_attributes: u32,
    file_name_length: u32,
    ea_size: u32,
    _reserved: u32,
    file_id: i64,
}

/// Fixed prefix of `FILE_FULL_DIR_INFORMATION` (68 bytes before UTF-16 `FileName`).
#[repr(C)]
#[derive(Clone, Copy)]
struct FileFullDirInfoHeader {
    next_entry_offset: u32,
    file_index: u32,
    creation_time: i64,
    last_access_time: i64,
    last_write_time: i64,
    change_time: i64,
    end_of_file: i64,
    allocation_size: i64,
    file_attributes: u32,
    file_name_length: u32,
    ea_size: u32,
}

/// Byte offset of `FileName` within `FILE_ID_FULL_DIR_INFORMATION`.
const FILE_ID_FULL_NAME_OFFSET: usize = 80;
/// Byte offset of `FileName` within `FILE_FULL_DIR_INFORMATION`.
/// (`ea_size` ends at offset 68; `FileName` starts immediately at 68, before 8-byte struct tail padding.)
const FILE_FULL_NAME_OFFSET: usize = 68;

const _: () = assert!(size_of::<FileIdFullDirInfoHeader>() == FILE_ID_FULL_NAME_OFFSET);
const _: () = assert!(std::mem::offset_of!(FileFullDirInfoHeader, ea_size) + 4 == FILE_FULL_NAME_OFFSET);

type NtQueryDirectoryFileExFn = unsafe extern "system" fn(
    file_handle: HANDLE,
    event: HANDLE,
    apc_routine: *const c_void,
    apc_context: *const c_void,
    io_status_block: *mut IO_STATUS_BLOCK,
    file_information: *mut c_void,
    length: u32,
    file_information_class: u32,
    query_flags: u32,
    file_name: *const c_void,
) -> NTSTATUS;

type NtQueryDirectoryFileFn = unsafe extern "system" fn(
    file_handle: HANDLE,
    event: HANDLE,
    apc_routine: *const c_void,
    apc_context: *const c_void,
    io_status_block: *mut IO_STATUS_BLOCK,
    file_information: *mut c_void,
    length: u32,
    file_information_class: u32,
    return_single_entry: u8,
    file_name: *const c_void,
    restart_scan: u8,
) -> NTSTATUS;

enum NtDirQueryFn {
    Ex(NtQueryDirectoryFileExFn),
    Legacy(NtQueryDirectoryFileFn),
    Unavailable,
}

static NT_DIR_QUERY_FN: OnceLock<NtDirQueryFn> = OnceLock::new();

fn resolve_nt_query_fn() -> &'static NtDirQueryFn {
    NT_DIR_QUERY_FN.get_or_init(|| {
        const NTDLL_W: [u16; 10] = [
            b'n' as u16,
            b't' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        // SAFETY: `NTDLL_W` is a valid NUL-terminated UTF-16 module name and `ntdll.dll`
        // is always loaded for the lifetime of every Win32 process.
        let module = unsafe { GetModuleHandleW(NTDLL_W.as_ptr()) };
        if module.is_null() {
            return NtDirQueryFn::Unavailable;
        }

        // Prefer NtQueryDirectoryFileEx (Windows 10 1709+).
        // SAFETY: `module` is non-null `ntdll.dll` and the symbol name is NUL-terminated.
        let ex_ptr = unsafe { GetProcAddress(module, c"NtQueryDirectoryFileEx".as_ptr().cast()) };
        if let Some(proc_fn) = ex_ptr {
            // SAFETY: Symbol signature matches the documented WDK `NtQueryDirectoryFileEx`.
            let func: NtQueryDirectoryFileExFn = unsafe { std::mem::transmute(proc_fn) };
            return NtDirQueryFn::Ex(func);
        }

        // Fallback to NtQueryDirectoryFile (all Windows NT versions).
        // SAFETY: `module` is non-null `ntdll.dll` and the symbol name is NUL-terminated.
        let legacy_ptr = unsafe { GetProcAddress(module, c"NtQueryDirectoryFile".as_ptr().cast()) };
        if let Some(proc_fn) = legacy_ptr {
            // SAFETY: Symbol signature matches the documented WDK `NtQueryDirectoryFile`.
            let func: NtQueryDirectoryFileFn = unsafe { std::mem::transmute(proc_fn) };
            return NtDirQueryFn::Legacy(func);
        }

        NtDirQueryFn::Unavailable
    })
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an owned valid Win32 handle obtained from `CreateFileW`.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// Thread-local reusable 64 KiB aligned buffer for `NtQueryDirectoryFile(Ex)`.
pub(crate) struct WindowsBulkScanner {
    buffer: Box<[u64; BULK_BUF_U64S]>,
    wide_path_buf: Vec<u16>,
}

impl WindowsBulkScanner {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            buffer: Box::new([0u64; BULK_BUF_U64S]),
            wide_path_buf: Vec::with_capacity(260),
        }
    }

    pub(crate) fn read_dir_bulk<F>(
        &mut self,
        dir_path: &Path,
        mut on_entry: F,
    ) -> Result<(), BulkScanError>
    where
        F: FnMut(BulkDirEntry),
    {
        let query_fn = resolve_nt_query_fn();
        if matches!(query_fn, NtDirQueryFn::Unavailable) {
            return Err(BulkScanError::Unsupported);
        }

        encode_win32_dir_path(dir_path, &mut self.wide_path_buf);

        // SAFETY: `wide_path_buf` is NUL-terminated UTF-16. `FILE_FLAG_BACKUP_SEMANTICS`
        // is required to open directory handles with `CreateFileW`.
        let raw_handle = unsafe {
            CreateFileW(
                self.wide_path_buf.as_ptr(),
                FILE_LIST_DIRECTORY | SYNCHRONIZE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                ptr::null_mut(),
            )
        };

        if raw_handle == INVALID_HANDLE_VALUE || raw_handle.is_null() {
            // SAFETY: `GetLastError` is thread-local and always safe to call after Win32 failure.
            let err = unsafe { GetLastError() };
            return if err == ERROR_ACCESS_DENIED {
                Err(BulkScanError::PermissionDenied)
            } else {
                Err(BulkScanError::IoError)
            };
        }
        let handle = OwnedHandle(raw_handle);

        // First try `FileIdFullDirectoryInformation` (38) which includes 64-bit FileId.
        // If a filesystem (e.g., FAT32/exFAT/certain network shares) rejects class 38,
        // retry the same open handle with `FileFullDirectoryInformation` (2).
        match self.query_loop(
            handle.0,
            query_fn,
            FILE_ID_FULL_DIRECTORY_INFORMATION,
            &mut on_entry,
        ) {
            Ok(()) => Ok(()),
            Err(BulkScanError::Unsupported) => self.query_loop(
                handle.0,
                query_fn,
                FILE_FULL_DIRECTORY_INFORMATION,
                &mut on_entry,
            ),
            Err(other) => Err(other),
        }
    }

    fn query_loop<F>(
        &mut self,
        handle: HANDLE,
        query_fn: &NtDirQueryFn,
        info_class: u32,
        on_entry: &mut F,
    ) -> Result<(), BulkScanError>
    where
        F: FnMut(BulkDirEntry),
    {
        let mut restart = true;
        let buf_ptr = self.buffer.as_mut_ptr().cast::<c_void>();
        let buf_len = BULK_BUF_BYTES as u32;

        loop {
            // SAFETY: `IO_STATUS_BLOCK` is a plain C struct safe to zero-initialize.
            let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
            let status = match *query_fn {
                NtDirQueryFn::Ex(f) => {
                    let flags = if restart { SL_RESTART_SCAN } else { 0 };
                    // SAFETY: `handle` is an open synchronous directory handle, `buf_ptr`
                    // points to `buf_len` bytes of 8-byte-aligned writable memory, and
                    // `iosb` lives for the synchronous call duration.
                    unsafe {
                        f(
                            handle,
                            ptr::null_mut(),
                            ptr::null(),
                            ptr::null(),
                            &raw mut iosb,
                            buf_ptr,
                            buf_len,
                            info_class,
                            flags,
                            ptr::null(),
                        )
                    }
                }
                NtDirQueryFn::Legacy(f) => {
                    // SAFETY: Same preconditions as `NtQueryDirectoryFileEx`.
                    unsafe {
                        f(
                            handle,
                            ptr::null_mut(),
                            ptr::null(),
                            ptr::null(),
                            &raw mut iosb,
                            buf_ptr,
                            buf_len,
                            info_class,
                            0,
                            ptr::null(),
                            u8::from(restart),
                        )
                    }
                }
                NtDirQueryFn::Unavailable => return Err(BulkScanError::Unsupported),
            };
            restart = false;

            if status == STATUS_NO_MORE_FILES || status == STATUS_NO_SUCH_FILE {
                return Ok(());
            }
            if status == STATUS_ACCESS_DENIED {
                return Err(BulkScanError::PermissionDenied);
            }
            if status == STATUS_INVALID_INFO_CLASS
                || status == STATUS_NOT_SUPPORTED
                || status == STATUS_INVALID_PARAMETER
            {
                return Err(BulkScanError::Unsupported);
            }
            if status != STATUS_SUCCESS {
                return Err(BulkScanError::IoError);
            }

            let bytes_written = iosb.Information.min(BULK_BUF_BYTES);
            if bytes_written == 0 {
                return Ok(());
            }

            // SAFETY: `self.buffer` is initialized memory of size `BULK_BUF_BYTES`,
            // and `bytes_written <= BULK_BUF_BYTES`.
            let slice = unsafe {
                std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), bytes_written)
            };

            if info_class == FILE_ID_FULL_DIRECTORY_INFORMATION {
                parse_id_full_entries(slice, on_entry);
            } else {
                parse_full_entries(slice, on_entry);
            }
        }
    }
}

fn encode_win32_dir_path(path: &Path, out: &mut Vec<u16>) {
    out.clear();
    let raw = path.as_os_str();
    let wide_len = raw.encode_wide().count();
    let is_already_prefixed = raw
        .to_str()
        .is_some_and(|s| s.starts_with(r"\\?\") || s.starts_with(r"\\.\"));

    // Apply `\\?\` extended-length prefix for long absolute paths (>= 240 chars)
    // so directories deep inside node_modules/toolchains never hit MAX_PATH.
    if !is_already_prefixed && wide_len >= 240 && path.is_absolute() {
        let mut iter = raw.encode_wide().peekable();
        let is_unc = iter.peek() == Some(&(b'\\' as u16)) && {
            let mut look = raw.encode_wide();
            look.next() == Some(b'\\' as u16) && look.next() == Some(b'\\' as u16)
        };
        if is_unc {
            // `\\server\share` -> `\\?\UNC\server\share`
            for ch in r"\\?\UNC\".encode_utf16() {
                out.push(ch);
            }
            for ch in raw.encode_wide().skip(2) {
                out.push(if ch == b'/' as u16 { b'\\' as u16 } else { ch });
            }
        } else {
            for ch in r"\\?\".encode_utf16() {
                out.push(ch);
            }
            for ch in raw.encode_wide() {
                out.push(if ch == b'/' as u16 { b'\\' as u16 } else { ch });
            }
        }
    } else {
        out.extend(raw.encode_wide());
    }
    out.push(0);
}

fn parse_id_full_entries<F>(buf: &[u8], on_entry: &mut F)
where
    F: FnMut(BulkDirEntry),
{
    let hdr_size = size_of::<FileIdFullDirInfoHeader>();
    let mut offset = 0usize;

    while offset.checked_add(hdr_size).is_some_and(|end| end <= buf.len()) {
        // SAFETY: Bounds checked above; `read_unaligned` handles arbitrary offsets safely.
        let hdr = unsafe {
            ptr::read_unaligned(buf.as_ptr().add(offset).cast::<FileIdFullDirInfoHeader>())
        };

        let name_start = offset + hdr_size;
        let name_byte_len = hdr.file_name_length as usize;
        if let Some(name_end) = name_start.checked_add(name_byte_len)
            && name_end <= buf.len()
        {
            emit_parsed_entry(
                &buf[name_start..name_end],
                hdr.end_of_file,
                hdr.allocation_size,
                hdr.file_id.cast_unsigned(),
                hdr.last_write_time,
                hdr.creation_time,
                hdr.file_attributes,
                hdr.ea_size,
                on_entry,
            );
        }

        if hdr.next_entry_offset == 0 {
            break;
        }
        let Some(next) = offset.checked_add(hdr.next_entry_offset as usize) else {
            break;
        };
        if next <= offset || next >= buf.len() {
            break;
        }
        offset = next;
    }
}

fn parse_full_entries<F>(buf: &[u8], on_entry: &mut F)
where
    F: FnMut(BulkDirEntry),
{
    let hdr_size = FILE_FULL_NAME_OFFSET;
    let mut offset = 0usize;

    while offset.checked_add(hdr_size).is_some_and(|end| end <= buf.len()) {
        // SAFETY: `FILE_FULL_NAME_OFFSET == 68` bytes cover every field up through `ea_size`;
        // read fields via explicit unaligned loads so we never read past `buf.len()` into tail padding.
        let (next_entry_offset, creation_time, last_write_time, end_of_file, allocation_size, file_attributes, file_name_length, ea_size) = unsafe {
            let base = buf.as_ptr().add(offset);
            (
                ptr::read_unaligned(base.add(0).cast::<u32>()),
                ptr::read_unaligned(base.add(8).cast::<i64>()),
                ptr::read_unaligned(base.add(24).cast::<i64>()),
                ptr::read_unaligned(base.add(40).cast::<i64>()),
                ptr::read_unaligned(base.add(48).cast::<i64>()),
                ptr::read_unaligned(base.add(56).cast::<u32>()),
                ptr::read_unaligned(base.add(60).cast::<u32>()),
                ptr::read_unaligned(base.add(64).cast::<u32>()),
            )
        };

        let name_start = offset + hdr_size;
        let name_byte_len = file_name_length as usize;
        if let Some(name_end) = name_start.checked_add(name_byte_len)
            && name_end <= buf.len()
        {
            emit_parsed_entry(
                &buf[name_start..name_end],
                end_of_file,
                allocation_size,
                0,
                last_write_time,
                creation_time,
                file_attributes,
                ea_size,
                on_entry,
            );
        }

        if next_entry_offset == 0 {
            break;
        }
        let Some(next) = offset.checked_add(next_entry_offset as usize) else {
            break;
        };
        if next <= offset || next >= buf.len() {
            break;
        }
        offset = next;
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_parsed_entry<F>(
    name_utf16le: &[u8],
    end_of_file: i64,
    allocation_size: i64,
    file_id: u64,
    last_write_time: i64,
    creation_time: i64,
    file_attributes: u32,
    ea_size: u32,
    on_entry: &mut F,
) where
    F: FnMut(BulkDirEntry),
{
    // Skip "." and ".." directly on raw UTF-16LE bytes without allocating.
    if is_dot_or_dotdot_utf16le(name_utf16le) {
        return;
    }
    let Some(name) = decode_utf16le_name(name_utf16le) else {
        return;
    };

    let is_reparse_point = (file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
    let reparse_tag = if is_reparse_point { ea_size } else { 0 };
    let is_symlink = is_reparse_point
        && matches!(
            reparse_tag,
            IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_MOUNT_POINT
        );
    let raw_is_dir = (file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
    // Match `std::fs::Metadata::is_dir()` on Windows: directory symlinks/junctions
    // are reported as symlinks (`is_dir = false`) so traversal never recurses into loops.
    let is_dir = raw_is_dir && !is_symlink;

    let is_cloud_reparse =
        is_reparse_point && (reparse_tag & IO_REPARSE_TAG_CLOUD_MASK) == IO_REPARSE_TAG_CLOUD;
    let is_dataless = !is_dir
        && ((file_attributes
            & (FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS))
            != 0
            || (is_cloud_reparse
                && (file_attributes & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_UNPINNED)) != 0));

    let size = if is_dir || end_of_file < 0 {
        0
    } else {
        end_of_file.cast_unsigned()
    };
    let allocated = if is_dir || is_dataless || allocation_size < 0 {
        0
    } else {
        allocation_size.cast_unsigned()
    };

    on_entry(BulkDirEntry {
        name,
        size,
        allocated,
        file_id,
        nlink: 0,
        modified_unix: nt_time_to_unix(last_write_time),
        created_unix: nt_time_to_unix(creation_time),
        is_dir,
        is_symlink,
        is_reparse_point,
        is_dataless,
        is_special: false,
    });
}

#[inline]
fn is_dot_or_dotdot_utf16le(bytes: &[u8]) -> bool {
    bytes == [b'.', 0] || bytes == [b'.', 0, b'.', 0]
}

fn decode_utf16le_name(bytes: &[u8]) -> Option<CompactString> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let char_count = bytes.len() / 2;

    // Fast ASCII stack path (covers >95% of Windows filenames with zero heap allocs).
    let (pairs, _) = bytes.as_chunks::<2>();
    if char_count <= 256 {
        let mut ascii = [0u8; 256];
        let mut is_ascii = true;
        for (i, &[lo, hi]) in pairs.iter().enumerate() {
            if hi == 0 && lo < 0x80 {
                ascii[i] = lo;
            } else {
                is_ascii = false;
                break;
            }
        }
        if is_ascii && let Ok(s) = std::str::from_utf8(&ascii[..char_count]) {
            return Some(CompactString::new(s));
        }
    }

    let units = pairs.iter().copied().map(u16::from_le_bytes);
    let mut out = CompactString::with_capacity(char_count);
    for ch in std::char::decode_utf16(units) {
        out.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "datatree_native_{label}_{}_{nonce}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn test_bulk_scanner_reads_files_subdirs_unicode_and_hardlinks() {
        let root = make_temp_dir("basic");
        let sub = root.join("sub_folder");
        assert!(fs::create_dir(&sub).is_ok());

        let file_a = root.join("alpha.bin");
        let payload = vec![0xABu8; 8192];
        assert!(fs::write(&file_a, &payload).is_ok());

        let hardlink_b = root.join("beta_link.bin");
        assert!(fs::hard_link(&file_a, &hardlink_b).is_ok());

        let unicode_file = root.join("日本語_テスト.txt");
        assert!(fs::write(&unicode_file, b"hello").is_ok());

        let mut scanner = WindowsBulkScanner::new();
        let mut entries = Vec::new();
        let res = scanner.read_dir_bulk(&root, |e| entries.push(e));
        assert!(res.is_ok(), "bulk scan failed: {res:?}");

        let alpha = entries.iter().find(|e| e.name == "alpha.bin");
        let beta = entries.iter().find(|e| e.name == "beta_link.bin");
        let uni = entries.iter().find(|e| e.name == "日本語_テスト.txt");
        let folder = entries.iter().find(|e| e.name == "sub_folder");

        assert!(alpha.is_some());
        assert!(beta.is_some());
        assert!(uni.is_some());
        assert!(folder.is_some());

        if let (Some(a), Some(b)) = (alpha, beta) {
            assert_eq!(a.size, 8192);
            assert!(a.allocated >= 8192);
            assert_ne!(a.file_id, 0, "NTFS should supply non-zero FileId");
            assert_eq!(
                a.file_id, b.file_id,
                "Hardlinked files must share identical FileId"
            );
            assert!(!a.is_dir);
            assert!(a.modified_unix > 1_500_000_000);
        }
        if let Some(u) = uni {
            assert_eq!(u.size, 5);
        }
        if let Some(d) = folder {
            assert!(d.is_dir);
            assert!(!d.is_symlink);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_dot_skip_and_utf16_decoder() {
        assert!(is_dot_or_dotdot_utf16le(&[b'.', 0]));
        assert!(is_dot_or_dotdot_utf16le(&[b'.', 0, b'.', 0]));
        assert!(!is_dot_or_dotdot_utf16le(&[b'a', 0]));

        let utf16: Vec<u8> = "Cargo.toml"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(decode_utf16le_name(&utf16).as_deref(), Some("Cargo.toml"));
    }
}
