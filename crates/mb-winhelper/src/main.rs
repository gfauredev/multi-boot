//! `mbwin`: started by Windows Setup in Windows PE, through the temporary
//! answer file multiboot writes before booting a Windows ISO (see
//! `mb_image::windows`). Usage: `mbwin NONCE DRIVE:`.
//!
//! It reads `DRIVE:\multiboot\windows.txt`; if the nonce matches (this is
//! the stick multiboot booted from), it attaches the ISO file named there as
//! a read-only virtual DVD drive (VirtDisk, as Explorer's "Mount" does), so
//! that Setup finds `sources\install.wim` on it. What it saw and did goes to
//! the stick's boot log (`\multiboot\log.txt`), in a session marked
//! `(Windows PE)`. It always exits with 0: Setup must go on regardless.
//!
//! Last, it moves the answer file that started it (`DRIVE:\autounattend.xml`,
//! if it holds this nonce) to `\multiboot\windows\autounattend.used.xml`.
//! Setup has read it and cached it in `%WINDIR%\Panther` before running
//! any command from it, and uses that copy for the later passes; left at
//! the root of a removable drive, it would apply to any later Setup run
//! while the stick is plugged in.
use std::fmt::Write as _;
use std::time::{Duration, Instant};

mod sys;

struct Log(String);

impl Log {
    fn line(&mut self, level: &str, msg: &str) {
        let (_, time) = mb_journal::utc(now());
        println!("{level} {msg}");
        let _ = writeln!(self.0, "{time} {level:<5} {msg}");
    }
    fn info(&mut self, msg: &str) {
        self.line("INFO", msg);
    }
    fn warn(&mut self, msg: &str) {
        self.line("WARN", msg);
    }
}

const SETUP_KEY: &str = "SYSTEM\\Setup";
/// Registry values that tell Windows Setup where it booted from (logged).
const BOOT_VALUES: [(&str, &str); 4] = [
    ("SYSTEM\\CurrentControlSet\\Control", "FirmwareBootDevice"),
    ("SYSTEM\\CurrentControlSet\\Control", "SystemBootDevice"),
    (SETUP_KEY, "SystemPartition"),
    (SETUP_KEY, "OsLoaderPath"),
];

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parses `NONCE DRIVE:` (the drive normalised to `X:`).
fn parse_args(args: &[String]) -> Option<(u64, String)> {
    let nonce = u64::from_str_radix(args.get(1)?, 16).ok()?;
    let d = args.get(2)?.trim_end_matches(['\\', '/']);
    let mut c = d.chars();
    match (c.next(), c.next(), c.next()) {
        (Some(l), Some(':'), None) if l.is_ascii_alphabetic() => {
            Some((nonce, format!("{}:", l.to_ascii_uppercase())))
        }
        _ => None,
    }
}

/// Drives holding Windows Setup sources (`X:` style).
fn setup_sources() -> Vec<String> {
    sys::drives()
        .into_iter()
        .filter(|d| {
            ["install.wim", "install.esd", "install.swm"]
                .iter()
                .any(|f| std::path::Path::new(&format!("{d}\\sources\\{f}")).exists())
        })
        .collect()
}

/// Validates an ISO path from `windows.txt` so it stays cleanly under `{drive}\`.
fn valid_iso_path(iso: &str) -> bool {
    if !iso.starts_with('\\')
        || iso.contains('\0')
        || iso.contains(':')
        || iso.contains('/')
        || iso.starts_with("\\\\")
    {
        return false;
    }
    iso.split('\\').all(|c| c != "..")
}

enum Outcome {
    Ok,
    StaleNonce(String),
    Err(String),
}

fn run(args: &[String], log: &mut Log) -> Outcome {
    let Some((nonce, drive)) = parse_args(args) else {
        return Outcome::Err("usage: mbwin NONCE DRIVE:".into());
    };
    let note_path = format!("{drive}\\multiboot\\windows.txt");
    let text = match std::fs::read_to_string(&note_path) {
        Ok(t) => t,
        Err(e) => return Outcome::StaleNonce(format!("{note_path}: {e}")),
    };
    let Some((want, iso)) = mb_image::windows::parse_note(&text) else {
        return Outcome::Err(format!("{note_path}: not a multiboot note"));
    };
    if want != nonce {
        return Outcome::StaleNonce(format!(
            "{note_path} is from another boot (stale), not attaching"
        ));
    }
    if !valid_iso_path(&iso) {
        return Outcome::Err(format!("{note_path}: invalid ISO path {iso:?}"));
    }
    log.info(&format!("drives: {}", sys::describe_drives()));
    let before = setup_sources();
    if !before.is_empty() {
        log.info(&format!("Setup sources already on {}", before.join(", ")));
    }
    let path = format!("{drive}{iso}");
    log.info(&format!("attaching {path} as a DVD drive"));
    let dev = match sys::attach_iso(&path) {
        Ok(d) => d,
        Err(e) => return Outcome::Err(e),
    };
    log.info(&format!("attached as {dev}"));
    // Windows Setup maps the firmware boot device (our virtual CD, an ARC
    // path such as multi(0)disk(0)cdrom(0)) to an NT device to tell the
    // boot medium from the target disks. Nothing in Windows answers to it,
    // so point it at the attached ISO, as after a real DVD boot.
    for (key, name) in BOOT_VALUES {
        log.info(&format!(
            "HKLM\\{key}\\{name}: {:?}",
            sys::reg_string(key, name)
        ));
    }
    match (sys::firmware_boot_device(), nt_device(&dev)) {
        (Some(arc), Some(nt)) if arc.to_ascii_lowercase().contains("cdrom(") => {
            match sys::link_arc_name(&arc.to_ascii_lowercase(), &nt) {
                Ok(()) => log.info(&format!("boot device \\ArcName\\{arc} -> {nt}")),
                Err(e) => log.warn(&format!("boot device {arc} not linked to {nt}: {e}")),
            }
        }
        (arc, _) => log.info(&format!("firmware boot device: {arc:?} (left as is)")),
    }
    // The volume gets its drive letter asynchronously.
    let start = Instant::now();
    loop {
        let now = setup_sources();
        let new: Vec<_> = now.iter().filter(|d| !before.contains(d)).collect();
        if let Some(d) = new.first() {
            log.info(&format!(
                "Setup sources found on {d} after {} ms",
                start.elapsed().as_millis()
            ));
            break;
        }
        if start.elapsed() > Duration::from_secs(30) {
            log.warn("no drive with sources\\install.wim/esd appeared within 30 s");
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    log.info(&format!("drives: {}", sys::describe_drives()));
    Outcome::Ok
}

/// Moves this boot's answer file out of Setup's search path (see the
/// crate documentation). Best effort: the next menu start removes it too.
fn archive_answer(drive: &str, nonce: u64, log: &mut Log) {
    use mb_image::windows::{ANSWER_PATH, USED_ANSWER_PATH, is_answer_for};
    let from = format!("{drive}{}", ANSWER_PATH.replace('/', "\\"));
    let to = format!("{drive}{}", USED_ANSWER_PATH.replace('/', "\\"));
    match std::fs::read(&from) {
        Ok(d) if is_answer_for(&d, nonce) => {
            let _ = std::fs::remove_file(&to);
            match std::fs::rename(&from, &to) {
                Ok(()) => log.info(&format!("answer file moved to {to} (Setup has read it)")),
                Err(e) => {
                    log.warn(&format!("answer file {from} not moved: {e}; removing it"));
                    let _ = std::fs::remove_file(&from);
                }
            }
        }
        Ok(_) => log.info(&format!("{from} is not this boot's: left as is")),
        Err(e) => log.info(&format!("{from}: {e}")),
    }
}

/// NT device name of a `\\.\CDROMn` path: `\Device\CdRomn`.
fn nt_device(path: &str) -> Option<String> {
    let n = path
        .to_ascii_uppercase()
        .strip_prefix("\\\\.\\CDROM")?
        .to_string();
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| format!("\\Device\\CdRom{n}"))
}

/// Appends the session to the stick's boot log, if there is one.
fn persist(drive: &str, body: &str) -> Result<(), String> {
    use std::io::{Seek, SeekFrom, Write};
    let path = format!("{drive}\\multiboot\\log.txt");
    let meta = std::fs::metadata(&path).map_err(|e| format!("{path}: {e}"))?;
    if meta.len() > 16 << 20 {
        return Err(format!("{path}: too large ({} bytes)", meta.len()));
    }
    let mut file = std::fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
    let (date, time) = mb_journal::utc(now());
    let title = format!(
        "{date} {time} multiboot {} (Windows PE)",
        env!("CARGO_PKG_VERSION")
    );
    let changed = mb_journal::append_session_in(&mut file, &title, body)
        .map_err(|e| format!("{path}: {e:?}"))?;
    if let Some(r) = changed {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|e| format!("{path}: {e}"))?;
        f.seek(SeekFrom::Start(r.start as u64))
            .and_then(|_| f.write_all(&file[r]))
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("{path}: {e}"))?;
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut log = Log(String::new());
    log.info(&format!("helper started: {}", args.join(" ")));
    let stale = match run(&args, &mut log) {
        Outcome::Ok => false,
        Outcome::StaleNonce(e) => {
            log.info(&e);
            true
        }
        Outcome::Err(e) => {
            log.warn(&e);
            false
        }
    };
    if !stale && let Some((nonce, drive)) = parse_args(&args) {
        archive_answer(&drive, nonce, &mut log);
        if let Err(e) = persist(&drive, &log.0) {
            eprintln!("boot log: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nt_names() {
        assert_eq!(
            nt_device("\\\\.\\CDROM0").as_deref(),
            Some("\\Device\\CdRom0")
        );
        assert_eq!(nt_device("\\\\.\\PhysicalDrive1"), None);
    }

    #[test]
    fn answer_file_moved_only_if_this_boots() {
        use mb_image::windows::answer_file;
        // Off Windows the paths are plain file names under this prefix.
        let dir = std::env::temp_dir().join(format!("mbwin-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let drive = dir.join("D:").to_string_lossy().into_owned();
        let from = format!("{drive}\\autounattend.xml");
        let to = format!("{drive}\\multiboot\\windows\\autounattend.used.xml");
        let mut log = Log(String::new());
        std::fs::write(&from, answer_file(None, 5).unwrap()).unwrap();
        archive_answer(&drive, 6, &mut log);
        assert!(std::path::Path::new(&from).exists(), "another boot's");
        archive_answer(&drive, 5, &mut log);
        assert!(!std::path::Path::new(&from).exists());
        assert!(
            std::fs::read_to_string(&to)
                .unwrap()
                .contains("0000000000000005")
        );
        std::fs::write(&from, "<unattend/>").unwrap();
        archive_answer(&drive, 5, &mut log);
        assert!(std::path::Path::new(&from).exists(), "not ours");
        std::fs::remove_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(&from);
        let _ = std::fs::remove_file(&to);
    }

    #[test]
    fn args() {
        let a = |v: &[&str]| parse_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(a(&["mbwin", "00ff", "d:"]), Some((255, "D:".into())));
        assert_eq!(a(&["mbwin", "1", "E:\\"]), Some((1, "E:".into())));
        assert_eq!(a(&["mbwin", "zz", "E:"]), None);
        assert_eq!(a(&["mbwin", "1", "EE:"]), None);
        assert_eq!(a(&["mbwin"]), None);
    }
}
