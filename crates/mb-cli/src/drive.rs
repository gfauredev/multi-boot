//! Drive layout, creation and inspection.
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use mb_blockdev::{BlockDevice, ReadAt, Slice};
use mb_config::{CONFIG_PATH, Config};
use mb_exfat::FormatOptions;
use mb_fs::DataFs;
use mb_gpt::mbr::{self, Mbr};
use mb_gpt::{Gpt, Guid, Partition, Table};

pub const DATA_NAME: &str = "MBDATA";
pub const ESP_NAME: &str = "MBEFI";
const MIB: u64 = 1 << 20;

/// Partition placement, in blocks.
#[derive(Debug)]
pub struct Layout {
    /// MBR partition table instead of GPT.
    pub mbr: bool,
    /// File system of the data partition.
    pub fs: mb_fs::Kind,
    pub data_first: u64,
    pub data_last: u64,
    pub esp_first: u64,
    pub esp_last: u64,
    pub esp_fs: crate::esp::EspFs,
}

impl Layout {
    /// Data partition at 1 MiB, ESP at the end of the disk, both 1 MiB aligned.
    /// With `mbr`, everything stays below 2^32 sectors (2 TiB with 512-byte
    /// sectors); the rest of a larger disk is left unused.
    pub fn compute(
        dev: &impl BlockDevice,
        data_size: Option<u64>,
        esp_size: u64,
        esp_fs: crate::esp::EspFs,
        mbr: bool,
        fs: mb_fs::Kind,
    ) -> Result<Self> {
        let bs = u64::from(dev.block_size());
        if bs == 0 || bs > MIB || !MIB.is_multiple_of(bs) {
            bail!("unsupported sector size {bs}");
        }
        let align = MIB / bs;
        let last_usable = if mbr {
            let end = dev.num_blocks().min(1 << 32);
            if end < dev.num_blocks() {
                eprintln!(
                    "note: MBR addresses at most {} GiB of this disk; the rest stays unused",
                    (end * bs) >> 30
                );
            }
            end.checked_sub(1).context("disk too small")?
        } else {
            Gpt::new(Guid::ZERO, dev.block_size(), dev.num_blocks()).last_usable
        };
        let esp_size = esp_size.max(crate::esp::min_size(esp_fs, dev.block_size()));
        if esp_size > crate::esp::max_size(esp_fs) {
            bail!("ESP too large for {}: use --esp-fs fat32", esp_fs.name());
        }
        let esp_blocks = esp_size
            .div_ceil(bs)
            .div_ceil(align)
            .checked_mul(align)
            .context("ESP size too large")?;
        let esp_last = last_usable;
        let esp_first = esp_last
            .checked_add(1)
            .and_then(|n| n.checked_sub(esp_blocks))
            .context("disk too small for the ESP")?
            / align
            * align;
        let data_first = align;
        let max_data_last = esp_first
            .checked_sub(1)
            .filter(|&m| m >= data_first)
            .context("disk too small for both the data partition and the ESP")?;
        let data_last = match data_size {
            Some(s) => {
                let blocks = s / bs / align * align;
                if blocks == 0 {
                    bail!("data partition size too small");
                }
                data_first
                    .checked_add(blocks - 1)
                    .context("data partition size too large")?
            }
            None => max_data_last,
        };
        if data_last > max_data_last {
            bail!(
                "data partition too large: at most {} MiB fit before the ESP",
                (max_data_last + 1 - data_first).saturating_mul(bs) / MIB
            );
        }
        if (data_last + 1 - data_first).saturating_mul(bs) < 32 * MIB {
            bail!("data partition must be at least 32 MiB");
        }
        Ok(Layout {
            mbr,
            fs,
            data_first,
            data_last,
            esp_first,
            esp_last,
            esp_fs,
        })
    }

    pub fn describe(&self, dev: &impl BlockDevice) -> String {
        let bs = u64::from(dev.block_size());
        let mib = |a: u64, b: u64| (b + 1 - a) * bs / MIB;
        let free = self.esp_first - self.data_last - 1;
        format!(
            "disk: {} MiB, {}-byte sectors, {}\n  {DATA_NAME:<7} {:<6} sectors {:>12}..={:<12} {:>9} MiB\n  \
             (free)        {:>9} MiB\n  {ESP_NAME:<7} ESP    sectors {:>12}..={:<12} {:>9} MiB ({})",
            dev.size() / MIB,
            bs,
            if self.mbr { "MBR" } else { "GPT" },
            self.fs.name(),
            self.data_first,
            self.data_last,
            mib(self.data_first, self.data_last),
            free * bs / MIB,
            self.esp_first,
            self.esp_last,
            mib(self.esp_first, self.esp_last),
            self.esp_fs.name(),
        )
    }
}

/// Formats `part`, the data partition, which starts at sector
/// `partition_offset` of its disk.
pub fn format_data(
    part: &mut impl BlockDevice,
    fs: mb_fs::Kind,
    label: &str,
    cluster: Option<u32>,
    serial: u32,
    partition_offset: u64,
) -> Result<()> {
    match fs {
        mb_fs::Kind::ExFat => mb_exfat::format(
            part,
            &FormatOptions {
                cluster_size: cluster,
                label: label.into(),
                serial,
                partition_offset,
            },
        )?,
        mb_fs::Kind::Fat32 => mb_fat::format(
            part,
            &mb_fat::FormatOptions {
                cluster_size: cluster,
                label: label.into(),
                serial,
                partition_offset,
                timestamp: 0,
            },
        )
        .map_err(|e| match e {
            mb_fat::Error::TooSmall => anyhow::anyhow!(
                "data partition too small for FAT32 (65525 clusters needed): make it larger \
                 or pass a smaller --cluster-size"
            ),
            e => e.into(),
        })?,
    }
    Ok(())
}

/// Gives a GPT drive's protective MBR a non-zero disk signature if it has
/// none (sticks made before it was set; see `install`). Returns it.
pub fn ensure_pmbr_signature(dev: &mut impl BlockDevice) -> Result<Option<u32>> {
    let mut m = Mbr::read(dev)?;
    if !m.is_protective() || m.disk_signature != 0 {
        return Ok(None);
    }
    m.disk_signature = Entropy(None).u32() | 1;
    m.write(dev)?;
    Ok(Some(m.disk_signature))
}

/// Deterministic or random bytes for GUIDs and serials.
pub struct Entropy(pub Option<u64>);

impl Entropy {
    fn bytes16(&mut self) -> [u8; 16] {
        let mut out = [0u8; 16];
        match &mut self.0 {
            Some(state) => {
                for chunk in out.chunks_mut(8) {
                    // splitmix64
                    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                    let mut z = *state;
                    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                    chunk.copy_from_slice(&(z ^ (z >> 31)).to_le_bytes());
                }
            }
            // The OS's random source on every platform (there is no
            // /dev/urandom on Windows).
            None => getrandom::fill(&mut out).expect("no random source"),
        }
        out
    }
    pub fn guid(&mut self) -> Guid {
        Guid::from_random(self.bytes16())
    }
    pub fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.bytes16()[..4].try_into().unwrap())
    }
}

pub fn install(
    dev: &mut impl BlockDevice,
    l: &Layout,
    efi: &[(String, Vec<u8>)],
    label: &str,
    cluster: Option<u32>,
    seed: Option<u64>,
) -> Result<()> {
    let bs = u64::from(dev.block_size());
    let mut rnd = Entropy(seed);
    // Wipe stale signatures first: at the start of each partition, and
    // before the first one, where an ISO written to the whole stick leaves
    // its volume descriptor (32 KiB). Systems would go on seeing that ISO.
    let zero = vec![0u8; MIB as usize];
    for first in [l.data_first, l.esp_first] {
        dev.write_at(first * bs, &zero)?;
    }
    dev.write_at(bs, &vec![0u8; ((l.data_first - 1) * bs) as usize])?;
    println!("writing partition table");
    if l.mbr {
        // A stale GPT would make tools (and firmware) prefer it: wipe both
        // headers.
        let sector = vec![0u8; bs as usize];
        dev.write_blocks(1, &sector)?;
        dev.write_blocks(dev.num_blocks() - 1, &sector)?;
        let mut m = Mbr::new(rnd.u32());
        let blocks32 =
            |a: u64, b: u64| u32::try_from(b + 1 - a).context("partition too large for MBR");
        // Active, for BIOSes that only boot disks with an active partition.
        m.add(mbr::Entry {
            bootable: true,
            ty: match l.fs {
                mb_fs::Kind::ExFat => mbr::TYPE_EXFAT,
                mb_fs::Kind::Fat32 => mbr::TYPE_FAT32_LBA,
            },
            first_lba: u32::try_from(l.data_first)?,
            blocks: blocks32(l.data_first, l.data_last)?,
        })?;
        m.add(mbr::Entry {
            bootable: false,
            ty: mbr::TYPE_ESP,
            first_lba: u32::try_from(l.esp_first)?,
            blocks: blocks32(l.esp_first, l.esp_last)?,
        })?;
        m.write(dev)?;
    } else {
        let mut gpt = Gpt::new(rnd.guid(), dev.block_size(), dev.num_blocks());
        gpt.add(Partition {
            type_guid: Guid::BASIC_DATA,
            unique_guid: rnd.guid(),
            first_lba: l.data_first,
            last_lba: l.data_last,
            attributes: 0,
            name: DATA_NAME.into(),
        })?;
        gpt.add(Partition {
            type_guid: Guid::EFI_SYSTEM,
            unique_guid: rnd.guid(),
            first_lba: l.esp_first,
            last_lba: l.esp_last,
            attributes: 0,
            name: ESP_NAME.into(),
        })?;
        gpt.write(dev, true)?;
        // A unique disk signature in the protective MBR (UEFI says unused,
        // zero): Windows writes zero in the protective MBR of every GPT disk
        // it initializes, and identifies some disks by it. With the stick
        // at zero too, Windows Setup finds its system disk "ambiguous"
        // (STATUS_AMBIGUOUS_SYSTEM_DEVICE) once it has set up the target.
        let mut pmbr = Mbr::read(dev)?;
        pmbr.disk_signature = rnd.u32() | 1;
        pmbr.write(dev)?;
    }

    println!("formatting ESP (FAT)");
    let (esp_start, esp_len) = (l.esp_first * bs, (l.esp_last + 1 - l.esp_first) * bs);
    crate::esp::write(dev, esp_start, esp_len, rnd.u32(), l.esp_fs, efi)?;

    println!("formatting data partition ({})", l.fs);
    let mut slice = Slice::new(&mut *dev, l.data_first, l.data_last + 1 - l.data_first)?;
    format_data(&mut slice, l.fs, label, cluster, rnd.u32(), l.data_first)?;
    let mut fs = DataFs::open(slice)?;
    create_log(&mut fs)?;
    fs.sync()?;
    dev.flush()?;
    Ok(())
}

/// Preallocates the persistent boot log (see `mb-journal`).
pub fn create_log<D: BlockDevice>(fs: &mut DataFs<D>) -> Result<()> {
    let mut dir = fs.mkdir_all(mb_journal::DIR)?;
    fs.write_file(
        &mut dir,
        mb_journal::NAME,
        &mb_journal::initial(mb_journal::DEFAULT_SIZE),
    )?;
    Ok(())
}

/// The boot log's file content, if present.
pub fn read_log<D: BlockDevice>(fs: &mut DataFs<D>) -> Result<Option<Vec<u8>>> {
    match fs.lookup(mb_journal::PATH) {
        Ok(n) => Ok(Some(fs.read_to_vec(&n)?)),
        Err(mb_fs::Error::NotFound) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Located partitions, as (byte offset, byte length).
#[derive(Debug)]
pub struct Drive {
    pub data: (u64, u64),
    pub esp: Option<(u64, u64)>,
    /// The ESP's GPT partition name (empty on MBR).
    pub esp_name: String,
    /// "GPT" or "MBR".
    pub table: &'static str,
}

/// Whether the drive is a multiboot drive: its ESP is multiboot's, or
/// its data partition has the boot log.
pub fn is_multiboot(dev: &mut impl BlockDevice, d: &Drive) -> Result<bool> {
    if let Some(esp) = d.esp
        && crate::esp::is_ours(dev, esp.0)?
    {
        return Ok(true);
    }
    let Ok(mut fs) = d.open_data(dev) else {
        return Ok(false);
    };
    Ok(fs.lookup(mb_journal::PATH).is_ok())
}

impl Drive {
    pub fn locate(dev: &mut impl BlockDevice) -> Result<Self> {
        let table = Table::read(dev).context("reading the partition table")?;
        if table.damaged() {
            eprintln!("warning: one GPT copy is damaged (run `check --fix`)");
        }
        let bs = u64::from(dev.block_size());
        let mut data = None;
        for p in table.data_candidates() {
            // An entry past the end of the disk is not the data partition.
            let Ok(mut slice) = Slice::new(&mut *dev, p.first_lba, p.blocks) else {
                continue;
            };
            if mb_fs::probe(&mut slice).is_ok() {
                let off = p
                    .first_lba
                    .checked_mul(bs)
                    .context("data partition offset overflow")?;
                let len = p
                    .blocks
                    .checked_mul(bs)
                    .context("data partition length overflow")?;
                data = Some((off, len));
                break;
            }
        }
        let data = data.context("no exFAT or FAT32 data partition found")?;
        let esp_part = table.esp();
        let esp = esp_part
            .as_ref()
            .and_then(|p| Some((p.first_lba.checked_mul(bs)?, p.blocks.checked_mul(bs)?)));
        Ok(Drive {
            data,
            esp,
            esp_name: esp_part.map(|p| p.name).unwrap_or_default(),
            table: table.kind_name(),
        })
    }

    pub fn open_data<'a, D: BlockDevice>(
        &self,
        dev: &'a mut D,
    ) -> Result<DataFs<Slice<&'a mut D>>> {
        let bs = u64::from(dev.block_size());
        let slice = Slice::new(dev, self.data.0 / bs, self.data.1 / bs)?;
        DataFs::open(slice).context("mounting the data partition")
    }
}

pub fn load_config<D: BlockDevice>(fs: &mut DataFs<D>) -> Config {
    match load_config_strict(fs) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("warning: ignoring {CONFIG_PATH}: {e:#}");
            Config::default()
        }
    }
}

/// Loads `CONFIG_PATH`, returning `Config::default()` only if the file does
/// not exist. Malformed or unreadable configs return an error so commands
/// that rewrite `config.json` do not clobber it.
pub fn load_config_strict<D: BlockDevice>(fs: &mut DataFs<D>) -> Result<Config> {
    let node = match fs.lookup(CONFIG_PATH) {
        Ok(n) => n,
        Err(mb_fs::Error::NotFound) => return Ok(Config::default()),
        Err(e) => return Err(e).with_context(|| format!("looking up {CONFIG_PATH}")),
    };
    if node.data_length > 1 << 20 {
        bail!("{CONFIG_PATH} is too large ({} bytes)", node.data_length);
    }
    let bytes = fs
        .read_to_vec(&node)
        .with_context(|| format!("reading {CONFIG_PATH}"))?;
    Config::from_json(&bytes).map_err(|e| anyhow::anyhow!("invalid {CONFIG_PATH}: {}", e.0))
}

pub fn add_file<D: BlockDevice>(
    fs: &mut DataFs<D>,
    src: &Path,
    dest: &str,
    force: bool,
) -> Result<()> {
    use std::io::Read;
    let name = src
        .file_name()
        .context("source has no file name")?
        .to_string_lossy()
        .to_string();
    // Checked before opening: Windows refuses to open a directory
    // ("Access is denied").
    let opening = || format!("opening {}", src.display());
    if !std::fs::metadata(src).with_context(opening)?.is_file() {
        bail!("{} is not a regular file", src.display());
    }
    let mut f = std::fs::File::open(src).with_context(opening)?;
    let meta = f.metadata()?;
    let size = meta.len();
    if size > fs.kind().max_file_size() {
        bail!(
            "{name} is {} MiB: a FAT32 data partition holds files below 4 GiB \
             (use an exFAT drive, `install --fs exfat`, the default)",
            size.div_ceil(MIB)
        );
    }
    let shown = format!("{}/{name}", dest.trim_end_matches('/'));
    let mut dir = fs.mkdir_all(dest)?;
    let old = match fs.find(&dir, &name) {
        Ok(_) if !force => bail!("{shown} already exists (use --force to replace)"),
        Ok(old) if old.is_dir() => bail!("{shown} is a directory"),
        Ok(old) => Some(old),
        Err(mb_fs::Error::NotFound) => None,
        Err(e) => return Err(e.into()),
    };
    let no_space = |e: mb_fs::Error| match e {
        mb_fs::Error::NoSpace => anyhow::anyhow!(
            "not enough contiguous free space for {name} ({} MiB){}",
            size.div_ceil(MIB),
            if old.is_some() {
                "; the old file is kept"
            } else {
                ""
            }
        ),
        e => e.into(),
    };
    // Checked before the old file goes, so a failed replacement keeps it.
    fs.ensure_room(old.as_ref(), size).map_err(no_space)?;
    if let Some(old) = &old {
        fs.remove(old)?;
    }
    let mut node = fs
        .create_contiguous(&mut dir, &name, size)
        .map_err(no_space)?;
    let copy = (|| -> Result<()> {
        let mut buf = vec![0u8; 4 << 20];
        let mut off = 0u64;
        while off < size {
            let want = (size - off).min(buf.len() as u64) as usize;
            let n = f.read(&mut buf[..want])?;
            if n == 0 {
                bail!("{} shrank while copying", src.display());
            }
            fs.write(&node, off, &buf[..n])?;
            off += n as u64;
            eprint!("\r{name}: {:>3}%", off * 100 / size.max(1));
            std::io::stderr().flush().ok();
        }
        fs.set_valid_length(&mut node, size)?;
        Ok(())
    })();
    if let Err(e) = copy {
        let _ = fs.remove(&node);
        let _ = fs.sync();
        return Err(e);
    }
    eprintln!("\r{name}: done ({} MiB, contiguous)", size.div_ceil(MIB));
    Ok(())
}

pub fn check(dev: &mut impl BlockDevice, fix: bool) -> Result<()> {
    let mut problems = 0;
    let mut table = Table::read(dev)?;
    match &table {
        Table::Gpt(_, st) => println!(
            "GPT: primary {} backup {}",
            ok(st.primary_ok),
            ok(st.backup_ok)
        ),
        Table::Mbr(_) => println!("MBR partition table"),
    }
    let windows = table.windows();
    for w in &windows {
        println!(
            "stale partition window: #{} {} (sectors {} + {})",
            w.index + 1,
            w.name,
            w.first_lba,
            w.blocks
        );
    }
    let parked = table.esp_parked();
    if parked {
        println!(
            "ESP parked (type changed for a Windows Setup; restored at the next multiboot start)"
        );
    }
    if !windows.is_empty() || parked || table.damaged() {
        if fix {
            table.remove_windows();
            table.park_esp(false);
            table.write(dev)?;
            println!("fixed: partition table rewritten");
        } else {
            problems += 1;
        }
    }
    match crate::biosboot::installed(
        dev,
        crate::biosboot::files(None)?
            .as_ref()
            .map(|f| f.0.as_slice()),
    )? {
        Some(n) => println!("BIOS boot: installed (stage 2: {n} sectors)"),
        None => println!("BIOS boot: not installed (UEFI only)"),
    }
    let d = Drive::locate(dev)?;
    let ours = is_multiboot(dev, &d)?;
    match d.esp {
        Some((s, l)) => match crate::esp::list_boot(dev, s, l) {
            Ok((fs, files)) => {
                println!("ESP: {} MiB, {}", l / MIB, fs.name());
                for (n, sz) in files {
                    println!("ESP: EFI/BOOT/{n} ({sz} bytes)");
                }
            }
            Err(e) => {
                println!("ESP: unreadable: {e}");
                problems += 1;
            }
        },
        None => {
            println!("ESP: missing");
            problems += 1;
        }
    }
    let mut fs = d.open_data(dev)?;
    println!(
        "data: {} label {:?}, cluster {} bytes",
        fs.kind(),
        fs.label(),
        fs.cluster_size()
    );
    if fs.was_dirty() {
        println!("warning: data partition is marked dirty (uncleanly unmounted)");
    }
    match fs.lookup(mb_journal::PATH) {
        Ok(n) if n.data_length == n.valid_data_length && fs.extents(&n)?.len() == 1 => {
            println!("boot log: {} KiB", n.data_length >> 10);
        }
        Ok(_) => {
            println!(
                "boot log: {} is not contiguous or not fully valid",
                mb_journal::PATH
            );
            problems += 1;
        }
        Err(mb_fs::Error::NotFound) if fix && ours => {
            create_log(&mut fs)?;
            fs.sync()?;
            println!("fixed: boot log created");
        }
        Err(mb_fs::Error::NotFound) => {
            println!("boot log: missing (created by `check --fix` or at the next boot)");
        }
        Err(e) => return Err(e.into()),
    }
    let helper = format!(
        "{}/{}",
        mb_image::windows::HELPER_DIR,
        mb_image::windows::HELPER_X64
    );
    match fs.lookup(&helper) {
        Ok(n) => println!("Windows Setup helper: {} KiB", n.data_length >> 10),
        Err(_) => println!("Windows Setup helper: missing (installed by `multiboot update`)"),
    }
    if mb_image::windows::pending(&mut fs) {
        if fix {
            let gone = mb_image::windows::cleanup(&mut fs).map_err(|e| anyhow::anyhow!(e))?;
            println!("fixed: removed the temporary {}", gone.join(", "));
        } else {
            println!(
                "temporary Windows answer file left by a boot: {} (removed at the next boot or by `check --fix`)",
                mb_image::windows::ANSWER_PATH
            );
            problems += 1;
        }
    }
    let cfg = load_config(&mut fs);
    for f in mb_image::scan::scan(&mut fs, &cfg) {
        let facts = mb_image::scan::facts(&mut fs, &f, d.data.0);
        if facts.fragments != 1 {
            println!(
                "fragmented: {} ({} extents): partition-window handoff unavailable",
                f.path, facts.fragments
            );
        }
    }
    if problems > 0 {
        bail!("{problems} problem(s) found");
    }
    println!("ok");
    Ok(())
}

fn ok(b: bool) -> &'static str {
    if b { "ok" } else { "DAMAGED" }
}

/// Reproducible mode (`install --seed`): host log entries carry neither
/// the wall-clock time (`SOURCE_DATE_EPOCH` or 0 instead) nor the command
/// line, so that the same inputs give the same image.
pub static REPRODUCIBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records a host-side operation (install, add, update, fix…) in the
/// drive's boot log, as a session of its own: the log then tells
/// everything that happened to the drive, in order. Best effort.
pub fn log_host<D: BlockDevice>(fs: &mut DataFs<D>, what: &str, lines: &[String]) {
    if let Err(e) = try_log_host(fs, what, lines) {
        eprintln!("note: not recorded in the boot log: {e:#}");
    }
}

fn try_log_host<D: BlockDevice>(fs: &mut DataFs<D>, what: &str, lines: &[String]) -> Result<()> {
    if !load_config(fs).log {
        return Ok(());
    }
    let Ok(node) = fs.lookup(mb_journal::PATH) else {
        return Ok(());
    };
    let (date, time) = utc_now();
    let command = if REPRODUCIBLE.load(std::sync::atomic::Ordering::Relaxed) {
        "(omitted: reproducible mode)".to_string()
    } else {
        std::env::args().collect::<Vec<_>>().join(" ")
    };
    let mut body = format!(
        "{time} INFO  host: {} {}, command: {command}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    for l in lines {
        body += &format!("{time} INFO  {l}\n");
    }
    let title = format!(
        "{date} {time} multiboot {} (host: {what})",
        env!("CARGO_PKG_VERSION")
    );
    // As the menus do: through the file's one extent, reading only the
    // header and writing only what changes.
    let ext = fs.extents(&node)?;
    let bs = u64::from(fs.device().block_size());
    if let [e] = ext.as_slice()
        && e.disk_offset.is_multiple_of(bs)
        && e.len.is_multiple_of(bs)
        && e.len == node.data_length
        && node.valid_data_length == node.data_length
    {
        let dev = Slice::new(fs.device(), e.disk_offset / bs, e.len / bs)?;
        mb_journal::Journal::open(dev, e.len)
            .and_then(|mut j| j.append_session(&title, &body))
            .map_err(|e| anyhow::anyhow!("writing the log: {e}"))?;
        fs.sync()?;
        return Ok(());
    }
    // Another layout (copied by another tool): the whole file in memory.
    let mut file = fs.read_to_vec(&node)?;
    let changed = mb_journal::append_session_in(&mut file, &title, &body)
        .map_err(|e| anyhow::anyhow!("writing the log: {e:?}"))?;
    if let Some(r) = changed {
        fs.write(&node, r.start as u64, &file[r])?;
        fs.sync()?;
    }
    Ok(())
}

/// Current UTC date and time, as "YYYY-MM-DD" and "HH:MM:SS".
fn utc_now() -> (String, String) {
    let secs = if REPRODUCIBLE.load(std::sync::atomic::Ordering::Relaxed) {
        std::env::var("SOURCE_DATE_EPOCH")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    } else {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    };
    mb_journal::utc(secs)
}
