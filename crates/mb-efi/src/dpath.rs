//! Raw device path construction and inspection.
use alloc::vec::Vec;

use uefi::proto::device_path::DevicePath;
use uefi_raw::protocol::device_path::DevicePathProtocol;

pub const END: [u8; 4] = [0x7F, 0xFF, 4, 0];

/// Our vendor GUID for virtual devices: 6d756c74-6962-6f6f-7400-766972746364.
pub const VENDOR_GUID: [u8; 16] = [
    0x74, 0x6c, 0x75, 0x6d, 0x62, 0x69, 0x6f, 0x6f, 0x74, 0x00, 0x76, 0x69, 0x72, 0x74, 0x63, 0x64,
];

fn node(t: u8, sub: u8, data: &[u8]) -> Vec<u8> {
    let len = (4 + data.len()) as u16;
    let mut v = Vec::with_capacity(len as usize);
    v.extend_from_slice(&[t, sub]);
    v.extend_from_slice(&len.to_le_bytes());
    v.extend_from_slice(data);
    v
}

/// `VenHw(VENDOR_GUID, id)` + end.
pub fn vendor_hw(id: u32) -> Vec<u8> {
    let mut d = Vec::from(VENDOR_GUID);
    d.extend_from_slice(&id.to_le_bytes());
    let mut v = node(1, 4, &d);
    v.extend_from_slice(&END);
    v
}

/// `parent` (with end) + `CDROM(entry, start, size)` + end.
pub fn cdrom(parent: &[u8], entry: u32, start: u64, size: u64) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(&entry.to_le_bytes());
    d.extend_from_slice(&start.to_le_bytes());
    d.extend_from_slice(&size.to_le_bytes());
    append(parent, &node(4, 2, &d))
}

/// `parent` (with end) + `\path` file node + end.
pub fn file(parent: &[u8], path: &str) -> Vec<u8> {
    let mut d: Vec<u8> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
    d.extend_from_slice(&[0, 0]);
    append(parent, &node(4, 4, &d))
}

fn append(parent: &[u8], n: &[u8]) -> Vec<u8> {
    let mut v = Vec::from(&parent[..parent.len() - 4]);
    v.extend_from_slice(n);
    v.extend_from_slice(&END);
    v
}

/// Raw bytes of a device path, end node included.
pub fn bytes(dp: &DevicePath) -> Vec<u8> {
    let start = core::ptr::from_ref(dp).cast::<u8>();
    let mut off = 0usize;
    loop {
        // SAFETY: a firmware device path is a well-formed node list ending
        // with an end-entire node; we only read node headers within it.
        let (t, s, len) = unsafe {
            let p = start.add(off);
            (
                *p,
                *p.add(1),
                u16::from_le_bytes([*p.add(2), *p.add(3)]) as usize,
            )
        };
        off += len.max(4);
        if t == 0x7F && s == 0xFF {
            break;
        }
    }
    // SAFETY: `off` bytes were just walked.
    Vec::from(unsafe { core::slice::from_raw_parts(start, off) })
}

/// Whether `dp` (with end) starts with all nodes of `prefix` (with end).
pub fn starts_with(dp: &[u8], prefix: &[u8]) -> bool {
    let p = &prefix[..prefix.len() - 4];
    dp.len() >= p.len() && &dp[..p.len()] == p
}

/// Borrows raw bytes as a `DevicePath`.
pub fn as_dp(b: &[u8]) -> &DevicePath {
    // SAFETY: callers pass well-formed paths built by this module or copied
    // from the firmware; the borrow keeps the bytes alive.
    unsafe { DevicePath::from_ffi_ptr(b.as_ptr().cast::<DevicePathProtocol>().cast()) }
}

/// Strips the last node (e.g. the partition) from a device path.
pub fn parent(b: &[u8]) -> Vec<u8> {
    let mut off = 0usize;
    let mut last = 0usize;
    while off + 4 <= b.len() {
        let (t, s, len) = (
            b[off],
            b[off + 1],
            u16::from_le_bytes([b[off + 2], b[off + 3]]) as usize,
        );
        if t == 0x7F && s == 0xFF {
            break;
        }
        last = off;
        off += len.max(4);
    }
    let mut v = Vec::from(&b[..last]);
    v.extend_from_slice(&END);
    v
}

/// `(type, subtype, data)` of each node before the end node.
pub fn nodes(b: &[u8]) -> Vec<(u8, u8, &[u8])> {
    let mut v = Vec::new();
    let mut off = 0usize;
    while off + 4 <= b.len() {
        let (t, s, len) = (
            b[off],
            b[off + 1],
            u16::from_le_bytes([b[off + 2], b[off + 3]]) as usize,
        );
        if (t == 0x7F && s == 0xFF) || len < 4 || off + len > b.len() {
            break;
        }
        v.push((t, s, &b[off + 4..off + len]));
        off += len;
    }
    v
}

/// Whether a device path is one of our virtual devices (`VenHw(VENDOR_GUID…)`).
pub fn is_ours(b: &[u8]) -> bool {
    nodes(b)
        .first()
        .is_some_and(|&(t, s, d)| t == 1 && s == 4 && d.starts_with(&VENDOR_GUID))
}

/// Whether a device path goes through USB (`USB`, `UsbWwid`, `UsbClass` nodes).
pub fn is_usb(b: &[u8]) -> bool {
    nodes(b)
        .iter()
        .any(|&(t, s, _)| t == 3 && matches!(s, 5 | 15 | 16))
}
