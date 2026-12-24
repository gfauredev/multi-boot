//! `multiboot`: create and manage multiboot drives.

// In place of the standard macros, which panic when the output is closed
// (`multiboot … | head`): see `output`. Defined first, for every module.
macro_rules! print {
    ($($arg:tt)*) => { $crate::output::stdout(format_args!($($arg)*)) };
}
macro_rules! println {
    () => { $crate::output::stdout(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::output::stdout(format_args!("{}\n", format_args!($($arg)*))) };
}
macro_rules! eprint {
    ($($arg:tt)*) => { $crate::output::stderr(format_args!($($arg)*)) };
}
macro_rules! eprintln {
    () => { $crate::output::stderr(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::output::stderr(format_args!("{}\n", format_args!($($arg)*))) };
}

mod biosboot;
mod device;
mod drive;
mod esp;
mod keep;
mod output;
mod persistence;

use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use mb_blockdev::BlockDevice;
use mb_image::{EnvFacts, plan};

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded.rs"));
}

#[derive(Parser)]
#[command(
    name = "multiboot",
    version,
    about = "Boot any ISO from an exFAT (or FAT32) partition, as if booted directly"
)]
struct Cli {
    /// Logical sector size used when the target is a regular image file.
    #[arg(long, global = true, default_value_t = 512)]
    sector_size: u32,
    /// Let add, put, rm and persistence change a disk that is not a
    /// multiboot drive (its first exFAT or FAT32 partition). Never the
    /// system disk.
    #[arg(long, global = true)]
    any_drive: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum DataFsArg {
    Exfat,
    Fat32,
}

impl From<DataFsArg> for mb_fs::Kind {
    fn from(a: DataFsArg) -> Self {
        match a {
            DataFsArg::Exfat => mb_fs::Kind::ExFat,
            DataFsArg::Fat32 => mb_fs::Kind::Fat32,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Erase TARGET and create a multiboot drive (GPT + exFAT data + ESP).
    Install(InstallArgs),
    /// Replace the UEFI binaries on the ESP; data is untouched.
    Update(UpdateArgs),
    /// Copy images onto the data partition, each in one contiguous extent.
    Add(AddArgs),
    /// Copy one file to PATH on the data partition (e.g. the configuration).
    Put(PutArgs),
    /// Give a live Linux image (Ubuntu and derivatives, Debian live, Arch)
    /// a persistence file, so that changes made in the live system are
    /// kept across boots.
    Persistence(PersistenceArgs),
    /// Write an ISO as the virtual CD shows it with persistence on (test aid).
    #[command(hide = true)]
    IsoOverlay(IsoOverlayArgs),
    /// Print a file of the data partition.
    Cat(CatArgs),
    /// Delete a file from the data partition.
    Rm(RmArgs),
    /// List bootable images as the firmware menu would.
    List(ListArgs),
    /// Show the boot plan the firmware would execute for images.
    Explain(ExplainArgs),
    /// Show the persistent boot log written by the boot menu.
    Logs(LogsArgs),
    /// Verify the drive; with --fix, remove stale partition windows.
    Check(CheckArgs),
}

#[derive(clap::Args)]
struct InstallArgs {
    target: PathBuf,
    /// Use an MBR (DOS) partition table instead of GPT (for firmware
    /// or tools that need one; at most 2 TiB are used).
    #[arg(long)]
    mbr: bool,
    /// File system of the data partition: exfat (any file size) or
    /// fat32 (files below 4 GiB; read by more firmware and tools).
    #[arg(long, value_enum, default_value_t = DataFsArg::Exfat)]
    fs: DataFsArg,
    /// Size of the data partition (e.g. 64G); default: all free space.
    #[arg(long, value_parser = parse_size)]
    data_size: Option<u64>,
    /// File system of the EFI system partition: fat16 (default, 16 MiB)
    /// or fat32 (64 MiB, at least 33 MiB; about 260 MiB with 4 KiB
    /// sectors).
    #[arg(long, value_enum, default_value_t = esp::EspFs::Fat16)]
    esp_fs: esp::EspFs,
    /// Size of the EFI system partition (default: 16M for FAT16, 64M for
    /// FAT32; raised to the file system's minimum if needed).
    #[arg(long, value_parser = parse_size)]
    esp_size: Option<u64>,
    /// Cluster size (e.g. 32K); default depends on the partition size.
    #[arg(long, value_parser = parse_size)]
    cluster_size: Option<u64>,
    /// Volume label (max 11 characters; ASCII on FAT32).
    #[arg(long, default_value = "MULTIBOOT", value_parser = parse_label)]
    label: String,
    /// Directory with BOOTX64.EFI / BOOTIA32.EFI / BOOTAA64.EFI /
    /// BOOTARM.EFI, or a whole ESP tree (default: embedded).
    #[arg(long)]
    efi_dir: Option<PathBuf>,
    /// Install the Secure Boot chain (Microsoft-signed shim, signed
    /// multiboot, MokManager, ENROLLME.CER).
    #[arg(long)]
    secure_boot: bool,
    /// Do not install the legacy BIOS boot code.
    #[arg(long)]
    no_bios: bool,
    /// Directory with the BIOS boot code (mbr.bin, stage2.bin; default:
    /// embedded).
    #[arg(long)]
    bios_dir: Option<PathBuf>,
    /// A Windows Setup helper, mbwin-ARCH.exe; repeat it for other
    /// architectures (default: `windows/` in --efi-dir, else embedded).
    #[arg(long)]
    windows_helper: Vec<PathBuf>,
    /// Derive GUIDs and serials from this seed (reproducible images).
    #[arg(long)]
    seed: Option<u64>,
    /// Do not ask for confirmation.
    #[arg(long)]
    yes: bool,
    /// Print the layout without writing anything.
    #[arg(long)]
    dry_run: bool,
    /// Keep the disk's partitions and files: put the ESP, and a new exFAT
    /// data partition before it when there is room, in free space; else
    /// use the first exFAT or FAT32 partition as the data partition (and
    /// with no free space for the ESP, shrink it to put the ESP in its
    /// free end).
    #[arg(long, conflicts_with_all = ["mbr", "fs", "data_size", "cluster_size", "label"])]
    non_destructive: bool,
}

#[derive(clap::Args)]
struct UpdateArgs {
    target: PathBuf,
    #[arg(long)]
    efi_dir: Option<PathBuf>,
    /// Install the Secure Boot chain (see `install --secure-boot`).
    #[arg(long)]
    secure_boot: bool,
    /// Directory with the BIOS boot code (default: embedded).
    #[arg(long)]
    bios_dir: Option<PathBuf>,
    /// A Windows Setup helper, mbwin-ARCH.exe; repeat it for other
    /// architectures (default: `windows/` in --efi-dir, else embedded).
    #[arg(long)]
    windows_helper: Vec<PathBuf>,
}

#[derive(clap::Args)]
struct AddArgs {
    target: PathBuf,
    files: Vec<PathBuf>,
    /// Destination directory on the data partition.
    #[arg(long, default_value = "/")]
    dest: String,
    /// Replace existing files with the same name.
    #[arg(long)]
    force: bool,
}

#[derive(clap::Args)]
struct PutArgs {
    target: PathBuf,
    src: PathBuf,
    path: String,
}

#[derive(clap::Args)]
struct PersistenceArgs {
    target: PathBuf,
    /// The image, e.g. /isos/ubuntu.iso.
    image: String,
    /// Size of the persistence file (FAT32 data partitions: below 4G).
    #[arg(long, value_parser = parse_size, default_value = "4G")]
    size: u64,
    /// Path of the file (default: /persistence/<image name>.dat).
    #[arg(long)]
    file: Option<String>,
    /// Delete the image's persistence file instead (also one an
    /// interrupted run left at the default path or at --file).
    #[arg(long)]
    remove: bool,
}

#[derive(clap::Args)]
struct IsoOverlayArgs {
    iso: PathBuf,
    out: PathBuf,
    /// Kernel arguments (default: the image's quirk if it has one, else
    /// its persistence family's).
    #[arg(long)]
    args: Option<String>,
}

#[derive(clap::Args)]
struct CatArgs {
    target: PathBuf,
    path: String,
}

#[derive(clap::Args)]
struct RmArgs {
    target: PathBuf,
    path: String,
}

#[derive(clap::Args)]
struct ListArgs {
    target: PathBuf,
}

#[derive(clap::Args)]
struct ExplainArgs {
    target: PathBuf,
    /// Only this image (path on the data partition).
    image: Option<String>,
    /// Assumed free RAM in MiB.
    #[arg(long, default_value_t = 8192)]
    ram: u64,
    /// Assume a write-protected drive.
    #[arg(long)]
    read_only: bool,
}

#[derive(clap::Args)]
struct LogsArgs {
    target: PathBuf,
    /// Number of most recent sessions (boots and host operations) to show (0: all).
    #[arg(long, short = 'n', default_value_t = 3)]
    sessions: usize,
    /// Empty the log.
    #[arg(long)]
    clear: bool,
}

#[derive(clap::Args)]
struct CheckArgs {
    target: PathBuf,
    #[arg(long)]
    fix: bool,
}

/// A volume label: at most 11 characters (UTF-16 units, exFAT's limit),
/// none a control character. Checked before anything is written.
fn parse_label(s: &str) -> Result<String, String> {
    if s.encode_utf16().count() > 11 {
        return Err(format!("{s:?} is longer than 11 characters"));
    }
    if s.chars().any(char::is_control) {
        return Err(format!("{s:?} holds a control character"));
    }
    Ok(s.to_string())
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num, mult) = match s.char_indices().find(|(_, c)| c.is_ascii_alphabetic()) {
        Some((i, _)) => {
            let unit = s[i..].to_ascii_uppercase();
            let m: u64 = match unit.trim_end_matches("IB").trim_end_matches('B') {
                "" => 1,
                "K" => 1 << 10,
                "M" => 1 << 20,
                "G" => 1 << 30,
                "T" => 1 << 40,
                _ => return Err(format!("unknown unit in {s:?}")),
            };
            (&s[..i], m)
        }
        None => (s, 1),
    };
    let n: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("invalid size {s:?}"))?;
    let bytes = n * mult as f64;
    // `as` would turn "-1G" into 0 and "inf" into u64::MAX silently.
    if !(bytes.is_finite() && bytes >= 0.0 && bytes < u64::MAX as f64) {
        return Err(format!("invalid size {s:?}"));
    }
    Ok(bytes as u64)
}

/// Files for the ESP. `dir` is either a directory with `BOOT*.EFI` files or
/// a whole ESP tree (it contains `EFI/`), e.g. a Secure Boot bundle: shim as
/// `EFI/BOOT/BOOTX64.EFI`, multiboot signed as `EFI/BOOT/grubx64.efi`,
/// MokManager and the certificate to enroll (`ENROLLME.CER`).
fn efi_files(dir: Option<&Path>, secure_boot: bool) -> Result<Vec<(String, Vec<u8>)>> {
    let sb_dir;
    let dir = match (dir, secure_boot) {
        (Some(d), _) => Some(d),
        (None, true) => {
            sb_dir = secure_boot_bundle().context(
                "no Secure Boot bundle found: set MB_SB_DIR or pass --efi-dir \
                 (see the README, section Secure Boot)",
            )?;
            Some(sb_dir.as_path())
        }
        (None, false) => None,
    };
    let mut out = Vec::new();
    if let Some(dir) = dir {
        if dir.join("EFI").is_dir() {
            walk(dir, dir, &mut out)?;
            out.sort();
        } else {
            for name in ["BOOTX64.EFI", "BOOTIA32.EFI", "BOOTAA64.EFI", "BOOTARM.EFI"] {
                let p = dir.join(name);
                if p.exists() {
                    out.push((format!("EFI/BOOT/{name}"), std::fs::read(&p)?));
                }
            }
        }
    } else {
        for (name, data) in embedded::EMBEDDED_EFI {
            out.push((format!("EFI/BOOT/{name}"), data.to_vec()));
        }
    }
    if out.is_empty() {
        bail!("no UEFI binaries: this build embeds none, pass --efi-dir");
    }
    if secure_boot
        && !out
            .iter()
            .any(|(p, _)| p.eq_ignore_ascii_case("ENROLLME.CER"))
    {
        bail!("not a Secure Boot bundle (no ENROLLME.CER)");
    }
    Ok(out)
}

type WindowsHelper = (mb_image::windows::Helper, Vec<u8>);

/// The Windows Setup helpers: `paths`, else `windows/mbwin-*.exe` in the EFI
/// directory, else the embedded ones (none in plain cargo builds).
fn windows_helper_files(paths: &[PathBuf], efi_dir: Option<&Path>) -> Result<Vec<WindowsHelper>> {
    use mb_image::windows::HELPERS;
    let read = |p: &Path| std::fs::read(p).with_context(|| format!("{}", p.display()));
    let mut out: Vec<WindowsHelper> = Vec::new();
    for p in paths {
        let exe = read(p)?;
        let helper = pe_machine(&exe)
            .and_then(|m| HELPERS.into_iter().find(|h| h.machine == m))
            .with_context(|| format!("{}: not a Windows program", p.display()))?;
        if out.iter().any(|(h, _)| *h == helper) {
            bail!("{}: a second {}", p.display(), helper.file);
        }
        out.push((helper, exe));
    }
    if out.is_empty()
        && let Some(dir) = efi_dir.map(|d| d.join("windows"))
    {
        for h in HELPERS {
            let p = dir.join(h.file);
            if p.exists() {
                out.push((h, read(&p)?));
            }
        }
    }
    if out.is_empty() {
        for h in HELPERS {
            let mut all = embedded::EMBEDDED_WINHELPERS.iter();
            if let Some((_, exe)) = all.find(|(name, _)| *name == h.file) {
                out.push((h, exe.to_vec()));
            }
        }
    }
    Ok(out)
}

/// The machine type of a PE image.
fn pe_machine(exe: &[u8]) -> Option<u16> {
    let mut padded = exe.to_vec();
    padded.resize(exe.len().next_multiple_of(512), 0);
    let mut dev = mb_blockdev::RamDevice::new(padded, 512);
    let info = mb_image::content::probe_efi(&mut dev, exe.len() as u64);
    info.ok().map(|i| i.machine)
}

/// Writes the helpers to the data partition; returns the log line.
fn install_windows_helpers<D: mb_blockdev::BlockDevice>(
    fs: &mut mb_fs::DataFs<D>,
    helpers: &[WindowsHelper],
) -> Result<String> {
    if helpers.is_empty() {
        println!(
            "note: this build has no Windows Setup helper (Windows ISOs will not find their files)"
        );
        return Ok("no Windows Setup helper in this build".into());
    }
    let mut log = Vec::new();
    for (h, exe) in helpers {
        mb_image::windows::install_helper(fs, h, exe).map_err(|e| anyhow::anyhow!(e))?;
        println!("installed the Windows Setup helper ({})", h.path());
        log.push(format!("{} ({} bytes)", h.path(), exe.len()));
    }
    Ok(format!("Windows Setup helper: {}", log.join(", ")))
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
    walk_inner(root, dir, 0, out)
}

fn walk_inner(root: &Path, dir: &Path, depth: u32, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
    if depth > 16 {
        bail!("directory tree too deep under {}", root.display());
    }
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        let meta = std::fs::metadata(&p)?;
        if meta.is_dir() {
            if e.file_type()?.is_symlink() {
                continue;
            }
            if dir == root
                && (e.file_name().eq_ignore_ascii_case("windows")
                    || e.file_name().eq_ignore_ascii_case("bios"))
            {
                continue;
            }
            walk_inner(root, &p, depth + 1, out)?;
        } else if meta.is_file() {
            let rel = p.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            out.push((rel, std::fs::read(&p)?));
        }
    }
    Ok(())
}

/// Installed Secure Boot bundle: `$MB_SB_DIR`, else
/// `<prefix>/share/multiboot/secure-boot` next to the executable.
fn secure_boot_bundle() -> Option<std::path::PathBuf> {
    if let Some(d) = std::env::var_os("MB_SB_DIR") {
        return Some(d.into());
    }
    let exe = std::env::current_exe().ok()?;
    let d = exe.parent()?.parent()?.join("share/multiboot/secure-boot");
    d.join("EFI").is_dir().then_some(d)
}

fn confirm(what: &str) -> Result<()> {
    eprint!("{what}\nType 'yes' to continue: ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    if line.trim() != "yes" {
        bail!("aborted");
    }
    Ok(())
}

fn human(n: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < units.len() {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", units[u])
}

fn now_timestamp() -> u32 {
    mb_exfat::entry::timestamp_from_unix(now_secs())
}

/// Unix time (`SOURCE_DATE_EPOCH` when set), for ext2.
fn now_unix() -> u32 {
    u32::try_from(now_secs()).unwrap_or(u32::MAX)
}

fn now_secs() -> u64 {
    std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        })
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

/// What a target must already be before a command may change it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// A drive whose ESP multiboot made (`update` rewrites it whole).
    OurEsp,
    /// A multiboot drive: its ESP, or else the boot log on its data
    /// partition.
    Multiboot,
    /// Any disk with a readable partition table (`check --fix`, which
    /// only removes multiboot's own temporary entries).
    Table,
}

/// `--any-drive`.
static ANY_DRIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Opens TARGET for a command that changes it. Before anything that
/// unmounts or locks its volumes (opening a disk for writing does, on
/// macOS and Windows), it refuses the system disk and checks, read-only,
/// that the target is what the command expects: a typo then changes or
/// unmounts nothing.
fn open_for_write(target: &Path, ss: u32, expect: Expect) -> Result<device::Target> {
    device::check_not_system_disk(target)?;
    {
        let mut t = device::open(target, false, ss)?;
        let ok = match expect {
            Expect::Table => {
                mb_gpt::Table::read(&mut t.dev).context("reading the partition table")?;
                true
            }
            Expect::OurEsp => {
                let d = drive::Drive::locate(&mut t.dev)?;
                match d.esp {
                    Some(esp) => our_esp(&mut t.dev, &d, esp.0)?,
                    None => false,
                }
            }
            Expect::Multiboot => {
                let d = drive::Drive::locate(&mut t.dev)?;
                ANY_DRIVE.load(std::sync::atomic::Ordering::Relaxed)
                    || drive::is_multiboot(&mut t.dev, &d)?
            }
        };
        if !ok {
            bail!(
                "{} is not a multiboot drive ({}); nothing was changed",
                target.display(),
                if expect == Expect::OurEsp {
                    "its EFI system partition was not made by multiboot: no MBEFI label"
                } else {
                    "no multiboot EFI system partition, no boot log; \
                     --any-drive writes to it anyway"
                }
            );
        }
    }
    device::open(target, true, ss)
}

fn run(cli: Cli) -> Result<()> {
    let ss = cli.sector_size;
    if !matches!(ss, 512 | 4096) {
        bail!("--sector-size must be 512 or 4096 (got {ss})");
    }
    ANY_DRIVE.store(cli.any_drive, std::sync::atomic::Ordering::Relaxed);
    match cli.cmd {
        Cmd::Install(a) => cmd_install(a, ss),
        Cmd::Update(a) => cmd_update(a, ss),
        Cmd::Add(a) => cmd_add(a, ss),
        Cmd::Put(a) => cmd_put(a, ss),
        Cmd::Persistence(a) => cmd_persistence(a, ss),
        Cmd::IsoOverlay(a) => cmd_iso_overlay(a),
        Cmd::Cat(a) => cmd_cat(a, ss),
        Cmd::Rm(a) => cmd_rm(a, ss),
        Cmd::List(a) => cmd_list(a, ss),
        Cmd::Explain(a) => cmd_explain(a, ss),
        Cmd::Logs(a) => cmd_logs(a, ss),
        Cmd::Check(a) => cmd_check(a, ss),
    }
}

fn cmd_install(a: InstallArgs, ss: u32) -> Result<()> {
    let InstallArgs {
        target,
        mbr,
        fs,
        data_size,
        esp_fs,
        esp_size,
        cluster_size,
        label,
        efi_dir,
        secure_boot,
        no_bios,
        bios_dir,
        windows_helper,
        seed,
        yes,
        dry_run,
        non_destructive,
    } = a;
    if matches!(fs, DataFsArg::Fat32) && !label.bytes().all(|c| c.is_ascii_graphic() || c == b' ') {
        bail!("a FAT32 label is ASCII only: {label:?}");
    }
    let helpers = windows_helper_files(&windows_helper, efi_dir.as_deref())?;
    let mut bios = if no_bios {
        None
    } else {
        biosboot::files(bios_dir.as_deref())?
    };
    let efi = efi_files(efi_dir.as_deref(), secure_boot)?;
    if !dry_run {
        device::check_not_system_disk(&target)?;
    }
    if seed.is_some() {
        drive::REPRODUCIBLE.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let stage2 = bios.as_ref().map(|(_, s)| s.len().div_ceil(512) as u64);
    let esp_size = esp_size.unwrap_or(esp_fs.default_size());
    enum Action {
        Keep(keep::Plan, String),
        Fresh(drive::Layout, String),
    }
    // Plan and confirm read-only first so aborting or a failed check never
    // unmounts/locks the target drive on macOS or Windows.
    let action = {
        let mut ro = device::open(&target, false, ss)?;
        if non_destructive {
            let plan = keep::Plan::compute(&mut ro.dev, esp_size, esp_fs, stage2)?;
            let bs = u64::from(ro.dev.block_size());
            esp::fits(
                esp_fs,
                ro.dev.block_size(),
                (plan.esp_last + 1 - plan.esp_first) * bs,
                &efi,
            )?;
            let description = plan.describe(&ro.dev);
            println!("{description}");
            if dry_run {
                return Ok(());
            }
            if !yes {
                confirm(&format!(
                    "{} will be changed (partition table, boot code{}); its files are kept, \
                     but back up what you cannot lose first.",
                    target.display(),
                    if plan.shrink_to.is_some() {
                        ", size of the data partition"
                    } else {
                        ", new partitions in free space"
                    }
                ))?;
            }
            Action::Keep(plan, description)
        } else {
            let layout =
                drive::Layout::compute(&ro.dev, data_size, esp_size, esp_fs, mbr, fs.into())?;
            let bs = u64::from(ro.dev.block_size());
            esp::fits(
                esp_fs,
                ro.dev.block_size(),
                (layout.esp_last + 1 - layout.esp_first) * bs,
                &efi,
            )?;
            let description = layout.describe(&ro.dev);
            println!("{description}");
            if dry_run {
                return Ok(());
            }
            if !yes {
                confirm(&format!("ALL DATA on {} will be erased.", target.display()))?;
            }
            Action::Fresh(layout, description)
        }
    };
    let mut t = device::open(&target, true, ss)?;
    let (description, first_part) = match action {
        Action::Keep(plan, description) => {
            let mut rnd = drive::Entropy(seed);
            plan.apply(&mut t.dev, &efi, &label, &mut rnd)?;
            if let Some(why) = &plan.bios_blocker {
                println!("note: no legacy BIOS boot code: {why}");
            }
            if plan.bios_blocker.is_some() {
                bios = None;
            }
            (description, plan.first_part)
        }
        Action::Fresh(layout, description) => {
            let cluster = cluster_size
                .map(u32::try_from)
                .transpose()
                .context("cluster size too large")?;
            drive::install(&mut t.dev, &layout, &efi, &label, cluster, seed)?;
            (description, layout.data_first)
        }
    };
    let bios_note = match &bios {
        Some((mbr, stage2)) if t.dev.block_size() == 512 => {
            println!("installing the legacy BIOS boot code");
            biosboot::install(&mut t.dev, mbr, stage2, first_part)?;
            format!("legacy BIOS boot code installed ({} bytes)", stage2.len())
        }
        Some(_) => {
            println!("note: no legacy BIOS boot on a drive with 4K sectors");
            "no legacy BIOS boot (4K sectors)".into()
        }
        None => "no legacy BIOS boot code".into(),
    };
    let mut lines: Vec<String> = description
        .lines()
        .map(|l| format!("layout: {l}"))
        .collect();
    lines.push(format!(
        "ESP: {}{}",
        efi.iter()
            .map(|(p, d)| format!("{p} ({} bytes)", d.len()))
            .collect::<Vec<_>>()
            .join(", "),
        if secure_boot {
            " [Secure Boot bundle]"
        } else {
            ""
        }
    ));
    lines.push(bios_note);
    let d = drive::Drive::locate(&mut t.dev)?;
    let mut fs = d.open_data(&mut t.dev)?;
    if non_destructive && drive::read_log(&mut fs)?.is_none() {
        drive::create_log(&mut fs)?;
        fs.sync()?;
    }
    lines.push(install_windows_helpers(&mut fs, &helpers)?);
    fs.sync()?;
    let what = if non_destructive {
        "install --non-destructive"
    } else {
        "install"
    };
    drive::log_host(&mut fs, what, &lines);
    let shown_label = fs.label().to_string();
    drop(fs);
    device::reread_partitions(&t);
    println!(
        "done: {} is ready; copy .iso files onto the {shown_label:?} partition",
        target.display()
    );
    Ok(())
}

/// Whether the ESP at `start` may be rewritten whole: multiboot made it
/// (MBEFI label), or, on a drive whose data partition has multiboot's boot
/// log, an interrupted update left it without a file system, or it is the
/// GPT partition multiboot named MBEFI (a repair by fsck may have dropped
/// the label of an interrupted update).
fn our_esp(dev: &mut impl BlockDevice, d: &drive::Drive, start: u64) -> Result<bool> {
    if esp::is_ours(dev, start)? {
        return Ok(true);
    }
    if d.esp_name != drive::ESP_NAME && !esp::is_unformatted(dev, start)? {
        return Ok(false);
    }
    let Ok(mut fs) = d.open_data(dev) else {
        return Ok(false);
    };
    Ok(fs.lookup(mb_journal::PATH).is_ok())
}

fn cmd_update(a: UpdateArgs, ss: u32) -> Result<()> {
    let UpdateArgs {
        target,
        efi_dir,
        secure_boot,
        bios_dir,
        windows_helper,
    } = a;
    let efi = efi_files(efi_dir.as_deref(), secure_boot)?;
    let helpers = windows_helper_files(&windows_helper, efi_dir.as_deref())?;
    let mut t = open_for_write(&target, ss, Expect::OurEsp)?;
    let d = drive::Drive::locate(&mut t.dev)?;
    let esp = d.esp.context("no multiboot ESP found")?;
    // The ESP is rewritten whole: never one multiboot did not make
    // (another system's, on a disk that also has an exFAT or FAT32
    // partition).
    if !our_esp(&mut t.dev, &d, esp.0)? {
        bail!(
            "{} is not a multiboot drive: its EFI system partition (at byte {}) \
             was not made by multiboot (no MBEFI label); nothing was changed",
            target.display(),
            esp.0
        );
    }
    // The same type and serial number (an ESP left without a file system
    // by an interrupted update: FAT16 if it fits).
    let fs = esp::rewrite_fs(&mut t.dev, esp.0, esp.1)?;
    let id = esp::volume_id(&mut t.dev, esp.0)?;
    esp::write(&mut t.dev, esp.0, esp.1, id, fs, &efi)?;
    println!("updated {} file(s) on the ESP", efi.len());
    let mut lines = vec![format!(
        "ESP updated: {}",
        efi.iter()
            .map(|(p, d)| format!("{p} ({} bytes)", d.len()))
            .collect::<Vec<_>>()
            .join(", ")
    )];
    if let Some(sig) = drive::ensure_pmbr_signature(&mut t.dev)? {
        println!("protective MBR: disk signature {sig:08x} (was 0)");
        lines.push(format!("protective MBR disk signature set to {sig:08x}"));
    }
    if let Some((mbr, stage2)) = biosboot::files(bios_dir.as_deref())?
        && t.dev.block_size() == 512
    {
        // Replace multiboot's own boot code; else install it only
        // where `install` would have (a non-destructive install
        // leaves a gap in use, e.g. another boot loader, alone).
        let table = mb_gpt::Table::read(&mut t.dev)?;
        let first = biosboot::first_partition(&table);
        let sectors = stage2.len().div_ceil(512) as u64;
        let blocker = if biosboot::installed(&mut t.dev, None)?.is_some() {
            (biosboot::STAGE2_LBA + sectors > first)
                .then(|| "no room before the first partition".to_string())
        } else {
            biosboot::gap_blocker(&mut t.dev, &table, first, sectors)?
        };
        match blocker {
            None => {
                biosboot::install(&mut t.dev, &mbr, &stage2, first)?;
                println!("updated the legacy BIOS boot code");
                lines.push(format!(
                    "legacy BIOS boot code updated ({} bytes)",
                    stage2.len()
                ));
            }
            Some(why) => {
                println!("note: legacy BIOS boot code not installed: {why}");
                lines.push(format!("legacy BIOS boot code not installed: {why}"));
            }
        }
    }
    let mut fs = d.open_data(&mut t.dev)?;
    lines.push(install_windows_helpers(&mut fs, &helpers)?);
    drive::log_host(&mut fs, "update", &lines);
    Ok(())
}

fn cmd_add(a: AddArgs, ss: u32) -> Result<()> {
    let AddArgs {
        target,
        files,
        dest,
        force,
    } = a;
    let mut t = open_for_write(&target, ss, Expect::Multiboot)?;
    let d = drive::Drive::locate(&mut t.dev)?;
    let mut fs = d.open_data(&mut t.dev)?;
    fs.set_timestamp(now_timestamp());
    let mut lines = Vec::new();
    for f in &files {
        drive::add_file(&mut fs, f, &dest, force)?;
        fs.sync()?;
        let size = std::fs::metadata(f).map(|m| m.len()).unwrap_or(0);
        let name = f.file_name().unwrap_or_default().to_string_lossy();
        lines.push(format!(
            "added {}/{name} ({size} bytes, contiguous)",
            dest.trim_end_matches('/')
        ));
    }
    drive::log_host(&mut fs, "add", &lines);
    Ok(())
}

fn cmd_put(a: PutArgs, ss: u32) -> Result<()> {
    let PutArgs { target, src, path } = a;
    let data = if src.as_os_str() == "-" {
        let mut v = Vec::new();
        std::io::stdin().read_to_end(&mut v)?;
        v
    } else {
        std::fs::read(&src)?
    };
    let mut t = open_for_write(&target, ss, Expect::Multiboot)?;
    let d = drive::Drive::locate(&mut t.dev)?;
    let mut fs = d.open_data(&mut t.dev)?;
    fs.set_timestamp(now_timestamp());
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", &path));
    let mut dirnode = fs.mkdir_all(dir)?;
    if let Err(e) = fs
        .replace_file(&mut dirnode, name, &data)
        .with_context(|| format!("writing {path}"))
    {
        let _ = fs.sync();
        return Err(e);
    }
    fs.sync()?;
    drive::log_host(
        &mut fs,
        "put",
        &[format!("wrote {path} ({} bytes)", data.len())],
    );
    Ok(())
}

fn cmd_persistence(a: PersistenceArgs, ss: u32) -> Result<()> {
    let PersistenceArgs {
        target,
        image,
        size,
        file,
        remove,
    } = a;
    let mut t = open_for_write(&target, ss, Expect::Multiboot)?;
    let lines = if remove {
        persistence::remove(&mut t.dev, &image, file.as_deref())?
    } else {
        let mut rnd = drive::Entropy(None);
        let uuid = rnd.guid().0;
        persistence::create(&mut t.dev, &image, size, file.as_deref(), uuid, now_unix())?
    };
    let d = drive::Drive::locate(&mut t.dev)?;
    let mut fs = d.open_data(&mut t.dev)?;
    drive::log_host(&mut fs, "persistence", &lines);
    Ok(())
}

fn cmd_iso_overlay(a: IsoOverlayArgs) -> Result<()> {
    let IsoOverlayArgs { iso, out, args } = a;
    persistence::write_overlaid(&iso, &out, args.as_deref())?;
    Ok(())
}

fn cmd_cat(a: CatArgs, ss: u32) -> Result<()> {
    let CatArgs { target, path } = a;
    let mut t = device::open(&target, false, ss)?;
    let d = drive::Drive::locate(&mut t.dev)?;
    let mut fs = d.open_data(&mut t.dev)?;
    let n = fs.lookup(&path)?;
    std::io::stdout().write_all(&fs.read_to_vec(&n)?)?;
    Ok(())
}

fn cmd_rm(a: RmArgs, ss: u32) -> Result<()> {
    let RmArgs { target, path } = a;
    let mut t = open_for_write(&target, ss, Expect::Multiboot)?;
    let d = drive::Drive::locate(&mut t.dev)?;
    let mut fs = d.open_data(&mut t.dev)?;
    let n = fs.lookup(&path)?;
    fs.remove(&n)?;
    fs.sync()?;
    drive::log_host(&mut fs, "rm", &[format!("removed {path}")]);
    Ok(())
}

fn cmd_list(a: ListArgs, ss: u32) -> Result<()> {
    let ListArgs { target } = a;
    let mut t = device::open(&target, false, ss)?;
    let d = drive::Drive::locate(&mut t.dev)?;
    let mut fs = d.open_data(&mut t.dev)?;
    let cfg = drive::load_config(&mut fs);
    for f in mb_image::scan::scan(&mut fs, &cfg) {
        let facts = mb_image::scan::facts(&mut fs, &f, d.data.0);
        let label = facts.label();
        let frag = if facts.fragments == 1 {
            String::new()
        } else {
            format!(" [{} fragments]", facts.fragments)
        };
        println!("{:<50} {:>10}  {label}{frag}", f.path, human(facts.size));
    }
    Ok(())
}

fn cmd_explain(a: ExplainArgs, ss: u32) -> Result<()> {
    let ExplainArgs {
        target,
        image,
        ram,
        read_only,
    } = a;
    let mut t = device::open(&target, false, ss)?;
    let bs = mb_blockdev::BlockDevice::block_size(&t.dev);
    let d = drive::Drive::locate(&mut t.dev)?;
    println!(
        "drive: {} partition table, data partition at byte {}",
        d.table, d.data.0
    );
    let free_entries = mb_gpt::Table::read(&mut t.dev)
        .map(|t| t.free_entries())
        .ok();
    let mut fs = d.open_data(&mut t.dev)?;
    let cfg = drive::load_config(&mut fs);
    let env = EnvFacts {
        disk_block_size: bs,
        disk_writable: !read_only,
        free_ram: Some(ram.saturating_mul(1 << 20)),
        ram_disk_protocol: true,
        acpi_table_protocol: true,
        efi_machine: Some(mb_image::content::MACHINE_X64),
        free_table_entries: free_entries,
    };
    let found = mb_image::scan::scan(&mut fs, &cfg);
    let mut any = false;
    let selected: Vec<_> = found
        .into_iter()
        .filter(|f| {
            image.as_ref().is_none_or(|i| {
                fs.names_equal(i.trim_start_matches('/'), f.path.trim_start_matches('/'))
            })
        })
        .collect();
    for f in &selected {
        any = true;
        let facts = mb_image::scan::facts(&mut fs, f, d.data.0);
        println!("== {}", f.path);
        match &facts.content {
            Ok(mb_image::content::Content::Iso(iso)) => {
                println!("label:   {:?}", iso.label);
                for e in &iso.boot_entries {
                    println!(
                        "boot:    platform {:#04x} at sector {} ({} bytes)",
                        e.platform, e.load_rba, e.image_len
                    );
                }
                println!(
                    "hybrid:  mbr={} gpt={} esp={}",
                    iso.hybrid.mbr, iso.hybrid.gpt, iso.hybrid.has_esp
                );
            }
            Ok(mb_image::content::Content::Disk(disk)) => {
                println!("content: {}", disk.describe());
            }
            Ok(mb_image::content::Content::Efi(efi)) => println!(
                "content: UEFI image for {} (subsystem {})",
                mb_image::content::machine_name(efi.machine),
                efi.subsystem
            ),
            Err(e) => println!("probe:   {e}"),
        }
        println!(
            "extents: {} (disk offset {:?})",
            facts.fragments, facts.disk_offset
        );
        match plan(&facts, &env, &cfg) {
            Ok(p) => print!("{p}"),
            Err(e) => println!("NOT BOOTABLE: {e}"),
        }
        if let Some(file) = cfg.image(&f.path).and_then(|c| c.persistence.clone()) {
            println!("{}", persistence::explain(&mut fs, f, &file, d.data.0));
        } else if matches!(facts.content, Ok(mb_image::content::Content::Iso(_)))
            && let Some(line) = persistence::explain_quirk(&mut fs, &f.path)
        {
            println!("{line}");
        }
    }
    if !any {
        bail!("no matching image");
    }
    Ok(())
}

fn cmd_logs(a: LogsArgs, ss: u32) -> Result<()> {
    let LogsArgs {
        target,
        sessions,
        clear,
    } = a;
    let mut t = if clear {
        open_for_write(&target, ss, Expect::Multiboot)?
    } else {
        device::open(&target, false, ss)?
    };
    let d = drive::Drive::locate(&mut t.dev)?;
    let mut fs = d.open_data(&mut t.dev)?;
    if clear {
        let node = fs.lookup(mb_journal::PATH)?;
        fs.write(&node, 0, &mb_journal::Header::EMPTY.render())?;
        fs.sync()?;
        println!("boot log cleared");
        return Ok(());
    }
    let Some(bytes) = drive::read_log(&mut fs)? else {
        bail!("no boot log on this drive ({})", mb_journal::PATH);
    };
    let text = mb_journal::ordered_text(&bytes).context("the boot log header is damaged")?;
    let all = mb_journal::sessions(&text);
    if all.is_empty() {
        println!("(nothing recorded yet)");
    }
    let skip = if sessions == 0 {
        0
    } else {
        all.len().saturating_sub(sessions)
    };
    for s in &all[skip..] {
        print!("{s}");
        if !s.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

fn cmd_check(a: CheckArgs, ss: u32) -> Result<()> {
    let CheckArgs { target, fix } = a;
    let mut t = if fix {
        open_for_write(&target, ss, Expect::Table)?
    } else {
        device::open(&target, false, ss)?
    };
    let result = drive::check(&mut t.dev, fix);
    if fix {
        if let Ok(d) = drive::Drive::locate(&mut t.dev)
            && drive::is_multiboot(&mut t.dev, &d).unwrap_or(false)
            && let Ok(mut fs) = d.open_data(&mut t.dev)
        {
            let verdict = match &result {
                Ok(()) => "no problem left".to_string(),
                Err(e) => format!("{e:#}"),
            };
            drive::log_host(&mut fs, "check --fix", &[format!("check --fix: {verdict}")]);
        }
        device::reread_partitions(&t);
    }
    result?;
    Ok(())
}

#[cfg(test)]
mod tests;
