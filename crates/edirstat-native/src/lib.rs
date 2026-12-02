#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Minimal, audited OS-native FFI facade for DataTree.
//!
//! `edirstat` and `edirstat-core` enforce `#![forbid(unsafe_code)]`. All OS
//! syscalls that require FFI (such as Windows `NtQueryDirectoryFileEx`,
//! `FSCTL_QUERY_USN_JOURNAL`, `FSCTL_READ_USN_JOURNAL`, and
//! `K32GetProcessMemoryInfo`) are isolated in this crate behind panic-free,
//! bounds-checked safe Rust APIs.

use std::path::{Path, PathBuf};

use compact_str::CompactString;

mod unix_parsers;
#[cfg(windows)]
mod windows_dir;
#[cfg(windows)]
mod windows_mem;
#[cfg(windows)]
mod windows_usn;
#[cfg(target_os = "linux")]
mod linux_dir;
#[cfg(target_os = "macos")]
mod macos_dir;
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod unix_stub;

/// One directory entry retrieved in bulk from the OS kernel.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct BulkDirEntry {
    pub name: CompactString,
    pub size: u64,
    pub allocated: u64,
    /// Stable per-volume file identifier (NTFS 64-bit File Reference Number on Windows).
    /// `0` when the underlying filesystem does not supply file IDs.
    pub file_id: u64,
    /// Hardlink count if reported by the OS bulk query (`0` = unknown, `1` = single link,
    /// `>= 2` = hardlinked). Callers can skip hardlink deduplication tracking when `nlink == 1`.
    pub nlink: u32,
    pub modified_unix: u32,
    pub created_unix: u32,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub is_reparse_point: bool,
    pub is_dataless: bool,
    pub is_special: bool,
}

/// Result of attempting a bulk directory read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkScanError {
    /// OS or filesystem does not support bulk enumeration; caller should fall
    /// back to `std::fs::read_dir`.
    Unsupported,
    /// Access was denied opening or querying the directory.
    PermissionDenied,
    /// Directory vanished or could not be opened for another I/O reason.
    IoError,
}

/// Reusable thread-local bulk directory scanner (holds a 64 KiB aligned buffer
/// on Windows, Linux `getdents64`+`statx`, and macOS `getattrlistbulk(2)`).
pub struct BulkDirScanner {
    #[cfg(windows)]
    inner: windows_dir::WindowsBulkScanner,
    #[cfg(target_os = "linux")]
    inner: linux_dir::LinuxBulkScanner,
    #[cfg(target_os = "macos")]
    inner: macos_dir::MacosBulkScanner,
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    inner: unix_stub::StubBulkScanner,
}

impl Default for BulkDirScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl BulkDirScanner {
    /// Allocates a reusable scanner with its 64 KiB staging buffer.
    #[must_use]
    pub fn new() -> Self {
        #[cfg(windows)]
        {
            Self {
                inner: windows_dir::WindowsBulkScanner::new(),
            }
        }
        #[cfg(target_os = "linux")]
        {
            Self {
                inner: linux_dir::LinuxBulkScanner::new(),
            }
        }
        #[cfg(target_os = "macos")]
        {
            Self {
                inner: macos_dir::MacosBulkScanner::new(),
            }
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            Self {
                inner: unix_stub::StubBulkScanner::new(),
            }
        }
    }

    /// Enumerates immediate children of `dir_path` in large kernel batches.
    ///
    /// Returns `Err(BulkScanError::Unsupported)` on platforms or filesystems
    /// that lack native bulk metadata queries so the caller can fall back to
    /// `std::fs::read_dir`.
    pub fn read_dir_bulk<F>(&mut self, dir_path: &Path, on_entry: F) -> Result<(), BulkScanError>
    where
        F: FnMut(BulkDirEntry),
    {
        self.inner.read_dir_bulk(dir_path, on_entry)
    }

    /// Returns `true` when this platform provides a native bulk scanner.
    #[must_use]
    pub const fn is_native_supported() -> bool {
        cfg!(any(windows, target_os = "linux", target_os = "macos"))
    }
}

/// Process memory telemetry used by `--bench-ui` and benchmark scripts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessMemoryInfo {
    pub working_set_bytes: u64,
    pub peak_working_set_bytes: u64,
    pub private_commit_bytes: u64,
}

/// Queries the current process's working set and private commit counters.
#[must_use]
pub fn current_process_memory() -> Option<ProcessMemoryInfo> {
    #[cfg(windows)]
    {
        windows_mem::current_process_memory()
    }
    #[cfg(target_os = "linux")]
    {
        linux_dir::current_process_memory()
    }
    #[cfg(target_os = "macos")]
    {
        macos_dir::current_process_memory()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Platform incremental change-journal backend available for a target volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalBackend {
    /// Windows NTFS USN Change Journal (`FSCTL_READ_USN_JOURNAL`).
    NtfsUsn,
    /// Linux Btrfs generation / subvolume tree-diff (planned native backend).
    BtrfsGeneration,
    /// macOS FSEvents journal stream (planned native backend).
    MacosFSEvents,
    /// Platform or filesystem does not expose an incremental change journal.
    Unsupported,
}

/// Detects the incremental journal backend supported by this OS for `volume_root`.
#[must_use]
pub fn detect_journal_backend(volume_root: &Path) -> JournalBackend {
    #[cfg(windows)]
    {
        if query_usn_journal(volume_root).is_ok() {
            JournalBackend::NtfsUsn
        } else {
            JournalBackend::Unsupported
        }
    }
    #[cfg(target_os = "linux")]
    {
        let _ = volume_root;
        JournalBackend::BtrfsGeneration
    }
    #[cfg(target_os = "macos")]
    {
        let _ = volume_root;
        JournalBackend::MacosFSEvents
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = volume_root;
        JournalBackend::Unsupported
    }
}

/// Active NTFS USN Change Journal state for a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnJournalState {
    pub volume_serial: u64,
    pub usn_journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
}

/// Deduplicated set of NTFS parent/directory references touched since a USN checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsnDeltaBatch {
    pub next_usn: i64,
    pub changed_parent_refs: Vec<u64>,
    pub changed_dir_refs: Vec<u64>,
    pub records_read: usize,
}

/// Reason a USN journal query or delta read could not proceed (caller falls back to full scan).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsnError {
    Unsupported,
    PermissionDenied,
    JournalNotActive,
    JournalWrapped,
    TooManyChanges,
    IoError,
}

/// Queries the NTFS USN Change Journal header for the volume containing `volume_root`.
pub fn query_usn_journal(volume_root: &Path) -> Result<UsnJournalState, UsnError> {
    #[cfg(windows)]
    {
        windows_usn::query_usn_journal(volume_root)
    }
    #[cfg(not(windows))]
    {
        let _ = volume_root;
        Err(UsnError::Unsupported)
    }
}

/// Reads all USN change records from `start_usn` up to the current journal head,
/// returning deduplicated parent & directory File Reference Numbers.
pub fn read_usn_delta(
    volume_root: &Path,
    journal_id: u64,
    start_usn: i64,
    max_records: usize,
) -> Result<UsnDeltaBatch, UsnError> {
    #[cfg(windows)]
    {
        windows_usn::read_usn_delta(volume_root, journal_id, start_usn, max_records)
    }
    #[cfg(not(windows))]
    {
        let _ = (volume_root, journal_id, start_usn, max_records);
        Err(UsnError::Unsupported)
    }
}

/// Resolves an NTFS 64-bit File Reference Number to its current filesystem path.
#[must_use]
pub fn resolve_file_id_to_path(volume_root: &Path, file_reference: u64) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        windows_usn::resolve_file_id_to_path(volume_root, file_reference)
    }
    #[cfg(not(windows))]
    {
        let _ = (volume_root, file_reference);
        None
    }
}

/// Converts a Windows FILETIME (100-ns intervals since 1601-01-01) to Unix seconds.
#[inline]
#[must_use]
pub(crate) fn nt_time_to_unix(nt_time: i64) -> u32 {
    const WINDOWS_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    if nt_time <= 0 {
        return 0;
    }
    let ticks = nt_time.cast_unsigned();
    if ticks <= WINDOWS_EPOCH_DIFF_100NS {
        return 0;
    }
    let unix_secs = (ticks - WINDOWS_EPOCH_DIFF_100NS) / 10_000_000;
    u32::try_from(unix_secs).unwrap_or(u32::MAX)
}
