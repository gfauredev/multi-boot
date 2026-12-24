#!/usr/bin/env bash
# End-to-end tests of the multiboot command line on Linux and macOS (the
# Windows twin is cli.ps1): every command, on image files and on a real
# block device, as a user runs them.
#
#   ci/e2e/cli.sh MULTIBOOT TESTDATA file      image files
#   ci/e2e/cli.sh MULTIBOOT TESTDATA device    a loop device (Linux) or an
#                                              attached raw image (macOS);
#                                              uses sudo
#   ci/e2e/cli.sh MULTIBOOT TESTDATA upgrade OLD [OUT]
#                                              installed with OLD (a
#                                              previous release), updated
#                                              with MULTIBOOT; the drive
#                                              is kept as OUT (to boot it,
#                                              ci/e2e/boot.sh)
#
# TESTDATA holds test.iso, test.img and tool.efi (the test payloads, see
# nix/test-isos.nix) and, optionally, secure-boot/ (a signed bundle, `nix
# build .#sb-test-bundle`). MB_VERSION, if set, is the version MULTIBOOT
# must report. LLVM_PROFILE_FILE (an instrumented MULTIBOOT, see
# ci/coverage-combined.sh) is passed through sudo. Portable to macOS's
# bash 3.2 and BSD tools.
set -euo pipefail

[ $# -ge 3 ] || { sed -n '2,/^set /p' "$0" | sed '$d'; exit 2; }
MB=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
TD=$(cd "$2" && pwd)
MODE=$3
# Absolute, like MB and TD: the tests run in a scratch directory.
OLD=${4:-}
case $OLD in "" | /*) ;; *) OLD=$PWD/$OLD ;; esac
OUT=${5:-}
case $OUT in "" | /*) ;; *) OUT=$PWD/$OUT ;; esac
SUDO=
WORK=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/mb-e2e.XXXXXX")
cleanup_cmds=()
cleanup() {
  local c
  for c in ${cleanup_cmds[@]+"${cleanup_cmds[@]}"}; do eval "$c" || true; done
  rm -rf "$WORK"
}
trap cleanup EXIT
cd "$WORK"

n=0
step() {
  n=$((n + 1))
  printf '\n=== %d. %s\n' "$n" "$*"
}
fail() {
  echo "FAIL: $*" >&2
  [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error title=CLI e2e ($MODE, step $n)::$*"
  exit 1
}
mb() { $SUDO "$MB" "$@"; }
# expect_fail PATTERN CMD...: CMD fails, its output matches PATTERN.
expect_fail() {
  local pat=$1 out
  shift
  if out=$("$@" 2>&1); then fail "succeeded, expected an error: $*"; fi
  printf '%s\n' "$out" | grep -Eiq -- "$pat" || fail "error of '$*' lacks /$pat/: $out"
}
# has FILE PATTERN...: every extended regex matches a line of FILE.
has() {
  local f=$1 p
  shift
  for p in "$@"; do grep -Eq -- "$p" "$f" || { cat "$f"; fail "$f lacks /$p/"; }; done
}
# An empty (sparse) image of SIZE MiB.
blank() { dd if=/dev/zero of="$1" bs=1048576 count=0 seek="$2" 2> /dev/null; }
sum() { cksum < "$1"; }

# Images, a disk image and an EFI application under /isos; the list and
# the plans show what the boot menu would.
populate() {
  local t=$1
  shift
  mb add "$t" "$TD/test.iso" "$TD/test.img" "$TD/tool.efi" --dest /isos "$@"
  mb list "$t" "$@" | tee list.txt
  has list.txt '^/isos/test\.iso .*MB_PAYLOAD' '^/isos/test\.img .*disk image \(GPT' \
    '^/isos/tool\.efi .*EFI application \(x64\)'
  mb explain "$t" "$@" | tee explain.txt
  has explain.txt 'medium: +Cd \(2048-byte blocks\)' 'medium: +Disk \(512-byte blocks\)' \
    'handoff: firmware-only'
}

file_mode() {
  step "version"
  "$MB" --version | tee version.txt
  [ -z "${MB_VERSION:-}" ] || has version.txt "^multiboot ${MB_VERSION//./\\.}$"
  "$MB" --help > /dev/null

  step "install (GPT, exFAT): dry run writes nothing"
  blank stick.img 1024
  before=$(sum stick.img)
  mb install stick.img --yes --dry-run | tee plan.txt
  has plan.txt 'GPT' 'MBDATA +exFAT' 'MBEFI +ESP'
  [ "$(sum stick.img)" = "$before" ] || fail "--dry-run changed the image"
  mb install stick.img --yes --seed 1
  mb check stick.img | tee check.txt
  has check.txt '^GPT: primary ok backup ok' 'BOOTX64\.EFI' 'BOOTAA64\.EFI' 'BOOTIA32\.EFI' 'BOOTARM\.EFI' \
    'BIOS boot: installed' 'data: exFAT label "MULTIBOOT"' '^ok$'

  step "add, list, explain"
  populate stick.img
  expect_fail 'exists|--force' mb add stick.img "$TD/tool.efi" --dest /isos
  mb add stick.img "$TD/tool.efi" --dest /isos --force
  mb check stick.img

  step "put, cat, rm"
  printf '{ "timeout": 3, "default": "/isos/test.iso" }\n' > config.json
  mb put stick.img config.json /multiboot/config.json
  mb cat stick.img /multiboot/config.json | cmp - config.json
  mb list stick.img > /dev/null
  head -c 3000000 "$TD/test.img" > blob.bin
  mb put stick.img blob.bin /data/deep/blob.bin
  mb cat stick.img /data/deep/blob.bin | cmp - blob.bin
  mb rm stick.img /data/deep/blob.bin
  expect_fail 'not found|No such|does not exist' mb cat stick.img /data/deep/blob.bin
  expect_fail 'not found|No such|does not exist' mb rm stick.img /nothing.iso
  mb check stick.img

  step "persistence"
  mb persistence stick.img /isos/test.iso --size 16M
  mb cat stick.img /multiboot/config.json | grep '"persistence": "/persistence/test.dat"' >/dev/null ||
    fail "persistence not configured"
  mb list stick.img > /dev/null
  mb persistence stick.img /isos/test.iso --remove
  expect_fail 'not found|No such|does not exist' mb cat stick.img /persistence/test.dat
  mb check stick.img

  step "logs"
  mb logs stick.img -n 0 | tee logs.txt
  has logs.txt '\(host: install\)' '\(host: add\)' '\(host: put\)' '\(host: rm\)' '\(host: persistence\)'
  mb logs stick.img --clear
  mb logs stick.img -n 0 > logs.txt
  if grep -q '(host: add)' logs.txt; then fail "logs --clear kept the log"; fi

  step "update keeps the data"
  mb cat stick.img /multiboot/config.json > before.json
  mb update stick.img
  mb cat stick.img /multiboot/config.json | cmp - before.json
  mb list stick.img | grep '^/isos/test\.iso' >/dev/null || fail "update lost an image"
  mb check stick.img

  step "install (MBR, FAT32, 512 MiB data partition)"
  blank mbr.img 1024
  mb install mbr.img --yes --seed 2 --mbr --fs fat32 --data-size 512M --label MBTEST
  mb check mbr.img | tee check.txt
  has check.txt 'data: FAT32 label "MBTEST"' '^ok$'
  populate mbr.img
  mb check mbr.img

  step "install (4096-byte sectors, no BIOS code)"
  blank 4k.img 1024
  mb install 4k.img --yes --seed 3 --sector-size 4096 --no-bios
  populate 4k.img --sector-size 4096
  mb check 4k.img --sector-size 4096

  if [ -d "$TD/secure-boot" ]; then
    step "install --secure-boot"
    blank sb.img 1024
    mb install sb.img --yes --seed 4 --secure-boot --efi-dir "$TD/secure-boot"
    mb check sb.img | tee check.txt
    has check.txt 'BOOTX64\.EFI' '^ok$'
    mb update sb.img --secure-boot --efi-dir "$TD/secure-boot"
    mb check sb.img
  fi

  step "errors"
  blank small.img 16
  expect_fail 'small|room|size' mb install small.img --yes
  blank plain.img 64
  expect_fail 'multiboot drive|partition|--any-drive' mb add plain.img "$TD/tool.efi"
  expect_fail 'No such|not found|cannot' mb add stick.img "$WORK/missing.iso"
  expect_fail '11|label' mb install plain.img --yes --label WAYTOOLONGLABEL
}

# A block device the size of a USB stick, made of an image file.
attach() {
  blank disk.img 1024
  case $(uname -s) in
    Linux)
      DEV=$(sudo losetup --find --show --partscan disk.img)
      cleanup_cmds+=("sudo losetup -d $DEV")
      ;;
    Darwin)
      DEV=$(hdiutil attach -imagekey diskimage-class=CRawDiskImage -nomount disk.img | awk 'NR==1 {print $1}')
      cleanup_cmds+=("hdiutil detach $DEV -force")
      ;;
    *) fail "no block devices on $(uname -s)" ;;
  esac
  echo "attached as $DEV"
}

# The disk holding the running system.
system_disk() {
  case $(uname -s) in
    Linux)
      # The device of / (its parent disk, if a partition), found by number
      # in sysfs: the mount source may be a name like /dev/root, and lsblk
      # does not always name the parent.
      local d
      d=$(readlink -f "/sys/dev/block/$(findmnt -no MAJ:MIN / | tr -d ' ')")
      [ -e "$d/partition" ] && d=$(dirname "$d")
      echo "/dev/$(basename "$d")"
      ;;
    Darwin) diskutil info / | awk -F: '/Part of Whole/ {gsub(/ /, "", $2); print "/dev/" $2}' ;;
  esac
}

device_mode() {
  SUDO=sudo
  # sudo resets the environment.
  [ -z "${LLVM_PROFILE_FILE:-}" ] || SUDO="sudo env LLVM_PROFILE_FILE=$LLVM_PROFILE_FILE"
  attach
  step "install on $DEV"
  mb install "$DEV" --yes --seed 1
  # The system may mount the new volumes (macOS): add unmounts them first.
  sleep 3
  step "add, list, check on $DEV"
  populate "$DEV"
  printf '{ "timeout": 5 }\n' > config.json
  mb put "$DEV" config.json /multiboot/config.json
  mb cat "$DEV" /multiboot/config.json | cmp - config.json
  mb check "$DEV"
  step "update on $DEV"
  mb update "$DEV"
  mb check "$DEV"
  mb logs "$DEV" -n 0 | grep '(host: update)' >/dev/null || fail "no update session in the log"
  case $(uname -s) in
    Linux) sudo sfdisk -d "$DEV" ;;
    Darwin) diskutil list "$DEV" ;;
  esac
  step "the system disk is refused"
  sys=$(system_disk)
  echo "system disk: $sys"
  expect_fail 'running system' mb install "$sys" --yes
}

# Installed by a previous release, updated by this one: the drive keeps
# its images and configuration and passes the checks; the boot itself is
# tested by boot.sh.
upgrade_mode() {
  [ -x "$OLD" ] || fail "no previous release binary: $OLD"
  step "install with $("$OLD" --version)"
  blank stick.img 1024
  "$OLD" install stick.img --yes --seed 1
  "$OLD" add stick.img "$TD/test.iso" "$TD/tool.efi" --dest /isos
  printf '{ "timeout": 0 }\n' > config.json
  "$OLD" put stick.img config.json /multiboot/config.json
  step "update with $("$MB" --version)"
  mb update stick.img
  mb check stick.img
  mb cat stick.img /multiboot/config.json | cmp - config.json
  mb list stick.img | tee list.txt
  has list.txt '^/isos/test\.iso' '^/isos/tool\.efi'
  mb logs stick.img -n 0 | tee logs.txt
  has logs.txt '\(host: install\)' '\(host: update\)'
  [ -z "$OUT" ] || cp stick.img "$OUT"
}

case $MODE in
  file) file_mode ;;
  device) device_mode ;;
  upgrade) upgrade_mode ;;
  *) fail "unknown mode $MODE" ;;
esac
printf '\nCLI e2e (%s): %d steps passed\n' "$MODE" "$n"
