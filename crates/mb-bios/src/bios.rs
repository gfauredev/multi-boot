//! BIOS services through the real-mode trampoline (see `asm.rs`).
use core::ptr::{addr_of, addr_of_mut, read_volatile, write_volatile};

/// Registers for a BIOS call (layout shared with the trampoline).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Regs {
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
    pub esi: u32,
    pub edi: u32,
    pub ebp: u32,
    pub eflags: u32,
    pub ds: u16,
    pub es: u16,
}

const _: () = assert!(core::mem::size_of::<Regs>() == crate::asm::REGS_SIZE);

impl Regs {
    pub fn carry(&self) -> bool {
        self.eflags & 1 != 0
    }
    pub fn zero(&self) -> bool {
        self.eflags & 0x40 != 0
    }
    pub fn ah(&self) -> u8 {
        (self.eax >> 8) as u8
    }
}

unsafe extern "C" {
    static mut rm_regs: Regs;
    static mut rm_int_insn: [u8; 2];
    fn real_int();
}

/// `int n` in real mode with `r` (updated with the results).
pub fn int(n: u8, r: &mut Regs) {
    // SAFETY: single-threaded, interrupts off in protected mode; the trampoline
    // only touches its own low-memory variables and the registers.
    unsafe {
        write_volatile(addr_of_mut!(rm_int_insn).cast::<u8>().add(1), n);
        write_volatile(addr_of_mut!(rm_regs), *r);
        real_int();
        *r = read_volatile(addr_of!(rm_regs));
    }
}

/// Reads physical memory below 1 MiB.
pub fn peek<T: Copy>(addr: usize) -> T {
    // SAFETY: low memory is always readable.
    unsafe { read_volatile(addr as *const T) }
}

pub fn poke<T: Copy>(addr: usize, v: T) {
    // SAFETY: callers write only BIOS data areas and our own buffers.
    unsafe { write_volatile(addr as *mut T, v) }
}

/// Reads an unaligned little-endian `u16` from low memory (e.g. BDA `0x413`).
pub fn peek_u16(addr: usize) -> u16 {
    let lo: u8 = peek(addr);
    let hi: u8 = peek(addr + 1);
    u16::from_le_bytes([lo, hi])
}

/// Writes an unaligned little-endian `u16` to low memory (e.g. BDA `0x413`).
pub fn poke_u16(addr: usize, v: u16) {
    let [lo, hi] = v.to_le_bytes();
    poke(addr, lo);
    poke(addr + 1, hi);
}

pub fn copy_to_low(addr: usize, data: &[u8]) {
    // SAFETY: destination is one of our low-memory buffers.
    unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), addr as *mut u8, data.len()) }
}

pub fn copy_from_low(addr: usize, out: &mut [u8]) {
    // SAFETY: source is one of our low-memory buffers.
    unsafe { core::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), out.len()) }
}

// --------------------------------------------------------------- console

pub fn putc(c: u8) {
    let mut r = Regs {
        eax: 0x0e00 | u32::from(c),
        ebx: 0x0007,
        ..Regs::default()
    };
    int(0x10, &mut r);
}

/// Lines of the text screen.
pub const ROWS: usize = 25;

/// Clears the 80x25 text screen.
pub fn clear() {
    let mut r = Regs {
        eax: 0x0600, // scroll the whole window
        ebx: 0x0700,
        edx: ((ROWS as u32 - 1) << 8) | 79,
        ..Regs::default()
    };
    int(0x10, &mut r);
    let mut r = Regs {
        eax: 0x0200, // cursor to the top left
        ..Regs::default()
    };
    int(0x10, &mut r);
}

/// A key press, if any (non-blocking): (scan code, ASCII).
pub fn key() -> Option<(u8, u8)> {
    let mut r = Regs {
        eax: 0x0100,
        ..Regs::default()
    };
    int(0x16, &mut r);
    if r.zero() {
        return None;
    }
    let mut r = Regs::default();
    int(0x16, &mut r);
    Some(((r.eax >> 8) as u8, r.eax as u8))
}

/// Waits `us` microseconds (INT 15h AH=86h; lets BIOS interrupts run).
pub fn sleep_us(us: u32) {
    let mut r = Regs {
        eax: 0x8600,
        ecx: us >> 16,
        edx: us & 0xffff,
        ..Regs::default()
    };
    int(0x15, &mut r);
}

fn bcd(v: u32) -> u32 {
    (v >> 4) * 10 + (v & 0xf)
}

/// RTC date and time: (year, month, day, hour, minute, second).
pub fn rtc() -> Option<(u32, u32, u32, u32, u32, u32)> {
    let mut t = Regs {
        eax: 0x0200,
        ..Regs::default()
    };
    int(0x1a, &mut t);
    let mut d = Regs {
        eax: 0x0400,
        ..Regs::default()
    };
    int(0x1a, &mut d);
    if t.carry() || d.carry() {
        return None;
    }
    let ch = (d.ecx >> 8) & 0xff;
    let cl = d.ecx & 0xff;
    Some((
        bcd(ch) * 100 + bcd(cl),
        bcd((d.edx >> 8) & 0xff),
        bcd(d.edx & 0xff),
        bcd((t.ecx >> 8) & 0xff),
        bcd(t.ecx & 0xff),
        bcd((t.edx >> 8) & 0xff),
    ))
}

/// Usable RAM ranges from INT 15h E820: (base, length) of type 1 entries.
pub fn e820() -> alloc::vec::Vec<(u64, u64, u32)> {
    const BUF: usize = 0x4000;
    let mut out = alloc::vec::Vec::new();
    let mut cont = 0u32;
    for _ in 0..128 {
        let mut r = Regs {
            eax: 0xe820,
            ebx: cont,
            ecx: 24,
            edx: 0x534d_4150,
            edi: BUF as u32,
            ..Regs::default()
        };
        int(0x15, &mut r);
        if r.carry() || r.eax != 0x534d_4150 {
            break;
        }
        let base: u64 = peek(BUF);
        let len: u64 = peek(BUF + 8);
        let ty: u32 = peek(BUF + 16);
        out.push((base, len, ty));
        cont = r.ebx;
        if cont == 0 {
            break;
        }
    }
    out
}

// --------------------------------------------------------------- serial

const COM1: u16 = 0x3f8;

fn outb(port: u16, v: u8) {
    // SAFETY: COM1 port I/O.
    unsafe { core::arch::asm!("out dx, al", in("dx") port, in("al") v, options(nomem, nostack)) }
}

fn inb(port: u16) -> u8 {
    let v: u8;
    // SAFETY: COM1 port I/O.
    unsafe { core::arch::asm!("in al, dx", in("dx") port, out("al") v, options(nomem, nostack)) }
    v
}

pub fn serial_init() {
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x80);
    outb(COM1, 0x01); // 115200 baud
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x03); // 8N1
    outb(COM1 + 2, 0xc7);
    outb(COM1 + 4, 0x03);
}

pub fn serial_putc(c: u8) {
    for _ in 0..100_000 {
        if inb(COM1 + 5) & 0x20 != 0 {
            break;
        }
    }
    outb(COM1, c);
}
