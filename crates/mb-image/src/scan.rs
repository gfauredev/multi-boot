//! Image discovery on the exFAT data partition and fact gathering.
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use mb_blockdev::{BlockDevice, ExtentMap};
use mb_config::Config;
use mb_fs::{DataFs, Node};

use crate::ImageFacts;
use crate::content::{self, Content};

/// File extensions recognised as bootable images.
pub const IMAGE_EXTENSIONS: &[&str] = &["iso", "img", "efi"];

/// A directory holding a file with one of these names (case-insensitive)
/// is not searched, nor are its subdirectories (`.ventoyignore` as in
/// Ventoy, so existing drives keep their layout).
pub const IGNORE_FILES: &[&str] = &[".multibootignore", ".ventoyignore"];

/// An image found on the data partition.
#[derive(Debug, Clone)]
pub struct Found {
    /// Absolute path, `/`-separated.
    pub path: String,
    pub node: Node,
}

fn is_image(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| IMAGE_EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext)))
}

/// Recursively lists images, honouring the scan settings, sorted by path.
pub fn scan<D: BlockDevice>(fs: &mut DataFs<D>, cfg: &Config) -> Vec<Found> {
    let mut out = Vec::new();
    // Directories already searched, by first cluster: on a damaged volume
    // one can contain itself, or appear in several places.
    let mut seen = alloc::collections::BTreeSet::new();
    let mut stack = alloc::vec![(String::new(), fs.root(), 0u32)];
    while let Some((prefix, dir, depth)) = stack.pop() {
        if !seen.insert(dir.first_cluster()) {
            log::debug!("{prefix}: directory already searched (damaged volume?)");
            continue;
        }
        let Ok(entries) = fs.read_dir(&dir) else {
            continue;
        };
        if entries
            .iter()
            .any(|n| !n.is_dir() && IGNORE_FILES.iter().any(|i| i.eq_ignore_ascii_case(&n.name)))
        {
            log::debug!(
                "{}: not searched (ignore file)",
                if prefix.is_empty() { "/" } else { &prefix }
            );
            continue;
        }
        for n in entries {
            if n.name.starts_with('.')
                || cfg
                    .scan
                    .exclude
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(&n.name))
            {
                continue;
            }
            let path = format!("{prefix}/{}", n.name);
            if n.is_dir() {
                if depth < cfg.scan.max_depth {
                    stack.push((path, n, depth + 1));
                }
            } else if is_image(&n.name) && n.data_length > 0 {
                out.push(Found { path, node: n });
            }
        }
    }
    out.sort_by_key(|f| f.path.to_lowercase());
    out
}

/// Gathers facts about an image. `part_offset` is the byte offset of the
/// data partition on the disk.
pub fn facts<D: BlockDevice>(fs: &mut DataFs<D>, found: &Found, part_offset: u64) -> ImageFacts {
    let size = found.node.data_length;
    let extents = match fs.extents(&found.node) {
        Ok(e) => e,
        Err(e) => {
            return ImageFacts {
                path: found.path.clone(),
                size,
                content: Err(e.to_string()),
                fragments: 0,
                disk_offset: None,
            };
        }
    };
    let fragments = extents.len();
    let contiguous = fragments == 1 && extents[0].len == size;
    let disk_offset = contiguous.then(|| part_offset + extents[0].disk_offset);
    let ext = found
        .path
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let content = probe(fs.device(), extents, size, &ext);
    ImageFacts {
        path: found.path.clone(),
        size,
        content,
        fragments,
        disk_offset,
    }
}

/// What the file holds: `.efi` a PE image; `.iso` an ISO 9660 image;
/// `.img` an ISO 9660 image (some are) or else a disk image.
fn probe<D: BlockDevice>(
    dev: &mut D,
    extents: Vec<mb_blockdev::Extent>,
    size: u64,
    ext: &str,
) -> Result<Content, String> {
    let bs = if ext == "img" && !size.is_multiple_of(2048) {
        512
    } else {
        2048
    };
    let mut m = ExtentMap::new(&mut *dev, extents.clone(), size, bs).map_err(|e| e.to_string())?;
    match ext {
        "efi" => content::probe_efi(&mut m, size).map(Content::Efi),
        "img" => match mb_iso::probe(&mut m, size) {
            Ok(i) => Ok(Content::Iso(i)),
            Err(_) => {
                drop(m);
                let mut d = ExtentMap::new(dev, extents, size, 512).map_err(|e| e.to_string())?;
                content::probe_disk(&mut d).map(Content::Disk)
            }
        },
        _ => mb_iso::probe(&mut m, size)
            .map(Content::Iso)
            .map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mb_blockdev::RamDevice;

    fn volumes() -> [DataFs<RamDevice>; 2] {
        let mut a = RamDevice::zeroed(512, 64 * 2048);
        mb_exfat::format(&mut a, &mb_exfat::FormatOptions::default()).unwrap();
        let mut b = RamDevice::zeroed(512, 64 * 2048);
        mb_fat::format(
            &mut b,
            &mb_fat::FormatOptions {
                cluster_size: Some(512),
                label: "MBDATA".into(),
                ..Default::default()
            },
        )
        .unwrap();
        [DataFs::open(a).unwrap(), DataFs::open(b).unwrap()]
    }

    fn put(fs: &mut DataFs<RamDevice>, dir: &str, name: &str) {
        let mut d = fs.mkdir_all(dir).unwrap();
        fs.write_file(&mut d, name, b"x").unwrap();
    }

    #[test]
    fn ignore_files_hide_directories() {
        for mut fs in volumes() {
            put(&mut fs, "/", "a.iso");
            put(&mut fs, "/keep", "b.ISO");
            put(&mut fs, "/skip", "c.iso");
            put(&mut fs, "/skip", ".ventoyignore");
            put(&mut fs, "/skip/deeper", "d.iso");
            put(&mut fs, "/also", "e.iso");
            put(&mut fs, "/also", ".MultibootIgnore");
            put(&mut fs, "/notes", "f.txt");
            let paths: Vec<String> = scan(&mut fs, &Config::default())
                .into_iter()
                .map(|f| f.path)
                .collect();
            assert_eq!(paths, ["/a.iso", "/keep/b.ISO"]);
            // At the root, nothing is searched.
            put(&mut fs, "/", ".multibootignore");
            assert!(scan(&mut fs, &Config::default()).is_empty());
        }
    }

    #[test]
    fn directory_cycles_are_searched_once() {
        use mb_blockdev::ReadAt;
        let [_, mut fs] = volumes();
        put(&mut fs, "/a", "x.iso");
        // Damage: /a gets an entry "LOOP" pointing at /a itself.
        let a = fs.lookup("/a").unwrap();
        let DataFs::Fat32(f) = &mut fs else {
            unreachable!()
        };
        let root = f.cluster_offset(2).unwrap();
        let own = f.cluster_offset(a.first_cluster()).unwrap();
        let mut dir = [0u8; 512];
        f.device().read_at(root, &mut dir).unwrap();
        let at = dir
            .chunks_exact(32)
            .position(|e| &e[..11] == b"A          ")
            .unwrap();
        let mut e = [0u8; 32];
        e.copy_from_slice(&dir[at * 32..at * 32 + 32]);
        e[..11].copy_from_slice(b"LOOP       ");
        let mut sub = [0u8; 512];
        f.device().read_at(own, &mut sub).unwrap();
        let free = sub.chunks_exact(32).position(|e| e[0] == 0).unwrap();
        f.device().write_at(own + free as u64 * 32, &e).unwrap();
        let mut cfg = Config::default();
        cfg.scan.max_depth = 30;
        let paths: Vec<String> = scan(&mut fs, &cfg).into_iter().map(|f| f.path).collect();
        assert_eq!(paths, ["/a/x.iso"]);
    }
}
