//! Pure, panic-free NTFS boot sector parser and validator.

/// Validated geometry extracted from an NTFS Volume Boot Record (VBR).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NtfsBootSector {
    pub sector_size: u64,
    pub sectors_per_cluster: u64,
    pub cluster_size: u64,
    pub mft_lcn: u64,
    pub mft_start_offset: u64,
}

/// Maximum cluster size accepted by NTFS (2 MiB).
const MAX_CLUSTER_SIZE: u64 = 2 * 1024 * 1024;

/// Parses and strictly validates an NTFS boot sector slice (`>= 512` bytes).
///
/// Rejects invalid OEM signatures, missing `0x55 0xAA` boot markers, zero or
/// non-power-of-two sector sizes, out-of-range cluster sizes, and overflowing
/// MFT byte offsets.
pub fn parse_boot_sector(boot_sector: &[u8]) -> Result<NtfsBootSector, &'static str> {
    if boot_sector.len() < 512 {
        return Err("Boot sector buffer is shorter than 512 bytes");
    }
    if &boot_sector[3..11] != b"NTFS    " || boot_sector[510] != 0x55 || boot_sector[511] != 0xAA {
        return Err("Volume boot sector is not a valid NTFS partition");
    }

    let sector_size = u64::from(u16::from_le_bytes([boot_sector[0x0B], boot_sector[0x0C]]));
    if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
        return Err("NTFS sector size is invalid");
    }

    let raw_spc = boot_sector[0x0D];
    let sectors_per_cluster = if raw_spc == 0 {
        return Err("NTFS sectors_per_cluster is zero");
    } else if raw_spc <= 128 {
        u64::from(raw_spc)
    } else {
        // NTFS encodes >128 sectors/cluster as negative signed power-of-two exponent
        // (e.g., 0xF4 = -12 -> 2^12 = 4096). Shift capped to avoid overflow.
        let shift = u32::from(raw_spc.wrapping_neg());
        if shift >= 24 {
            return Err("NTFS sectors_per_cluster exponent is out of range");
        }
        1u64 << shift
    };

    let cluster_size = sector_size
        .checked_mul(sectors_per_cluster)
        .ok_or("Cluster size calculation overflowed")?;
    if !(512..=MAX_CLUSTER_SIZE).contains(&cluster_size) || !cluster_size.is_power_of_two() {
        return Err("NTFS cluster size is out of valid range");
    }

    let mft_lcn = u64::from_le_bytes([
        boot_sector[0x30],
        boot_sector[0x31],
        boot_sector[0x32],
        boot_sector[0x33],
        boot_sector[0x34],
        boot_sector[0x35],
        boot_sector[0x36],
        boot_sector[0x37],
    ]);

    let mft_start_offset = mft_lcn
        .checked_mul(cluster_size)
        .ok_or("MFT start offset calculation overflowed")?;

    Ok(NtfsBootSector {
        sector_size,
        sectors_per_cluster,
        cluster_size,
        mft_lcn,
        mft_start_offset,
    })
}
