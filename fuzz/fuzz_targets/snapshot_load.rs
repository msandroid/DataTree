#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = edirstat_core::snapshot::load_snapshot_from_bytes(data);
});
