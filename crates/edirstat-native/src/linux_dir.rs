//! Linux native bulk directory scanner (`getdents64` + `statx`) and `/proc/self/status`
//! memory telemetry.

use std::{
    ffi::CString,
    os::unix::ffi::OsStrExt,
    path::Path,
};

use compact_str::CompactString;

use crate::{
    BulkDirEntry, BulkScanError, ProcessMemoryInfo,
    unix_parsers::{
        DT_BLK, DT_CHR, DT_DIR, DT_FIFO, DT_LNK, DT_SOCK, parse_linux_dirent64_buffer,
    },
};

const BULK_BUF_BYTES: usize = 64 * 1024;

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

pub(crate) struct LinuxBulkScanner {
    buffer: Vec<u8>,
    name_cstr_buf: Vec<u8>,
}

impl LinuxBulkScanner {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            buffer: vec![0u8; BULK_BUF_BYTES],
            name_cstr_buf: Vec::with_capacity(256),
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

        let statx_flags =
            libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT | libc::AT_STATX_DONT_SYNC;
        let statx_mask = libc::STATX_TYPE
            | libc::STATX_NLINK
            | libc::STATX_INO
            | libc::STATX_SIZE
            | libc::STATX_BLOCKS
            | libc::STATX_MTIME
            | libc::STATX_BTIME;

        loop {
            // SAFETY: `dir_fd.0` is a valid open directory fd and `self.buffer` is writable.
            let nread = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    dir_fd.0,
                    self.buffer.as_mut_ptr(),
                    self.buffer.len(),
                )
            };
            if nread < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                return if err == libc::EACCES || err == libc::EPERM {
                    Err(BulkScanError::PermissionDenied)
                } else {
                    Err(BulkScanError::IoError)
                };
            }
            if nread == 0 {
                break;
            }
            let valid_len = (nread as usize).min(self.buffer.len());
            let name_buf = &mut self.name_cstr_buf;

            parse_linux_dirent64_buffer(&self.buffer[..valid_len], |raw| {
                name_buf.clear();
                name_buf.extend_from_slice(raw.name_bytes);
                name_buf.push(0);

                let name = CompactString::from(String::from_utf8_lossy(raw.name_bytes));

                // SAFETY: `statx` struct is plain C data, safe to zero-initialize.
                let mut stx: libc::statx = unsafe { std::mem::zeroed() };
                // SAFETY: `dir_fd.0` is valid, `name_buf` is NUL-terminated.
                let rc = unsafe {
                    libc::statx(
                        dir_fd.0,
                        name_buf.as_ptr().cast::<libc::c_char>(),
                        statx_flags,
                        statx_mask,
                        &raw mut stx,
                    )
                };

                if rc == 0 {
                    let mode_type = u32::from(stx.stx_mode) & u32::from(libc::S_IFMT);
                    let is_dir = mode_type == u32::from(libc::S_IFDIR);
                    let is_symlink = mode_type == u32::from(libc::S_IFLNK);
                    let is_special = matches!(
                        mode_type,
                        x if x == u32::from(libc::S_IFBLK)
                            || x == u32::from(libc::S_IFCHR)
                            || x == u32::from(libc::S_IFIFO)
                            || x == u32::from(libc::S_IFSOCK)
                    );
                    let size = if is_dir { 0 } else { stx.stx_size };
                    let allocated = if is_dir {
                        0
                    } else {
                        stx.stx_blocks.saturating_mul(512)
                    };
                    let modified_unix = u32::try_from(stx.stx_mtime.tv_sec.max(0)).unwrap_or(u32::MAX);
                    let created_unix = if (stx.stx_mask & libc::STATX_BTIME) != 0 {
                        u32::try_from(stx.stx_btime.tv_sec.max(0)).unwrap_or(u32::MAX)
                    } else {
                        0
                    };
                    let file_id = if stx.stx_ino != 0 { stx.stx_ino } else { raw.ino };

                    on_entry(BulkDirEntry {
                        name,
                        size,
                        allocated,
                        file_id,
                        nlink: stx.stx_nlink,
                        modified_unix,
                        created_unix,
                        is_dir,
                        is_symlink,
                        is_reparse_point: false,
                        is_dataless: false,
                        is_special,
                    });
                } else {
                    // Fallback when statx fails (e.g. ENOENT race or EACCES): emit
                    // minimal entry from `d_type` so directory structure stays intact.
                    let is_dir = raw.d_type == DT_DIR;
                    let is_symlink = raw.d_type == DT_LNK;
                    let is_special = matches!(raw.d_type, DT_BLK | DT_CHR | DT_FIFO | DT_SOCK);
                    on_entry(BulkDirEntry {
                        name,
                        size: 0,
                        allocated: 0,
                        file_id: raw.ino,
                        nlink: 0,
                        modified_unix: 0,
                        created_unix: 0,
                        is_dir,
                        is_symlink,
                        is_reparse_point: false,
                        is_dataless: false,
                        is_special,
                    });
                }
            });
        }

        Ok(())
    }
}

/// Reads `VmRSS`, `VmHWM`, and `RssAnon` from `/proc/self/status` on Linux.
#[must_use]
pub(crate) fn current_process_memory() -> Option<ProcessMemoryInfo> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let mut rss_kb = 0u64;
    let mut hwm_kb = 0u64;
    let mut anon_kb = 0u64;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss_kb = parse_proc_kb(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm_kb = parse_proc_kb(rest);
        } else if let Some(rest) = line.strip_prefix("RssAnon:") {
            anon_kb = parse_proc_kb(rest);
        }
    }
    Some(ProcessMemoryInfo {
        working_set_bytes: rss_kb.saturating_mul(1024),
        peak_working_set_bytes: hwm_kb.max(rss_kb).saturating_mul(1024),
        private_commit_bytes: anon_kb.saturating_mul(1024),
    })
}

fn parse_proc_kb(val: &str) -> u64 {
    val.split_whitespace()
        .next()
        .and_then(|num| num.parse::<u64>().ok())
        .unwrap_or(0)
}
