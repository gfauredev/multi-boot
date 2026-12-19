#!/usr/bin/env bash
# Catalogue of real, unmodified ISOs used by ci/real-iso/run.sh.
# Usage: isos.sh NAME  ->  prints "KIND URL" (KIND: linux | windows).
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
win10)
  # Windows 10 Enterprise 22H2, evaluation edition (en-US), from Microsoft.
  echo "windows https://go.microsoft.com/fwlink/?linkid=2208844&clcid=0x409&culture=en-us&country=US" ;;
win11)
  # Windows 11 Enterprise 24H2, evaluation edition (en-US), from Microsoft.
  echo "windows https://go.microsoft.com/fwlink/?linkid=2289031&clcid=0x409&culture=en-us&country=US" ;;
*)
  echo "unknown ISO: $1" >&2; exit 2 ;;
esac
