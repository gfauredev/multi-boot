//! What the commands print, when nobody reads it any more: a pipe's reader
//! that stopped (`multiboot … | head -1`), a full disk behind `>`.
use std::fmt::Arguments;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set once a drive is open for writing. From then on a command runs to
/// its end whatever happens to its messages: stopping halfway through an
/// installation or an update would leave a drive that does not boot.
static WRITING: AtomicBool = AtomicBool::new(false);

/// A drive is about to be changed.
pub fn writing() {
    WRITING.store(true, Ordering::Relaxed);
}

/// `print!`: a closed output ends a command that only reads, quietly, as
/// with other command-line tools.
pub fn stdout(text: Arguments<'_>) {
    if std::io::stdout().write_fmt(text).is_err() && !WRITING.load(Ordering::Relaxed) {
        std::process::exit(141);
    }
}

/// `eprint!`: messages nobody can read are dropped.
pub fn stderr(text: Arguments<'_>) {
    let _ = std::io::stderr().write_fmt(text);
}
