# Testing Multiboot Locally

<!--toc:start-->

- [What There Is](#what-there-is)
- [Requirements](#requirements)
- [Boot Tests](#boot-tests)
- [Real ISOs](#real-isos)
  - [Windows](#windows)
- [Command Line, End to End](#command-line-end-to-end)
- [Power Loss](#power-loss)
- [Fuzzing](#fuzzing)
- [Mutation Testing](#mutation-testing)
- [By Hand](#by-hand)
- [Real Hardware](#real-hardware)
- [Sending Results](#sending-results)
- [Troubleshooting](#troubleshooting)
- [In CI](#in-ci)

<!--toc:end-->

Run everything CI runs locally via `ci/local.sh`.

```bash
ci/local.sh doctor        # is this machine ready?
```

```bash
ci/local.sh ci            # what CI runs on every push (~30-60 min the first time)
```

```bash
ci/local.sh iso win11 bios   # one real ISO: Windows 11 Setup under legacy BIOS
```

```bash
ci/local.sh results       # what passed, what failed, where the logs are
```

## What There Is

| Layer                   | Command                                                     | What it does                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | Time (first run)                               |
| ----------------------- | ----------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------- |
| Build, lint, unit tests | `ci/local.sh check`                                         | Builds every binary (UEFI x86_64/aarch64/ia32, BIOS, CLI, Windows helper), rustfmt, nixfmt, clippy for each target, shellcheck and actionlint, `cargo test` and its line coverage (`ci/coverage.sh`: at least 80%), the oracles (the CLI's drives checked by `fsck.exfat`, `sgdisk`, `fsck.fat`, persistence files by `e2fsck`, the persistence overlay by `isoinfo`/`xorriso`), the power-loss test, the Windows CLI under Wine (`windows-cli`), and a rebuild to check reproducibility | 10-30 min                                      |
| Boot tests              | `ci/local.sh vm [TEST...]`                                  | 29 QEMU/KVM boots of test payloads (ISO, `.img`, `.efi`, an El Torito diskette) and a NixOS ISO through each handoff, plus the ignore files, non-destructive installs and persistence, on GPT/MBR, exFAT/FAT32 drives, under UEFI (x86_64, aarch64, ia32), Secure Boot and legacy BIOS (`nix/vm-tests.nix`)                                                                                                                                                                              | 1-3 min each, plus building the NixOS ISO once |
| Real ISOs               | `ci/local.sh iso NAME [EXPERIMENT]`, `ci/local.sh isos SET` | Downloads a current, unmodified Linux, BSD, Windows or tool image (ISO, disk image or EFI application), puts it on a fresh multiboot drive and boots it under QEMU/KVM; decides from the VM's behaviour (a DHCP request, a known screen, Windows installed) whether it reached its own environment (`ci/real-iso/`)                                                                                                                                                                      | Linux: 3-10 min; Windows: 30 min to hours      |
| Command line            | `ci/e2e/cli.sh`, `ci/e2e/cli.ps1`                           | Every command as a user runs it, on image files and real block devices, on Linux, macOS and Windows; an upgrade from the previous release, then a boot                                                                                                                                                                                                                                                                                                                                   | 1-5 min                                        |
| Fuzzing, mutants        | `cargo +nightly fuzz run T`, `cargo mutants`                | libFuzzer on every parser of drive and image contents; mutation testing of the library crates                                                                                                                                                                                                                                                                                                                                                                                            | as long as you let them                        |
| By hand                 | `nix run .#qemu -- …`                                       | Boots any drive image in a window: UEFI, Secure Boot or legacy BIOS                                                                                                                                                                                                                                                                                                                                                                                                                      | —                                              |
| Real hardware           | `multiboot install /dev/sdX`, `multiboot logs /dev/sdX`     | Actual PCs and sticks (see below)                                                                                                                                                                                                                                                                                                                                                                                                                                                        | —                                              |

## Requirements

- **x86_64 Linux with KVM.** Virtualization (Intel VT-x or AMD-V) must be
  enabled (in firmware setup) and `/dev/kvm` accessible
- **[Nix](https://nixos.org/download) with flakes**, and the `kvm` system
- **RAM:** 8 GiB or more. Real-ISO VMs take 4 GiB and every CPU
- **Disk:** about 10 GiB for the Nix store. A Linux ISO run needs the ISO plus 2
  GiB; Windows run needs about 40 GiB: the ISO (cached), a stick image, and the
  target disk Setup installs to (sparse, up to ~20 GiB used)
- **sudo** (Windows runs only) at the end, the harness reads the target disk
  through a loop device to see whether Windows was installed; `ci/local.sh` asks
  for password once, at the start, and keeps sudo's timestamp fresh during the
  run

`ci/local.sh doctor` checks all of this and says what to fix.

## Boot Tests

```bash
ci/local.sh list                  # the tests and real-ISO jobs
```

```bash
ci/local.sh vm                    # all boot tests
```

```bash
ci/local.sh vm bios-payload windows-answer   # some (the vm- prefix is optional)
```

Without KVM (a VM without nested virtualisation, a cloud container), add
`--tcg`: QEMU then emulates the CPU in software. The payload tests take a few
minutes each that way; the NixOS and Windows tests are too slow for it.

```bash
ci/local.sh vm --tcg payload img-payload bios-img-payload efi-payload ignore nondestructive bios-nondestructive persistence bios-persistence
```

Each test is a Nix build: it creates a drive with the CLI, boots it from an
emulated USB stick and watches the serial console for the payload's success
line.

- Results are linked under `~/.cache/multiboot-tests/vm/TEST/`: the
  `serial.log`, and the stick's `boot-log.txt` for some tests. The terminal
  output is in `logs/TEST.log`.
- Nix keeps a passed test's result, so a test only runs again when something it
  depends on changes. `ci/local.sh vm --again TEST` deletes the result and boots
  again.
- A failure prints the end of the serial console. The full log is in
  `logs/TEST.log`, or in `nix log .#checks.x86_64-linux.TEST`.

## Real ISOs

```bash
ci/local.sh iso arch                 # UEFI
```

```bash
ci/local.sh iso fedora-workstation secure-boot
```

```bash
ci/local.sh iso debian-netinst bios
```

```bash
ci/local.sh isos linux               # every Linux job of the CI matrix, one after the other
```

```bash
ci/local.sh isos win11 bios          # sets add up: all win11 jobs, plus all BIOS jobs
```

`isos` takes `all` (the default), `linux`, `windows`, `uefi`, `bios`,
`secure-boot`, an ISO name (`win10`: all its jobs) or one job (`win10-uefi`,
`arch-bios`). The catalogue is in `ci/real-iso/isos.sh`, and the jobs (CI's too)
in `ci/real-iso/jobs.txt`. Downloads are kept in
`~/.cache/multiboot-tests/isos/`. A newer release (another URL) replaces its
cached file, and `--refresh` forces a new download.

Verdicts:

- **Linux, BSD, tools:** PASS once the booted system asks for a DHCP lease. Only
  a booted OS does that; the firmware never touches the network. Some pass on a
  screen only they show, read by OCR (`pass_re` in `ci/real-iso/run.sh`):
  Memtest86+'s test screen, FreeBSD's installer, OpenBSD's installer, OPNsense's
  console (OPNsense gets a second network card, its WAN, which asks for the
  lease), TrueNAS's console menu, the login prompts of Alpine and Void, Tails'
  Welcome Screen and the FreeDOS installer (a diskette image: floppy emulation,
  BIOS only). Each fails at once on a failure screen: an initramfs shell, a
  kernel panic, or an installer that found no medium (Proxmox VE and TrueNAS
  look for theirs by an ID file). Archives (`.zip`, `.bz2`, `.xz`) are unpacked
  first, and downloads with a published SHA-256 checked.
- **Windows:** PASS once unattended Setup has applied the image to an empty 64
  GiB target disk and rebooted, which shows that Setup found its sources through
  multiboot's handoff. Setup's answer file is `ci/real-iso/autounattend.xml`,
  merged by multiboot like any user answer file. It wipes the target disk, so it
  is meant for VMs only: never put it on a stick meant to boot on a real PC.
- **Secure Boot jobs, Windows:** PASS once Windows PE runs. Secure Boot is about
  the boot chain.

Options for `iso`:

| Option            | Effect                                                                                                                                                                                                           |
| ----------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--iso FILE`      | Boot local ISO file instead of downloading (any language or edition); add `--kind linux\|bsd\|tool\|windows` if NAME is not in the catalog, e.g. `ci/local.sh iso --iso ~/Downloads/x.iso --kind linux mydistro` |
| `--view gtk`      | Show the VM in a window while the harness drives it (don't type into it: the harness presses keys itself)                                                                                                        |
| `--view vnc`      | The same over VNC on `127.0.0.1:5900` (`VNC_DISPLAY=N` for port 5900+N)                                                                                                                                          |
| `--interactive`   | Manual VM driving                                                                                                                                                                                                |
| `--limit SECONDS` | Stop after this long (default: 900 for Linux, 18000 for Windows)                                                                                                                                                 |
| `--refresh`       | Download the ISO again                                                                                                                                                                                           |

Each run leaves its files in `~/.cache/multiboot-tests/real-iso/JOB/out/`:

| File                                                                               | Content                                                                                              |
| ---------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| `summary.txt`                                                                      | the verdict and the most telling lines of everything below                                           |
| `boot-log.txt`                                                                     | multiboot's persistent boot log from the stick (firmware, plan, handoff, Windows helper)             |
| `serial.log`                                                                       | the VM's serial console (firmware, multiboot, and the kernel when it logs there)                     |
| `shots/`                                                                           | a screenshot every 30 s (`NNN-SECONDSs.png`) and `ocr-last.txt`                                      |
| `explain.txt`                                                                      | `multiboot explain`: the boot plan                                                                   |
| Windows: `diag.txt`, `setupact*.log`, `setuperr.log`, `found*.log`, `logpaths.txt` | Setup's own view and logs, copied by the answer file's scripts to a small FAT drive while Setup runs |
| Windows: `target-*`, `target-partitions.txt`, `target-usage.txt`                   | Setup's logs and partitions on the target disk after its reboot, and how much it wrote               |
| Windows: `autounattend-merged.xml`                                                 | the temporary answer file as Setup read it                                                           |

### Windows

- **Windows 10 (UEFI and BIOS):** Setup applies the image and reboots in about
  30 minutes on GitHub's runners.
- **Windows 11 (UEFI and BIOS):** its Setup reads the answer file again at its
  disk step; the helper used to move it away by then, and Setup asked for a disk
  ("Select location to install Windows 11"). The helper now leaves it in place
  (multiboot removes it at its next start).
- **Secure Boot:** passes once Windows PE runs.
- The answer file's diagnostics (`mb-diag.cmd`, `mb-logcopy.cmd`) run as an
  asynchronous command: Setup waits for every process a synchronous command
  leaves behind.

> `ci/local.sh isos windows` runs all six Windows jobs one after the other

## Command Line, End to End

`ci/e2e/cli.sh` (Linux, macOS) and `ci/e2e/cli.ps1` (Windows) run every command
as a user would: install (GPT/MBR, exFAT/FAT32, 4 KiB sectors, Secure Boot),
add, list, explain, put, cat, rm, persistence, logs, update and check, and the
refusals (a drive too small, a label too long, the system disk). They need a CLI
and the test payloads:

```bash
mkdir -p td
cp "$(nix build --no-link --print-out-paths .#test-iso-payload)" td/test.iso
cp "$(nix build --no-link --print-out-paths .#test-disk-payload)" td/test.img
cp "$(nix build --no-link --print-out-paths .#payload)/BOOTX64.EFI" td/tool.efi
```

```bash
ci/e2e/cli.sh "$(nix build --no-link --print-out-paths .#default)/bin/multiboot" td file
```

`device` instead of `file` runs them on a loop device (Linux) or an attached
image (macOS), with sudo; `upgrade OLD OUT` installs with an older CLI `OLD`,
updates with the new one and keeps the drive as `OUT`, which
`ci/e2e/boot.sh OUT "$(nix build --no-link --print-out-paths .#ovmf)/FV" MB-PAYLOAD-OK`
boots. CI upgrades from the latest release.

## Power Loss

```bash
nix build -L .#checks.x86_64-linux.power-loss
```

`nix/power-loss.sh` runs add, put, rm, persistence, update and install on exFAT
and FAT32 drives with a CLI built with the `fault-injection` feature, and cuts
the power at each of their writes in turn (`MB_FAULT_WRITES=N`: the Nth write is
torn, half of its blocks written, and the process exits). After each cut: the
drive is still recognized and keeps what it had, the file system is consistent
or marked dirty, and once repaired as the OS would (`fsck`), the same command
run again succeeds and leaves a drive that `fsck` and `multiboot check` accept.
`CASES="fat32:put"` and `CUTS="12"` narrow a local run of the script.

## Fuzzing

```bash
cd fuzz
```

```bash
cargo +nightly run --example seeds -- corpus   # seeds: small exFAT, FAT32, GPT, ISO images, configs, logs
```

```bash
cargo +nightly fuzz run -O fs corpus/fs -- -max_total_time=600
```

The targets (`cargo +nightly fuzz list`) cover every parser of what a drive or
an image holds: `iso` (ISO 9660, El Torito, UDF, persistence patching), `fs`,
`exfat`, `fat`, `gpt` (and MBR, disk images), `config`, `journal`, `answer`
(Windows answer files) and `efi` (PE headers). A crash leaves its input in
`artifacts/TARGET/`; `cargo +nightly fuzz run TARGET FILE` replays it.

## Mutation Testing

```bash
cargo install cargo-mutants --locked
```

```bash
cargo mutants -p mb-config -p mb-journal   # or: --in-diff change.diff
```

Each mutant (an operator, a constant or a function body changed) should make a
unit test fail; the missed ones are listed in `mutants.out/missed.txt`. Pull
requests are checked on their changed lines; the weekly run covers the library
crates (`.cargo/mutants.toml` excludes formatting code).

## By Hand

Build a drive image and boot it in a window:

```bash
nix build .#cli && truncate -s 16G stick.img
```

```bash
./result/bin/multiboot install stick.img --yes
```

```bash
./result/bin/multiboot add stick.img ~/Downloads/*.iso
```

```bash
nix run .#qemu -- stick.img                        # UEFI (OVMF)
```

```bash
nix run .#qemu -- --bios stick.img                 # legacy BIOS (SeaBIOS)
```

```bash
nix run .#qemu -- --target disk.img stick.img      # plus an empty 64 GiB internal disk to install to
```

For Secure Boot, install the bundle signed with the test key; the firmware has
that key enrolled as a MOK:

```bash
./result/bin/multiboot install stick.img --yes --secure-boot --efi-dir "$(nix build --print-out-paths .#sb-test-bundle)"
```

```bash
nix run .#qemu -- --secure-boot stick.img
```

Persistence with a real live ISO (Ubuntu desktop, Debian live, Arch; `add` it
first): give it a persistence file, boot it, create a file in the live session
(e.g. `touch ~/kept`), reboot, check that it is still there. `multiboot logs`
shows the patched configuration files and the window.

```bash
./result/bin/multiboot persistence stick.img /isos/ubuntu-24.04.3-desktop-amd64.iso --size 2G
```

Extra arguments go to QEMU, e.g. `-serial stdio`. Afterwards, look at what
happened with `multiboot logs stick.img`, `multiboot check stick.img` and
`multiboot explain stick.img`.

## Real Hardware

This is what the VMs cannot tell: how firmware from real vendors behaves.

1. `nix build .#cli`, then `./result/bin/multiboot install /dev/sdX`. This
   **erases the stick**; check the device with `lsblk` first.
2. Copy ISOs onto its `MULTIBOOT` partition with any file manager, or use
   `multiboot add /dev/sdX FILE.iso`, which also makes each file contiguous.
3. Boot it on each PC available
   - UEFI with Secure Boot off and on (after `install --secure-boot`, enroll
     `ENROLLME.CER` in MokManager on the first boot);
   - legacy BIOS/CSM where the firmware still has it. For Windows, Setup runs
     interactively. Choose the disk, and don't install over a needed one
4. Plug the stick back into Linux and collect the log:
   `multiboot logs /dev/sdX -n 0 > boot-log.txt`. Every boot, and every
   multiboot command run on the stick, is in it: firmware vendor and version,
   disks, the plan, the handoff and errors.
5. `multiboot check /dev/sdX` verifies the drive. `--fix` removes leftover
   partition windows and puts back an ESP that a Windows boot parked.

## Sending Results

```bash
ci/local.sh pack
```

This writes `multiboot-test-results-DATE.tar.gz` in the current directory. It
holds the logs, summaries and screenshots, and leaves out ISOs and disk images;
it is usually a few MB. Attach it, plus any real-hardware `boot-log.txt`, to an
issue or a message.

## Troubleshooting

| Symptom                                                                 | Fix                                                                                                                                        |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `/dev/kvm is missing or not accessible`                                 | enable VT-x/AMD-V in the firmware setup; `sudo usermod -aG kvm "$USER"` and log in again (or run the payload tests with `vm --tcg`)        |
| a boot test fails at once with "required system feature kvm"            | add `kvm` to `system-features` in `/etc/nix/nix.conf`, restart `nix-daemon`                                                                |
| `No space left on device`                                               | `MB_TEST_DIR=/big/disk ci/local.sh …`; delete `~/.cache/multiboot-tests/real-iso/*/` (stick and target images) and `isos/`; `nix store gc` |
| a download fails (404)                                                  | the publisher moved the ISO: update `ci/real-iso/isos.sh`, or use `--iso FILE`                                                             |
| Windows run asks for the sudo password at the end                       | the keep-alive stopped (e.g. a laptop slept); the run's results stay in `out/`, only the final disk check is missing                       |
| a Linux ISO "times out" while its desktop is visible in the screenshots | it never asked for an address over DHCP; send the `out/` directory, the verdict may need a new rule                                        |

## In CI

`.github/workflows/ci.yml` runs one pipeline per push and pull request, each
stage starting only once the previous one passed:

1. formatting: `rustfmt`, `nixfmt`;
2. lints: clippy (host, UEFI and BIOS crates), shellcheck and actionlint;
3. build, then a rebuild to check reproducibility;
4. unit tests, with their line coverage in the job summary (and the LCOV file as
   the `coverage` artifact): the run fails below 80%, or more than 2 points
   below the previous run's (this branch's, else the default branch's); then the
   oracles and the power-loss test;
5. boot tests (`nix/vm-tests.nix`), and alongside them the command line end to
   end on Linux, macOS and Windows (`.github/workflows/e2e.yml`) and a minute of
   fuzzing per target (`.github/workflows/fuzz.yml`);
6. real ISOs (`.github/workflows/real-isos.yml`): every job of
   `ci/real-iso/jobs.txt` on the default branch and for release tags; elsewhere
   only those the commit message asks for: `[real-iso: windows]`,
   `[real-iso: secure-boot]`, `[real-iso: bios]`, `[real-iso: all]` or a job id
   (`[real-iso: nixos]`, `[real-iso: win11-bios]`; several add up). A manual run
   of `real ISOs` takes any set of jobs;
7. release dry run (`.github/workflows/package.yml`): every asset built and
   tested on Linux, macOS and Windows, then a draft release created, checked and
   deleted, when what it packages changed; never for pull requests.

Releases are published by `.github/workflows/cd.yml`, run only for a pushed
SemVer tag naming `Cargo.toml`'s version (README, Releasing): the whole `ci`
workflow first (what already passed with the same inputs is skipped), then
`package.yml` publishing the release, then every package and the development
shell pushed to the `gfauredev` Cachix cache (secret `CACHIX_AUTH_TOKEN`) and
old releases deleted (`ci/release-prune.sh`).

Apart from the pipeline: fuzzing for ten minutes per target every night
(`fuzz.yml`), and mutation testing (`.github/workflows/mutants.yml`) of a pull
request's changed lines (up to 60 mutants) and, weekly, of everything.

### What Runs

A test runs only if what it depends on changed since it last passed, and a heavy
one (over ~10 minutes) only on the default branch and for tags. `ci/plan.sh`
decides, for every step of the checks job and every other job: it hashes the
test's inputs (the Nix store paths of what it builds or runs, which change with
any source they are built from; the Git trees of the scripts and workflow it
reads; the fuzzing time, the pull request's diff, the real ISO's current
download URL, the latest release for the upgrade test) into a key. Once the test
passes, `.github/actions/passed` records it under that key twice, and later runs
(of any branch or tag, or of the same pull request; never of a fork) skip the
test if they find either record:

- an empty cache entry: all are listed in one request, but GitHub evicts them
  after 7 days unused;
- an artifact: kept 90 days whether used or not, but looked up one request per
  key, so only for tests still to run on the default branch and tags (where the
  long and scheduled ones run), and a quiet week does not rerun them.

Each job summary has a table of what ran and why.

Heavy: the power-loss test, `vm-bios-nixos-window`, every real ISO, the Nix
build for macOS (`e2e.yml`, built from source), the nightly fuzzing and the
weekly mutation testing. On other branches, a `[real-iso: ...]` commit message
tag still asks for real ISOs. A manual run of `ci` (`run`: `all`, or names such
as `power-loss vm-bios-nixos-window`) runs tests even if they passed, heavy ones
included; manual runs of `fuzz`, `mutants` and `real ISOs` run everything they
are asked for. To run every test once more after changing what a key covers,
bump `SALT` in `ci/plan.sh`.
