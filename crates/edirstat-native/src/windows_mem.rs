use std::mem::size_of;

use windows_sys::Win32::System::{
    ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
    Threading::GetCurrentProcess,
};

use crate::ProcessMemoryInfo;

#[must_use]
pub(crate) fn current_process_memory() -> Option<ProcessMemoryInfo> {
    // SAFETY: `PROCESS_MEMORY_COUNTERS_EX` is a plain C struct safe to zero-initialize.
    let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    counters.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;

    // SAFETY: `GetCurrentProcess()` returns the pseudo-handle for the current process,
    // and `counters` is valid for `counters.cb` bytes.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut counters).cast(),
            counters.cb,
        )
    };
    if ok == 0 {
        return None;
    }

    Some(ProcessMemoryInfo {
        working_set_bytes: counters.WorkingSetSize as u64,
        peak_working_set_bytes: counters.PeakWorkingSetSize as u64,
        private_commit_bytes: counters.PrivateUsage as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_current_process_memory_nonzero() {
        let info = current_process_memory();
        assert!(info.is_some());
        if let Some(m) = info {
            assert!(m.working_set_bytes > 0);
            assert!(m.peak_working_set_bytes >= m.working_set_bytes);
            assert!(m.private_commit_bytes > 0);
        }
    }
}
