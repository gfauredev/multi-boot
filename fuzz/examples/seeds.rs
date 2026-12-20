//! Writes a starting corpus for every target (valid file systems, a GPT,
//! an ISO, a configuration, a log, answer files, a PE header): from an
//! empty corpus, libFuzzer hardly gets past exFAT's boot checksum.
//!   cargo +nightly run --example seeds -- corpus
use std::path::Path;

use mb_blockdev::{BlockDevice, RamDevice};

const MIB: u64 = 1 << 20;

/// At most the first MiB, without trailing zeros.
fn trimmed(d: &[u8]) -> &[u8] {
    let d = &d[..d.len().min(MIB as usize)];
    let end = d.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    &d[..end.div_ceil(512) * 512]
}

fn save(dir: &Path, target: &str, name: &str, data: &[u8]) {
    let d = dir.join(target);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join(name), data).unwrap();
}

fn exfat() -> Vec<u8> {
    let mut dev = RamDevice::zeroed(512, 8 * MIB / 512);
    let opts = mb_exfat::FormatOptions {
        cluster_size: Some(4096),
        label: "MULTIBOOT".into(),
        ..Default::default()
    };
    mb_exfat::format(&mut dev, &opts).unwrap();
    let mut fs = mb_exfat::ExFat::open(dev).unwrap();
    let mut isos = fs.mkdir_all("/isos/sub dir").unwrap();
    fs.write_file(&mut isos, "a long file name.iso", &[0x43; 5000])
        .unwrap();
    let mut mb = fs.mkdir_all("/multiboot").unwrap();
    fs.write_file(&mut mb, "config.json", b"{\"timeout\":3}")
        .unwrap();
    fs.sync().unwrap();
    fs.into_device().into_inner()
}

fn fat32() -> Vec<u8> {
    // Below 64 MiB the data area is aligned to 4 KiB only: the FATs and
    // the root directory are in the first MiB.
    let mut dev = RamDevice::zeroed(512, 40 * MIB / 512);
    let opts = mb_fat::FormatOptions {
        cluster_size: Some(512),
        label: "MULTIBOOT".into(),
        ..Default::default()
    };
    mb_fat::format(&mut dev, &opts).unwrap();
    let mut fs = mb_fat::Fat32::open(dev).unwrap();
    let mut isos = fs.mkdir_all("/isos/Sub Dir").unwrap();
    fs.write_file(&mut isos, "A long file name.iso", &[0x43; 5000])
        .unwrap();
    fs.write_file(&mut isos, "SHORT.IMG", &[1; 700]).unwrap();
    fs.sync().unwrap();
    fs.into_device().into_inner()
}

fn gpt() -> Vec<u8> {
    use mb_gpt::{Gpt, Guid, Partition};
    let mut dev = RamDevice::zeroed(512, 64 * MIB / 512);
    let mut g = Gpt::new(Guid::from_random([7; 16]), 512, dev.num_blocks());
    for (i, (t, name, first, last)) in [
        (Guid::BASIC_DATA, "MBDATA", 2048, 100_000),
        (Guid::EFI_SYSTEM, "MBEFI", 100_001, 120_000),
    ]
    .into_iter()
    .enumerate()
    {
        g.add(Partition {
            type_guid: t,
            unique_guid: Guid::from_random([i as u8 + 1; 16]),
            first_lba: first,
            last_lba: last,
            attributes: 0,
            name: name.into(),
        })
        .unwrap();
    }
    g.write(&mut dev, true).unwrap();
    dev.into_inner()
}

/// Primary volume descriptor, terminator, and a root directory with `.`,
/// `..` and one file.
fn iso() -> Vec<u8> {
    let mut v = vec![0u8; 20 * 2048];
    let rec = |extent: u32, size: u32, flags: u8, name: &[u8]| {
        let len = 33 + name.len() + (name.len() + 1) % 2;
        let mut r = vec![0u8; len];
        r[0] = len as u8;
        r[2..6].copy_from_slice(&extent.to_le_bytes());
        r[6..10].copy_from_slice(&extent.to_be_bytes());
        r[10..14].copy_from_slice(&size.to_le_bytes());
        r[14..18].copy_from_slice(&size.to_be_bytes());
        r[25] = flags;
        r[28] = 1;
        r[31] = 1;
        r[32] = name.len() as u8;
        r[33..33 + name.len()].copy_from_slice(name);
        r
    };
    let pvd = &mut v[16 * 2048..17 * 2048];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1;
    pvd[40..50].copy_from_slice(b"MB_PAYLOAD");
    pvd[80..84].copy_from_slice(&20u32.to_le_bytes());
    pvd[84..88].copy_from_slice(&20u32.to_be_bytes());
    pvd[128..130].copy_from_slice(&2048u16.to_le_bytes());
    pvd[130..132].copy_from_slice(&2048u16.to_be_bytes());
    let root = rec(18, 2048, 2, &[0]);
    pvd[156..156 + 34].copy_from_slice(&root);
    let term = &mut v[17 * 2048..18 * 2048];
    term[0] = 255;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;
    let mut dir = Vec::new();
    dir.extend(rec(18, 2048, 2, &[0]));
    dir.extend(rec(18, 2048, 2, &[1]));
    dir.extend(rec(19, 13, 0, b"MBTEST.CFG;1"));
    v[18 * 2048..18 * 2048 + dir.len()].copy_from_slice(&dir);
    v[19 * 2048..19 * 2048 + 13].copy_from_slice(b"linux /casper");
    v
}

/// Headers of a small x64 EFI application.
fn pe() -> Vec<u8> {
    let mut v = vec![0u8; 1024];
    v[0..2].copy_from_slice(b"MZ");
    v[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    v[0x80..0x84].copy_from_slice(b"PE\0\0");
    v[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
    v[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
    v[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
    v[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
    v[0x98 + 68..0x98 + 70].copy_from_slice(&10u16.to_le_bytes());
    v
}

fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| "corpus".into());
    let dir = Path::new(&dir);
    let ex = exfat();
    let fat = fat32();
    save(dir, "exfat", "seed", trimmed(&ex));
    save(dir, "fat", "seed", trimmed(&fat));
    save(dir, "fs", "seed-exfat", trimmed(&ex));
    save(dir, "fs", "seed-fat32", trimmed(&fat));
    save(dir, "gpt", "seed", trimmed(&gpt()));
    let iso = iso();
    save(dir, "iso", "seed", &iso);
    save(
        dir,
        "config",
        "default",
        mb_config::Config::default().to_json().as_bytes(),
    );
    save(
        dir,
        "config",
        "images",
        br#"{"version":1,"timeout":5,"default":"/isos/a.iso","handoff_order":["ram-disk"],"images":[{"path":"/isos/a.iso","title":"A","handoff":"partition-window","persistence":"/persistence/a.dat"}],"text_height":32}"#,
    );
    let mut log = mb_journal::initial(8192);
    mb_journal::append_session_in(
        &mut log,
        "multiboot 0.1.0 (x86_64)",
        "12:00:00 INFO  booting\n",
    )
    .unwrap();
    mb_journal::append_session_in(
        &mut log,
        "multiboot 0.1.0 (host: add)",
        "added /isos/a.iso\n",
    )
    .unwrap();
    save(dir, "journal", "seed", &log);
    save(
        dir,
        "answer",
        "real-image",
        include_bytes!("../../ci/real-image/autounattend.xml"),
    );
    save(
        dir,
        "answer",
        "user",
        br#"<?xml version="1.0"?><unattend xmlns="urn:schemas-microsoft-com:unattend"><settings pass="windowsPE"><component name="Microsoft-Windows-Setup"><RunSynchronous><RunSynchronousCommand><Order>1</Order><Path>x.cmd</Path></RunSynchronousCommand></RunSynchronous></component></settings></unattend>"#,
    );
    save(dir, "efi", "seed", &pe());
    println!("seeds written to {}", dir.display());
}
