//! Pure, panic-free NTFS Update Sequence Array (USA) sector fixup.

/// Applies the NTFS Sector Update Sequence Array (USA) fixup in-place to
/// restore the original last two bytes of each 512-byte sector.
///
/// Uses checked arithmetic throughout so arbitrary or fuzz-mutated inputs
/// never panic or index out of bounds.
#[inline]
pub fn apply_fixup(buffer: &mut [u8]) -> bool {
    if buffer.len() < 24 {
        return false;
    }
    if &buffer[0..4] != b"FILE" && &buffer[0..4] != b"INDX" {
        return false;
    }
    let update_seq_offset = usize::from(u16::from_le_bytes([buffer[4], buffer[5]]));
    let update_seq_count = usize::from(u16::from_le_bytes([buffer[6], buffer[7]]));

    if update_seq_count == 0 {
        return false;
    }
    let Some(array_bytes) = update_seq_count.checked_mul(2) else {
        return false;
    };
    let Some(array_end) = update_seq_offset.checked_add(array_bytes) else {
        return false;
    };
    if array_end > buffer.len() {
        return false;
    }

    let usn = [buffer[update_seq_offset], buffer[update_seq_offset + 1]];
    let mut array_pos = update_seq_offset + 2;
    let mut sector_pos = 512usize - 2;

    for _ in 1..update_seq_count {
        let Some(sector_end) = sector_pos.checked_add(2) else {
            return false;
        };
        let Some(next_array) = array_pos.checked_add(2) else {
            return false;
        };
        if sector_end > buffer.len() || next_array > buffer.len() {
            return false;
        }
        if [buffer[sector_pos], buffer[sector_pos + 1]] != usn {
            return false;
        }
        buffer[sector_pos] = buffer[array_pos];
        buffer[sector_pos + 1] = buffer[array_pos + 1];
        array_pos = next_array;
        let Some(next_sector) = sector_pos.checked_add(512) else {
            return false;
        };
        sector_pos = next_sector;
    }
    true
}
