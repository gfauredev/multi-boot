# Multiboot

<!--toc:start-->

- [Architectures](#architectures)
- [Usage](#usage)
  - [Boot Menu](#boot-menu)
  - [Auto Persistence](#auto-persistence)
  - [Boot Log (Bug Reports)](#boot-log-bug-reports)
  - [Configuration](#configuration)
- [Secure Boot](#secure-boot)
  - [Sign a Bundle with Your Own Key](#sign-a-bundle-with-your-own-key)
  - [Images](#images)
- [Development](#development)
  - [Releasing](#releasing)
- [Reference](#reference)

<!--toc:end-->

Boot any image copied to a drive as if each had been written to it directly.
Ventoy alternative but smaller scope, pure Rust, and Nix reproducible build.

- Linux, macOS, Windows simple CLI
- UEFI and legacy BIOS support, on x86 and ARM, 64-bit and 32-bit
  - 16 MiB FAT16 EFI System Partition holding the EFI app
  - Disk first sectors holding the BIOS boot code
- `.iso`, `.img`, `.efi` bootable images support
  - Linux, BSDs, Windows, MemTest86…
  - El Torito diskette images (FreeDOS…)
- Secure Boot support (with one custom key enrolled into EFI firmware)
- GPT or MBR partition table
- exFAT or FAT32 bootable images storage
- Fuzzy search of the images by file name in the boot menu
- Auto persistence support for Debian, Arch Linux, some derivatives

## Architectures

A drive boots on every one of them, whichever machine installed it. The image
must support the machine too: multiboot does not emulate anything.

| Boot | 64-bit | 32-bit |
| --- | --- | --- |
| x86 UEFI | `BOOTX64.EFI` | `BOOTIA32.EFI` |
| ARM UEFI | `BOOTAA64.EFI` | `BOOTARM.EFI` (ARMv7) |
| x86 legacy BIOS | yes | yes (Pentium and later) |

> Secure Boot needs a 64-bit machine: Microsoft signs no 32-bit shim

| Command line | 64-bit | 32-bit |
| --- | --- | --- |
| Linux, x86 | `x86_64-linux`, Flatpak | `i586-linux` |
| Linux, ARM | `aarch64-linux`, Flatpak | `armv6-linux` (hardware floating point) |
| Windows, x86 | `x86_64-windows` | `i686-windows` |
| Windows, ARM | `aarch64-windows` | |
| macOS | `macos` (Intel and Apple silicon) | |

## Usage

```bash
multiboot install /dev/sdX                   # erases the whole drive
```

```bash
multiboot install /dev/sdX --data-size 64G   # leave the rest free
```

> Copying ISOs with usual method (file manager, `cp`) also works, but risk
> creating fragmented files that can only use the RAM disk handoff
> (`multiboot check` detects them)

```bash
multiboot install /dev/sdX --non-destructive  # keep the stick's files
```

> Free space is prioritized when there is room, otherwise existing exFAT or
> FAT32 partition holds the images and might be shrank to fit the ESP

```bash
multiboot install /dev/sdX --mbr      # MBR partition table (older PCs)
```

```bash
multiboot install /dev/sdX --fs fat32 # FAT32 data partition (defaults to exFAT)
```

```bash
multiboot install /dev/sdX --esp-fs fat32 # 64 MiB FAT32 ESP (defaults to 16 MiB FAT16)
```

> Use `--esp-size` so set the boot partition size

```bash
multiboot add /dev/sdX ~/some.iso            # contiguous copy
```

### Boot Menu

Up and Down select an image, Enter boots it. Typing searches the file names: the
letters typed must appear in this order, not necessarily side by side, and
separate words in any order (`ubsrv` or `server ub` find
`ubuntu-24.04-live-server-amd64.iso`). The best match comes first. Backspace
erases, Esc shows every image again (then, on UEFI, returns to the firmware).

### Auto Persistence

```sh
multiboot persistence /dev/sdX /isos/ubuntu.iso --size 8G # creates `/persistence/ubuntu.dat`
```

### Boot Log (Bug Reports)

Every boot writes a detailed log to `/multiboot/log.txt` on the data partition.

```bash
multiboot logs /dev/sdX # read last 3 sessions; -n 0 for all
```

### Configuration

Configuration options to configure in the `/multiboot/config.json` file of the
`MULTIBOOT` partition.

- `default`: Path of the image selected first (e.g. `/isos/arch.iso`), instead of
  the first one in alphabetical order. If it is missing, the menu waits for a
  choice
- `timeout`: Seconds before booting the selected image, `0` to boot at once;
  unset, the menu waits for a choice
- `text_height`: Text height in pixels (accepts 20, 24, 32 or multiples)

## Secure Boot

First install an EFI bundle to the drive, either (by default) signed by this
project’s [maintainer](https://github.com/gfauredev) or by your own key (see
[below](#sign-a-bundle-with-your-own-key)).

```bash
multiboot install /dev/sdX --secure-boot  # signed by this project’s maintiainer key
```

On the first boot of **multiboot** on a specific machine, shim does not know its
key yet and starts MokManager. To enroll it, select _Enroll key from disk_,
select the stick's EFI partition, select `ENROLLME.CER`, then _Continue_ and
_Yes_, and finally reboot.

This can also be done from a running Linux with
`sudo mokutil --import ENROLLME.CER`, then requiring confirmation in MokManager
at the next boot.

> Enrolling a certificate trusts everything signed by its key, keep it secure

### Sign a Bundle with Your Own Key

Trusts only what you signed, rather than the release's key.

```bash
nix run .#sb-keygen -- ~/sb-keys     # key.pem (keep it secure), cert.pem, cert.der
```

```bash
nix run .#sign-bundle -- ~/sb-keys/key.pem ~/sb-keys/cert.pem ./sb-bundle # your custom signed bundle, see below how to create it
```

```bash
multiboot install /dev/sdX --secure-boot --efi-dir ./sb-bundle   # or: multiboot update … (keeps the images)
```

### Images

Only some images are already signed by a trusted (Microsoft’s) key; Windows, and
distributions booting through a Microsoft-signed shim (Ubuntu, Fedora, Debian,
openSUSE, RHEL, Rocky, AlmaLinux…).

You’ll need to sign other images with your key, for example with the `.efi`
images signing helper included in this repo:
`nix run .#sign-efi -- ~/sb-keys/key.pem ~/sb-keys/cert.pem tool.efi tool-signed.efi`.

## Development

The project uses [Nix] to download all (proper versions of) required
dependencies, configure the development environment (shell) and build the
application, reproducibly. The [Nix] environment and tooling is defined in
[`flake.nix`], enable it with `nix develop` or automatically at `cd` with an
allowed [`.envrc`](.envrc) (`direnv allow`) via [`direnv`] (recommended).

Release builds must be pure reproducible `nix build`, but faster incremental
builds may be preferred for development speed.

```bash
cargo test           # host crates
```

```bash
cargo build -p mb-efi --target x86_64-unknown-uefi # or aarch64-, i686-
```

```bash
cargo build --release -p mb-efi --target armv7a-none-eabi # 32-bit ARM, then see crates/mb-armefi
```

```bash
cargo build --release -p mb-bios --target i586-unknown-linux-gnu # legacy BIOS
```

```bash
nix flake check      # everything, including QEMU/KVM boot tests
```

```bash
nix run .#qemu -- disk.img   # boot a drive image in QEMU + OVMF (--bios, --secure-boot, --target DISK)
```

```bash
ci/local.sh doctor           # then: ci/local.sh ci, ci/local.sh iso win11 bios, ...
```

### Testing

Run everything CI runs locally via `ci/local.sh`.

```bash
ci/local.sh doctor        # is this machine ready?
```

```bash
ci/local.sh ci            # what CI runs on pull requests (~30-60 min the first time)
```

```bash
ci/local.sh image win11 bios # one real image: Windows 11 Setup under legacy BIOS
```

```bash
ci/local.sh results       # what passed, what failed, where the logs are
```

### Releasing

Bump the version in a pull request and merge it into `main` once CI passes:

```bash
ci/version.sh bump           # or: bump major|minor|patch, set 1.2.0
```

Without a level, `bump` raises the last SemVer tag's version as the
[Conventional Commits] since then ask: major for a breaking change in a commit of
any type (`!` before the colon, as in `chore!:`, or a `BREAKING CHANGE:` line),
minor for a `feat:`, patch otherwise.

Commands chain, stopping at the first failure: `ci/version.sh bump cmt tag`
bumps, commits and tags. Push the tag only once its commit is on `main` and has
passed the full CI: the release workflow refuses it otherwise. If the tag was
pushed too early, re-run that workflow once CI has passed.

Every release asset has a signed build attestation, which tells the workflow and
commit that built it:

```bash
gh attestation verify multiboot-1.2.3-x86_64-linux --repo gfauredev/multi-boot
```

## Reference

**Firmware and boot process**

- [UEFI Specification 2.11](https://uefi.org/specs/UEFI/2.11/): boot manager,
  `LoadImage`/`StartImage`, device paths, Block I/O, Simple File System,
  [media access and the RAM disk protocol](https://uefi.org/specs/UEFI/2.11/13_Protocols_Media_Access.html)
- [UEFI Platform Initialization (PI) Specification 1.9](https://uefi.org/specs/PI/1.9/):
  how firmware is built (DXE drivers, dispatch)
- [ACPI Specification 6.5](https://uefi.org/specs/ACPI/6.5/): tables, including
  NFIT (persistent memory, used by RAM disk handoff)
- [TianoCore EDK II](https://github.com/tianocore/edk2): reference UEFI
  implementation;
  [OVMF](https://github.com/tianocore/edk2/blob/master/OvmfPkg/README) (virtual
  machine firmware used in tests) and
  [RamDiskDxe](https://github.com/tianocore/edk2/tree/master/MdeModulePkg/Universal/Disk/RamDiskDxe)
- [uefi-rs](https://rust-osdev.github.io/uefi-rs/): Rust UEFI crate and its
  guide
- [UEFI boot: how does that actually work, then?](https://www.happyassassin.net/posts/2014/01/25/uefi-boot-how-does-that-actually-work-then/)
  (Adam Williamson): clearest introduction to UEFI booting
- Rod Smith's
  [Managing EFI Boot Loaders for Linux](https://www.rodsbooks.com/efi-bootloaders/)
- Arch Wiki,
  [Arch boot process](https://wiki.archlinux.org/title/Arch_boot_process):
  firmware, boot loaders and initramfs, BIOS and UEFI side by side
- OSDev Wiki: [UEFI](https://wiki.osdev.org/UEFI),
  [Boot Sequence](https://wiki.osdev.org/Boot_Sequence),
  [Rolling Your Own Bootloader](https://wiki.osdev.org/Rolling_Your_Own_Bootloader)
- Writing an OS in Rust blog
  [Boot Process](https://os.phil-opp.com/minimal-rust-kernel/#the-boot-process)

**Legacy BIOS**

- OSDev Wiki: [Real Mode](https://wiki.osdev.org/Real_Mode),
  [MBR (x86)](https://wiki.osdev.org/MBR_(x86)),
  [Disk access using the BIOS (INT 13h)](https://wiki.osdev.org/Disk_access_using_the_BIOS_(INT_13h))
- [Ralf Brown's Interrupt List](https://www.ctyme.com/rbrown.htm): every BIOS
  service, including INT 13h extensions and El Torito (AH=4Bh)
- [SeaBIOS](https://www.seabios.org/): open-source BIOS used by QEMU
- [BIOS Boot Specification 1.01](https://www.scs.stanford.edu/nyu/04fa/lab/specsbbs101.pdf)
  (Compaq, Phoenix, Intel): how a BIOS picks and starts boot devices
- OSDev Wiki: [Memory Map (x86)](https://wiki.osdev.org/Memory_Map_(x86))
  (conventional memory, EBDA, BDA word at `0x413`),
  [Detecting Memory (x86)](https://wiki.osdev.org/Detecting_Memory_(x86))
  (E820), [Protected Mode](https://wiki.osdev.org/Protected_Mode),
  [A20 Line](https://wiki.osdev.org/A20_Line)
- [Intel 64 and IA-32 Architectures Software Developer's Manuals](https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html),
  volume 3: mode switching (real and protected mode)
- Andries Brouwer's
  [list of MBR partition types](https://www.win.tue.nl/~aeb/partitions/partition_types-1.html)
- [MEMDISK](https://wiki.syslinux.org/wiki/index.php?title=MEMDISK) (Syslinux)
  and [iPXE `sanboot`](https://ipxe.org/cmd/sanboot): prior art for emulating
  disks and CDs under BIOS

**Partitions, file systems, images**

- [GUID Partition Table](https://uefi.org/specs/UEFI/2.11/05_GUID_Partition_Table_Format.html)
  (UEFI spec chapter 5, also protective MBR), Microsoft's
  [Windows and GPT FAQ](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/windows-and-gpt-faq)
  (partition attributes), OSDev [GPT](https://wiki.osdev.org/GPT)
- [exFAT file system specification](https://learn.microsoft.com/en-us/windows/win32/fileio/exfat-specification)
  (Microsoft); Microsoft's FAT32 specification, "FAT: General Overview of
  On-Disk Format" (2000, with long file names), and OSDev
  [FAT](https://wiki.osdev.org/FAT), for FAT16 (ESP) and FAT32 (ESP with
  `--esp-fs fat32`, data partition with `--fs fat32`)
- [ECMA-119](https://ecma-international.org/publications-and-standards/standards/ecma-119/)
  (ISO 9660), OSDev [ISO 9660](https://wiki.osdev.org/ISO_9660)
- ["El Torito" Bootable CD-ROM Format Specification 1.0](https://pdos.csail.mit.edu/6.828/2018/readings/boot-cdrom.pdf),
  OSDev [El-Torito](https://wiki.osdev.org/El-Torito)
- [ECMA-167](https://ecma-international.org/publications-and-standards/standards/ecma-167/)
  and [OSTA UDF 2.60](http://www.osta.org/specs/pdf/udf260.pdf): UDF, file
  system of Windows ISOs
- [ext4 disk layout](https://docs.kernel.org/filesystems/ext4/index.html)
  (kernel documentation; ext2 is its subset): persistence volumes
- OSDev [ISO 9660](https://wiki.osdev.org/ISO_9660) (with Rock Ridge) and
  [Joliet specification](https://pismotec.com/cfs/jolspec.html): name extensions
  the persistence overlay keeps consistent

**Operating system loaders**

- Linux: [x86 boot protocol](https://docs.kernel.org/arch/x86/boot.html),
  [EFI stub](https://docs.kernel.org/admin-guide/efi-stub.html),
  [NVDIMM / persistent memory](https://docs.kernel.org/driver-api/nvdimm/nvdimm.html)
  (how `/dev/pmem` appears from NFIT)
- [Boot Loader Specification](https://uapi-group.org/specifications/specs/boot_loader_specification/)
  (UAPI group)
- Live systems' persistence: Ubuntu's
  [casper(7)](https://manpages.ubuntu.com/manpages/noble/man7/casper.7.html),
  Debian's
  [live-boot(7)](https://manpages.debian.org/stable/live-boot-doc/live-boot.7.en.html)
  and
  [persistence.conf(5)](https://manpages.debian.org/stable/live-boot-doc/persistence.conf.5.en.html),
  [archiso's boot parameters](https://gitlab.archlinux.org/archlinux/archiso/-/blob/master/docs/README.bootparams)
- [GNU GRUB manual](https://www.gnu.org/software/grub/manual/grub/), in
  particular
  [loopback booting](https://www.gnu.org/software/grub/manual/grub/html_node/Loopback-booting.html)
  of ISO files
- Windows:
  [WinPE](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/winpe-intro),
  [Setup automation and answer-file search order](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/windows-setup-automation-overview),
  [Setup command-line options](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/windows-setup-command-line-options),
  [BCD boot options](https://learn.microsoft.com/en-us/windows-hardware/drivers/devtest/boot-options-in-windows),
  [`AttachVirtualDisk`](https://learn.microsoft.com/en-us/windows/win32/api/virtdisk/nf-virtdisk-attachvirtualdisk)
  (mounting ISO files),
  [unattend `RunSynchronous`](https://learn.microsoft.com/en-us/windows-hardware/customize/desktop/unattend/microsoft-windows-setup-runsynchronous)
  (commands run in Windows PE), [wimboot](https://ipxe.org/wimboot) (booting
  WIMs without ISO)

**Secure Boot**

- [shim](https://github.com/rhboot/shim) and its
  [SBAT](https://github.com/rhboot/shim/blob/main/SBAT.md) revocation scheme
- Rod Smith:
  [Dealing with Secure Boot](https://www.rodsbooks.com/efi-bootloaders/secureboot.html),
  [Controlling Secure Boot](https://www.rodsbooks.com/efi-bootloaders/controlling-sb.html)
  (own keys, MOK)
- Microsoft,
  [Secure Boot key creation and management guidance](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/windows-secure-boot-key-creation-and-management-guidance)
- [Debian wiki: SecureBoot](https://wiki.debian.org/SecureBoot),
  [Arch Wiki: Secure Boot](https://wiki.archlinux.org/title/Unified_Extensible_Firmware_Interface/Secure_Boot)

**Prior art and tooling**

- [Ventoy](https://www.ventoy.net/en/doc_start.html)
  ([source](https://github.com/ventoy/Ventoy)): project this one is an
  alternative to
- [virt-firmware](https://gitlab.com/kraxel/virt-firmware): edits OVMF variable
  stores (Secure Boot keys) for tests
- [SMBIOS specification](https://www.dmtf.org/standards/smbios) (DMTF): machine
  identification in boot log
- [Flatpak documentation](https://docs.flatpak.org/en/latest/)

[Cargo]: https://doc.rust-lang.org/cargo
[cargo test]: https://doc.rust-lang.org/cargo/commands/cargo-test.html
[cargo-llvm-cov]: https://github.com/taiki-e/cargo-llvm-cov
[Clippy]: https://github.com/rust-lang/rust-clippy
[Conventional Commits]: https://www.conventionalcommits.org
[Conventional Branch]: https://conventional-branch.github.io
[direnv]: https://direnv.net
[`direnv`]: https://direnv.net
[`flake.nix`]: flake.nix
[GPL-3.0]: https://www.gnu.org/licenses/gpl-3.0.en.html
[Guilhem Fauré]: https://www.guilhemfau.re
[Git]: https://git-scm.com
[GitHub Pull Requests]: https://github.com/gfauredev/project/pulls
[GitHub Issues]: https://github.com/gfauredev/project/issues
[GitHub Flow]: https://githubflow.github.io
[Helix]: https://helix-editor.com
[lcov]: https://github.com/linux-test-project/lcov
[lldb]: https://lldb.llvm.org
[llvm-cov]: https://llvm.org/docs/CommandGuide/llvm-cov.html
[Maestro]: https://maestro.dev
[nextest]: https://nexte.st
[Nix]: https://nixos.org
[pwa]: https://developer.mozilla.org/en-US/docs/Web/Progressive_web_apps
[pagespeed insights]: https://pagespeed.web.dev
[renovate]: https://www.mend.io/renovate
[rust-analyzer]: https://rust-analyzer.github.io
[rust]: https://www.rust-lang.org
[rustc]: https://doc.rust-lang.org/rustc
[rustdoc]: https://doc.rust-lang.org/rustdoc
[rustfmt]: https://github.com/rust-lang/rustfmt
[VS Code]: https://code.visualstudio.com
[SemVer]: https://semver.org
[Serde]: https://serde.rs
[IndexedDB]: https://developer.mozilla.org/en-US/docs/Web/API/IndexedDB_API
[Rexie]: https://github.com/wasmerio/rexie
[SQLite]: https://www.sqlite.org/index.html
[Rusqlite]: https://github.com/rusqlite/rusqlite
[Reqwest]: https://github.com/seanmonstar/reqwest
[Time]: https://github.com/time-rs/time
[Tokio]: https://tokio.rs
[yellow labs]: https://yellowlab.tools
[Web-sys]: https://rustwasm.github.io/wasm-bindgen/web-sys/index.html
