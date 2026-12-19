//! Text-mode menu.
use core::time::Duration;

use uefi::boot;
use uefi::proto::console::text::{Key, ScanCode};
use uefi::{print, println, system};

use crate::Ctx;

pub fn read_key() -> Option<Key> {
    system::with_stdin(|i| i.read_key().ok().flatten())
}

pub fn wait_key() {
    while read_key().is_some() {}
    loop {
        if read_key().is_some() {
            return;
        }
        boot::stall(Duration::from_millis(50));
    }
}

fn default_index(ctx: &Ctx) -> usize {
    ctx.cfg
        .default
        .as_deref()
        .and_then(|d| {
            let d = d.trim_start_matches('/');
            ctx.images
                .iter()
                .position(|e| e.found.path.trim_start_matches('/').eq_ignore_ascii_case(d))
        })
        .unwrap_or(0)
}

fn draw(ctx: &Ctx, sel: usize, countdown: Option<u32>) {
    let _ = system::with_stdout(|o| o.clear());
    println!("multiboot: select an image (Up/Down, Enter; Esc returns to the firmware)\n");
    for (i, e) in ctx.images.iter().enumerate() {
        let mark = if i == sel { '>' } else { ' ' };
        let label = e.facts.label();
        let how = match &e.plan {
            Ok(p) => p.handoff.name(),
            Err(_) => "not bootable",
        };
        println!("{mark} {}  [{label}]  ({how})", e.found.path);
    }
    if let Some(e) = ctx.images.get(sel) {
        println!();
        match &e.plan {
            Ok(p) => print!("{p}"),
            Err(err) => println!("{err}"),
        }
    }
    if let Some(s) = countdown {
        println!("\nbooting the selected image in {s} s");
    }
}

/// Returns the index of the image to boot, or `None` to exit.
pub fn choose(ctx: &Ctx, allow_timeout: bool) -> Option<usize> {
    if ctx.images.is_empty() {
        log::warn!("no images found on the data partition; copy .iso, .img or .efi files onto it");
        crate::journal::flush();
        wait_key();
        return None;
    }
    let mut sel = default_index(ctx);
    let mut countdown = if allow_timeout { ctx.cfg.timeout } else { None };
    if countdown == Some(0) {
        log::info!("booting {} (timeout 0)", ctx.images[sel].found.path);
        return Some(sel);
    }
    draw(ctx, sel, countdown);
    let mut ticks = 0u32;
    loop {
        if let Some(k) = read_key() {
            countdown = None;
            match k {
                Key::Special(ScanCode::UP) => {
                    sel = sel.checked_sub(1).unwrap_or(ctx.images.len() - 1)
                }
                Key::Special(ScanCode::DOWN) => sel = (sel + 1) % ctx.images.len(),
                Key::Special(ScanCode::ESCAPE) => {
                    log::info!("menu: escape");
                    return None;
                }
                Key::Printable(c) if c == '\r' || c == '\n' => {
                    log::info!("menu: selected {}", ctx.images[sel].found.path);
                    return Some(sel);
                }
                _ => {}
            }
            draw(ctx, sel, countdown);
            continue;
        }
        boot::stall(Duration::from_millis(50));
        if let Some(s) = countdown {
            ticks += 1;
            if ticks == 20 {
                ticks = 0;
                if s <= 1 {
                    log::info!("menu: timeout, booting {}", ctx.images[sel].found.path);
                    return Some(sel);
                }
                countdown = Some(s - 1);
                draw(ctx, sel, countdown);
            }
        }
    }
}
