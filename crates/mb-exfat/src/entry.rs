//! Directory entries and entry sets.
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

pub const ENTRY: usize = 32;

pub const T_END: u8 = 0x00;
pub const T_BITMAP: u8 = 0x81;
pub const T_UPCASE: u8 = 0x82;
pub const T_LABEL: u8 = 0x83;
pub const T_FILE: u8 = 0x85;
pub const T_STREAM: u8 = 0xC0;
pub const T_NAME: u8 = 0xC1;
pub const IN_USE: u8 = 0x80;

pub const ATTR_READ_ONLY: u16 = 0x01;
pub const ATTR_HIDDEN: u16 = 0x02;
pub const ATTR_SYSTEM: u16 = 0x04;
pub const ATTR_DIRECTORY: u16 = 0x10;
pub const ATTR_ARCHIVE: u16 = 0x20;

pub const FLAG_ALLOC_POSSIBLE: u8 = 0x01;
pub const FLAG_NO_FAT_CHAIN: u8 = 0x02;

pub const NAME_CHARS_PER_ENTRY: usize = 15;
pub const MAX_NAME: usize = 255;

pub fn set_checksum(set: &[u8]) -> u16 {
    set.iter().enumerate().fold(0u16, |c, (i, &b)| {
        if i == 2 || i == 3 {
            c
        } else {
            c.rotate_right(1).wrapping_add(u16::from(b))
        }
    })
}

pub fn name_hash(upcased: &[u16]) -> u16 {
    upcased
        .iter()
        .flat_map(|u| u.to_le_bytes())
        .fold(0u16, |c, b| c.rotate_right(1).wrapping_add(u16::from(b)))
}

/// Fields of a file/directory entry set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetInfo {
    pub name: String,
    pub attributes: u16,
    pub first_cluster: u32,
    pub data_length: u64,
    pub valid_data_length: u64,
    pub no_fat_chain: bool,
    pub timestamp: u32,
}

/// Builds the raw bytes of an entry set (file + stream + names), checksummed.
pub fn build_set(info: &SetInfo, upcase: &[u16]) -> Vec<u8> {
    let name: Vec<u16> = info.name.encode_utf16().collect();
    let up: Vec<u16> = name.iter().map(|&c| upcase[c as usize]).collect();
    let name_entries = name.len().div_ceil(NAME_CHARS_PER_ENTRY);
    let secondary = 1 + name_entries;
    let mut set = vec![0u8; (1 + secondary) * ENTRY];
    {
        let f = &mut set[0..ENTRY];
        f[0] = T_FILE;
        f[1] = secondary as u8;
        f[4..6].copy_from_slice(&info.attributes.to_le_bytes());
        for o in [8, 12, 16] {
            f[o..o + 4].copy_from_slice(&info.timestamp.to_le_bytes());
        }
    }
    {
        let s = &mut set[ENTRY..2 * ENTRY];
        s[0] = T_STREAM;
        s[1] = FLAG_ALLOC_POSSIBLE
            | if info.no_fat_chain {
                FLAG_NO_FAT_CHAIN
            } else {
                0
            };
        s[3] = name.len() as u8;
        s[4..6].copy_from_slice(&name_hash(&up).to_le_bytes());
        s[8..16].copy_from_slice(&info.valid_data_length.to_le_bytes());
        s[20..24].copy_from_slice(&info.first_cluster.to_le_bytes());
        s[24..32].copy_from_slice(&info.data_length.to_le_bytes());
    }
    for (k, chunk) in name.chunks(NAME_CHARS_PER_ENTRY).enumerate() {
        let e = &mut set[(2 + k) * ENTRY..(3 + k) * ENTRY];
        e[0] = T_NAME;
        for (j, u) in chunk.iter().enumerate() {
            e[2 + 2 * j..4 + 2 * j].copy_from_slice(&u.to_le_bytes());
        }
    }
    let ck = set_checksum(&set);
    set[2..4].copy_from_slice(&ck.to_le_bytes());
    set
}

/// Parses an entry set starting at a file entry. Returns `None` if malformed.
pub fn parse_set(set: &[u8]) -> Option<SetInfo> {
    if set.len() < 3 * ENTRY || set[0] != T_FILE {
        return None;
    }
    let secondary = set[1] as usize;
    if set.len() != (1 + secondary) * ENTRY || set[ENTRY] != T_STREAM {
        return None;
    }
    let stored = u16::from_le_bytes([set[2], set[3]]);
    if set_checksum(set) != stored {
        return None;
    }
    let s = &set[ENTRY..2 * ENTRY];
    let name_len = s[3] as usize;
    let mut name = Vec::with_capacity(name_len);
    for k in 0..secondary - 1 {
        let e = &set[(2 + k) * ENTRY..(3 + k) * ENTRY];
        if e[0] != T_NAME {
            break;
        }
        for j in 0..NAME_CHARS_PER_ENTRY {
            if name.len() < name_len {
                name.push(u16::from_le_bytes([e[2 + 2 * j], e[3 + 2 * j]]));
            }
        }
    }
    if name.len() != name_len {
        return None;
    }
    Some(SetInfo {
        name: String::from_utf16_lossy(&name),
        attributes: u16::from_le_bytes([set[4], set[5]]),
        first_cluster: u32::from_le_bytes(s[20..24].try_into().ok()?),
        data_length: u64::from_le_bytes(s[24..32].try_into().ok()?),
        valid_data_length: u64::from_le_bytes(s[8..16].try_into().ok()?),
        no_fat_chain: s[1] & FLAG_NO_FAT_CHAIN != 0,
        timestamp: u32::from_le_bytes(set[8..12].try_into().ok()?),
    })
}

/// Packs a date/time into the exFAT timestamp format (local time, 2 s resolution).
pub fn timestamp(year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> u32 {
    let y = u32::from(year.saturating_sub(1980).min(127));
    (y << 25)
        | (u32::from(month) << 21)
        | (u32::from(day) << 16)
        | (u32::from(hour) << 11)
        | (u32::from(minute) << 5)
        | u32::from(second / 2)
}

/// Converts seconds since the Unix epoch (UTC) to an exFAT timestamp.
pub fn timestamp_from_unix(secs: u64) -> u32 {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let y = (yoe + era * 400 + i64::from(m <= 2)) as u16;
    timestamp(
        y,
        m,
        d,
        (rem / 3600) as u8,
        (rem / 60 % 60) as u8,
        (rem % 60) as u8,
    )
}
