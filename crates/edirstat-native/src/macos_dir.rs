//! macOS native bulk directory scanner (`getattrlistbulk(2)`) and process memory
//! telemetry (`getrusage`).

use std::{
    ffi::{CString, c_void},
    os::unix::ffi::OsStrExt,
    path::Path,
};

use crate::{
    BulkDirEntry, BulkScanError, ProcessMemoryInfo,
    unix_parsers::{macos_attr, parse_macos_attrlistbulk_buffer},
};

const BULK_BUF_BYTES: usize = 64 * 1024;
const ATTR_BIT_MAP_COUNT: u16 = 5;
const FSOPT_NOFOLLOW: u64 = 0x0000_0001;
const FSOPT_PACK_INVAL_ATTRS: u64 = 0x0000_0008;

#[repr(C)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

unsafe extern "C" {
    fn getattrlistbulk(
        dirfd: libc::c_int,
        alist: *mut AttrList,
        attribute_buffer: *mut c_void,
        buffer_size: libc::size_t,
        options: u64,
    ) -> libc::c_int;
}

struct OwnedFd(libc::c_int);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` is an open file descriptor owned exclusively by `OwnedFd`.
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

pub(crate) struct MacosBulkScanner {
    buffer: Vec<u8>,
}

impl MacosBulkScanner {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            buffer: vec![0u8; BULK_BUF_BYTES],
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
        let Ok(c_path) = CString::new(dir_path.as_os_str().as_bytes()) else {
            return Err(BulkScanError::IoError);
        };

        // SAFETY: `c_path` is a valid NUL-terminated C string.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return if err == libc::EACCES || err == libc::EPERM {
                Err(BulkScanError::PermissionDenied)
            } else {
                Err(BulkScanError::IoError)
            };
        }
        let dir_fd = OwnedFd(raw_fd);

        let mut attr_list = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: macos_attr::REQUESTED_COMMONATTR,
            volattr: 0,
            dirattr: 0,
            fileattr: macos_attr::REQUESTED_FILEATTR,
            forkattr: 0,
        };

        loop {
            // SAFETY: `dir_fd.0` is a valid directory fd, `attr_list` is properly
            // initialized with `ATTR_BIT_MAP_COUNT`, and `self.buffer` is writable.
            let count = unsafe {
                getattrlistbulk(
                    dir_fd.0,
                    &raw mut attr_list,
                    self.buffer.as_mut_ptr().cast::<c_void>(),
                    self.buffer.len(),
                    FSOPT_NOFOLLOW | FSOPT_PACK_INVAL_ATTRS,
                )
            };
            if count < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                return if err == libc::EACCES || err == libc::EPERM {
                    Err(BulkScanError::PermissionDenied)
                } else if err == libc::ENOTSUP || err == libc::EINVAL {
                    Err(BulkScanError::Unsupported)
                } else {
                    Err(BulkScanError::IoError)
                };
            }
            if count == 0 {
                break;
            }
            parse_macos_attrlistbulk_buffer(&self.buffer, count as usize, &mut on_entry);
        }

        Ok(())
    }
}

/// Queries peak resident set size via `getrusage(RUSAGE_SELF)` (macOS reports `ru_maxrss` in bytes).
#[must_use]
pub(crate) fn current_process_memory() -> Option<ProcessMemoryInfo> {
    // SAFETY: `rusage` is a plain C struct safe to zero-initialize.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` points to valid writable storage.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) };
    if rc != 0 {
        return None;
    }
    let peak = u64::try_from(usage.ru_maxrss.max(0)).unwrap_or(0);
    Some(ProcessMemoryInfo {
        working_set_bytes: peak,
        peak_working_set_bytes: peak,
        private_commit_bytes: peak,
    })
}
