//! `multiboot persistence`: a persistence file for a live Linux image.
use anyhow::{Context, Result, bail};
use mb_blockdev::{BlockDevice, ExtentMap, ReadAt, Slice};
use mb_config::CONFIG_PATH;
use mb_image::persist::{self, Family};
use mb_image::quirks;

use crate::drive::{self, Drive};

/// Default persistence file of an image: `/persistence/<name>.dat`.
pub fn default_path(image: &str) -> String {
    let name = image.rsplit('/').next().unwrap_or(image);
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    format!("/persistence/{stem}.dat")
}

/// The image's persistence family (from its directories).
fn family_of<D: BlockDevice>(fs: &mut mb_fs::DataFs<D>, image: &str) -> Result<Family> {
    let node = fs
        .lookup(image)
        .with_context(|| format!("{image}: not found"))?;
    let len = node.data_length;
    let extents = fs.extents(&node)?;
    let mut m = ExtentMap::new(fs.device(), extents, len, 2048)?;
    persist::family(&mut m, len).map_err(|e| anyhow::anyhow!("{image}: {e}"))
}

/// Creates the file (contiguous), formats it, records it in the config.
/// Returns log lines.
pub fn create(
    dev: &mut impl BlockDevice,
    image: &str,
    size: u64,
    file: Option<&str>,
    uuid: [u8; 16],
    unix_time: u32,
) -> Result<Vec<String>> {
    let d = Drive::locate(dev)?;
    let mut fs = d.open_data(dev)?;
    fs.set_timestamp(mb_exfat::entry::timestamp_from_unix(u64::from(unix_time)));
    let mut cfg = drive::load_config_strict(&mut fs)?;
    let family = family_of(&mut fs, image)?;
    let path = file.map_or_else(|| default_path(image), String::from);
    if fs.lookup(&path).is_ok() {
        bail!("{path} exists (remove it first: multiboot persistence --remove)");
    }
    if size < mb_ext2::MIN_SIZE {
        bail!("persistence size too small (at least 8 MiB)");
    }
    if size > fs.kind().max_file_size() {
        bail!(
            "{} holds files below 4 GiB only: choose a smaller --size",
            fs.kind()
        );
    }
    let size = size / persist::FILE_ALIGN * persist::FILE_ALIGN;
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", &path));
    let mut dirnode = fs.mkdir_all(dir)?;
    println!(
        "creating {path} ({} MiB, contiguous) for {} persistence",
        size >> 20,
        family.name()
    );
    // Started on a 4 KiB disk boundary: the boot menus refuse others (see
    // `persist::prepare`). Without such a run, any run, which the check below
    // explains if it is not aligned.
    let mut node = fs
        .create_contiguous_aligned(&mut dirnode, name, size, d.data.0, persist::FILE_ALIGN)
        .or_else(|_| fs.create_contiguous(&mut dirnode, name, size))
        .with_context(|| format!("creating {path} (not enough contiguous free space?)"))?;
    let init = (|| -> Result<()> {
        fs.set_valid_length(&mut node, size)?;
        let ext = fs.extents(&node)?;
        if ext.len() != 1 {
            bail!("{path} is not contiguous");
        }
        // No aligned start exists when the cluster heap itself is not aligned
        // (a FAT32 volume formatted elsewhere): say so now rather than at boot.
        if !(d.data.0 + ext[0].disk_offset).is_multiple_of(persist::FILE_ALIGN) {
            bail!(
                "{path} would start at disk byte {}, not a multiple of {}, which the boot \
                 menus require ({}-byte clusters on this {} partition); nothing was kept",
                d.data.0 + ext[0].disk_offset,
                persist::FILE_ALIGN,
                fs.cluster_size(),
                fs.kind()
            );
        }
        // Zeroed, so the live system cannot read what deleted files left in
        // these clusters (through the ext2 free blocks).
        {
            use std::io::Write;
            let zeros = vec![0u8; 4 << 20];
            let at = ext[0].disk_offset;
            let mut done = 0u64;
            while done < size {
                let n = (size - done).min(zeros.len() as u64);
                fs.device()
                    .write_at(at + done, &zeros[..n as usize])
                    .with_context(|| format!("zeroing {path}"))?;
                done += n;
                eprint!("\rzeroing {path}: {:>3}%", done * 100 / size);
                std::io::stderr().flush().ok();
            }
            eprintln!();
        }
        let bs = u64::from(fs.device().block_size());
        println!(
            "formatting it: ext2, label {:?}{}",
            family.label(),
            if family.files().is_empty() {
                String::new()
            } else {
                format!(
                    ", with {}",
                    family
                        .files()
                        .iter()
                        .map(|f| f.0)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        );
        {
            let mut slice = Slice::new(fs.device(), ext[0].disk_offset / bs, size / bs)?;
            mb_ext2::format(
                &mut slice,
                &mb_ext2::FormatOptions {
                    label: family.label(),
                    uuid,
                    timestamp: unix_time,
                    files: family.files(),
                },
            )?;
        }
        let entry = match cfg.images.iter().position(|i| {
            fs.names_equal(
                i.path.trim_start_matches('/'),
                image.trim_start_matches('/'),
            )
        }) {
            Some(i) => &mut cfg.images[i],
            None => {
                cfg.images.push(mb_config::ImageConfig {
                    path: image.into(),
                    ..Default::default()
                });
                cfg.images.last_mut().unwrap()
            }
        };
        entry.persistence = Some(path.clone());
        write_config(&mut fs, &cfg)?;
        Ok(())
    })();
    if let Err(e) = init {
        let _ = fs.remove(&node);
        let _ = fs.sync();
        return Err(e);
    }
    fs.sync()?;
    println!("{image} now boots with persistence ({CONFIG_PATH} updated)");
    Ok(vec![
        format!("persistence for {image}: {path} ({} MiB)", size >> 20),
        format!(
            "{}: ext2 labelled {:?}, kernel argument {:?}",
            family.name(),
            family.label(),
            family.kernel_args()
        ),
    ])
}

/// What a boot would do with the image's persistence `file` (`explain`).
pub fn explain<D: BlockDevice>(
    fs: &mut mb_fs::DataFs<D>,
    image: &mb_image::scan::Found,
    file: &str,
    data_offset: u64,
) -> String {
    let found = fs.lookup(file).map_err(|e| e.to_string()).and_then(|node| {
        let ext = fs.extents(&node).map_err(|e| e.to_string())?;
        match ext.as_slice() {
            [x] if x.len >= node.data_length => Ok((x.disk_offset + data_offset, node.data_length)),
            _ => Err("not contiguous".into()),
        }
    });
    let r = fs
        .extents(&image.node)
        .map_err(|e| e.to_string())
        .and_then(|ext| {
            let len = image.node.data_length;
            let mut iso = ExtentMap::new(fs.device(), ext, len, 2048).map_err(|e| e.to_string())?;
            persist::prepare(file, found, &mut iso, len)
        });
    match r {
        Ok(p) => format!(
            "persistence: {file} ({}, {} MiB, label {:?}); {:?} added to {}",
            p.family.name(),
            p.len >> 20,
            p.family.label(),
            p.family.kernel_args(),
            p.overlay.patched.join(", ")
        ),
        Err(e) => format!("persistence: NOT USED: {e}"),
    }
}

/// Removes the image's persistence file and its config entry; without an
/// entry, a file left at its path (`file`, else the default one) by an
/// interrupted `create`.
pub fn remove(dev: &mut impl BlockDevice, image: &str, file: Option<&str>) -> Result<Vec<String>> {
    let d = Drive::locate(dev)?;
    let mut fs = d.open_data(dev)?;
    let mut cfg = drive::load_config_strict(&mut fs)?;
    let entry = cfg.images.iter_mut().find(|i| {
        fs.names_equal(
            i.path.trim_start_matches('/'),
            image.trim_start_matches('/'),
        )
    });
    let Some(path) = entry.and_then(|e| e.persistence.take()) else {
        let path = file.map_or_else(|| default_path(image), String::from);
        let Ok(n) = fs.lookup(&path) else {
            bail!("{image} has no persistence");
        };
        fs.remove(&n)?;
        fs.sync()?;
        println!("removed {path} (not in the configuration: left by an interrupted run)");
        return Ok(vec![format!("leftover persistence file {path} removed")]);
    };
    if let Ok(n) = fs.lookup(&path) {
        fs.remove(&n)?;
    }
    if let Err(e) = write_config(&mut fs, &cfg) {
        let _ = fs.sync();
        return Err(e);
    }
    fs.sync()?;
    println!("removed {path}");
    Ok(vec![format!("persistence for {image} removed ({path})")])
}

fn write_config<D: BlockDevice>(fs: &mut mb_fs::DataFs<D>, cfg: &mb_config::Config) -> Result<()> {
    let (dir, name) = CONFIG_PATH.rsplit_once('/').unwrap();
    let mut dirnode = fs.mkdir_all(dir)?;
    fs.replace_file(&mut dirnode, name, cfg.to_json().as_bytes())
        .with_context(|| format!("writing {CONFIG_PATH}"))?;
    Ok(())
}

/// `explain`: the boot quirk an ISO needs (see `mb_image::quirks`), if any.
pub fn explain_quirk<D: BlockDevice>(fs: &mut mb_fs::DataFs<D>, image: &str) -> Option<String> {
    let node = fs.lookup(image).ok()?;
    let len = node.data_length;
    let extents = fs.extents(&node).ok()?;
    let mut m = ExtentMap::new(fs.device(), extents, len, 2048).ok()?;
    match quirks::overlay(&mut m, len) {
        Ok(Some((q, ov))) => Some(format!(
            "quirk:   {}: kernel arguments {:?} added to {} (partition-window handoff)",
            q.name(),
            q.kernel_args(),
            ov.patched.join(", ")
        )),
        Ok(None) => None,
        Err(e) => Some(format!("quirk:   not checked: {e}")),
    }
}

/// `iso-overlay`: writes the image as the virtual CD shows it with the
/// image's quirk (`mb_image::quirks`) or persistence turned on (for checking
/// with other tools).
pub fn write_overlaid(
    iso: &std::path::Path,
    out: &std::path::Path,
    args: Option<&str>,
) -> Result<()> {
    let file = std::fs::File::open(iso)?;
    let len = file.metadata()?.len();
    let mut dev = mb_blockdev::FileDevice::new(file, 2048, len.div_ceil(2048) * 2048, true);
    let quirk = match args {
        Some(_) => None,
        None => quirks::overlay(&mut dev, len).map_err(anyhow::Error::msg)?,
    };
    let ov = match (quirk, args) {
        (Some((q, ov)), _) => {
            println!("{}: kernel arguments {:?}", q.name(), q.kernel_args());
            ov
        }
        (None, Some(a)) => persist::overlay(&mut dev, len, a).map_err(anyhow::Error::msg)?,
        (None, None) => {
            let a = persist::family(&mut dev, len)
                .map_err(anyhow::Error::msg)?
                .kernel_args();
            persist::overlay(&mut dev, len, &a).map_err(anyhow::Error::msg)?
        }
    };
    for p in &ov.patched {
        println!("patched {p}");
    }
    let mut o = persist::Overlaid {
        dev,
        overlay: ov,
        base_len: len,
    };
    let mut w = std::io::BufWriter::new(std::fs::File::create(out)?);
    let mut buf = vec![0u8; 2048 * 256];
    let n = o.num_blocks();
    let mut lba = 0;
    while lba < n {
        let k = (n - lba).min(256);
        let b = &mut buf[..(k * 2048) as usize];
        o.read_blocks(lba, b)?;
        std::io::Write::write_all(&mut w, b)?;
        lba += k;
    }
    std::io::Write::flush(&mut w)?;
    Ok(())
}
