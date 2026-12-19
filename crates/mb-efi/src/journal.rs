//! Boot journal: every log record is kept in memory and, once the data
//! partition is found, appended to the persistent log file
//! (`/multiboot/log.txt`, see the `mb-journal` crate). Info and above are
//! also shown on screen.
//!
//! The menu flushes at every point after which it may lose control: before
//! starting a loader, before returning to the firmware, on panic.
use alloc::format;
use alloc::string::String;
use core::cell::UnsafeCell;
use core::fmt::Write as _;

use mb_blockdev::{BlockDevice, Slice};
use mb_fs::DataFs;
use mb_journal::{DEFAULT_SIZE, Journal, SESSION_MARK};
use uefi::println;

use crate::disk::UefiDisk;

/// Keep at most this much unflushed text (oldest dropped).
const MAX_PENDING: usize = 1 << 20;

struct State {
    pending: String,
    sink: Option<Journal<Slice<UefiDisk>>>,
    echo_debug: bool,
    busy: bool,
}

struct Global(UnsafeCell<State>);
// SAFETY: UEFI boot services run on one processor; nothing here is touched
// from interrupt context.
unsafe impl Sync for Global {}

static STATE: Global = Global(UnsafeCell::new(State {
    pending: String::new(),
    sink: None,
    echo_debug: false,
    busy: false,
}));

/// Runs `f` on the state unless already inside (re-entrancy from a panic).
fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    // SAFETY: single-threaded; `busy` prevents aliasing `&mut` on re-entry.
    let s = unsafe { &mut *STATE.0.get() };
    if s.busy {
        return None;
    }
    s.busy = true;
    let r = f(s);
    s.busy = false;
    Some(r)
}

struct Logger;
static LOGGER: Logger = Logger;

impl log::Log for Logger {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, r: &log::Record<'_>) {
        let echo_debug = with(|s| s.echo_debug).unwrap_or(false);
        match r.level() {
            log::Level::Error => println!("error: {}", r.args()),
            log::Level::Warn => println!("warning: {}", r.args()),
            log::Level::Info => println!("{}", r.args()),
            _ if echo_debug => println!("  {}", r.args()),
            _ => {}
        }
        let mut line = String::new();
        let _ = writeln!(line, "{} {:<5} {}", clock(), r.level(), r.args());
        with(|s| {
            s.pending.push_str(&line);
            if s.pending.len() > MAX_PENDING {
                let cut = s.pending.len() - MAX_PENDING / 2;
                let cut = (cut..s.pending.len())
                    .find(|&i| s.pending.is_char_boundary(i))
                    .unwrap_or(s.pending.len());
                s.pending.replace_range(..cut, "[... dropped ...]\n");
            }
        });
    }

    fn flush(&self) {
        flush();
    }
}

/// `HH:MM:SS` from the real-time clock.
fn clock() -> String {
    match uefi::runtime::get_time() {
        Ok(t) => format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second()),
        Err(_) => String::from("--:--:--"),
    }
}

/// Date and time for the session header.
pub fn now() -> String {
    match uefi::runtime::get_time() {
        Ok(t) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            t.year(),
            t.month(),
            t.day(),
            t.hour(),
            t.minute(),
            t.second()
        ),
        Err(e) => format!("(no clock: {:?})", e.status()),
    }
}

pub fn init() {
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Trace);
}

pub fn set_echo_debug(on: bool) {
    with(|s| s.echo_debug = on);
}

/// Finds (or creates) the log file on the data partition and starts a
/// session in it. Records logged so far are kept and written first.
pub fn attach(
    fs: &mut DataFs<Slice<&mut UefiDisk>>,
    disk: &UefiDisk,
    data_offset: u64,
) -> Result<(), String> {
    let node = match fs.lookup(mb_journal::PATH) {
        Ok(n) => n,
        Err(mb_fs::Error::NotFound) if !disk.read_only() => {
            log::info!("creating {}", mb_journal::PATH);
            let mut dir = fs
                .mkdir_all(mb_journal::DIR)
                .map_err(|e| format!("creating {}: {e}", mb_journal::DIR))?;
            let n = fs
                .write_file(
                    &mut dir,
                    mb_journal::NAME,
                    &mb_journal::initial(DEFAULT_SIZE),
                )
                .map_err(|e| format!("creating {}: {e}", mb_journal::PATH))?;
            fs.sync().map_err(|e| format!("sync: {e}"))?;
            n
        }
        Err(e) => return Err(format!("{}: {e}", mb_journal::PATH)),
    };
    if disk.read_only() {
        return Err("the boot disk is read-only".into());
    }
    let ext = fs.extents(&node).map_err(|e| format!("log extents: {e}"))?;
    let [e] = ext.as_slice() else {
        return Err(format!("{} is not contiguous", mb_journal::PATH));
    };
    let bsz = u64::from(disk.block_size());
    let start = data_offset + e.disk_offset;
    if !start.is_multiple_of(bsz) || !e.len.is_multiple_of(bsz) || e.len != node.data_length {
        return Err(format!("{} has an unusable layout", mb_journal::PATH));
    }
    let dev = Slice::new(disk.clone(), start / bsz, e.len / bsz).map_err(|e| format!("{e}"))?;
    let mut j = Journal::open(dev, e.len).map_err(|e| format!("opening log: {e}"))?;
    let n = j.begin_session();
    let mark = format!(
        "{SESSION_MARK}{n} === {} multiboot {} ({})\n",
        now(),
        env!("CARGO_PKG_VERSION"),
        crate::ARCH
    );
    with(|s| {
        s.pending.insert_str(0, &mark);
        s.sink = Some(j);
    });
    log::debug!("log file: {} bytes at disk byte {start}", e.len);
    flush();
    Ok(())
}

/// Writes pending records to the log file (if attached).
pub fn flush() {
    let failed = with(|s| {
        let j = s.sink.as_mut()?;
        if s.pending.is_empty() {
            return None;
        }
        let r = j
            .append(s.pending.as_bytes())
            .and_then(|()| j.dev_mut().flush());
        s.pending.clear();
        match r {
            Ok(()) => None,
            Err(e) => {
                s.sink = None;
                Some(e)
            }
        }
    })
    .flatten();
    if let Some(e) = failed {
        log::warn!("boot log disabled: write failed: {e}");
    }
}
