//! Text-mode menu.
use alloc::format;
use alloc::string::String;
use core::time::Duration;

use mb_config::menu::{self, Action, Menu};
use uefi::boot;
use uefi::proto::console::text::{Key, ScanCode};
use uefi::system;

use crate::{Ctx, console};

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

/// The keys the menu knows; the others only stop the countdown.
fn menu_key(k: Key) -> Option<menu::Key> {
    Some(match k {
        Key::Special(ScanCode::UP) => menu::Key::Up,
        Key::Special(ScanCode::DOWN) => menu::Key::Down,
        Key::Special(ScanCode::ESCAPE) => menu::Key::Escape,
        Key::Special(ScanCode::DELETE) => menu::Key::Erase,
        Key::Special(_) => return None,
        Key::Printable(c) => match char::from(c) {
            '\r' | '\n' => menu::Key::Enter,
            // Backspace; DEL is what serial terminals send for it.
            '\u{8}' | '\u{7f}' => menu::Key::Erase,
            c => menu::Key::Char(c),
        },
    })
}

fn draw(ctx: &Ctx, menu: &Menu, countdown: Option<u32>) {
    let selected = menu.selected();
    let details = match selected.map(|i| &ctx.images[i].plan) {
        Some(Ok(p)) => format!("{p}"),
        Some(Err(err)) => format!("{err}\n"),
        None => String::new(),
    };
    // Around the list: title, search, details, countdown, blank lines.
    let rows = console::rows().saturating_sub(details.lines().count() + 8);
    console::clear();
    println!("multiboot: select an image (Up/Down, Enter; type to search; Esc: firmware)\n");
    if !menu.query().is_empty() {
        println!(
            "search: {}_  ({} of {}; Esc: all)\n",
            menu.query(),
            menu.matches(),
            ctx.images.len()
        );
    }
    for &i in menu.visible(rows.max(5)) {
        let e = &ctx.images[i];
        let mark = if selected == Some(i) { '>' } else { ' ' };
        let label = e.facts.label();
        let how = match &e.plan {
            Ok(p) => p.handoff.name(),
            Err(_) => "not bootable",
        };
        println!("{mark} {}  [{label}]  ({how})", e.found.path);
    }
    print!("\n{details}");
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
    let paths = || ctx.images.iter().map(|e| e.found.path.as_str());
    let start = ctx.cfg.menu_start(paths());
    let mut menu = Menu::new(paths(), start.selected);
    let mut countdown = start.timeout.filter(|_| allow_timeout);
    if countdown == Some(0) {
        log::info!(
            "booting {} (timeout 0)",
            ctx.images[start.selected].found.path
        );
        return Some(start.selected);
    }
    draw(ctx, &menu, countdown);
    if start.default_missing {
        log::warn!(
            "default image {} not found: choose an image",
            ctx.cfg.default.as_deref().unwrap_or_default()
        );
        crate::journal::flush();
    }
    let mut ticks = 0u32;
    loop {
        if let Some(k) = read_key() {
            countdown = None;
            match menu_key(k).map(|k| menu.press(k)) {
                Some(Action::Boot(i)) => {
                    log::info!("menu: selected {}", ctx.images[i].found.path);
                    return Some(i);
                }
                Some(Action::Leave) => {
                    log::info!("menu: escape");
                    return None;
                }
                Some(Action::Draw) | None => draw(ctx, &menu, countdown),
            }
            continue;
        }
        boot::stall(Duration::from_millis(50));
        if let Some(s) = countdown {
            ticks += 1;
            if ticks == 20 {
                ticks = 0;
                if s <= 1 {
                    let i = start.selected;
                    log::info!("menu: timeout, booting {}", ctx.images[i].found.path);
                    return Some(i);
                }
                countdown = Some(s - 1);
                draw(ctx, &menu, countdown);
            }
        }
    }
}
