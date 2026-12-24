//! Console and persistent boot log (same file and format as the UEFI menu:
//! `/multiboot/log.txt`, see `mb-journal`).
use alloc::format;
use alloc::string::String;
use core::cell::UnsafeCell;
use core::fmt::Write;

use mb_blockdev::{BlockDevice, Slice};
use mb_fs::DataFs;
use mb_journal::{DEFAULT_SIZE, Journal, SESSION_MARK};

use crate::bios;
use crate::disk::BiosDisk;

struct State {
    pending: String,
    sink: Option<Journal<Slice<BiosDisk>>>,
    echo_debug: bool,
}

struct Global(UnsafeCell<State>);
// SAFETY: single-threaded loader, no interrupts in protected mode.
unsafe impl Sync for Global {}

static STATE: Global = Global(UnsafeCell::new(State {
    pending: String::new(),
    sink: None,
    echo_debug: false,
}));

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    // SAFETY: see `Global`; never re-entered (logging does not log).
    f(unsafe { &mut *STATE.0.get() })
}

/// Text to the screen and the serial port.
pub struct Console;

impl Write for Console {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                bios::putc(b'\r');
                bios::serial_putc(b'\r');
            }
            let c = if b.is_ascii() { b } else { b'?' };
            bios::putc(c);
            bios::serial_putc(c);
        }
        Ok(())
    }
}

#[macro_export]
macro_rules! println {
    ($($t:tt)*) => {{
        use core::fmt::Write as _;
        let _ = writeln!($crate::journal::Console, $($t)*);
    }};
}

#[macro_export]
macro_rules! print {
    ($($t:tt)*) => {{
        use core::fmt::Write as _;
        let _ = write!($crate::journal::Console, $($t)*);
    }};
}

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, r: &log::Record<'_>) {
        let echo_debug = with(|s| s.echo_debug);
        match r.level() {
            log::Level::Error => println!("error: {}", r.args()),
            log::Level::Warn => println!("warning: {}", r.args()),
            log::Level::Info => println!("{}", r.args()),
            _ if echo_debug => println!("  {}", r.args()),
            _ => {
                // Debug records still reach the serial port.
                for b in format!("  {}\r\n", r.args()).bytes() {
                    bios::serial_putc(b);
                }
            }
        }
        let line = format!("{} {:<5} {}\n", now_time(), r.level(), r.args());
        with(|s| s.pending.push_str(&line));
    }
    fn flush(&self) {}
}

static LOGGER: Logger = Logger;

pub fn init() {
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Debug);
}

pub fn set_echo_debug(on: bool) {
    with(|s| s.echo_debug = on);
}

fn now_time() -> String {
    match bios::rtc() {
        Some((_, _, _, h, m, s)) => format!("{h:02}:{m:02}:{s:02}"),
        None => String::from("--:--:--"),
    }
}

pub fn now() -> String {
    match bios::rtc() {
        Some((y, mo, d, h, mi, s)) => format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}"),
        None => String::from("(no clock)"),
    }
}

/// Opens (or creates) the log file and starts a session in it.
pub fn attach<D: BlockDevice>(
    fs: &mut DataFs<D>,
    disk: &BiosDisk,
    data_offset: u64,
) -> Result<(), String> {
    let node = match fs.lookup(mb_journal::PATH) {
        Ok(n) => n,
        Err(mb_fs::Error::NotFound) => {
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
        "{SESSION_MARK}{n} === {} multiboot {} (BIOS)\n",
        now(),
        env!("CARGO_PKG_VERSION"),
    );
    with(|s| {
        s.pending.insert_str(0, &mark);
        s.sink = Some(j);
    });
    flush();
    Ok(())
}

/// Writes pending records to the log file.
pub fn flush() {
    let (Some(mut j), buf) = with(|s| {
        if s.pending.is_empty() || s.sink.is_none() {
            (None, String::new())
        } else {
            (s.sink.take(), core::mem::take(&mut s.pending))
        }
    }) else {
        return;
    };
    let ok = j
        .append(buf.as_bytes())
        .and_then(|()| j.dev_mut().flush())
        .is_ok();
    with(|s| {
        if ok {
            s.sink = Some(j);
        }
    });
}
