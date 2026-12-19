//! Either partition table, behind one interface: what the boot menu and the
//! host tool need (find the data partition and the ESP, add and remove
//! partition windows, repair).
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use mb_blockdev::BlockDevice;

use crate::mbr::{self, Mbr};
use crate::{Gpt, Guid, ReadStatus, Result};

/// What a partition is, for multiboot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Esp,
    /// GPT basic data / MBR exFAT-NTFS: a data partition candidate.
    Data,
    Window,
    Other,
}

/// A partition of either table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// Slot in the table (0-based).
    pub index: usize,
    pub kind: Kind,
    pub first_lba: u64,
    pub blocks: u64,
    /// GPT name (empty on MBR).
    pub name: String,
    /// GPT type GUID or MBR type byte, for display.
    pub type_text: String,
}

/// A partition window to add, see [`Table::add_windows`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSpec {
    pub label: String,
    pub type_guid: Guid,
    pub unique_guid: Guid,
    pub attributes: u64,
    pub first: u64,
    pub last: u64,
}

impl WindowSpec {
    /// A plain window (read-only basic data), as for an ISO.
    pub fn plain(label: &str, unique_guid: Guid, first: u64, last: u64) -> Self {
        WindowSpec {
            label: label.into(),
            type_guid: Guid::BASIC_DATA,
            unique_guid,
            attributes: crate::attr::WINDOW,
            first,
            last,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Table {
    Gpt(Gpt, ReadStatus),
    Mbr(alloc::boxed::Box<Mbr>),
}

impl Table {
    /// Reads the table: an MBR when sector 0 holds a plausible MBR table
    /// (not a GPT's protective MBR), else the GPT.
    pub fn read(dev: &mut impl BlockDevice) -> Result<Self> {
        let mut s = vec![0u8; dev.block_size() as usize];
        dev.read_blocks(0, &mut s)?;
        if let Some(m) = Mbr::parse(&s)
            && m.is_plausible(dev.num_blocks())
        {
            return Ok(Table::Mbr(alloc::boxed::Box::new(m)));
        }
        let (g, st) = Gpt::read(dev)?;
        Ok(Table::Gpt(g, st))
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Table::Gpt(..) => "GPT",
            Table::Mbr(_) => "MBR",
        }
    }

    /// Damaged GPT copies (always `false` for MBR).
    pub fn damaged(&self) -> bool {
        match self {
            Table::Gpt(_, st) => !st.primary_ok || !st.backup_ok,
            Table::Mbr(_) => false,
        }
    }

    pub fn parts(&self) -> Vec<Part> {
        match self {
            Table::Gpt(g, _) => g
                .partitions()
                .map(|(i, p)| Part {
                    index: i,
                    kind: if p.is_window() {
                        Kind::Window
                    } else if p.type_guid == Guid::EFI_SYSTEM || p.type_guid == Guid::ESP_PARKED {
                        Kind::Esp
                    } else if p.type_guid == Guid::BASIC_DATA {
                        Kind::Data
                    } else {
                        Kind::Other
                    },
                    first_lba: p.first_lba,
                    blocks: p.num_blocks(),
                    name: p.name.clone(),
                    type_text: alloc::format!("{}", p.type_guid),
                })
                .collect(),
            Table::Mbr(m) => m
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.is_used())
                .map(|(i, e)| Part {
                    index: i,
                    kind: if m.is_window(i) {
                        Kind::Window
                    } else {
                        match e.ty {
                            mbr::TYPE_ESP => Kind::Esp,
                            mbr::TYPE_EXFAT | mbr::TYPE_FAT32_LBA | mbr::TYPE_FAT32 => Kind::Data,
                            _ => Kind::Other,
                        }
                    },
                    first_lba: u64::from(e.first_lba),
                    blocks: u64::from(e.blocks),
                    name: String::new(),
                    type_text: alloc::format!(
                        "0x{:02x}{}",
                        e.ty,
                        if e.bootable { " (active)" } else { "" }
                    ),
                })
                .collect(),
        }
    }

    /// The data partition: the one named `MBDATA` (GPT) if any, else the
    /// first data candidate. Callers check the file system.
    pub fn data_candidates(&self) -> Vec<Part> {
        let mut v: Vec<Part> = self
            .parts()
            .into_iter()
            .filter(|p| p.kind == Kind::Data)
            .collect();
        v.sort_by_key(|p| p.name != "MBDATA");
        v
    }

    /// The ESP, preferring the one named `MBEFI` (GPT).
    pub fn esp(&self) -> Option<Part> {
        let mut v: Vec<Part> = self
            .parts()
            .into_iter()
            .filter(|p| p.kind == Kind::Esp)
            .collect();
        v.sort_by_key(|p| p.name != "MBEFI");
        v.into_iter().next()
    }

    /// Gives multiboot's ESP (GPT, named `MBEFI`) the [`Guid::ESP_PARKED`]
    /// type (`park`), or its ESP type back. Returns whether it changed.
    pub fn park_esp(&mut self, park: bool) -> bool {
        let Table::Gpt(g, _) = self else {
            return false;
        };
        let (from, to) = if park {
            (Guid::EFI_SYSTEM, Guid::ESP_PARKED)
        } else {
            (Guid::ESP_PARKED, Guid::EFI_SYSTEM)
        };
        let mut changed = false;
        for e in &mut g.entries {
            if e.is_used() && e.type_guid == from && e.name == "MBEFI" {
                e.type_guid = to;
                changed = true;
            }
        }
        changed
    }

    /// Whether multiboot's ESP is parked (see [`Table::park_esp`]).
    pub fn esp_parked(&self) -> bool {
        match self {
            Table::Gpt(g, _) => g.partitions().any(|(_, p)| p.type_guid == Guid::ESP_PARKED),
            Table::Mbr(_) => false,
        }
    }

    pub fn windows(&self) -> Vec<Part> {
        self.parts()
            .into_iter()
            .filter(|p| p.kind == Kind::Window)
            .collect()
    }

    /// Adds a partition window over blocks `first..=last` (replacing any
    /// previous one). `id` makes the GPT entry's unique GUID.
    pub fn add_window(&mut self, label: &str, id: Guid, first: u64, last: u64) -> Result<()> {
        self.remove_windows();
        match self {
            Table::Gpt(g, _) => g.add_window(label, id, first, last).map(|_| ()),
            Table::Mbr(m) => m.add_window(first, last).map(|_| ()),
        }
    }

    /// Replaces any windows with these (the partitions of a disk image, a
    /// persistence file next to an ISO's window). GPT entries get the
    /// given type, unique GUID and attributes; MBR entries the window type.
    pub fn add_windows(&mut self, windows: &[WindowSpec]) -> Result<()> {
        self.remove_windows();
        for w in windows {
            match self {
                Table::Gpt(g, _) => {
                    g.add_window_as(
                        &w.label,
                        w.type_guid,
                        w.unique_guid,
                        w.attributes,
                        w.first,
                        w.last,
                    )?;
                }
                Table::Mbr(m) => {
                    m.add_window(w.first, w.last)?;
                }
            }
        }
        Ok(())
    }

    /// Entries a window could take: unused ones and existing windows.
    pub fn free_entries(&self) -> usize {
        match self {
            Table::Gpt(g, _) => g
                .entries
                .iter()
                .filter(|e| !e.is_used() || e.is_window())
                .count(),
            Table::Mbr(m) => (0..4)
                .filter(|&i| !m.entries[i].is_used() || m.is_window(i))
                .count(),
        }
    }

    pub fn remove_windows(&mut self) -> usize {
        match self {
            Table::Gpt(g, _) => g.remove_windows(),
            Table::Mbr(m) => m.remove_windows(),
        }
    }

    /// Writes the table back (both GPT copies; the MBR sector).
    pub fn write(&mut self, dev: &mut impl BlockDevice) -> Result<()> {
        match self {
            Table::Gpt(g, st) => {
                g.write(dev, false)?;
                *st = ReadStatus {
                    primary_ok: true,
                    backup_ok: true,
                };
                Ok(())
            }
            Table::Mbr(m) => m.write(dev),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Partition, mbr::Entry};
    use mb_blockdev::RamDevice;

    #[test]
    fn parks_the_esp() {
        let mut dev = RamDevice::zeroed(512, 65536);
        let mut g = Gpt::new(Guid::from_random([3; 16]), 512, 65536);
        g.add(Partition {
            type_guid: Guid::EFI_SYSTEM,
            unique_guid: Guid::from_random([5; 16]),
            first_lba: 2048,
            last_lba: 4095,
            attributes: 0,
            name: "MBEFI".into(),
        })
        .unwrap();
        g.write(&mut dev, true).unwrap();
        let mut t = Table::read(&mut dev).unwrap();
        assert!(!t.esp_parked());
        assert!(t.park_esp(true));
        assert!(!t.park_esp(true));
        t.write(&mut dev).unwrap();
        let mut t = Table::read(&mut dev).unwrap();
        assert!(t.esp_parked());
        assert_eq!(t.esp().map(|p| p.first_lba), Some(2048));
        assert!(t.park_esp(false));
        t.write(&mut dev).unwrap();
        assert!(!Table::read(&mut dev).unwrap().esp_parked());
    }

    #[test]
    fn several_typed_windows() {
        let mut dev = RamDevice::zeroed(512, 65536);
        let mut g = Gpt::new(Guid::from_random([3; 16]), 512, 65536);
        g.add(Partition {
            type_guid: Guid::BASIC_DATA,
            unique_guid: Guid::from_random([4; 16]),
            first_lba: 2048,
            last_lba: 60000,
            attributes: 0,
            name: "MBDATA".into(),
        })
        .unwrap();
        g.write(&mut dev, true).unwrap();
        let mut t = Table::read(&mut dev).unwrap();
        let free = t.free_entries();
        let w = [
            WindowSpec {
                label: "EFI".into(),
                type_guid: Guid::EFI_SYSTEM,
                unique_guid: Guid([1; 16]),
                attributes: 0,
                first: 4096,
                last: 6143,
            },
            WindowSpec {
                label: "root".into(),
                type_guid: Guid::LINUX_FS,
                unique_guid: Guid([2; 16]),
                attributes: 0,
                first: 6144,
                last: 9000,
            },
        ];
        t.add_windows(&w).unwrap();
        t.write(&mut dev).unwrap();
        let t = Table::read(&mut dev).unwrap();
        assert_eq!(t.windows().len(), 2);
        assert_eq!(t.free_entries(), free);
        // Windows are neither the ESP nor a data partition.
        assert_eq!(t.esp(), None);
        assert_eq!(t.data_candidates().len(), 1);
        let Table::Gpt(g, _) = &t else { panic!() };
        let root = g.windows().find(|p| p.type_guid == Guid::LINUX_FS).unwrap();
        assert_eq!(
            (root.unique_guid, root.name.as_str()),
            (Guid([2; 16]), "mb-window:root")
        );
        let mut t = t;
        assert_eq!(t.remove_windows(), 2);

        // MBR: windows take the spare slots.
        let mut dev = RamDevice::zeroed(512, 65536);
        let mut m = mbr::Mbr::new(9);
        m.add(mbr::Entry {
            bootable: false,
            ty: mbr::TYPE_EXFAT,
            first_lba: 2048,
            blocks: 50000,
        })
        .unwrap();
        m.write(&mut dev).unwrap();
        let mut t = Table::read(&mut dev).unwrap();
        assert_eq!(t.free_entries(), 3);
        t.add_windows(&w).unwrap();
        assert_eq!(t.windows().len(), 2);
        assert_eq!(t.free_entries(), 3);
        let mut more = w.to_vec();
        more.push(w[0].clone());
        more.push(w[0].clone());
        assert!(t.add_windows(&more).is_err());
    }

    #[test]
    fn detects_both_kinds() {
        let mut dev = RamDevice::zeroed(512, 65536);
        let mut g = Gpt::new(Guid::from_random([3; 16]), 512, 65536);
        g.add(Partition {
            type_guid: Guid::BASIC_DATA,
            unique_guid: Guid::from_random([4; 16]),
            first_lba: 2048,
            last_lba: 4095,
            attributes: 0,
            name: "MBDATA".into(),
        })
        .unwrap();
        g.write(&mut dev, true).unwrap();
        let mut t = Table::read(&mut dev).unwrap();
        assert_eq!(t.kind_name(), "GPT");
        assert_eq!(t.data_candidates()[0].first_lba, 2048);
        t.add_window("X", Guid::from_random([5; 16]), 3000, 3500)
            .unwrap();
        t.write(&mut dev).unwrap();
        let mut t = Table::read(&mut dev).unwrap();
        assert_eq!(t.windows().len(), 1);
        assert_eq!(t.remove_windows(), 1);

        let mut dev = RamDevice::zeroed(512, 65536);
        let mut m = Mbr::new(7);
        m.add(Entry {
            bootable: false,
            ty: mbr::TYPE_EXFAT,
            first_lba: 2048,
            blocks: 2048,
        })
        .unwrap();
        m.add(Entry {
            bootable: false,
            ty: mbr::TYPE_ESP,
            first_lba: 4096,
            blocks: 2048,
        })
        .unwrap();
        m.write(&mut dev).unwrap();
        let mut t = Table::read(&mut dev).unwrap();
        assert_eq!(t.kind_name(), "MBR");
        assert_eq!(t.esp().unwrap().first_lba, 4096);
        t.add_window("X", Guid::ZERO, 2100, 2200).unwrap();
        t.write(&mut dev).unwrap();
        let t = Table::read(&mut dev).unwrap();
        assert_eq!(t.windows()[0].first_lba, 2100);
        assert_eq!(t.data_candidates().len(), 1);
    }
}

#[cfg(test)]
mod props {
    use super::*;
    use crate::mbr::{Entry, Mbr};
    use mb_blockdev::RamDevice;
    use proptest::prelude::*;

    fn entry() -> impl Strategy<Value = Entry> {
        (any::<bool>(), any::<u8>(), any::<u32>(), any::<u32>()).prop_map(
            |(bootable, ty, first, blocks)| Entry {
                bootable,
                ty,
                first_lba: first,
                blocks,
            },
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// MBR serialization round-trips, boot code included.
        #[test]
        fn mbr_roundtrip(
            sig in any::<u32>(),
            code in proptest::collection::vec(any::<u8>(), 440),
            entries in proptest::array::uniform4(entry()),
        ) {
            let mut m = Mbr::new(sig);
            m.code.copy_from_slice(&code);
            // Unused entries (type 0 or no sectors) are written as zeros.
            m.entries = entries.map(|e| if e.is_used() { e } else { Entry::default() });
            let back = Mbr::parse(&m.to_sector(512)).unwrap();
            prop_assert_eq!(back, m);
        }

        /// Whatever the first sectors and the last one hold, reading the
        /// table gives a table or an error, never a panic; a table's
        /// partitions lie on the disk.
        #[test]
        fn arbitrary_disk_never_panics(
            head in proptest::collection::vec(any::<u8>(), 512 * 3),
            tail in proptest::collection::vec(any::<u8>(), 512),
            sig in any::<bool>(),
        ) {
            let blocks = 4096u64;
            let mut dev = RamDevice::zeroed(512, blocks);
            let mut head = head;
            if sig {
                head[510] = 0x55;
                head[511] = 0xAA;
                head[512..520].copy_from_slice(b"EFI PART");
            }
            dev.write_blocks(0, &head).unwrap();
            dev.write_blocks(blocks - 1, &tail).unwrap();
            if let Ok(t) = Table::read(&mut dev) {
                for p in t.parts() {
                    prop_assert!(p.first_lba + p.blocks <= blocks, "{:?}", p);
                }
                let _ = t.data_candidates();
            }
        }

        /// Adding then removing a partition window restores the table,
        /// for GPT and MBR alike.
        #[test]
        fn window_add_remove_restores(
            mbr in any::<bool>(),
            first in 50_000u64..60_000,
            len in 1u64..5000,
        ) {
            let blocks = 65_536u64;
            let mut dev = RamDevice::zeroed(512, blocks);
            if mbr {
                let mut m = Mbr::new(0x1234);
                m.add(Entry { bootable: true, ty: crate::mbr::TYPE_EXFAT, first_lba: 2048, blocks: 62_000 }).unwrap();
                m.write(&mut dev).unwrap();
            } else {
                let mut g = Gpt::new(Guid::from_random([3; 16]), 512, blocks);
                g.add(crate::Partition {
                    type_guid: Guid::BASIC_DATA,
                    unique_guid: Guid::from_random([1; 16]),
                    first_lba: 2048,
                    last_lba: 64_047,
                    attributes: 0,
                    name: "MBDATA".into(),
                })
                .unwrap();
                g.write(&mut dev, true).unwrap();
            }
            let before = dev.data().to_vec();
            let mut t = Table::read(&mut dev).unwrap();
            t.add_window("ISO", Guid::from_random([9; 16]), first, first + len - 1).unwrap();
            t.write(&mut dev).unwrap();
            let mut t = Table::read(&mut dev).unwrap();
            prop_assert_eq!(t.windows().len(), 1);
            prop_assert_eq!(t.remove_windows(), 1);
            t.write(&mut dev).unwrap();
            prop_assert!(Table::read(&mut dev).unwrap().windows().is_empty());
            if mbr {
                prop_assert_eq!(&dev.data()[..512], &before[..512]);
            }
        }
    }
}
