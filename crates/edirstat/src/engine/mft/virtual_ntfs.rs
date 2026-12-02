//! In-memory Virtual NTFS volume & `$MFT` fixture builder + deterministic fuzz
//! regression tests (runs without admin privileges on every OS).

use super::{
    MFT_RECORD_SIZE,
    boot::parse_boot_sector,
    fixup::apply_fixup,
    fuzz_parse_record,
    runs::{decode_data_runs, parse_attribute_list_entries, parse_mft0_data_runs},
    try_scan_mft,
};
use crate::engine::{
    coordinator::Coordinator,
    traversal::TraversalStats,
};
use edirstat_core::state::SharedState;
use std::sync::{Arc, atomic::AtomicBool};

/// Builds a valid 512-byte NTFS boot sector for tests.
fn build_boot_sector(sector_size: u16, spc: u8, mft_lcn: u64) -> [u8; 512] {
    let mut b = [0u8; 512];
    b[3..11].copy_from_slice(b"NTFS    ");
    b[0x0B..0x0D].copy_from_slice(&sector_size.to_le_bytes());
    b[0x0D] = spc;
    b[0x30..0x38].copy_from_slice(&mft_lcn.to_le_bytes());
    b[510] = 0x55;
    b[511] = 0xAA;
    b
}

/// Applies a valid USA fixup signature to a 1024-byte MFT record so `apply_fixup` succeeds.
fn stamp_usa_fixup(rec: &mut [u8; MFT_RECORD_SIZE], usn: u16) {
    let usa_off = 48usize;
    rec[4..6].copy_from_slice(&(usa_off as u16).to_le_bytes());
    rec[6..8].copy_from_slice(&3u16.to_le_bytes()); // USN + 2 sectors (512 + 512 = 1024)
    rec[usa_off..usa_off + 2].copy_from_slice(&usn.to_le_bytes());
    // Save original sector-end bytes into USA array, then stamp USN at sector ends.
    rec[usa_off + 2] = rec[510];
    rec[usa_off + 3] = rec[511];
    rec[usa_off + 4] = rec[1022];
    rec[usa_off + 5] = rec[1023];
    rec[510..512].copy_from_slice(&usn.to_le_bytes());
    rec[1022..1024].copy_from_slice(&usn.to_le_bytes());
}

fn new_mft_record(is_dir: bool, base_record_id: u64) -> ([u8; MFT_RECORD_SIZE], usize) {
    let mut rec = [0u8; MFT_RECORD_SIZE];
    rec[0..4].copy_from_slice(b"FILE");
    let first_attr = 56u16;
    rec[20..22].copy_from_slice(&first_attr.to_le_bytes());
    let flags: u16 = if is_dir { 0x03 } else { 0x01 };
    rec[22..24].copy_from_slice(&flags.to_le_bytes());
    rec[32..40].copy_from_slice(&base_record_id.to_le_bytes());
    (rec, usize::from(first_attr))
}

fn append_resident_attr(rec: &mut [u8; MFT_RECORD_SIZE], pos: &mut usize, ty: u32, val: &[u8]) {
    let val_off = 24usize;
    let raw_len = val_off + val.len();
    let aligned_len = (raw_len + 7) & !7;
    assert!(*pos + aligned_len + 4 <= MFT_RECORD_SIZE);
    rec[*pos..*pos + 4].copy_from_slice(&ty.to_le_bytes());
    rec[*pos + 4..*pos + 8].copy_from_slice(&(aligned_len as u32).to_le_bytes());
    rec[*pos + 8] = 0; // resident
    rec[*pos + 16..*pos + 20].copy_from_slice(&(val.len() as u32).to_le_bytes());
    rec[*pos + 20..*pos + 22].copy_from_slice(&(val_off as u16).to_le_bytes());
    rec[*pos + val_off..*pos + val_off + val.len()].copy_from_slice(val);
    *pos += aligned_len;
}

fn append_non_resident_data(
    rec: &mut [u8; MFT_RECORD_SIZE],
    pos: &mut usize,
    allocated: u64,
    logical: u64,
    runs: &[u8],
) {
    let runs_off = 64usize;
    let aligned_len = ((runs_off + runs.len()) + 7) & !7;
    assert!(*pos + aligned_len + 4 <= MFT_RECORD_SIZE);
    rec[*pos..*pos + 4].copy_from_slice(&0x80u32.to_le_bytes());
    rec[*pos + 4..*pos + 8].copy_from_slice(&(aligned_len as u32).to_le_bytes());
    rec[*pos + 8] = 1; // non-resident
    rec[*pos + 32..*pos + 34].copy_from_slice(&(runs_off as u16).to_le_bytes());
    rec[*pos + 40..*pos + 48].copy_from_slice(&allocated.to_le_bytes());
    rec[*pos + 48..*pos + 56].copy_from_slice(&logical.to_le_bytes());
    rec[*pos + runs_off..*pos + runs_off + runs.len()].copy_from_slice(runs);
    *pos += aligned_len;
}

fn finish_record(rec: &mut [u8; MFT_RECORD_SIZE], pos: usize, usn: u16) {
    rec[pos..pos + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    stamp_usa_fixup(rec, usn);
}

fn build_file_name_val(parent_ref: u64, name: &str, namespace: u8, fallback_size: u64) -> Vec<u8> {
    let utf16: Vec<u16> = name.encode_utf16().collect();
    let mut val = vec![0u8; 66 + utf16.len() * 2];
    val[0..8].copy_from_slice(&parent_ref.to_le_bytes());
    val[48..56].copy_from_slice(&fallback_size.to_le_bytes());
    val[64] = utf16.len() as u8;
    val[65] = namespace;
    for (i, unit) in utf16.iter().enumerate() {
        val[66 + i * 2..68 + i * 2].copy_from_slice(&unit.to_le_bytes());
    }
    val
}

fn build_attr_list_entry(attr_type: u32, start_vcn: u64, record_id: u64) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[0..4].copy_from_slice(&attr_type.to_le_bytes());
    e[4..6].copy_from_slice(&32u16.to_le_bytes());
    e[8..16].copy_from_slice(&start_vcn.to_le_bytes());
    e[16..24].copy_from_slice(&record_id.to_le_bytes());
    e
}

#[test]
fn test_boot_sector_validation() {
    let valid = build_boot_sector(512, 8, 786_432);
    let parsed = parse_boot_sector(&valid);
    assert!(parsed.is_ok());
    if let Ok(b) = parsed {
        assert_eq!(b.cluster_size, 4096);
        assert_eq!(b.mft_start_offset, 786_432 * 4096);
    }

    // Zero sectors/cluster must be rejected.
    let bad_cluster_count = build_boot_sector(512, 0, 10);
    assert!(parse_boot_sector(&bad_cluster_count).is_err());

    // Non-power-of-two sector size must be rejected.
    let bad_sector_size = build_boot_sector(600, 8, 10);
    assert!(parse_boot_sector(&bad_sector_size).is_err());

    // Overflowing MFT start offset must be rejected.
    let bad_off = build_boot_sector(512, 8, u64::MAX);
    assert!(parse_boot_sector(&bad_off).is_err());

    // Truncated buffer must be rejected.
    assert!(parse_boot_sector(&[0u8; 100]).is_err());
}

#[test]
fn test_data_runs_and_mft0_fragmented_and_sparse() {
    // Run 1: len=4 clusters (1B), lcn=+100 (1B) => header 0x11, 0x04, 0x64
    // Run 2 (sparse): len=2 clusters (1B), offset=0B => header 0x01, 0x02
    // Run 3 (negative delta): len=3 clusters, delta=-10 (0xF6) => header 0x11, 0x03, 0xF6
    // Terminator: 0x00
    let runs_raw = [0x11, 0x04, 0x64, 0x01, 0x02, 0x11, 0x03, 0xF6, 0x00];
    let runs = decode_data_runs(&runs_raw);
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].length_clusters, 4);
    assert_eq!(runs[0].lcn, Some(100));
    assert_eq!(runs[1].length_clusters, 2);
    assert_eq!(runs[1].lcn, None);
    assert_eq!(runs[2].length_clusters, 3);
    assert_eq!(runs[2].lcn, Some(90));

    let (mut rec0, mut pos) = new_mft_record(false, 0);
    append_non_resident_data(&mut rec0, &mut pos, 9 * 4096, 9 * 4096, &runs_raw);
    finish_record(&mut rec0, pos, 7);
    assert!(apply_fixup(&mut rec0));

    let (mft0_runs, logical) = parse_mft0_data_runs(&rec0);
    assert_eq!(mft0_runs.len(), 3);
    assert_eq!(logical, 9 * 4096);
}

#[test]
fn test_tiny_mft_under_six_records_does_not_panic() {
    // Regression test for `first_child[5]` out-of-bounds panic when max_records <= 5.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("datatree_mft_tiny_{}_{nonce}", std::process::id()));
    assert!(std::fs::create_dir_all(&dir).is_ok());
    let path = dir.join("$MFT");
    let mut raw = vec![0u8; 3 * MFT_RECORD_SIZE];
    let (mut rec0, pos0) = new_mft_record(false, 0);
    finish_record(&mut rec0, pos0, 1);
    raw[0..MFT_RECORD_SIZE].copy_from_slice(&rec0);
    assert!(std::fs::write(&path, &raw).is_ok());

    let (tx, _rx) = crossbeam::channel::unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    let stats = TraversalStats::default();
    let res = try_scan_mft(&path, &cancel, &tx, &stats);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        res.is_err(),
        "Tiny <6-record $MFT must return Err rather than panicking"
    );
}

#[test]
fn test_virtual_ntfs_attribute_list_extension_and_hardlinks() {
    // Build a 24-record standalone $MFT (NTFS user records begin at ID 16):
    // - Record 5: root "."
    // - Record 16: dir "docs" under 5
    // - Record 17: dir "backup" under 5
    // - Record 18: base file with $ATTRIBUTE_LIST pointing to extension Record 19
    //              (Record 18 has no $FILE_NAME or $DATA of its own!)
    // - Record 19: extension record (base_record_id = 18) carrying $FILE_NAME ("report.pdf" in dir 16)
    //              AND a second hardlink ("report_copy.pdf" in dir 17) AND $DATA (size 12345, alloc 16384)
    let mut mft = vec![0u8; 24 * MFT_RECORD_SIZE];

    // Record 5: root dir
    let (mut r5, mut p5) = new_mft_record(true, 0);
    let fn5 = build_file_name_val(5, ".", 3, 0);
    append_resident_attr(&mut r5, &mut p5, 0x30, &fn5);
    finish_record(&mut r5, p5, 1);
    mft[5 * MFT_RECORD_SIZE..6 * MFT_RECORD_SIZE].copy_from_slice(&r5);

    // Record 16: "docs"
    let (mut r16, mut p16) = new_mft_record(true, 0);
    let fn16 = build_file_name_val(5, "docs", 1, 0);
    append_resident_attr(&mut r16, &mut p16, 0x30, &fn16);
    finish_record(&mut r16, p16, 2);
    mft[16 * MFT_RECORD_SIZE..17 * MFT_RECORD_SIZE].copy_from_slice(&r16);

    // Record 17: "backup"
    let (mut r17, mut p17) = new_mft_record(true, 0);
    let fn17 = build_file_name_val(5, "backup", 1, 0);
    append_resident_attr(&mut r17, &mut p17, 0x30, &fn17);
    finish_record(&mut r17, p17, 3);
    mft[17 * MFT_RECORD_SIZE..18 * MFT_RECORD_SIZE].copy_from_slice(&r17);

    // Record 18: base record with resident $ATTRIBUTE_LIST referencing extension record 19
    let (mut r18, mut p18) = new_mft_record(false, 0);
    let mut attr_list = Vec::new();
    attr_list.extend_from_slice(&build_attr_list_entry(0x30, 0, 19));
    attr_list.extend_from_slice(&build_attr_list_entry(0x80, 0, 19));
    append_resident_attr(&mut r18, &mut p18, 0x20, &attr_list);
    finish_record(&mut r18, p18, 4);
    mft[18 * MFT_RECORD_SIZE..19 * MFT_RECORD_SIZE].copy_from_slice(&r18);

    // Verify attribute list parser directly too
    let parsed_list = parse_attribute_list_entries(&attr_list);
    assert_eq!(parsed_list.len(), 2);
    assert_eq!(parsed_list[0].attr_type, 0x30);
    assert_eq!(parsed_list[0].record_id, 19);
    assert_eq!(parsed_list[1].attr_type, 0x80);
    assert_eq!(parsed_list[1].record_id, 19);

    // Record 19: extension record for base 18 carrying two hardlink names + non-resident $DATA
    let (mut r19, mut p19) = new_mft_record(false, 18);
    let primary_name_attr = build_file_name_val(16, "report.pdf", 1, 12345);
    let hardlink_name_attr = build_file_name_val(17, "report_copy.pdf", 1, 12345);
    append_resident_attr(&mut r19, &mut p19, 0x30, &primary_name_attr);
    append_resident_attr(&mut r19, &mut p19, 0x30, &hardlink_name_attr);
    append_non_resident_data(&mut r19, &mut p19, 16384, 12345, &[0x11, 0x04, 0x20, 0x00]);
    finish_record(&mut r19, p19, 5);
    mft[19 * MFT_RECORD_SIZE..20 * MFT_RECORD_SIZE].copy_from_slice(&r19);

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("datatree_mft_ext_{}_{nonce}", std::process::id()));
    assert!(std::fs::create_dir_all(&dir).is_ok());
    let path = dir.join("$MFT");
    assert!(std::fs::write(&path, &mft).is_ok());

    let shared = Arc::new(SharedState::new());
    let (tx, rx) = crossbeam::channel::unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    let res = try_scan_mft(&path, &cancel, &tx, &shared.scan_stats);
    drop(tx);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(res.is_ok(), "virtual MFT scan failed: {res:?}");

    let mut coord = Coordinator::new(rx, shared.clone());
    coord.run_coordinator_loop("virtual");

    let snap = shared.current_snapshot.load();
    let names: Vec<&str> = snap
        .nodes
        .iter()
        .filter_map(|n| snap.string_pool.get(n.name_id))
        .collect();
    assert!(names.contains(&"docs"), "missing docs: {names:?}");
    assert!(names.contains(&"backup"), "missing backup: {names:?}");
    assert!(
        names.contains(&"report.pdf"),
        "missing primary extension name: {names:?}"
    );
    assert!(
        names.contains(&"report_copy.pdf"),
        "missing hardlink extension name: {names:?}"
    );
    let report_node = snap
        .nodes
        .iter()
        .find(|n| snap.string_pool.get(n.name_id) == Some("report.pdf"));
    assert!(report_node.is_some());
    if let Some(rn) = report_node {
        assert_eq!(rn.size, 12345);
        assert_eq!(rn.allocated, 16384);
    }
}

#[test]
fn test_deterministic_fuzz_corpus_never_panics() {
    // Xorshift64* deterministic corpus across 1,000 mutated buffers covering all pure MFT parsers.
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next_u64 = || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };

    for case in 0..1000usize {
        let len = (next_u64() as usize) % 2048;
        let mut buf = vec![0u8; len];
        for chunk in buf.chunks_mut(8) {
            let v = next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
        // Inject valid magic headers on half the cases to exercise deep parser paths.
        if case % 2 == 0 && buf.len() >= 24 {
            buf[0..4].copy_from_slice(b"FILE");
        }
        if case % 5 == 0 && buf.len() >= 512 {
            buf[3..11].copy_from_slice(b"NTFS    ");
            buf[510] = 0x55;
            buf[511] = 0xAA;
        }

        let _ = parse_boot_sector(&buf);
        let _ = decode_data_runs(&buf);
        let _ = parse_mft0_data_runs(&buf);
        let _ = parse_attribute_list_entries(&buf);
        fuzz_parse_record(&buf);
    }
}
