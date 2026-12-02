#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = edirstat::engine::mft::boot::parse_boot_sector(data);
});
