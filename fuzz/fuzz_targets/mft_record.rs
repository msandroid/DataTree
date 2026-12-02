#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    edirstat::engine::mft::fuzz_parse_record(data);
});
