#!/usr/bin/env bash
# Catalogue of real, unmodified images used by ci/real-iso/run.sh.
# Usage: isos.sh NAME  ->  prints "KIND URL [member=GLOB] [ext=EXT] [sha256=HEX]"
#   KIND: linux | bsd | tool (booted until DHCP or a known screen, see
#         run.sh) | windows (unattended Setup);
#   URL: the image, or a .zip, .bz2 or .xz holding it;
#   member: the file to take from a .zip (default: its only .iso/.img);
#   ext: iso | img | efi, the image type (default: from the URL);
#   sha256: the download's checksum, from the publisher (checked).
# Versioned file names are resolved from the official directory listings so
# the tests follow current releases.
set -euo pipefail

latest() { # URL REGEX -> newest matching file name in a directory listing
  curl -fsSL "$1" | grep -oE "$2" | sort -uV | tail -n 1
}

case "${1:?usage: isos.sh NAME}" in
arch)
  echo "linux https://geo.mirror.pkgbuild.com/iso/latest/archlinux-x86_64.iso" ;;
ubuntu-server)
  base=https://releases.ubuntu.com/26.04/
  echo "linux $base$(latest $base 'ubuntu-26\.04(\.[0-9]+)?-live-server-amd64\.iso')" ;;
ubuntu-desktop)
  base=https://releases.ubuntu.com/26.04/
  echo "linux $base$(latest $base 'ubuntu-26\.04(\.[0-9]+)?-desktop-amd64\.iso')" ;;
fedora-workstation)
  rel=https://dl.fedoraproject.org/pub/fedora/linux/releases/
  v=$(curl -fsSL $rel | grep -oE 'href="[0-9]+/"' | grep -oE '[0-9]+' | sort -n | tail -n 1)
  base=$rel$v/Workstation/x86_64/iso/
  echo "linux $base$(latest "$base" 'Fedora-Workstation-Live[-A-Za-z0-9_.]*\.iso')" ;;
debian-netinst)
  base=https://cdimage.debian.org/debian-cd/current/amd64/iso-cd/
  echo "linux $base$(latest $base 'debian-[0-9.]+-amd64-netinst\.iso')" ;;
debian-live)
  base=https://cdimage.debian.org/debian-cd/current-live/amd64/iso-hybrid/
  echo "linux $base$(latest $base 'debian-live-[0-9.]+-amd64-standard\.iso')" ;;
nixos)
  # Minimal installer of the newest NixOS release (YY.05 or YY.11) whose
  # channel exists; the channel's "latest" link redirects to the versioned
  # file (so ISO_CACHE notices new builds).
  y=$(date -u +%y)
  for v in "$y.11" "$y.05" "$((10#$y - 1)).11" "$((10#$y - 1)).05"; do
    url=$(curl -fsS -o /dev/null -w '%{redirect_url}' \
      "https://channels.nixos.org/nixos-$v/latest-nixos-minimal-x86_64-linux.iso" 2>/dev/null) || continue
    [ -z "$url" ] || break
  done
  [ -n "$url" ] || { echo "nixos: no release channel found" >&2; exit 1; }
  echo "linux $url" ;;
almalinux)
  # Boot ISO (Anaconda, network install) of the newest major release.
  rel=https://repo.almalinux.org/almalinux/
  v=$(curl -fsSL $rel | grep -oE 'href="[0-9]+/"' | grep -oE '[0-9]+' | sort -n | tail -n 1)
  base=$rel$v/isos/x86_64/
  echo "linux $base$(latest "$base" "AlmaLinux-$v\\.[0-9]+-x86_64-boot\\.iso")" ;;
opensuse-tumbleweed)
  # Network installer (linuxrc, then YaST) of the newest snapshot.
  base=https://download.opensuse.org/tumbleweed/iso/
  echo "linux $base$(latest $base 'openSUSE-Tumbleweed-NET-x86_64-Snapshot[0-9]+-Media\.iso')" ;;
rocky)
  # Boot ISO (Anaconda, network install) of the newest major release.
  rel=https://download.rockylinux.org/pub/rocky/
  v=$(curl -fsSL $rel | grep -oE 'href="[0-9]+/"' | grep -oE '[0-9]+' | sort -n | tail -n 1)
  base=$rel$v/isos/x86_64/
  echo "linux $base$(latest "$base" "Rocky-$v\\.[0-9]+-x86_64-boot\\.iso")" ;;
freebsd)
  # Installer (disc1, a live system) of the newest release.
  rel=https://download.freebsd.org/releases/ISO-IMAGES/
  v=$(curl -fsSL $rel | grep -oE 'href="[0-9]+\.[0-9]+/"' | grep -oE '[0-9]+\.[0-9]+' | sort -V | tail -n 1)
  f=FreeBSD-$v-RELEASE-amd64-disc1.iso.xz
  sum=$(curl -fsSL "$rel$v/CHECKSUM.SHA256-FreeBSD-$v-RELEASE-amd64" | sed -n "s/^SHA256 ($f) = \([0-9a-f]*\)$/\1/p")
  echo "bsd $rel$v/$f sha256=$sum" ;;
hirens-bootcd-pe)
  # Hiren's BootCD PE (Windows PE with tools): one URL for every version,
  # so the version goes in the URL's fragment (ISO_CACHE then notices a new
  # one); the checksum is the download page's.
  page=$(curl -fsSL https://www.hirensbootcd.org/download/)
  v=$(grep -oE 'v[0-9]+\.[0-9]+(\.[0-9]+)?\.iso' <<<"$page" | head -n 1)
  sum=$(grep -oE 'sha256">[0-9a-f]{64}' <<<"$page" | head -n 1 | cut -d'>' -f2)
  echo "tool https://www.hirensbootcd.org/files/HBCD_PE_x64.iso#${v%.iso} sha256=$sum" ;;
memtest86plus | memtest86plus-efi)
  # Memtest86+ (memtest.org): the ISO, or the bare EFI application.
  v=$(curl -fsSL https://www.memtest.org/ | grep -oE 'download/v[0-9.]+/' | sort -uV | tail -n 1)
  base=https://www.memtest.org/$v
  if [ "$1" = memtest86plus ]; then
    echo "tool $base$(latest "$base/sha256sum.txt" 'mt86plus_[0-9.]+_x86_64\.iso\.zip') member=memtest.iso"
  else
    echo "tool $base$(latest "$base/sha256sum.txt" 'mt86plus_[0-9.]+\.binaries\.zip') member=mt86p_*_x86_64 ext=efi"
  fi ;;
openbsd | openbsd-img)
  # Installer of the newest release: the CD image, or the disk image.
  rel=https://cdn.openbsd.org/pub/OpenBSD/
  v=$(curl -fsSL $rel | grep -oE 'href="[0-9]+\.[0-9]+/"' | grep -oE '[0-9]+\.[0-9]+' | sort -V | tail -n 1)
  ext=iso
  [ "$1" = openbsd ] || ext=img
  echo "bsd $rel$v/amd64/install${v//./}.$ext" ;;
opnsense | opnsense-img)
  # Newest release: the installer ISO (live system), or the VGA disk image.
  rel=https://pkg.opnsense.org/releases/
  v=$(curl -fsSL $rel | grep -oE 'href="[0-9]+\.[0-9]+/"' | grep -oE '[0-9]+\.[0-9]+' | sort -V | tail -n 1)
  if [ "$1" = opnsense ]; then
    echo "bsd $rel$v/OPNsense-$v-dvd-amd64.iso.bz2"
  else
    echo "bsd $rel$v/OPNsense-$v-vga-amd64.img.bz2"
  fi ;;
win10)
  # Windows 10 Enterprise 22H2, evaluation edition (en-US), from Microsoft.
  echo "windows https://go.microsoft.com/fwlink/?linkid=2208844&clcid=0x409&culture=en-us&country=US" ;;
win11)
  # Windows 11 Enterprise 24H2, evaluation edition (en-US), from Microsoft.
  echo "windows https://go.microsoft.com/fwlink/?linkid=2289031&clcid=0x409&culture=en-us&country=US" ;;
*)
  echo "unknown ISO: $1" >&2; exit 2 ;;
esac
