//! Pure, panic-free NTFS data-run and `$ATTRIBUTE_LIST` decoders.

/// Maximum number of data runs accepted from a single attribute to guard
/// against OOM on corrupted or fuzz-mutated MFT records.
const MAX_DATA_RUNS: usize = 1_000_000;

/// One contiguous extent (or sparse gap when `lcn == None`) in an NTFS non-resident attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataRun {
    pub length_clusters: u64,
    pub lcn: Option<i64>,
}

/// One entry decoded from a resident `$ATTRIBUTE_LIST` (`0x20`) attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttributeListEntry {
    pub attr_type: u32,
    pub start_vcn: u64,
    pub record_id: u64,
    pub name_len: u8,
}

/// Decodes NTFS non-resident data runs mapping sequential cluster layouts.
#[must_use]
pub fn decode_data_runs(mut data_runs_bytes: &[u8]) -> Vec<DataRun> {
    let mut runs = Vec::new();
    let mut previous_lcn = 0i64;

    while !data_runs_bytes.is_empty() && runs.len() < MAX_DATA_RUNS {
        let header = data_runs_bytes[0];
        if header == 0 {
            break;
        }
        data_runs_bytes = &data_runs_bytes[1..];

        let len_bytes_count = usize::from(header & 0x0F);
        let offset_bytes_count = usize::from((header & 0xF0) >> 4);

        if len_bytes_count > 8 || offset_bytes_count > 8 {
            break;
        }
        if len_bytes_count == 0 && offset_bytes_count == 0 {
            break;
        }

        let Some(total_bytes) = len_bytes_count.checked_add(offset_bytes_count) else {
            break;
        };
        if data_runs_bytes.len() < total_bytes {
            break;
        }

        let mut len_buf = [0u8; 8];
        if let Some(slice) = data_runs_bytes.get(..len_bytes_count) {
            len_buf[..len_bytes_count].copy_from_slice(slice);
        } else {
            break;
        }
        let length_clusters = u64::from_le_bytes(len_buf);
        data_runs_bytes = &data_runs_bytes[len_bytes_count..];

        let lcn = if offset_bytes_count > 0 {
            let mut off_buf = [0u8; 8];
            if let Some(slice) = data_runs_bytes.get(..offset_bytes_count) {
                off_buf[..offset_bytes_count].copy_from_slice(slice);
            } else {
                break;
            }
            let mut offset = i64::from_le_bytes(off_buf);
            let unused_bits = (8 - offset_bytes_count) * 8;
            offset = (offset << unused_bits) >> unused_bits;
            data_runs_bytes = &data_runs_bytes[offset_bytes_count..];

            let current_lcn = previous_lcn.wrapping_add(offset);
            previous_lcn = current_lcn;
            Some(current_lcn)
        } else {
            None
        };

        runs.push(DataRun {
            length_clusters,
            lcn,
        });
    }
    runs
}

/// Extracts the non-resident `$DATA` runs and logical length from `$MFT` Record 0.
#[must_use]
pub fn parse_mft0_data_runs(record_data: &[u8]) -> (Vec<DataRun>, u64) {
    if record_data.len() < 24 {
        return (Vec::new(), 0);
    }
    let mut offset = usize::from(u16::from_le_bytes([record_data[20], record_data[21]]));
    while offset
        .checked_add(8)
        .is_some_and(|end| end <= record_data.len())
    {
        let ty = u32::from_le_bytes([
            record_data[offset],
            record_data[offset + 1],
            record_data[offset + 2],
            record_data[offset + 3],
        ]);
        if ty == 0xFFFF_FFFF {
            break;
        }
        let length = u32::from_le_bytes([
            record_data[offset + 4],
            record_data[offset + 5],
            record_data[offset + 6],
            record_data[offset + 7],
        ]) as usize;

        let Some(end) = offset.checked_add(length) else {
            break;
        };
        if length < 16 || end > record_data.len() {
            break;
        }

        let is_non_resident = record_data[offset + 8] != 0;
        if ty == 0x80 && is_non_resident && length >= 56 {
            let payload = &record_data[offset..end];
            let data_runs_offset = usize::from(u16::from_le_bytes([payload[32], payload[33]]));
            if data_runs_offset < payload.len() {
                let value_length = u64::from_le_bytes([
                    payload[48],
                    payload[49],
                    payload[50],
                    payload[51],
                    payload[52],
                    payload[53],
                    payload[54],
                    payload[55],
                ]);
                let runs = decode_data_runs(&payload[data_runs_offset..]);
                return (runs, value_length);
            }
        }
        offset = end;
    }
    (Vec::new(), 0)
}

/// Parses a resident `$ATTRIBUTE_LIST` (`0x20`) attribute value slice into structured entries.
///
/// Each NTFS `ATTRIBUTE_LIST_ENTRY` is at least 26 bytes:
/// - `0..4`: `attr_type` (`u32`)
/// - `4..6`: `record_length` (`u16`, must be `>= 26`)
/// - `6`: `name_len` (`u8`, in UTF-16 code units)
/// - `7`: `name_offset` (`u8`)
/// - `8..16`: `start_vcn` (`u64`)
/// - `16..24`: `base_file_reference` (`u64`, low 48 bits = MFT record index)
/// - `24..26`: `attribute_id` (`u16`)
#[must_use]
pub fn parse_attribute_list_entries(val: &[u8]) -> Vec<AttributeListEntry> {
    let mut entries = Vec::new();
    let mut pos = 0usize;

    while pos.checked_add(26).is_some_and(|end| end <= val.len()) {
        let attr_type = u32::from_le_bytes([val[pos], val[pos + 1], val[pos + 2], val[pos + 3]]);
        let rec_len = usize::from(u16::from_le_bytes([val[pos + 4], val[pos + 5]]));
        let Some(next_pos) = pos.checked_add(rec_len) else {
            break;
        };
        if rec_len < 26 || next_pos > val.len() {
            break;
        }
        let name_len = val[pos + 6];
        let start_vcn = u64::from_le_bytes([
            val[pos + 8],
            val[pos + 9],
            val[pos + 10],
            val[pos + 11],
            val[pos + 12],
            val[pos + 13],
            val[pos + 14],
            val[pos + 15],
        ]);
        let record_id = u64::from_le_bytes([
            val[pos + 16],
            val[pos + 17],
            val[pos + 18],
            val[pos + 19],
            val[pos + 20],
            val[pos + 21],
            val[pos + 22],
            val[pos + 23],
        ]) & 0x0000_FFFF_FFFF_FFFF;

        entries.push(AttributeListEntry {
            attr_type,
            start_vcn,
            record_id,
            name_len,
        });
        pos = next_pos;
    }

    entries
}
