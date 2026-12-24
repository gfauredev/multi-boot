//! The command line on image files, end to end: every command, as a user
//! runs it, then read back with the library crates.
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use clap::Parser;
use mb_blockdev::{FileDevice, ReadAt};

use super::{Cli, drive, parse_label, parse_size, run};
use crate::esp::EspFs;

/// `run` sets process-wide flags (`--any-drive`, reproducible mode): one
/// command at a time.
static CLI: Mutex<()> = Mutex::new(());

const MIB: u64 = 1 << 20;

#[test]
fn labels() {
    assert_eq!(parse_label("MULTIBOOT"), Ok("MULTIBOOT".into()));
    assert_eq!(parse_label("Clé USB 1"), Ok("Clé USB 1".into()));
    assert_eq!(parse_label(""), Ok(String::new()));
    for bad in ["WAYTOOLONGLABEL", "tab\there", "ÉÉÉÉÉÉÉÉÉÉÉÉ"] {
        assert!(parse_label(bad).is_err(), "{bad}");
    }
}

/// A label the data file system refuses is refused before the drive is
/// touched.
#[test]
fn labels_checked_first() {
    let t = Scratch::new("labels");
    let (efi, bios) = t.boot_files();
    let img = t.sparse("d.img", 256 * MIB);
    let base = [
        "install",
        s(&img),
        "--yes",
        "--efi-dir",
        s(&efi),
        "--bios-dir",
        s(&bios),
    ];
    mb_err(
        &[&base[..], &["--fs", "fat32", "--label", "Clé"]].concat(),
        "ASCII",
    );
    assert!(mb(&[&base[..], &["--label", "WAYTOOLONGLABEL"]].concat()).is_err());
    let data = std::fs::read(&img).unwrap();
    assert!(data.iter().all(|&b| b == 0), "the image was written");
}

#[test]
fn sizes() {
    assert_eq!(parse_size("64M"), Ok(64 << 20));
    assert_eq!(parse_size("1.5GiB"), Ok(3 << 29));
    assert_eq!(parse_size("32k"), Ok(32 << 10));
    assert_eq!(parse_size("4096"), Ok(4096));
    for bad in ["-1G", "inf", "NaN", "1e30T", "12X", ""] {
        assert!(parse_size(bad).is_err(), "{bad}");
    }
}

/// A scratch directory, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("mb-cli-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    /// A sparse file of `bytes`.
    fn sparse(&self, name: &str, bytes: u64) -> PathBuf {
        let p = self.path(name);
        std::fs::File::create(&p).unwrap().set_len(bytes).unwrap();
        p
    }
    fn write(&self, name: &str, data: &[u8]) -> PathBuf {
        let p = self.path(name);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(&p, data).unwrap();
        p
    }
    /// UEFI binaries and BIOS boot code to install.
    fn boot_files(&self) -> (PathBuf, PathBuf) {
        self.write("efi/BOOTX64.EFI", &pe(0x8664));
        self.write("efi/BOOTIA32.EFI", &pe(0x14c));
        let mut mbr = vec![0u8; 424];
        mbr[0] = 0xFA;
        self.write("bios/mbr.bin", &mbr);
        self.write("bios/stage2.bin", &[0x90; 3000]);
        (self.path("efi"), self.path("bios"))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs the command line `args` (after the program name).
fn mb<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> anyhow::Result<()> {
    let mut argv = vec![std::ffi::OsString::from("multiboot")];
    argv.extend(args.iter().map(|a| a.as_ref().to_os_string()));
    let cli = Cli::try_parse_from(argv)?;
    let _one = CLI.lock().unwrap_or_else(|e| e.into_inner());
    run(cli)
}

/// `mb`, expecting a failure whose message contains `want`.
fn mb_err<S: AsRef<std::ffi::OsStr>>(args: &[S], want: &str) {
    match mb(args) {
        Ok(()) => panic!("succeeded, expected an error with {want:?}"),
        Err(e) => {
            let msg = format!("{e:#}");
            assert!(msg.contains(want), "error {msg:?} lacks {want:?}");
        }
    }
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// The data partition's file at `path`, if any.
fn read_file(img: &Path, ss: u32, path: &str) -> Option<Vec<u8>> {
    let f = std::fs::File::open(img).unwrap();
    let len = f.metadata().unwrap().len();
    let mut dev = FileDevice::new(f, ss, len, true);
    let d = drive::Drive::locate(&mut dev).unwrap();
    let mut fs = d.open_data(&mut dev).unwrap();
    let n = fs.lookup(path).ok()?;
    Some(fs.read_to_vec(&n).unwrap())
}

fn log_text(img: &Path, ss: u32) -> String {
    let bytes = read_file(img, ss, mb_journal::PATH).expect("no boot log");
    mb_journal::ordered_text(&bytes).unwrap()
}

/// A minimal PE/COFF image for `machine` (EFI application).
fn pe(machine: u16) -> Vec<u8> {
    let mut d = vec![0u8; 1024];
    d[..2].copy_from_slice(b"MZ");
    d[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    d[0x80..0x84].copy_from_slice(b"PE\0\0");
    d[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
    d[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
    // Subsystem: EFI application.
    d[0x98 + 68..0x98 + 70].copy_from_slice(&10u16.to_le_bytes());
    d
}

/// An ISO 9660 directory record.
fn record(extent: u32, size: u32, dir: bool, name: &[u8]) -> Vec<u8> {
    let mut r = vec![0u8; 33 + name.len() + (1 - name.len() % 2)];
    r[0] = r.len() as u8;
    r[2..6].copy_from_slice(&extent.to_le_bytes());
    r[6..10].copy_from_slice(&extent.to_be_bytes());
    r[10..14].copy_from_slice(&size.to_le_bytes());
    r[14..18].copy_from_slice(&size.to_be_bytes());
    r[25] = if dir { 2 } else { 0 };
    r[32] = name.len() as u8;
    r[33..33 + name.len()].copy_from_slice(name);
    r
}

/// A small El Torito ISO (BIOS and UEFI entries) with `/casper` and a GRUB
/// configuration: an Ubuntu-like live image, so that persistence applies.
fn live_iso() -> Vec<u8> {
    let mut d = vec![0u8; 2048 * 64];
    let put = |d: &mut Vec<u8>, lba: usize, s: &[u8]| {
        d[lba * 2048..lba * 2048 + s.len()].copy_from_slice(s)
    };
    let mut s = [0u8; 2048];
    s[0] = 1;
    s[1..6].copy_from_slice(b"CD001");
    s[6] = 1;
    s[40..72].fill(b' ');
    s[40..44].copy_from_slice(b"LIVE");
    s[80..84].copy_from_slice(&64u32.to_le_bytes());
    s[128..130].copy_from_slice(&2048u16.to_le_bytes());
    let root = record(30, 2048, true, &[0]);
    s[156..156 + root.len()].copy_from_slice(&root);
    put(&mut d, 16, &s);
    // Boot record, terminator, boot catalog.
    s = [0u8; 2048];
    s[1..6].copy_from_slice(b"CD001");
    s[6] = 1;
    s[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
    s[71..75].copy_from_slice(&20u32.to_le_bytes());
    put(&mut d, 17, &s);
    s = [0u8; 2048];
    s[0] = 255;
    s[1..6].copy_from_slice(b"CD001");
    put(&mut d, 18, &s);
    s = [0u8; 2048];
    s[0] = 1;
    s[30] = 0x55;
    s[31] = 0xAA;
    let sum = s[..32].chunks_exact(2).fold(0u16, |a, c| {
        a.wrapping_add(u16::from_le_bytes([c[0], c[1]]))
    });
    s[28..30].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
    s[32] = 0x88;
    s[38..40].copy_from_slice(&4u16.to_le_bytes());
    s[40..44].copy_from_slice(&40u32.to_le_bytes());
    s[64] = 0x91;
    s[65] = 0xEF;
    s[66..68].copy_from_slice(&1u16.to_le_bytes());
    s[96] = 0x88;
    s[102..104].copy_from_slice(&1u16.to_le_bytes());
    s[104..108].copy_from_slice(&40u32.to_le_bytes());
    put(&mut d, 20, &s);
    // The EFI boot image: a tiny FAT.
    s = [0u8; 2048];
    s[11..13].copy_from_slice(&512u16.to_le_bytes());
    s[13] = 1;
    s[19..21].copy_from_slice(&16u16.to_le_bytes());
    s[510] = 0x55;
    s[511] = 0xAA;
    put(&mut d, 40, &s);
    let mut dir = Vec::new();
    dir.extend(record(30, 2048, true, &[0]));
    dir.extend(record(30, 2048, true, &[1]));
    dir.extend(record(31, 2048, true, b"CASPER"));
    dir.extend(record(50, 21, false, b"BOOT.CFG;1"));
    put(&mut d, 30, &dir);
    let mut dir = Vec::new();
    dir.extend(record(31, 2048, true, &[0]));
    dir.extend(record(30, 2048, true, &[1]));
    dir.extend(record(50, 21, false, b"GRUB.CFG;1"));
    put(&mut d, 31, &dir);
    put(&mut d, 50, b"linux /vmlinuz quiet\n");
    d
}

/// A GPT disk image with one FAT partition (8 MiB).
fn disk_image() -> Vec<u8> {
    use mb_gpt::{Gpt, Guid, Partition};
    let blocks = 8 * MIB / 512;
    let mut dev = mb_blockdev::RamDevice::zeroed(512, blocks);
    let mut g = Gpt::new(Guid::from_random([7; 16]), 512, blocks);
    g.add(Partition {
        type_guid: Guid::EFI_SYSTEM,
        unique_guid: Guid::from_random([8; 16]),
        first_lba: 2048,
        last_lba: blocks - 34,
        attributes: 0,
        name: "ESP".into(),
    })
    .unwrap();
    g.write(&mut dev, true).unwrap();
    let mut out = vec![0u8; (blocks * 512) as usize];
    mb_blockdev::BlockDevice::read_blocks(&mut dev, 0, &mut out).unwrap();
    out
}

#[test]
fn install_add_explain_persistence_check_logs() {
    let t = Scratch::new("main");
    let (efi, bios) = t.boot_files();
    let img = t.sparse("stick.img", 512 * MIB);
    let base = [
        "install",
        s(&img),
        "--yes",
        "--seed",
        "1",
        "--efi-dir",
        s(&efi),
        "--bios-dir",
        s(&bios),
    ];

    // A dry run writes nothing.
    mb(&[&base[..], &["--dry-run"]].concat()).unwrap();
    assert!(std::fs::read(&img).unwrap().iter().all(|&b| b == 0));

    mb(&base).unwrap();
    let first = std::fs::read(&img).unwrap();
    // The same seed gives the same drive.
    mb(&base).unwrap();
    assert!(std::fs::read(&img).unwrap() == first, "not reproducible");
    mb(&["check", s(&img)]).unwrap();

    // Images: an ISO, a disk image and an EFI application.
    let iso = t.write("live.iso", &live_iso());
    let raw = t.write("disk.img", &disk_image());
    let tool = t.write("tool.efi", &pe(0x8664));
    mb(&[
        "add",
        s(&img),
        s(&iso),
        s(&raw),
        s(&tool),
        "--dest",
        "/isos",
    ])
    .unwrap();
    assert_eq!(read_file(&img, 512, "/isos/live.iso").unwrap(), live_iso());
    mb_err(
        &["add", s(&img), s(&iso), "--dest", "/isos"],
        "already exists",
    );
    mb(&["add", s(&img), s(&iso), "--dest", "/isos", "--force"]).unwrap();
    mb_err(
        &["add", s(&img), s(&t.0), "--dest", "/isos"],
        "not a regular file",
    );
    mb_err(&["add", s(&img), s(&t.path("missing.iso"))], "opening");

    mb(&["list", s(&img)]).unwrap();
    mb(&["explain", s(&img)]).unwrap();
    mb(&[
        "explain",
        s(&img),
        "/isos/live.iso",
        "--read-only",
        "--ram",
        "64",
    ])
    .unwrap();
    mb_err(
        &["explain", s(&img), "/isos/nothing.iso"],
        "no matching image",
    );

    // A configuration, then persistence, which records itself in it.
    let cfg = t.write("config.json", br#"{"timeout": 3}"#);
    mb(&["put", s(&img), s(&cfg), "/multiboot/config.json"]).unwrap();
    mb(&["cat", s(&img), "/multiboot/config.json"]).unwrap();
    mb(&["persistence", s(&img), "/isos/live.iso", "--size", "16M"]).unwrap();
    let cfg = String::from_utf8(read_file(&img, 512, "/multiboot/config.json").unwrap()).unwrap();
    assert!(cfg.contains("/persistence/live.dat"), "{cfg}");
    assert_eq!(
        read_file(&img, 512, "/persistence/live.dat").unwrap().len() as u64,
        16 * MIB
    );
    mb(&["explain", s(&img), "/isos/live.iso"]).unwrap();
    mb_err(
        &["persistence", s(&img), "/isos/live.iso", "--size", "16M"],
        "exists",
    );
    mb_err(
        &["persistence", s(&img), "/isos/tool.efi", "--size", "16M"],
        "/isos/tool.efi",
    );
    mb_err(
        &[
            "persistence",
            s(&img),
            "/isos/disk.img",
            "--size",
            "1M",
            "--file",
            "/p.dat",
        ],
        "",
    );
    mb(&["persistence", s(&img), "/isos/live.iso", "--remove"]).unwrap();
    assert!(read_file(&img, 512, "/persistence/live.dat").is_none());
    mb_err(
        &["persistence", s(&img), "/isos/live.iso", "--remove"],
        "has no persistence",
    );
    mb_err(
        &["persistence", s(&img), "/isos/disk.img", "--remove"],
        "has no persistence",
    );
    // A file left by an interrupted run (not in the configuration) blocks
    // a new one until --remove deletes it.
    let leftover = t.write("leftover.dat", &[0u8; 4096]);
    mb(&["put", s(&img), s(&leftover), "/persistence/live.dat"]).unwrap();
    mb_err(
        &["persistence", s(&img), "/isos/live.iso", "--size", "16M"],
        "persistence --remove",
    );
    mb(&["persistence", s(&img), "/isos/live.iso", "--remove"]).unwrap();
    assert!(read_file(&img, 512, "/persistence/live.dat").is_none());
    mb(&["put", s(&img), s(&leftover), "/elsewhere.dat"]).unwrap();
    mb(&[
        "persistence",
        s(&img),
        "/isos/live.iso",
        "--remove",
        "--file",
        "/elsewhere.dat",
    ])
    .unwrap();
    assert!(read_file(&img, 512, "/elsewhere.dat").is_none());

    // What the virtual CD shows with persistence on.
    let overlaid = t.path("overlaid.iso");
    mb(&["iso-overlay", s(&iso), s(&overlaid)]).unwrap();
    assert!(std::fs::metadata(&overlaid).unwrap().len() >= live_iso().len() as u64);
    mb(&[
        "iso-overlay",
        s(&iso),
        s(&overlaid),
        "--args",
        "persistent quiet",
    ])
    .unwrap();

    mb(&["rm", s(&img), "/isos/disk.img"]).unwrap();
    assert!(read_file(&img, 512, "/isos/disk.img").is_none());
    mb_err(&["rm", s(&img), "/isos/disk.img"], "");

    mb(&[
        "update",
        s(&img),
        "--efi-dir",
        s(&efi),
        "--bios-dir",
        s(&bios),
    ])
    .unwrap();
    mb(&["check", s(&img)]).unwrap();
    mb(&["check", s(&img), "--fix"]).unwrap();

    // Every host operation is in the boot log.
    let log = log_text(&img, 512);
    for what in [
        "(host: install)",
        "(host: add)",
        "(host: put)",
        "(host: persistence)",
        "(host: rm)",
        "(host: update)",
        "(host: check --fix)",
    ] {
        assert!(log.contains(what), "{what} missing from the log:\n{log}");
    }
    mb(&["logs", s(&img)]).unwrap();
    mb(&["logs", s(&img), "-n", "0"]).unwrap();
    mb(&["logs", s(&img), "--clear"]).unwrap();
    assert!(!log_text(&img, 512).contains("(host: install)"));
    mb(&["logs", s(&img)]).unwrap();

    // A logged-out configuration: nothing more is recorded.
    let quiet = t.write("quiet.json", br#"{"log": false}"#);
    mb(&["put", s(&img), s(&quiet), "/multiboot/config.json"]).unwrap();
    mb(&["rm", s(&img), "/isos/tool.efi"]).unwrap();
    assert!(!log_text(&img, 512).contains("(host: rm)"));
    // A broken configuration is ignored by readers, refused by writers.
    let bad = t.write("bad.json", b"{not json");
    mb(&["put", s(&img), s(&bad), "/multiboot/config.json"]).unwrap();
    mb(&["list", s(&img)]).unwrap();
    mb_err(
        &["persistence", s(&img), "/isos/live.iso", "--size", "16M"],
        "invalid /multiboot/config.json",
    );
}

#[test]
fn mbr_fat32_and_4k_sectors() {
    let t = Scratch::new("variants");
    let (efi, bios) = t.boot_files();
    let iso = t.write("live.iso", &live_iso());

    let img = t.sparse("mbr.img", 1024 * MIB);
    mb(&[
        "install",
        s(&img),
        "--yes",
        "--mbr",
        "--fs",
        "fat32",
        "--label",
        "STICK",
        "--efi-dir",
        s(&efi),
        "--bios-dir",
        s(&bios),
        "--data-size",
        "600M",
    ])
    .unwrap();
    mb(&["add", s(&img), s(&iso)]).unwrap();
    mb(&["check", s(&img)]).unwrap();
    mb(&["explain", s(&img)]).unwrap();
    mb(&["persistence", s(&img), "/live.iso", "--size", "8M"]).unwrap();
    mb_err(
        &[
            "persistence",
            s(&img),
            "/live.iso",
            "--size",
            "1M",
            "--file",
            "/x.dat",
        ],
        "too small",
    );
    mb_err(
        &[
            "persistence",
            s(&img),
            "/live.iso",
            "--size",
            "5G",
            "--file",
            "/y.dat",
        ],
        "below 4 GiB",
    );
    // FAT32 holds files below 4 GiB only.
    let big = t.sparse("big.iso", 5 << 30);
    mb_err(&["add", s(&img), s(&big)], "below 4 GiB");
    mb(&["update", s(&img), "--efi-dir", s(&efi)]).unwrap();
    assert!(log_text(&img, 512).contains("(host: update)"));
    // An update cut off while formatting the ESP left no file system
    // there: the next update rewrites it.
    {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&img)
            .unwrap();
        let len = f.metadata().unwrap().len();
        let mut dev = FileDevice::new(f, 512, len, false);
        let esp = drive::Drive::locate(&mut dev).unwrap().esp.unwrap();
        dev.write_at(esp.0, &[0u8; 512]).unwrap();
    }
    mb(&["update", s(&img), "--efi-dir", s(&efi)]).unwrap();
    mb(&["check", s(&img)]).unwrap();

    // 4 KiB sectors: no BIOS boot.
    let img4k = t.sparse("4k.img", 1024 * MIB);
    mb(&[
        "--sector-size",
        "4096",
        "install",
        s(&img4k),
        "--yes",
        "--seed",
        "4",
        "--efi-dir",
        s(&efi),
        "--bios-dir",
        s(&bios),
    ])
    .unwrap();
    mb(&["--sector-size", "4096", "add", s(&img4k), s(&iso)]).unwrap();
    mb(&["--sector-size", "4096", "check", s(&img4k)]).unwrap();
    mb(&["--sector-size", "4096", "list", s(&img4k)]).unwrap();
    assert!(log_text(&img4k, 4096).contains("no legacy BIOS boot (4K sectors)"));
}

#[test]
fn refusals() {
    let t = Scratch::new("refusals");
    let (efi, bios) = t.boot_files();
    let small = t.sparse("small.img", 16 * MIB);
    let blank = t.sparse("blank.img", 256 * MIB);
    let iso = t.write("live.iso", &live_iso());

    mb_err(
        &["--sector-size", "1000", "list", s(&blank)],
        "--sector-size",
    );
    mb_err(&["install", s(&small), "--yes", "--efi-dir", s(&efi)], "");
    mb_err(
        &[
            "install",
            s(&t.path("none.img")),
            "--yes",
            "--efi-dir",
            s(&efi),
        ],
        "cannot open",
    );
    mb_err(
        &["install", s(&t.0), "--yes", "--efi-dir", s(&efi)],
        "regular file",
    );
    mb_err(
        &[
            "install",
            s(&blank),
            "--yes",
            "--efi-dir",
            s(&t.path("empty")),
        ],
        "",
    );
    std::fs::create_dir_all(t.path("empty")).unwrap();
    mb_err(
        &[
            "install",
            s(&blank),
            "--yes",
            "--efi-dir",
            s(&t.path("empty")),
        ],
        "no UEFI binaries",
    );
    mb_err(
        &[
            "install",
            s(&blank),
            "--yes",
            "--efi-dir",
            s(&efi),
            "--secure-boot",
        ],
        "not a Secure Boot bundle",
    );
    mb_err(
        &[
            "install",
            s(&blank),
            "--yes",
            "--efi-dir",
            s(&efi),
            "--data-size",
            "1G",
        ],
        "data partition too large",
    );
    mb_err(
        &[
            "install",
            s(&blank),
            "--yes",
            "--efi-dir",
            s(&efi),
            "--data-size",
            "16M",
        ],
        "at least 32 MiB",
    );
    mb_err(
        &[
            "install",
            s(&blank),
            "--yes",
            "--efi-dir",
            s(&efi),
            "--data-size",
            "100",
        ],
        "too small",
    );
    mb_err(
        &[
            "install",
            s(&blank),
            "--yes",
            "--efi-dir",
            s(&efi),
            "--windows-helper",
            s(&t.path("none.exe")),
        ],
        "none.exe",
    );
    mb_err(
        &[
            "install",
            s(&blank),
            "--yes",
            "--efi-dir",
            s(&efi),
            "--fs",
            "fat32",
            "--cluster-size",
            "64K",
        ],
        "too small for FAT32",
    );

    // Not a multiboot drive: a GPT disk with an exFAT partition only.
    for cmd in [
        vec!["add", s(&blank), s(&iso)],
        vec!["list", s(&blank)],
        vec!["check", s(&blank)],
    ] {
        mb_err(&cmd, "");
    }
    let foreign = t.sparse("foreign.img", 256 * MIB);
    {
        use mb_gpt::{Gpt, Guid, Partition};
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&foreign)
            .unwrap();
        let mut dev = FileDevice::new(f, 512, 256 * MIB, false);
        let blocks = 256 * MIB / 512;
        let mut g = Gpt::new(Guid::from_random([3; 16]), 512, blocks);
        g.add(Partition {
            type_guid: Guid::BASIC_DATA,
            unique_guid: Guid::from_random([4; 16]),
            first_lba: 2048,
            last_lba: blocks - 2048,
            attributes: 0,
            name: "DATA".into(),
        })
        .unwrap();
        g.write(&mut dev, true).unwrap();
        let mut part = mb_blockdev::Slice::new(&mut dev, 2048, blocks - 4096).unwrap();
        drive::format_data(&mut part, mb_fs::Kind::ExFat, "OTHER", None, 9, 2048).unwrap();
    }
    mb_err(&["add", s(&foreign), s(&iso)], "not a multiboot drive");
    mb_err(
        &["update", s(&foreign), "--efi-dir", s(&efi)],
        "not a multiboot drive",
    );
    mb_err(&["logs", s(&foreign)], "no boot log");
    mb(&["--any-drive", "add", s(&foreign), s(&iso)]).unwrap();
    mb(&["list", s(&foreign)]).unwrap();
    // `check` reports the missing ESP; `--fix` only cleans what multiboot
    // left, and does not make it a multiboot drive.
    mb_err(&["check", s(&foreign)], "problem");
    mb_err(&["check", s(&foreign), "--fix"], "problem");
    assert!(read_file(&foreign, 512, mb_journal::PATH).is_none());

    // Keeping the files: the ESP goes into the free end of the disk.
    mb(&[
        "install",
        s(&foreign),
        "--non-destructive",
        "--yes",
        "--efi-dir",
        s(&efi),
        "--bios-dir",
        s(&bios),
        "--dry-run",
    ])
    .unwrap();
    mb(&[
        "install",
        s(&foreign),
        "--non-destructive",
        "--yes",
        "--efi-dir",
        s(&efi),
        "--bios-dir",
        s(&bios),
    ])
    .unwrap();
    assert_eq!(read_file(&foreign, 512, "/live.iso").unwrap(), live_iso());
    assert!(log_text(&foreign, 512).contains("(host: install --non-destructive)"));
    mb(&["check", s(&foreign)]).unwrap();
    mb(&[
        "update",
        s(&foreign),
        "--efi-dir",
        s(&efi),
        "--bios-dir",
        s(&bios),
    ])
    .unwrap();
}

#[test]
fn layout_and_config_errors() {
    use mb_blockdev::RamDevice;
    let dev = RamDevice::zeroed(512, 256 * MIB / 512);
    let l = drive::Layout::compute(
        &dev,
        None,
        64 * MIB,
        EspFs::Fat32,
        false,
        mb_fs::Kind::ExFat,
    )
    .unwrap();
    assert!(l.describe(&dev).contains("GPT"));
    let l = drive::Layout::compute(
        &dev,
        Some(64 * MIB),
        64 * MIB,
        EspFs::Fat32,
        true,
        mb_fs::Kind::Fat32,
    )
    .unwrap();
    assert_eq!(l.data_last + 1 - l.data_first, 64 * MIB / 512);
    assert!(l.describe(&dev).contains("MBR"));
    let odd = RamDevice::zeroed(2 << 20, 4);
    assert!(
        drive::Layout::compute(&odd, None, 0, EspFs::Fat16, false, mb_fs::Kind::ExFat).is_err()
    );
    let tiny = RamDevice::zeroed(512, 2048);
    assert!(
        drive::Layout::compute(&tiny, None, 0, EspFs::Fat16, true, mb_fs::Kind::ExFat).is_err()
    );
    assert!(
        drive::Layout::compute(&dev, None, 1 << 40, EspFs::Fat16, false, mb_fs::Kind::ExFat)
            .is_err()
    );
    // FAT16 (default): 16 MiB at the end, 1 MiB aligned; no more than 2 GiB.
    let l = drive::Layout::compute(
        &dev,
        None,
        16 * MIB,
        EspFs::Fat16,
        false,
        mb_fs::Kind::ExFat,
    )
    .unwrap();
    // (plus the unaligned tail before the backup GPT)
    assert!((16 * MIB..17 * MIB).contains(&((l.esp_last + 1 - l.esp_first) * 512)));
    assert!(l.describe(&dev).contains("(FAT16)"));
    let big = RamDevice::zeroed(512, 8 << 30 >> 9);
    assert!(
        drive::Layout::compute(&big, None, 3 << 30, EspFs::Fat16, false, mb_fs::Kind::ExFat)
            .is_err()
    );

    // A protective MBR without a disk signature gets one, once.
    let mut dev = RamDevice::zeroed(512, 256 * MIB / 512);
    let mut g = mb_gpt::Gpt::new(mb_gpt::Guid::from_random([5; 16]), 512, 256 * MIB / 512);
    g.add(mb_gpt::Partition {
        type_guid: mb_gpt::Guid::BASIC_DATA,
        unique_guid: mb_gpt::Guid::from_random([6; 16]),
        first_lba: 2048,
        last_lba: 4095,
        attributes: 0,
        name: "X".into(),
    })
    .unwrap();
    g.write(&mut dev, true).unwrap();
    let mut pmbr = mb_gpt::mbr::Mbr::read(&mut dev).unwrap();
    pmbr.disk_signature = 0;
    pmbr.write(&mut dev).unwrap();
    assert!(drive::ensure_pmbr_signature(&mut dev).unwrap().is_some());
    assert!(drive::ensure_pmbr_signature(&mut dev).unwrap().is_none());

    // Random entropy (no seed) differs between draws.
    let mut r = drive::Entropy(None);
    assert_ne!(r.guid().0, r.guid().0);
}

/// One Windows Setup helper per architecture, told apart by their contents;
/// `update` replaces those it is given.
#[test]
fn windows_helpers_per_architecture() {
    use mb_image::windows::HELPERS;
    let t = Scratch::new("winhelpers");
    let (efi, bios) = t.boot_files();
    let img = t.sparse("stick.img", 256 * MIB);
    let exe = |machine, mark| {
        let mut d = pe(machine);
        d[1000] = mark;
        d
    };
    let x86 = t.write("a.exe", &exe(0x14c, 1));
    let x64 = t.write("b.exe", &exe(0x8664, 1));
    let install = |helpers: &[&Path]| {
        let mut args = vec!["install", s(&img), "--yes", "--seed", "1"];
        args.extend(["--efi-dir", s(&efi), "--bios-dir", s(&bios)]);
        for h in helpers {
            args.extend(["--windows-helper", s(h)]);
        }
        mb(&args)
    };
    install(&[&x86, &x64]).unwrap();
    let on_drive = || -> Vec<Option<Vec<u8>>> {
        let read = |h: &mb_image::windows::Helper| read_file(&img, 512, &h.path());
        HELPERS.iter().map(read).collect()
    };
    let files = ["mbwin-x64.exe", "mbwin-x86.exe", "mbwin-arm64.exe"];
    assert_eq!(HELPERS.map(|h| h.file), files);
    let old = [Some(exe(0x8664, 1)), Some(exe(0x14c, 1)), None];
    assert_eq!(on_drive(), old);

    // `--efi-dir` brings those next to the EFI binaries.
    t.write("efi/windows/mbwin-x64.exe", &exe(0x8664, 2));
    t.write("efi/windows/mbwin-arm64.exe", &exe(0xaa64, 2));
    mb(&[
        "update",
        s(&img),
        "--efi-dir",
        s(&efi),
        "--bios-dir",
        s(&bios),
    ])
    .unwrap();
    let new = [
        Some(exe(0x8664, 2)),
        Some(exe(0x14c, 1)),
        Some(exe(0xaa64, 2)),
    ];
    assert_eq!(on_drive(), new);

    let again = t.write("c.exe", &exe(0x8664, 3));
    let two = install(&[&x64, &again]).unwrap_err().to_string();
    assert!(two.contains("a second mbwin-x64.exe"), "{two}");
    let text = t.write("d.exe", b"not a program");
    let bad = install(&[&text]).unwrap_err().to_string();
    assert!(bad.contains("not a Windows program"), "{bad}");
    // Neither attempt touched the drive.
    assert_eq!(on_drive(), new);
}
