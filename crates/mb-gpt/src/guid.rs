use core::fmt;
use core::str::FromStr;

/// A GUID in its on-disk (mixed-endian) byte layout.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct Guid(pub [u8; 16]);

impl Guid {
    pub const ZERO: Guid = Guid([0; 16]);
    pub const EFI_SYSTEM: Guid = Guid::from_fields(
        0xC12A7328,
        0xF81F,
        0x11D2,
        [0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B],
    );
    pub const BASIC_DATA: Guid = Guid::from_fields(
        0xEBD0A0A2,
        0xB9E5,
        0x4433,
        [0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7],
    );
    /// Linux file system data.
    pub const LINUX_FS: Guid = Guid::from_fields(
        0x0FC63DAF,
        0x8483,
        0x4772,
        [0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4],
    );

    /// multiboot's ESP while a Windows Setup runs: a type no OS takes for an
    /// EFI system partition (Setup finds two ESPs "ambiguous" once it has
    /// made its own). Restored to [`Guid::EFI_SYSTEM`] at the next start.
    pub const ESP_PARKED: Guid = Guid::from_fields(
        0x6D756C74,
        0x6962,
        0x4F6F,
        [0x80, 0x74, 0x65, 0x73, 0x70, 0x6B, 0x65, 0x64],
    );

    pub const fn from_fields(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
        let a = d1.to_le_bytes();
        let b = d2.to_le_bytes();
        let c = d3.to_le_bytes();
        Guid([
            a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4],
            d4[5], d4[6], d4[7],
        ])
    }

    /// Builds a version-4-shaped GUID from arbitrary bytes (e.g. random or hashed).
    pub fn from_random(mut bytes: [u8; 16]) -> Self {
        bytes[7] = (bytes[7] & 0x0F) | 0x40;
        bytes[8] = (bytes[8] & 0x3F) | 0x80;
        Guid(bytes)
    }

    /// The unique GUID of a partition window for the boot with `nonce`
    /// (`tag` tells windows of one boot apart: `b"mbwindow"` for the image,
    /// `b"mbwpers\0"` for its persistence file).
    pub fn window(nonce: u64, tag: &[u8; 8]) -> Self {
        let mut g = [0u8; 16];
        g[..8].copy_from_slice(&nonce.to_le_bytes());
        g[8..].copy_from_slice(tag);
        Self::from_random(g)
    }

    pub fn is_zero(&self) -> bool {
        self.0 == [0; 16]
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        write!(
            f,
            "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u16::from_le_bytes([b[4], b[5]]),
            u16::from_le_bytes([b[6], b[7]]),
            b[8],
            b[9],
            b[10],
            b[11],
            b[12],
            b[13],
            b[14],
            b[15]
        )
    }
}

impl fmt::Debug for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for Guid {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        let parts: [&str; 5] = {
            let mut it = s.split('-');
            let p = [it.next(), it.next(), it.next(), it.next(), it.next()];
            if it.next().is_some() {
                return Err(());
            }
            match p {
                [Some(a), Some(b), Some(c), Some(d), Some(e)] => [a, b, c, d, e],
                _ => return Err(()),
            }
        };
        let lens = [8, 4, 4, 4, 12];
        if parts.iter().zip(lens).any(|(p, l)| p.len() != l) {
            return Err(());
        }
        let d1 = u32::from_str_radix(parts[0], 16).map_err(|_| ())?;
        let d2 = u16::from_str_radix(parts[1], 16).map_err(|_| ())?;
        let d3 = u16::from_str_radix(parts[2], 16).map_err(|_| ())?;
        let mut d4 = [0u8; 8];
        let tail = [parts[3], parts[4]].concat_bytes();
        for (i, chunk) in tail.chunks(2).enumerate() {
            let s = core::str::from_utf8(chunk).map_err(|_| ())?;
            d4[i] = u8::from_str_radix(s, 16).map_err(|_| ())?;
        }
        Ok(Guid::from_fields(d1, d2, d3, d4))
    }
}

trait ConcatBytes {
    fn concat_bytes(&self) -> [u8; 16];
}
impl ConcatBytes for [&str; 2] {
    fn concat_bytes(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[..4].copy_from_slice(self[0].as_bytes());
        out[4..].copy_from_slice(self[1].as_bytes());
        out
    }
}
