#!/usr/bin/env bash
# Catalogue of real, unmodified images used by ci/real-image/run.sh.
# Usage: images.sh NAME  ->  prints "KIND URL [member=GLOB] [ext=EXT] [sha256=HEX]
#        [fallback=URL]"
#   KIND: linux | bsd | tool (booted until DHCP or a known screen, see
#         run.sh) | windows (unattended Setup);
#   URL: the image, or a .zip, .bz2 or .xz holding it;
#   member: the file to take from a .zip (default: its only .iso/.img);
#   ext: iso | img | efi, the image type (default: from the URL);
#   sha256: the download's checksum, from the publisher (checked);
#   fallback: the same image elsewhere, for when URL fails.
# Versioned file names are resolved from the official directory listings so
# the tests follow current releases.
set -euo pipefail

latest() { # URL REGEX -> newest matching file name in a directory listing
  curl -fsSL "$1" | grep -oE "$2" | sort -uV | tail -n 1
}

case "${1:?usage: images.sh NAME}" in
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
  # file (so IMAGE_CACHE notices new builds).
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
  # Network installer (linuxrc, then YaST) of the newest snapshot. Only
  # that one is kept, so a snapshot named here can be gone by the time it
  # is downloaded: the download goes through the Current alias, the
  # snapshot in the fragment (IMAGE_CACHE and ci/plan.sh notice a new one).
  # download.opensuse.org redirects to a mirror, which can be down or lack
  # the file (and retries get the same one): fall back to openSUSE's own
  # server.
  base=https://download.opensuse.org/tumbleweed/iso/
  file=openSUSE-Tumbleweed-NET-x86_64-Current.iso
  snap=$(latest $base 'openSUSE-Tumbleweed-NET-x86_64-Snapshot[0-9]+-Media\.iso' | grep -oE 'Snapshot[0-9]+')
  echo "linux $base$file#$snap fallback=https://downloadcontent.opensuse.org/tumbleweed/iso/$file" ;;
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
  # so the version goes in the URL's fragment (IMAGE_CACHE then notices a new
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
proxmox-ve)
  # Installer of the newest release: it finds its medium by an ID file.
  base=https://enterprise.proxmox.com/iso/
  f=$(latest $base 'proxmox-ve_[0-9.]+-[0-9]+\.iso')
  sum=$(curl -fsSL ${base}SHA256SUMS | awk -v f="$f" '$2 == f { print $1 }')
  echo "linux $base$f sha256=$sum" ;;
truenas)
  # Installer of the newest release (not a beta, RC or nightly): it looks
  # for its medium by ID too.
  base=https://download.sys.truenas.net/
  path=$(curl -fsSL $base | grep -oE 'href="[^"]*/TrueNAS-[-A-Z]*[0-9][0-9.]*\.iso"' |
    sed 's/^href="//; s/"$//' | grep -viE 'beta|rc|alpha|nightl|master' |
    awk -F/ '{ v = $NF; sub(/^TrueNAS-(SCALE-)?/, "", v); print v, $0 }' |
    sort -V | tail -n 1 | cut -d' ' -f2)
  echo "linux $base$path sha256=$(curl -fsSL "$base$path.sha256" | grep -oE '^[0-9a-f]{64}')" ;;
alpine)
  # Standard ISO (live, from RAM) of the newest stable release.
  base=https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/x86_64/
  f=$(latest $base 'alpine-standard-[0-9.]+-x86_64\.iso')
  echo "linux $base$f sha256=$(curl -fsSL "$base$f.sha256" | cut -d' ' -f1)" ;;
void)
  # Live image (base, glibc) of the current release.
  base=https://repo-default.voidlinux.org/live/current/
  f=$(latest $base 'void-live-x86_64-[0-9]+-base\.iso')
  sum=$(curl -fsSL ${base}sha256sum.txt | sed -n "s/^SHA256 ($f) = \([0-9a-f]*\)$/\1/p")
  echo "linux $base$f sha256=$sum" ;;
tails)
  # The USB image (GPT, one EFI system partition; live-boot finds its
  # medium) named by Tails' own update description, with its checksum. Not
  # the ISO: its only El Torito entry is isolinux's (BIOS only).
  json=$(curl -fsSL https://tails.net/install/v2/Tails/amd64/stable/latest.json | tr -d ' \n')
  entry=$(grep -oE '"sha256":"[0-9a-f]{64}","size":[0-9]+,"url":"[^"]*\.img"' <<<"$json" | head -n 1)
  url=${entry##*\"url\":\"} url=${url%\"}
  echo "linux $url sha256=$(grep -oE '[0-9a-f]{64}' <<<"$entry")" ;;
kali)
  # Installer ISO (hybrid, debian-installer) of the current release. The
  # live ISO is published as a torrent only (no web seed): not
  # downloadable here. The closing quote of the listing's href: not the
  # .iso.torrent files.
  base=https://cdimage.kali.org/current/
  f=$(latest $base 'kali-linux-[0-9.]+[a-z]?-installer-amd64\.iso"' | tr -d '"')
  sum=$(curl -fsSL ${base}SHA256SUMS | awk -v f="$f" '$2 == f { print $1 }')
  echo "linux $base$f sha256=$sum" ;;
pop-os)
  # Live ISO (systemd-boot under UEFI) of the newest LTS build, from the
  # API Pop!_OS' own downloads use.
  y=$(date -u +%y)
  for v in "$y.04" "$((10#$y - 2)).04" "$((10#$y - 4)).04"; do
    info=$(curl -fsS "https://api.pop-os.org/builds/$v/intel" 2>/dev/null) || continue
    grep -q '"url"' <<<"$info" && break
  done
  url=$(grep -oE '"url":"[^"]*\.iso"' <<<"$info" | cut -d'"' -f4)
  echo "linux $url sha256=$(grep -oE '"sha_sum":"[0-9a-f]{64}"' <<<"$info" | cut -d'"' -f4)" ;;
freedos)
  # Legacy CD of the newest release: a 1.44 MB El Torito diskette image
  # (floppy emulation, BIOS only) that boots FreeDOS.
  rel=https://www.ibiblio.org/pub/micro/pc-stuff/freedos/files/distributions/
  v=$(curl -fsSL $rel | grep -oE 'href="[0-9]+\.[0-9]+/"' | grep -oE '[0-9]+\.[0-9]+' | sort -V | tail -n 1)
  f=FD${v//./}-LegacyCD.zip
  sum=$(curl -fsSL "$rel$v/verify.txt" | awk -v f="$f" '$2 == f && length($1) == 64 { print $1 }')
  echo "tool $rel$v/$f member=FD${v//./}LGCY.iso sha256=$sum" ;;
win10)
  # Windows 10 Enterprise 22H2, evaluation edition (en-US), from Microsoft.
  echo "windows https://go.microsoft.com/fwlink/?linkid=2208844&clcid=0x409&culture=en-us&country=US" ;;
win11)
  # Windows 11 Enterprise 24H2, evaluation edition (en-US), from Microsoft.
  echo "windows https://go.microsoft.com/fwlink/?linkid=2289031&clcid=0x409&culture=en-us&country=US" ;;
winserver2025)
  # Windows Server 2025, evaluation edition (en-US), from Microsoft; the
  # answer file installs image 1 (Standard, Server Core).
  echo "windows https://go.microsoft.com/fwlink/?linkid=2293312&clcid=0x409&culture=en-us&country=US" ;;
*)
  echo "unknown image: $1" >&2; exit 2 ;;
esac
