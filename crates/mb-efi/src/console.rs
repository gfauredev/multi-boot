//! The console: text drawn on the screen at a size that suits it.
//!
//! Firmware consoles draw an 8x19 font whatever the resolution: tiny on a
//! high-density laptop panel (2256x1504, say). Where the screen is tall
//! enough, multiboot draws its own text through the Graphics Output
//! Protocol instead (Noto Sans Mono, pre-rasterized: 20, 24 or 32 px tall,
//! times an integer factor), choosing the smallest size that gives at most
//! [`ROWS`] lines; `text_height` in the configuration overrides it (0 keeps
//! the firmware console). Text is then mirrored to the serial ports, as the
//! firmware console does (the boot tests read it there).
//!
//! The screen goes back to the firmware ([`release`]) before a loader
//! starts and before returning to the firmware.
use alloc::vec;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::fmt::{self, Write as _};

use noto_sans_mono_bitmap::{FontWeight, RasterHeight, get_raster, get_raster_width};
use uefi::boot::{self as bs, OpenProtocolAttributes, OpenProtocolParams, ScopedProtocol};
use uefi::proto::console::gop::{BltOp, BltPixel, BltRegion, GraphicsOutput};
use uefi::proto::console::serial::Serial;
use uefi::{Handle, system};

/// Lines the automatic size aims at (at most).
const ROWS: usize = 50;
/// Below this height the firmware console is as good: keep it.
const MIN_OWN: usize = 24;
/// Never fewer columns and rows than this (the size steps down).
const MIN_COLS: usize = 60;
const MIN_ROWS: usize = 20;
const BASES: [RasterHeight; 3] = [
    RasterHeight::Size20,
    RasterHeight::Size24,
    RasterHeight::Size32,
];
const WEIGHT: FontWeight = FontWeight::Regular;
const FG: BltPixel = BltPixel::new(0xd0, 0xd0, 0xd0);
const BG: BltPixel = BltPixel::new(0, 0, 0);

/// A glyph size: a rasterized height and an integer scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Size {
    base: RasterHeight,
    scale: usize,
}

impl Size {
    fn height(self) -> usize {
        self.base.val() * self.scale
    }
    fn width(self) -> usize {
        get_raster_width(WEIGHT, self.base) * self.scale
    }
}

/// Every size, smallest first.
fn sizes() -> Vec<Size> {
    let mut v: Vec<Size> = (1..=4)
        .flat_map(|scale| BASES.iter().map(move |&base| Size { base, scale }))
        .collect();
    v.sort_by_key(|s| s.height());
    v.dedup_by_key(|s| s.height());
    v
}

/// The size for a `w`x`h` screen: `want` pixels tall (config), else about
/// [`ROWS`] lines; `None`: keep the firmware console.
fn choose(w: usize, h: usize, want: Option<u32>) -> Option<Size> {
    let target = match want {
        Some(0) => return None,
        Some(px) => px as usize,
        None => h / ROWS,
    };
    let all = sizes();
    let mut i = all
        .iter()
        .position(|s| s.height() >= target)
        .unwrap_or(all.len() - 1);
    // The text must still fit.
    while i > 0 && (w / all[i].width() < MIN_COLS || h / all[i].height() < MIN_ROWS) {
        i -= 1;
    }
    let s = all[i];
    if w / s.width() < MIN_COLS || h / s.height() < MIN_ROWS {
        return None;
    }
    (want.is_some() || s.height() >= MIN_OWN).then_some(s)
}

struct Screen {
    gop: ScopedProtocol<GraphicsOutput>,
    serial: Vec<ScopedProtocol<Serial>>,
    size: Size,
    /// Cell size, text origin, columns, rows, cursor (cells).
    cw: usize,
    ch: usize,
    x0: usize,
    y0: usize,
    cols: usize,
    rows: usize,
    col: usize,
    row: usize,
    glyph: Vec<BltPixel>,
}

impl Screen {
    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let _ = self.gop.blt(BltOp::VideoFill {
            color: BG,
            dest: (x, y),
            dims: (w, h),
        });
    }

    fn clear(&mut self) {
        let (w, h) = self.gop.current_mode_info().resolution();
        self.fill(0, 0, w, h);
        self.col = 0;
        self.row = 0;
    }

    fn newline(&mut self) {
        self.col = 0;
        if self.row + 1 < self.rows {
            self.row += 1;
            return;
        }
        // Scroll one line up.
        let (x0, y0, ch) = (self.x0, self.y0, self.ch);
        let (w, h) = (self.cols * self.cw, (self.rows - 1) * ch);
        let _ = self.gop.blt(BltOp::VideoToVideo {
            src: (x0, y0 + ch),
            dest: (x0, y0),
            dims: (w, h),
        });
        self.fill(x0, y0 + h, w, ch);
    }

    fn put(&mut self, c: char) {
        match c {
            '\n' => return self.newline(),
            '\r' => {
                self.col = 0;
                return;
            }
            '\t' => {
                for _ in 0..(8 - self.col % 8) {
                    self.put(' ');
                }
                return;
            }
            _ => {}
        }
        if self.col >= self.cols {
            self.newline();
        }
        let r = get_raster(c, WEIGHT, self.size.base)
            .or_else(|| get_raster('?', WEIGHT, self.size.base));
        let (cw, ch, k) = (self.cw, self.ch, self.size.scale);
        if let Some(r) = r {
            for (y, row) in r.rows().enumerate() {
                for (x, &a) in row.iter().enumerate() {
                    let a = u16::from(a);
                    let mix =
                        |f: u8, b: u8| ((u16::from(f) * a + u16::from(b) * (255 - a)) / 255) as u8;
                    let p = BltPixel::new(
                        mix(FG.red, BG.red),
                        mix(FG.green, BG.green),
                        mix(FG.blue, BG.blue),
                    );
                    for dy in 0..k {
                        let line = (y * k + dy) * cw + x * k;
                        self.glyph[line..line + k].fill(p);
                    }
                }
            }
        }
        let dest = (self.x0 + self.col * cw, self.y0 + self.row * ch);
        let _ = self.gop.blt(BltOp::BufferToVideo {
            buffer: &self.glyph,
            src: BltRegion::Full,
            dest,
            dims: (cw, ch),
        });
        self.col += 1;
    }

    fn mirror(&mut self, s: &str) {
        for port in &mut self.serial {
            for part in s.split_inclusive('\n') {
                let (text, nl) = match part.strip_suffix('\n') {
                    Some(t) => (t, true),
                    None => (part, false),
                };
                let _ = port.write(text.as_bytes());
                if nl {
                    let _ = port.write(b"\r\n");
                }
            }
        }
    }
}

struct Global(UnsafeCell<Option<Screen>>);
// SAFETY: UEFI boot services run on one processor; nothing here is touched
// from interrupt context.
unsafe impl Sync for Global {}
static SCREEN: Global = Global(UnsafeCell::new(None));

fn screen() -> &'static mut Option<Screen> {
    // SAFETY: single-threaded, and no caller keeps the reference across a
    // call that takes it again.
    unsafe { &mut *SCREEN.0.get() }
}

/// The console's own GOP (the firmware's console splitter draws on every
/// screen through it), else the first one.
fn gop() -> Option<ScopedProtocol<GraphicsOutput>> {
    let st = uefi::table::system_table_raw()?;
    // SAFETY: the system table is valid while boot services run.
    let con = unsafe { Handle::from_ptr(st.as_ref().stdout_handle.cast()) };
    let handles = con
        .into_iter()
        .chain(bs::find_handles::<GraphicsOutput>().unwrap_or_default());
    for handle in handles {
        // SAFETY: GET_PROTOCOL: the console driver keeps owning it; the
        // protocol stays valid while boot services run.
        let g = unsafe {
            bs::open_protocol::<GraphicsOutput>(
                OpenProtocolParams {
                    handle,
                    agent: bs::image_handle(),
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )
        };
        if let Ok(g) = g {
            return Some(g);
        }
    }
    None
}

fn serial_ports() -> Vec<ScopedProtocol<Serial>> {
    bs::find_handles::<Serial>()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|handle| {
            // SAFETY: as in `gop`.
            unsafe {
                bs::open_protocol::<Serial>(
                    OpenProtocolParams {
                        handle,
                        agent: bs::image_handle(),
                        controller: None,
                    },
                    OpenProtocolAttributes::GetProtocol,
                )
            }
            .ok()
        })
        .collect()
}

/// Takes the screen over if that gives larger text (see the module
/// documentation); `text_height` is the configuration's. Idempotent.
pub fn init(text_height: Option<u32>) {
    release();
    let Some(gop) = gop() else { return };
    let (w, h) = gop.current_mode_info().resolution();
    let Some(size) = choose(w, h, text_height) else {
        return;
    };
    let (cw, ch) = (size.width(), size.height());
    let (cols, rows) = ((w - ch) / cw, (h - ch) / ch);
    let mut s = Screen {
        gop,
        serial: serial_ports(),
        size,
        cw,
        ch,
        x0: ch / 2,
        y0: ch / 2,
        cols,
        rows,
        col: 0,
        row: 0,
        glyph: vec![BG; cw * ch],
    };
    let _ = system::with_stdout(|o| o.enable_cursor(false));
    s.clear();
    *screen() = Some(s);
    log::debug!(
        "console: {w}x{h}, {} px text ({} x{}), {cols}x{rows} cells",
        size.height(),
        size.base.val(),
        size.scale
    );
}

/// Gives the screen back to the firmware console (cleared).
pub fn release() {
    if let Some(mut s) = screen().take() {
        s.clear();
        drop(s);
        let _ = system::with_stdout(|o| o.clear());
    }
}

/// Whether multiboot draws the text itself.
pub fn active() -> bool {
    screen().is_some()
}

/// Lines of the console.
pub fn rows() -> usize {
    match screen() {
        Some(s) => s.rows,
        None => system::with_stdout(|o| o.current_mode())
            .ok()
            .flatten()
            .map_or(25, |m| m.rows()),
    }
}

pub fn clear() {
    match screen() {
        Some(s) => s.clear(),
        None => {
            let _ = system::with_stdout(|o| o.clear());
        }
    }
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments<'_>) {
    struct W;
    impl fmt::Write for W {
        fn write_str(&mut self, t: &str) -> fmt::Result {
            match screen() {
                Some(s) => {
                    t.chars().for_each(|c| s.put(c));
                    s.mirror(t);
                    Ok(())
                }
                None => system::with_stdout(|o| o.write_str(t)),
            }
        }
    }
    let _ = W.write_fmt(args);
}
