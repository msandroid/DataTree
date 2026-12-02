use std::path::Path;

use crate::{BulkDirEntry, BulkScanError};

/// Placeholder scanner for non-Windows targets (extension point for Linux
/// `getdents64` + `statx` and macOS `getattrlistbulk(2)`).
pub(crate) struct StubBulkScanner;

impl StubBulkScanner {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self
    }

    #[allow(clippy::unused_self)]
    pub(crate) fn read_dir_bulk<F>(
        &mut self,
        _dir_path: &Path,
        _on_entry: F,
    ) -> Result<(), BulkScanError>
    where
        F: FnMut(BulkDirEntry),
    {
        Err(BulkScanError::Unsupported)
    }
}
