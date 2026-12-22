//! Persistent boot log ("journal").
//!
//! The boot menu cannot rely on any file system driver to keep a log, and it
//! must never risk the data partition's metadata. So the log lives in a file
//! that the host tool (or the menu itself, once) preallocates contiguously on
//! the exFAT data partition, `/multiboot/log.txt`, and the menu only ever
//! overwrites that file's own data blocks.
//!
//! Layout of the file (`size` bytes, valid data length = size):
//! - bytes `[0, 512)`: a one-line ASCII header with fixed-width numbers,
//!   `multiboot log v1; next=…; wraps=…; sessions=…`, padded with NULs;
//! - bytes `[512, size)`: a ring of UTF-8 text. `next` is where the next
//!   byte goes; once the end is reached writing continues at 512 and `wraps`
//!   counts how often that happened.
//!
//! The file stays readable with any text viewer (NULs aside);
//! [`ordered_text`] puts the ring back in chronological order.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use mb_blockdev::{ReadAt, Result};

/// Directory and name of the log file on the data partition.
pub const DIR: &str = "/multiboot";
pub const NAME: &str = "log.txt";
pub const PATH: &str = "/multiboot/log.txt";
/// Default size of the log file.
pub const DEFAULT_SIZE: u64 = 4 << 20;
/// Size of the header area.
pub const HEADER: u64 = 512;
const MAGIC: &str = "multiboot log v1; ";
/// First line of every session.
pub const SESSION_MARK: &str = "=== multiboot session ";

/// Parsed header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub next: u64,
    pub wraps: u64,
    pub sessions: u64,
}

impl Header {
    pub const EMPTY: Header = Header {
        next: HEADER,
        wraps: 0,
        sessions: 0,
    };

    /// Parses a header; `None` if it is not a (valid) journal header for a
    /// file of `size` bytes.
    pub fn parse(b: &[u8], size: u64) -> Option<Header> {
        let line = b.get(..b.iter().position(|&c| c == b'\n')?)?;
        let line = core::str::from_utf8(line).ok()?;
        let rest = line.strip_prefix(MAGIC)?;
        let mut h = Header::EMPTY;
        for field in rest.split("; ") {
            let (k, v) = field.split_once('=')?;
            let v: u64 = v.trim().parse().ok()?;
            match k {
                "next" => h.next = v,
                "wraps" => h.wraps = v,
                "sessions" => h.sessions = v,
                _ => {}
            }
        }
        (h.next >= HEADER && h.next < size).then_some(h)
    }

    /// The 512-byte header block.
    pub fn render(&self) -> [u8; HEADER as usize] {
        let mut s = String::new();
        let _ = write!(
            s,
            "{MAGIC}next={:016}; wraps={:08}; sessions={:08}\n\
             Ring buffer written by the multiboot boot menu; \
             read it in order with `multiboot logs`.\n",
            self.next, self.wraps, self.sessions
        );
        let mut out = [0u8; HEADER as usize];
        out[..s.len()].copy_from_slice(s.as_bytes());
        out
    }
}

/// Content of a freshly created log file of `size` bytes.
pub fn initial(size: u64) -> Vec<u8> {
    let mut v = alloc::vec![0u8; size as usize];
    v[..HEADER as usize].copy_from_slice(&Header::EMPTY.render());
    v
}

/// Writer over the log file's bytes (`dev` addresses the file: offset 0 is
/// its first byte).
#[derive(Debug)]
pub struct Journal<D> {
    dev: D,
    size: u64,
    header: Header,
}

impl<D: ReadAt> Journal<D> {
    /// Opens the log; an invalid header (new or damaged file) is reset.
    pub fn open(mut dev: D, size: u64) -> Result<Self> {
        if size <= HEADER + 64 {
            return Err(mb_blockdev::Error::Other("log file too small"));
        }
        let mut b = [0u8; HEADER as usize];
        dev.read_at(0, &mut b)?;
        let header = match Header::parse(&b, size) {
            Some(h) => h,
            None => {
                dev.write_at(0, &Header::EMPTY.render())?;
                Header::EMPTY
            }
        };
        Ok(Journal { dev, size, header })
    }

    pub fn header(&self) -> Header {
        self.header
    }

    /// Starts a new session: returns its number (1-based); the caller then
    /// appends a line starting with [`SESSION_MARK`].
    pub fn begin_session(&mut self) -> u64 {
        // Saturating: the count comes from the file, and an overflow would
        // stop the boot menu at every start.
        self.header.sessions = self.header.sessions.saturating_add(1);
        self.header.sessions
    }

    /// Appends text and updates the header.
    pub fn append(&mut self, mut data: &[u8]) -> Result<()> {
        let cap = self.size - HEADER;
        if data.len() as u64 > cap {
            data = &data[data.len() - cap as usize..];
        }
        let mut h = self.header;
        while !data.is_empty() {
            let room = (self.size - h.next) as usize;
            let n = room.min(data.len());
            self.dev.write_at(h.next, &data[..n])?;
            data = &data[n..];
            h.next += n as u64;
            if h.next == self.size {
                h.next = HEADER;
                h.wraps = h.wraps.saturating_add(1);
            }
        }
        self.dev.write_at(0, &h.render())?;
        self.header = h;
        Ok(())
    }

    /// Appends a whole session: the mark line (`title` follows the
    /// session number) and `body`, its records, one per line.
    pub fn append_session(&mut self, title: &str, body: &str) -> Result<()> {
        let n = self.begin_session();
        let mut text = alloc::format!("{SESSION_MARK}{n} === {title}\n{body}");
        if !text.ends_with('\n') {
            text.push('\n');
        }
        self.append(text.as_bytes())
    }

    pub fn dev_mut(&mut self) -> &mut D {
        &mut self.dev
    }

    pub fn into_inner(self) -> D {
        self.dev
    }
}

/// The log text in chronological order, from the whole file's bytes.
/// A record cut by the ring's wrap-around (the oldest) is dropped.
pub fn ordered_text(file: &[u8]) -> Option<String> {
    let size = file.len() as u64;
    let h = Header::parse(file.get(..HEADER as usize)?, size)?;
    let next = h.next as usize;
    let mut bytes: Vec<u8> = Vec::new();
    if h.wraps > 0 {
        let old = &file[next..];
        // Skip the partial line at the wrap point.
        let start = old
            .iter()
            .position(|&c| c == b'\n')
            .map_or(old.len(), |p| p + 1);
        bytes.extend_from_slice(&old[start..]);
    }
    bytes.extend_from_slice(&file[HEADER as usize..next]);
    bytes.retain(|&c| c != 0);
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Splits ordered log text into sessions (each starting with its mark line).
pub fn sessions(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = None;
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with(SESSION_MARK) {
            if let Some(s) = start {
                out.push(&text[s..pos]);
            }
            start = Some(pos);
        }
        pos += line.len();
    }
    if let Some(s) = start {
        out.push(&text[s..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use mb_blockdev::RamDevice;
    use proptest::prelude::*;

    fn fresh(size: u64) -> Journal<RamDevice<Vec<u8>>> {
        let dev = RamDevice::new(initial(size), 512);
        Journal::open(dev, size).unwrap()
    }

    fn text(j: Journal<RamDevice<Vec<u8>>>) -> String {
        let bytes = j.into_inner().into_inner();
        ordered_text(&bytes).unwrap()
    }

    #[test]
    fn default_size() {
        assert_eq!(DEFAULT_SIZE, 4 * 1024 * 1024);
    }

    #[test]
    fn header_roundtrip() {
        let h = Header {
            next: 1234,
            wraps: 5,
            sessions: 7,
        };
        assert_eq!(Header::parse(&h.render(), 4096), Some(h));
        assert_eq!(Header::parse(&h.render(), 1000), None);
        assert_eq!(Header::parse(&[0u8; 512], 4096), None);
    }

    #[test]
    fn damaged_header_is_reset() {
        let dev = RamDevice::new(alloc::vec![0xAAu8; 8192], 512);
        let j = Journal::open(dev, 8192).unwrap();
        assert_eq!(j.header(), Header::EMPTY);
    }

    #[test]
    fn counters_do_not_overflow() {
        let h = Header {
            next: 4000,
            wraps: u64::MAX,
            sessions: u64::MAX,
        };
        let mut f = initial(4096);
        f[..512].copy_from_slice(&h.render());
        append_session_in(&mut f, "t", &"line\n".repeat(100)).unwrap();
        let h = Header::parse(&f, 4096).unwrap();
        assert!(h.next < 4000, "wrapped");
        assert_eq!((h.wraps, h.sessions), (u64::MAX, u64::MAX));
    }

    #[test]
    fn sessions_in_order_across_wrap() {
        let mut j = fresh(4096);
        for i in 0..200 {
            let n = j.begin_session();
            j.append(format!("{SESSION_MARK}{n} ===\nline a {i}\nline b {i}\n").as_bytes())
                .unwrap();
        }
        assert!(j.header().wraps > 0);
        let t = text(j);
        let s = sessions(&t);
        assert!(s.len() > 3);
        let last = s.last().unwrap();
        assert!(last.starts_with(&format!("{SESSION_MARK}200 ===")));
        assert!(last.contains("line b 199"));
        // Sessions are in order and complete except possibly the first.
        for w in s[1..].windows(2) {
            let n = |x: &str| {
                x[SESSION_MARK.len()..]
                    .split(' ')
                    .next()
                    .unwrap()
                    .parse::<u32>()
                    .unwrap()
            };
            assert_eq!(n(w[0]) + 1, n(w[1]));
        }
    }

    proptest! {
        /// Whatever is appended, the ordered text ends with the most recent
        /// bytes (as much as fits).
        #[test]
        fn keeps_the_latest(chunks in proptest::collection::vec("[a-z ]{0,300}\n", 1..60)) {
            let size = 2048u64;
            let mut j = fresh(size);
            let mut all = String::new();
            for c in &chunks {
                j.append(c.as_bytes()).unwrap();
                all.push_str(c);
            }
            let t = text(j);
            prop_assert!(all.ends_with(&t));
            prop_assert!(t.len() as u64 <= size - HEADER);
            if (all.len() as u64) < size - HEADER {
                prop_assert_eq!(t, all);
            }
        }
    }
}

/// Appends a session (`title`: what follows the session number on the mark
/// line, `body`: its records, one per line) to a whole log file held in
/// memory, as tools outside the boot menu do (host tool, Windows helper).
/// Returns the changed byte range, to write back.
pub fn append_session_in(
    file: &mut [u8],
    title: &str,
    body: &str,
) -> Result<Option<core::ops::Range<usize>>> {
    let old = file.to_vec();
    let size = file.len() as u64;
    {
        let dev = mb_blockdev::RamDevice::new(&mut *file, 512);
        Journal::open(dev, size)?.append_session(title, body)?;
    }
    let first = old.iter().zip(file.iter()).position(|(a, b)| a != b);
    let last = old.iter().zip(file.iter()).rposition(|(a, b)| a != b);
    Ok(first.zip(last).map(|(f, l)| f..l + 1))
}

/// UTC date and time of a Unix timestamp: ("YYYY-MM-DD", "HH:MM:SS").
pub fn utc(secs: u64) -> (String, String) {
    let (days, rem) = (secs / 86400, secs % 86400);
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        alloc::format!("{y:04}-{m:02}-{d:02}"),
        alloc::format!("{:02}:{:02}:{:02}", rem / 3600, rem / 60 % 60, rem % 60),
    )
}

#[cfg(test)]
mod append_tests {
    use super::*;

    #[test]
    fn append_and_utc() {
        assert_eq!(utc(0), ("1970-01-01".into(), "00:00:00".into()));
        assert_eq!(
            utc(1_798_329_600 + 3661),
            ("2026-12-27".into(), "01:01:01".into())
        );
        let mut f = initial(4096);
        let r = append_session_in(&mut f, "t1 (host: x)", "a\nb")
            .unwrap()
            .unwrap();
        assert!(r.start < 512 && r.end > 512, "header and text");
        append_session_in(&mut f, "t2", "c\n").unwrap();
        let text = ordered_text(&f).unwrap();
        let s = sessions(&text);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0], "=== multiboot session 1 === t1 (host: x)\na\nb\n");
        assert!(s[1].starts_with("=== multiboot session 2 === t2\nc\n"));
    }
}
