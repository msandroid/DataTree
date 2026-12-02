#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = edirstat::engine::mft::runs::decode_data_runs(data);
    let _ = edirstat::engine::mft::runs::parse_mft0_data_runs(data);
    let _ = edirstat::engine::mft::runs::parse_attribute_list_entries(data);
});
