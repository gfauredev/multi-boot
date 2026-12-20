# Multiboot

<!--toc:start-->

- [Usage](#usage)
  - [Boot Log (Bug Reports)](#boot-log-bug-reports)
  - [Menu Text Size](#menu-text-size)
- [Secure Boot](#secure-boot)
  - [Your Own Key](#your-own-key)
  - [Images](#images)
  - [Firmware](#firmware)
- [Development](#development)
  - [Releasing](#releasing)
- [Reference](#reference)

<!--toc:end-->

Minimal Ventoy alternative, pure Rust, Nix build. Copy ISO files onto a USB
drive and boot any of them from a menu, with UEFI (Secure Boot included) or
legacy BIOS, **as if each had been written to the drive directly**.

- GPT or MBR partition table
- exFAT or FAT32 data partition storing bootable images
- UEFI and legacy BIOS supported
  - 16 MiB FAT16 EFI System Partition holding the EFI app (FAT32 optional)
  - Disk first sectors holding the BIOS boot code
- `.iso`, `.img`, `.efi` bootable images supported
  - Linux, BSDs, Windows, MemTest86…
  - El Torito diskette images (floppy emulation, BIOS) such as FreeDOS's
- Secure Boot supported (Microsoft-signed shim, your own key enrolled once)
- Linux, macOS, Windows simple CLI
- Auto persistence supported for Debian, Arch Linux, some derivatives

## Usage

```bash
multiboot install /dev/sdX                   # erases the whole drive
```

```bash
multiboot install /dev/sdX --data-size 64G   # leave the rest free
```

```bash
multiboot add /dev/sdX ~/some.iso            # contiguous copy
```

> Copying ISOs with usual method (file manager, `cp`) also works, but fragmented
> files can only use the RAM disk handoff (`multiboot check` detects them)

```bash
multiboot install /dev/sdX --non-destructive  # keep the stick's files
```

> Free space is used first: the ESP goes there, with a new exFAT data partition
> before it when there is room (1 GiB or more next to an existing exFAT/FAT32
> partition). Otherwise that partition holds the images and, with no free space
> for the ESP, gives up the free end of its file system for it

```bash
multiboot install /dev/sdX --mbr      # MBR partition table (older PCs)
```

```bash
multiboot install /dev/sdX --fs fat32 # FAT32 data partition (defaults to exFAT)
```

```bash
multiboot install /dev/sdX --esp-fs fat32 # 64 MiB FAT32 ESP (defaults to 16 MiB FAT16)
```

> FAT16 holds the EFI apps (about 1.5 MiB, 5 MiB with Secure Boot); the UEFI
> specification allows it on removable media. FAT32, for firmware that reads
> only FAT32, needs at least 33 MiB (about 260 MiB on 4 KiB-sector drives).
> `--esp-size` sets either size; `update` keeps the ESP's type

```sh
multiboot persistence /dev/sdX /isos/ubuntu.iso --size 8G # creates `/persistence/ubuntu.dat`
```

### Boot Log (Bug Reports)

Every boot writes a detailed log to `/multiboot/log.txt` on the data partition.

```bash
multiboot logs /dev/sdX # read last 3 sessions; -n 0 for all
```

### Menu Text Size

On UEFI, the menu draws its own text, sized for about 50 lines on the screen (24
px on 1080p, 32 px on 1440p, 2256x1504 or 1600p, 48 px on 4K); on screens 1000
px tall or less, the firmware's console stays. `text_height` in
`/multiboot/config.json` sets it in pixels (20, 24, 32 or a multiple), `0` keeps
the firmware's:

```bash
echo '{"text_height": 32}' > config.json && multiboot put /dev/sdX config.json /multiboot/config.json
```

## Secure Boot

```text
firmware (db: Microsoft UEFI CA) -> shim (signed by Microsoft) -> multiboot (MOK) -> image's loader (db or MOK)
```

```bash
multiboot install /dev/sdX --secure-boot  # the release's bundle (Flatpak, or MB_SB_DIR=unzipped secure-boot.zip)
```

On the first boot, shim does not know multiboot's key yet and starts MokManager:
_Enroll key from disk_, the stick's EFI partition, `ENROLLME.CER`, _Continue_,
_Yes_, reboot. Once; or from a running Linux:
`sudo mokutil --import ENROLLME.CER`, then confirm in MokManager at the next
boot. Enrolling a certificate trusts everything signed by its key.

### Your Own Key

Trust only what you signed, rather than the release's key:

```bash
nix run .#sb-keygen -- ~/sb-keys     # key.pem (keep it off the stick), cert.pem, cert.der
```

```bash
nix run .#sign-bundle -- ~/sb-keys/key.pem ~/sb-keys/cert.pem ./sb-bundle
```

```bash
multiboot install /dev/sdX --secure-boot --efi-dir ./sb-bundle   # or: multiboot update … (keeps the images)
```

Then enroll its `ENROLLME.CER` (your `cert.der`) as above.

### Images

Under Secure Boot, shim checks each image's loader against the firmware's `db`
and the MOK list.

- **Signed by Microsoft**: Windows, and distributions booting through a
  Microsoft-signed shim (Ubuntu, Fedora, Debian, openSUSE, RHEL, Rocky,
  AlmaLinux…) boot as they are.
- **Signed by someone else** (a distribution's own key): enroll its certificate
  as a MOK (MokManager's _Enroll key from disk_, or `mokutil --import`).
- **Unsigned** (Arch Linux, the BSDs, Memtest86+…): sign it with your key,
  already enrolled. An `.efi` image:
  `nix run .#sign-efi -- ~/sb-keys/key.pem ~/sb-keys/cert.pem tool.efi tool-signed.efi`,
  then `multiboot add`. An ISO carries its loader inside
  (`\EFI\BOOT\BOOTX64.EFI` and the El Torito EFI image): rebuild it with its
  loader signed by your key, or turn Secure Boot off to boot it.

### Firmware

- Secure Boot on, in its standard (Microsoft keys) mode. On PCs that do not
  trust third-party Microsoft-signed loaders by default (Secured-core PCs, some
  Lenovo and Surface), enable _Allow Microsoft 3rd Party UEFI CA_ (or similar),
  which shim needs.
- Alternatively, own the firmware's keys: in setup mode (clear the keys in the
  firmware setup), `sbctl create-keys && sbctl enroll-keys --microsoft` keeps
  Microsoft's certificates (Windows, shim, graphics option ROMs) next to yours.
  Images signed with an `sbctl` key are then in `db` and need no MOK; multiboot
  still goes through shim.
- `multiboot logs /dev/sdX` shows the Secure Boot state the menu found, and any
  image Secure Boot refused.

## Development

```bash
nix develop          # toolchain with UEFI targets, QEMU, OVMF, fsck tools
```

Linux (x86_64, aarch64) and macOS on Apple silicon (nixpkgs no longer supports
Intel Macs): `nix run github:gfauredev/multi-boot -- --help` runs the CLI, with
every boot binary; on macOS the development shell has QEMU without KVM or OVMF
(`nix run .#qemu` emulates the PC with QEMU's own UEFI firmware, without Secure
Boot), and the boot tests, firmware and Secure Boot tools need Linux.

```bash
cargo test           # host crates
```

```bash
cargo build -p mb-efi --target x86_64-unknown-uefi
```

```bash
nix flake check      # everything, including QEMU/KVM boot tests
```

Besides unit and boot tests: real current ISOs booted in CI, the command line
end to end on Linux, macOS and Windows, power cuts at every write, fuzzing and
mutation testing ([TESTING.md](TESTING.md)).

```bash
nix run .#qemu -- disk.img   # boot a drive image in QEMU + OVMF (--bios, --secure-boot, --target DISK)
```

```bash
ci/local.sh doctor           # then: ci/local.sh ci, ci/local.sh iso win11 bios, ...
```

### Releasing

The version lives in `Cargo.toml` (`[workspace.package]`); `ci/version.sh`
copies it to `Cargo.lock` and the AppStream metainfo. A pushed SemVer tag naming
it releases it (`.github/workflows/cd.yml`, run only for such tags), once the
whole pipeline (every real ISO included) passes for it:

```bash
ci/version.sh bump minor     # or: ci/version.sh set 1.2.0; ci/version.sh check
```

```bash
git commit -am "Release $(ci/version.sh)" && git tag "v$(ci/version.sh)" && git push origin HEAD "v$(ci/version.sh)"
```

`vX.Y.Z-rc.1` makes a pre-release. Releases are immutable (enable it in
Settings, General, Releases): a published version is never replaced, fix forward
with the next one. Kept: the newest release of each of the last 8 major versions
and of the last 4 minor versions, and the last 2 releases; older releases are
deleted, their tags kept.

## Reference

**Firmware and boot process**

- [UEFI Specification 2.11](https://uefi.org/specs/UEFI/2.11/): boot manager,
  `LoadImage`/`StartImage`, device paths, Block I/O, Simple File System,
  [media access and the RAM disk protocol](https://uefi.org/specs/UEFI/2.11/13_Protocols_Media_Access.html).
- [UEFI Platform Initialization (PI) Specification 1.9](https://uefi.org/specs/PI/1.9/):
  how firmware is built (DXE drivers, dispatch).
- [ACPI Specification 6.5](https://uefi.org/specs/ACPI/6.5/): tables, including
  NFIT (persistent memory, used by the RAM disk handoff).
- [TianoCore EDK II](https://github.com/tianocore/edk2): the reference UEFI
  implementation;
  [OVMF](https://github.com/tianocore/edk2/blob/master/OvmfPkg/README) (the
  virtual machine firmware used in the tests) and
  [RamDiskDxe](https://github.com/tianocore/edk2/tree/master/MdeModulePkg/Universal/Disk/RamDiskDxe).
- [uefi-rs](https://rust-osdev.github.io/uefi-rs/): the Rust UEFI crate and its
  guide.
- [UEFI boot: how does that actually work, then?](https://www.happyassassin.net/posts/2014/01/25/uefi-boot-how-does-that-actually-work-then/)
  (Adam Williamson): the clearest introduction to UEFI booting.
- Rod Smith's
  [Managing EFI Boot Loaders for Linux](https://www.rodsbooks.com/efi-bootloaders/).
- Arch Wiki,
  [Arch boot process](https://wiki.archlinux.org/title/Arch_boot_process):
  firmware, boot loaders and initramfs, BIOS and UEFI side by side.
- OSDev Wiki: [UEFI](https://wiki.osdev.org/UEFI),
  [Boot Sequence](https://wiki.osdev.org/Boot_Sequence),
  [Rolling Your Own Bootloader](https://wiki.osdev.org/Rolling_Your_Own_Bootloader).
- Writing an OS in Rust blog
  [Boot Process](https://os.phil-opp.com/minimal-rust-kernel/#the-boot-process)

**Legacy BIOS**

- OSDev Wiki: [Real Mode](https://wiki.osdev.org/Real_Mode),
  [MBR (x86)](<https://wiki.osdev.org/MBR_(x86)>),
  [Disk access using the BIOS (INT 13h)](<https://wiki.osdev.org/Disk_access_using_the_BIOS_(INT_13h)>).
- [Ralf Brown's Interrupt List](https://www.ctyme.com/rbrown.htm): every BIOS
  service, including INT 13h extensions and El Torito (AH=4Bh).
- [SeaBIOS](https://www.seabios.org/): the open-source BIOS used by QEMU.
- [BIOS Boot Specification 1.01](https://www.scs.stanford.edu/nyu/04fa/lab/specsbbs101.pdf)
  (Compaq, Phoenix, Intel): how a BIOS picks and starts boot devices.
- OSDev Wiki: [Memory Map (x86)](<https://wiki.osdev.org/Memory_Map_(x86)>)
  (conventional memory, EBDA, the BDA word at `0x413`),
  [Detecting Memory (x86)](<https://wiki.osdev.org/Detecting_Memory_(x86)>)
  (E820), [Setting Up Long Mode](https://wiki.osdev.org/Setting_Up_Long_Mode),
  [A20 Line](https://wiki.osdev.org/A20_Line).
- [Intel 64 and IA-32 Architectures Software Developer's Manuals](https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html),
  volume 3: mode switching (real, protected, long mode) and paging.
- Andries Brouwer's
  [list of MBR partition types](https://www.win.tue.nl/~aeb/partitions/partition_types-1.html).
- [MEMDISK](https://wiki.syslinux.org/wiki/index.php?title=MEMDISK) (Syslinux)
  and [iPXE `sanboot`](https://ipxe.org/cmd/sanboot): prior art for emulating
  disks and CDs under BIOS.

**Partitions, file systems, images**

- [GUID Partition Table](https://uefi.org/specs/UEFI/2.11/05_GUID_Partition_Table_Format.html)
  (UEFI spec chapter 5, also the protective MBR), Microsoft's
  [Windows and GPT FAQ](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/windows-and-gpt-faq)
  (partition attributes), OSDev [GPT](https://wiki.osdev.org/GPT).
- [exFAT file system specification](https://learn.microsoft.com/en-us/windows/win32/fileio/exfat-specification)
  (Microsoft); Microsoft's FAT32 specification, "FAT: General Overview of
  On-Disk Format" (2000, with long file names), and OSDev
  [FAT](https://wiki.osdev.org/FAT), for FAT16 (the ESP) and FAT32 (the ESP
  with `--esp-fs fat32`, the data partition with `--fs fat32`).
- [ECMA-119](https://ecma-international.org/publications-and-standards/standards/ecma-119/)
  (ISO 9660), OSDev [ISO 9660](https://wiki.osdev.org/ISO_9660).
- ["El Torito" Bootable CD-ROM Format Specification 1.0](https://pdos.csail.mit.edu/6.828/2018/readings/boot-cdrom.pdf),
  OSDev [El-Torito](https://wiki.osdev.org/El-Torito).
- [ECMA-167](https://ecma-international.org/publications-and-standards/standards/ecma-167/)
  and [OSTA UDF 2.60](http://www.osta.org/specs/pdf/udf260.pdf): UDF, the file
  system of Windows ISOs.
- [ext4 disk layout](https://docs.kernel.org/filesystems/ext4/index.html)
  (kernel documentation; ext2 is its subset): the persistence volumes.
- OSDev [ISO 9660](https://wiki.osdev.org/ISO_9660) (with Rock Ridge) and the
  [Joliet specification](https://pismotec.com/cfs/jolspec.html): the name
  extensions the persistence overlay keeps consistent.

**Operating system loaders**

- Linux: [x86 boot protocol](https://docs.kernel.org/arch/x86/boot.html),
  [EFI stub](https://docs.kernel.org/admin-guide/efi-stub.html),
  [NVDIMM / persistent memory](https://docs.kernel.org/driver-api/nvdimm/nvdimm.html)
  (how `/dev/pmem` appears from NFIT).
- [Boot Loader Specification](https://uapi-group.org/specifications/specs/boot_loader_specification/)
  (UAPI group).
- Live systems' persistence: Ubuntu's
  [casper(7)](https://manpages.ubuntu.com/manpages/noble/man7/casper.7.html),
  Debian's
  [live-boot(7)](https://manpages.debian.org/stable/live-boot-doc/live-boot.7.en.html)
  and
  [persistence.conf(5)](https://manpages.debian.org/stable/live-boot-doc/persistence.conf.5.en.html),
  [archiso's boot parameters](https://gitlab.archlinux.org/archlinux/archiso/-/blob/master/docs/README.bootparams).
- [GNU GRUB manual](https://www.gnu.org/software/grub/manual/grub/), in
  particular
  [loopback booting](https://www.gnu.org/software/grub/manual/grub/html_node/Loopback-booting.html)
  of ISO files.
- Windows:
  [WinPE](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/winpe-intro),
  [Setup automation and answer-file search order](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/windows-setup-automation-overview),
  [Setup command-line options](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/windows-setup-command-line-options),
  [BCD boot options](https://learn.microsoft.com/en-us/windows-hardware/drivers/devtest/boot-options-in-windows),
  [`AttachVirtualDisk`](https://learn.microsoft.com/en-us/windows/win32/api/virtdisk/nf-virtdisk-attachvirtualdisk)
  (mounting ISO files),
  [unattend `RunSynchronous`](https://learn.microsoft.com/en-us/windows-hardware/customize/desktop/unattend/microsoft-windows-setup-runsynchronous)
  (commands run in Windows PE), [wimboot](https://ipxe.org/wimboot) (booting
  WIMs without the ISO).

**Secure Boot**

- [shim](https://github.com/rhboot/shim) and its
  [SBAT](https://github.com/rhboot/shim/blob/main/SBAT.md) revocation scheme.
- Rod Smith:
  [Dealing with Secure Boot](https://www.rodsbooks.com/efi-bootloaders/secureboot.html),
  [Controlling Secure Boot](https://www.rodsbooks.com/efi-bootloaders/controlling-sb.html)
  (own keys, MOK).
- Microsoft,
  [Secure Boot key creation and management guidance](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/windows-secure-boot-key-creation-and-management-guidance).
- [Debian wiki: SecureBoot](https://wiki.debian.org/SecureBoot),
  [Arch Wiki: Secure Boot](https://wiki.archlinux.org/title/Unified_Extensible_Firmware_Interface/Secure_Boot).

**Prior art and tooling**

- [Ventoy](https://www.ventoy.net/en/doc_start.html)
  ([source](https://github.com/ventoy/Ventoy)): the project this one is an
  alternative to.
- [virt-firmware](https://gitlab.com/kraxel/virt-firmware): edits OVMF variable
  stores (Secure Boot keys) for tests.
- [SMBIOS specification](https://www.dmtf.org/standards/smbios) (DMTF): machine
  identification in the boot log.
- [Flatpak documentation](https://docs.flatpak.org/en/latest/).
