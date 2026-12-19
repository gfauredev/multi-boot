//! Up-case table generation, (de)compression and checksum.
use alloc::vec;
use alloc::vec::Vec;

/// Full 65536-entry mapping derived from Unicode simple uppercase mappings
/// (multi-character or non-BMP mappings map to themselves).
pub fn generate() -> Vec<u16> {
    (0u32..=0xFFFF)
        .map(|c| {
            char::from_u32(c)
                .and_then(|ch| {
                    let mut up = ch.to_uppercase();
                    match (up.next(), up.next()) {
                        (Some(u), None) if (u as u32) <= 0xFFFF => Some(u as u16),
                        _ => None,
                    }
                })
                .unwrap_or(c as u16)
        })
        .collect()
}

/// Compresses a mapping: identity runs are stored as `0xFFFF, run_length`.
pub fn compress(map: &[u16]) -> Vec<u8> {
    let mut out: Vec<u16> = Vec::new();
    let mut i = 0usize;
    while i < map.len() {
        if map[i] as usize == i {
            let mut j = i;
            while j < map.len() && map[j] as usize == j && j - i < 0xFFFF {
                j += 1;
            }
            out.push(0xFFFF);
            out.push((j - i) as u16);
            i = j;
        } else {
            out.push(map[i]);
            i += 1;
        }
    }
    out.iter().flat_map(|u| u.to_le_bytes()).collect()
}

/// Decodes a (possibly compressed) table into a full 65536-entry mapping.
pub fn decompress(bytes: &[u8]) -> Vec<u16> {
    let mut map: Vec<u16> = (0..=0xFFFFu32).map(|c| c as u16).collect();
    let words: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let mut idx = 0usize;
    let mut k = 0usize;
    while k < words.len() && idx < map.len() {
        if words[k] == 0xFFFF && k + 1 < words.len() {
            idx += words[k + 1] as usize;
            k += 2;
        } else {
            map[idx] = words[k];
            idx += 1;
            k += 1;
        }
    }
    map
}

pub fn checksum(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(0u32, |c, &b| c.rotate_right(1).wrapping_add(u32::from(b)))
}

/// An empty mapping placeholder (identity), used before the table is loaded.
pub fn identity() -> Vec<u16> {
    let mut v = vec![0u16; 0x10000];
    for (i, x) in v.iter_mut().enumerate() {
        *x = i as u16;
    }
    v
}
