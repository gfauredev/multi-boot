#!/usr/bin/env bash
# Boots one real, unmodified image (ISO, disk image or EFI application; see
# images.sh) from a multiboot drive under QEMU/KVM + OVMF and decides whether
# it reached its own environment:
#   linux, bsd, tool: the booted system came up far enough to ask for a
#            DHCP lease (only an OS does that; the NIC has no option ROM, so
#            the firmware never touches the network), or showed a screen
#            only it shows (pass_re below: for systems that do not ask for
#            a lease, such as Memtest86+);
#   windows: unattended Setup found its install image (the ISO, attached by
#            multiboot's temporary answer file and helper) and applied it to
#            an empty target disk (checked on the disk after Setup's first
#            reboot). The test's answer file is the user answer file that
#            multiboot merges; a FAT drive holds diagnostics and Setup logs.
# Screenshots are taken periodically and OCR'd for the report. A run that
# fails with the VM still up (frozen, too slow) also leaves what the VM and
# the host were doing in vm-state.txt; host.txt describes the host.
# Usage: ci/real-image/run.sh NAME [EXPERIMENT]   (needs nix, sudo, unless
#        run as root, for the Windows disk check, and /dev/kvm: without it,
#        QEMU emulates the CPU, many times slower, so raise LIMIT)
# Environment (ci/local.sh sets these for local runs):
#   WORK         scratch directory (default /mnt/real-image)
#   IMAGE_FILE     boot this image instead of downloading NAME's
#   KIND         linux | bsd | tool | windows, for an IMAGE_FILE whose NAME
#                images.sh lacks
#   IMAGE_CACHE    keep downloads in this directory and reuse them
#   VIEW         gtk | vnc: show the VM (vnc: 127.0.0.1:5900+VNC_DISPLAY)
#   INTERACTIVE  1: no key presses and no verdict until the VM stops (you
#                drive it; implies VIEW=gtk unless VIEW is set)
#   LIMIT        seconds before the run is stopped (default: 900 for Linux,
#                18000 for Windows)
# shellcheck disable=SC2054 # commas are QEMU option syntax
set -euo pipefail
# Their names before the rename (ISO_FILE, ISO_CACHE), still accepted.
IMAGE_FILE=${IMAGE_FILE:-${ISO_FILE:-}}
IMAGE_CACHE=${IMAGE_CACHE:-${ISO_CACHE:-}}
name=${1:?usage: run.sh NAME [EXPERIMENT]}
# Experiments (diagnostic variants, not product behaviour):
#   gap-window: also write the ISO raw into free space after the exFAT
#     partition, under its own GPT entry that overlaps nothing, and keep
#     multiboot away from the GPT (firmware-only handoff). Tells whether the
#     booted OS can use a non-overlapping window.
#   secure-boot: Secure Boot enforced, Microsoft keys enrolled (OVMF with
#     SMM); the stick holds the Secure Boot bundle signed with the test key,
#     enrolled as a MOK. Windows passes once Windows PE runs (the answer
#     file's first command wrote diag.txt): Secure Boot is about the boot
#     chain, Setup's later steps are the Windows handoff's business.
#   bios: legacy BIOS (SeaBIOS) instead of UEFI: multiboot's MBR code and
#     BIOS loader start the ISO's El Torito BIOS image.
#   target-first: the target disk on its own AHCI controller in a PCI slot
#     before the USB controller, so the firmware lists it before the stick
#     (rdisk(0)). Tells whether Windows Setup picks its system disk by
#     firmware disk order when it cannot map its boot device to a disk.
experiment=${2:-}
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
work=${WORK:-/mnt/real-image}/$name${experiment:+-$experiment}
out=$work/out
mkdir -p "$out/shots"
cd "$work"

log() { echo "[$(date +%T)] $*"; }

if [ -n "${IMAGE_FILE:-}" ]; then
  [ -f "$IMAGE_FILE" ] || { echo "IMAGE_FILE $IMAGE_FILE: no such file" >&2; exit 2; }
  IMAGE_FILE=$(realpath "$IMAGE_FILE")
  kind=${KIND:-$("$here/images.sh" "$name" 2>/dev/null | cut -d' ' -f1 || true)}
  url="local file $IMAGE_FILE"
  extra=""
else
  read -r kind url extra < <("$here/images.sh" "$name") || true
fi
case $kind in linux | bsd | tool | windows) ;; *)
  echo "$name: unknown image (see ci/real-image/images.sh; with IMAGE_FILE, set KIND=linux|bsd|tool|windows)" >&2
  exit 2 ;;
esac
# Archive member, image type, etc. (images.sh's key=value fields).
member="" ext="" sha256="" fallback=""
for kv in $extra; do
  case $kv in
  member=*) member=${kv#member=} ;;
  ext=*) ext=${kv#ext=} ;;
  sha256=*) sha256=${kv#sha256=} ;;
  fallback=*) fallback=${kv#fallback=} ;;
  esac
done
# The URL without query or fragment (curl sends no fragment).
path=${url%%[?#]*}
src=${IMAGE_FILE:-$path}
src=${src%.bz2}
src=${src%.xz}
if [ -z "$ext" ]; then
  case ${member:-$src} in
  *.img | *.IMG) ext=img ;;
  *.efi | *.EFI) ext=efi ;;
  *) ext=iso ;;
  esac
fi
# The image as copied onto the stick (/isos/NAME.EXT).
img=$name.$ext
interactive=${INTERACTIVE:-}
[ -z "$interactive" ] || VIEW=${VIEW:-gtk}
sudo=sudo
[ "$(id -u)" != 0 ] || sudo=""
tools=$(nix build --no-link --print-out-paths "$repo#real-image-tools")
cli=$(nix build --no-link --print-out-paths "$repo#cli")
if [ "$experiment" = secure-boot ]; then
  ovmf=$(nix build --no-link --print-out-paths "$repo#ovmf-sb")
  vars=$(nix build --no-link --print-out-paths "$repo#ovmf-sb-vars-mok")
  bundle=$(nix build --no-link --print-out-paths "$repo#sb-test-bundle")
  install_args=(--secure-boot --efi-dir "$bundle")
  machine=q35,smm=on
elif [ "$experiment" = bios ]; then
  ovmf=""
  vars=/dev/null
  install_args=()
  machine=q35
else
  ovmf=$(nix build --no-link --print-out-paths "$repo#ovmf")
  vars=$ovmf/FV/OVMF_VARS.fd
  install_args=()
  machine=q35
fi
export PATH="$cli/bin:$tools/bin:$PATH"
df -h "$work"

[ -n "${IMAGE_FILE:-}" ] || log "downloading $url (unless cached)"
# Downloads the image to $1, unpacking it if the URL is an archive.
fetch() {
  local dl=$1.download from=$url rc tries=0
  rm -f "$dl"
  # A transfer cut off midway (curl 18: partial file, 56: receive error,
  # 92: HTTP/2 stream error) resumes where it stopped; curl's own --retry
  # retries the other transient errors. A server that does not answer
  # within 20 s, or stalls for 60 s, is a timeout (28): retried, not waited
  # for. Any other failure: the fallback URL, if any, from the start (it may
  # hold another build).
  until curl -fL --connect-timeout 20 --speed-limit 1024 --speed-time 60 \
    --retry 5 --retry-delay 10 --no-progress-meter -C - -o "$dl" \
    -w 'from %{url_effective} (%{remote_ip}): %{size_download} bytes in %{time_total} s\n' "$from"; do
    rc=$?
    tries=$((tries + 1))
    if [[ $rc =~ ^(18|56|92)$ ]] && [ $tries -lt 5 ]; then
      log "download cut off (curl $rc) after $(($(stat -c %s "$dl" 2>/dev/null || echo 0) >> 20)) MiB: resuming"
      sleep 10
    elif [ -n "$fallback" ] && [ "$from" != "$fallback" ]; then
      log "download failed (curl $rc): trying $fallback"
      from=$fallback tries=0
      rm -f "$dl"
    else
      exit $rc
    fi
  done
  sha256sum "$dl" | sed "s|$dl|${path##*/}|" >"$out/sha256-download.txt"
  if [ -n "$sha256" ] && ! grep -q "^$sha256 " "$out/sha256-download.txt"; then
    echo "${path##*/}: SHA-256 $(cut -d' ' -f1 "$out/sha256-download.txt"), the publisher's is $sha256" >&2
    rm -f "$dl"
    exit 1
  fi
  case $path in
  *.zip)
    local list m
    list=$(unzip -Z1 "$dl")
    if [ -n "$member" ]; then
      # shellcheck disable=SC2053 # member is a glob
      m=$(while read -r f; do [[ $f != $member ]] || echo "$f"; done <<<"$list" | head -n 1)
    else
      m=$(grep -iE '\.(iso|img)$' <<<"$list" | head -n 1)
    fi
    [ -n "$m" ] || { echo "no ${member:-.iso or .img} in ${path##*/}: $list" >&2; exit 1; }
    log "unpacking $m"
    unzip -p "$dl" "$m" >"$1"
    rm "$dl" ;;
  *.bz2) log "unpacking"; bzip2 -dc "$dl" >"$1"; rm "$dl" ;;
  *.xz) log "unpacking"; xz -dc "$dl" >"$1"; rm "$dl" ;;
  *) mv "$dl" "$1" ;;
  esac
}
rm -f "$img"
if [ -n "${IMAGE_FILE:-}" ]; then
  log "using $IMAGE_FILE"
  ln -s "$IMAGE_FILE" "$img"
elif [ -n "${IMAGE_CACHE:-}" ]; then
  mkdir -p "$IMAGE_CACHE"
  cached=$IMAGE_CACHE/$img
  # A new release (another URL) replaces the cached file.
  if [ -s "$cached" ] && [ "$(cat "$cached.url" 2>/dev/null)" = "$url" ]; then
    log "using the cached $cached"
  else
    fetch "$cached.part"
    mv "$cached.part" "$cached"
    printf '%s\n' "$url" >"$cached.url"
  fi
  ln -s "$cached" "$img"
else
  fetch "$img"
fi
size=$(stat -L -c %s "$img")
log "image: $img, $((size >> 20)) MiB"
sha256sum "$img" | tee "$out/sha256.txt"

# The multiboot drive: the ISO plus room for the file system and the ESP.
if [ "$experiment" = gap-window ]; then
  truncate -s $((2 * (size >> 30) + 4))G stick.img
  multiboot install stick.img --yes --seed 1 --data-size $(((size >> 30) + 2))G
else
  truncate -s $(((size >> 30) + 2))G stick.img
  multiboot install stick.img --yes --seed 1 "${install_args[@]}"
fi
multiboot add stick.img "$img" --dest /isos
echo '{"timeout": 0}' >config.json
if [ "$experiment" = gap-window ]; then
  data_end=$(sgdisk -i 1 stick.img | sed -n 's/^Last sector: \([0-9]*\).*/\1/p')
  first=$(((data_end / 2048 + 1) * 2048))
  last=$((first + (size + 511) / 512 - 1))
  dd if="$img" of=stick.img bs=4M seek=$((first * 512)) oflag=seek_bytes conv=notrunc status=none
  sgdisk -a 1 -n "3:$first:$last" -t 3:0700 -c 3:isowindow -A 3:set:60 stick.img
  sgdisk -p stick.img
  echo '{"timeout": 0, "handoff_order": ["firmware-only"]}' >config.json
fi
rm "$img"
multiboot put stick.img config.json /multiboot/config.json
multiboot explain stick.img | tee "$out/explain.txt"

[ -z "$ovmf" ] || { cp "$vars" vars.fd && chmod +w vars.fd; }
: >serial.log
# The stick's USB controller. QEMU's xHCI fails the 384 KiB reads with
# which FreeBSD mounts OPNsense's disk image ("CCB request completed with
# an error", also when the image is the stick itself): EHCI for that one.
usb='qemu-xhci'
case $name in opnsense-img) usb='usb-ehci' ;; esac
if [ -e /dev/kvm ]; then
  # Windows guests under nested KVM (e.g. GitHub Actions on Azure) freeze
  # or crawl without Hyper-V enlightenments: hv_relaxed disables strict
  # watchdog timeouts, hv_spinlocks yields on preempted lock holders, and
  # hv_time/hv_synic/hv_stimer/hv_vapic/hv_tlbflush/hv_ipi replace costly
  # emulated timers and APIC/IPI exits.
  cpu=host
  if [ "$kind" = windows ] || [[ $name == hirens* ]]; then
    cpu=host,hv_relaxed,hv_vapic,hv_spinlocks=0x1fff,hv_vpindex,hv_runtime,hv_time,hv_synic,hv_stimer,hv_tlbflush,hv_ipi,hv_frequencies
  fi
  accel=(-enable-kvm -cpu "$cpu")
else
  log "no /dev/kvm: QEMU emulates the CPU (TCG), many times slower"
  accel=(-accel tcg,thread=multi -cpu max)
fi
qemu=(qemu-system-x86_64 "${accel[@]}" -machine "$machine" -smp "$(nproc)" -m 4096
  -rtc base=utc,clock=host
  -vga std -serial file:serial.log -no-reboot
  -monitor unix:mon.sock,server=on,wait=off
  -device "$usb,id=usb"
  -drive if=none,id=stick,format=raw,cache=unsafe,file=stick.img
  -device usb-storage,bus=usb.0,drive=stick,removable=on)
[ "$experiment" != target-first ] || qemu[-5]+=",addr=0x1e" qemu[-1]+=",bootindex=0"
# SeaBIOS boots only the first hard disk: make it the stick (Windows runs
# add an IDE target disk, which would come first).
[ "$experiment" != bios ] || qemu[-1]+=",bootindex=0"
# UEFI firmware (none: SeaBIOS, QEMU's default).
[ -z "$ovmf" ] || qemu+=(-drive "if=pflash,format=raw,unit=0,readonly=on,file=$ovmf/FV/OVMF_CODE.fd"
  -drive if=pflash,format=raw,unit=1,file=vars.fd)
# Secure Boot OVMF: the variable flash is only writable from SMM.
[ "$experiment" != secure-boot ] || qemu+=(-global driver=cfi.pflash01,property=secure,value=on)
# Seconds during which Enter is pressed (boot menus without a timeout;
# installers asking language/country/keyboard before configuring the network).
enter_until=50
# A screen that proves the system runs (OCR, case-insensitive ERE), for
# systems that may not ask for a DHCP lease.
pass_re=""
# Network cards (OPNsense: LAN and WAN; it asks for a lease on WAN only).
nics=1
# Press a key once the ISO's loader starts ("Press any key to boot from
# CD or DVD", Windows boot managers).
press_key=""
# A prompt on the serial console answered once with Enter (its last line).
serial_enter=""
# More failure screens (OCR, ERE) for this image.
extra_fail=""
[ "$kind" != windows ] || press_key=1
case $name in
debian-netinst | kali) enter_until=150 ;;
# Its test screen (the inverted title bar reads poorly).
memtest86plus*) pass_re='Memtest86\+|Testing: *[0-9.]+ ?[KMG]B|Test #[0-9]+ \[' ;;
# boot> and the loader's menu start on their own; a key press would stop
# the installer's autoinstall (DHCP) or start OPNsense's interface
# assignment and importer dialogs.
openbsd*)
  enter_until=0
  pass_re='OpenBSD.*installation|installation program|\(I\)nstall, \(U\)pgrade' ;;
opnsense*)
  enter_until=0
  nics=2
  pass_re='\*\*\* OPNsense|OPNsense\.(localdomain|internal)' ;;
# bsdinstall, once the kernel has mounted the ISO: its title line (OCR
# reads little of its dialogs) or its first dialog. Not the loader's menu,
# which reads "Welcome to FreeBSD" and draws the title in ASCII art. The
# install media's dual console first asks for the terminal type.
freebsd*)
  serial_enter='Console type \[[a-z0-9]+\]: *$'
  pass_re='^ *FreeBSD Installer *$|begin an installation|use the live system' ;;
# Windows PE: its boot manager asks for a key, then PE brings the network
# up (DHCP).
hirens*) press_key=1 ;;
# Installers that look for their medium by an ID file; their failure
# screens. TrueNAS shows its console menu (Enter picks Install/Upgrade, the
# next screen asks for the destination disk) and asks for no lease.
proxmox-ve) extra_fail='no device with valid ISO found|check your installation medium' ;;
truenas)
  extra_fail='no device with valid ISO found'
  pass_re='Install/Upgrade|Choose destination media|TrueNAS.*(Install|Console Setup)' ;;
# Live systems that ask for no lease before a login: their login prompt.
# Tails brings the network up only once its Welcome Screen is done.
alpine) pass_re='localhost login:|Welcome to Alpine' ;;
void) pass_re='void-live login:' ;;
tails) pass_re='Welcome to Tails|Start Tails' ;;
# The diskette image's installer (OCR reads the O as a zero).
freedos)
  enter_until=0
  pass_re='Free ?D[O0]S [0-9.]+ - Install|preferred language' ;;
esac
case $kind in
linux | bsd | tool)
  limit=${LIMIT:-900}
  # Windows PE starts slowly through the emulated USB stick.
  case $name in hirens*) limit=${LIMIT:-2400} ;; esac
  for i in $(seq 0 $((nics - 1))); do
    qemu+=(-netdev "user,id=n$i" -device "e1000,netdev=n$i,romfile="
      -object "filter-dump,id=d$i,netdev=n$i,file=net$i.pcap")
  done
  fail_re='emergency|Kernel panic|initramfs\)|Unable to find a medium|did not show up|Dropping to|rootfs ?\]|dracut:/#|mountroot>|^panic:|cannot open root'
  [ -z "$extra_fail" ] || fail_re+="|$extra_fail"
  ;;
windows)
  # Applying the image takes hours through the emulated USB stick.
  limit=${LIMIT:-18000}
  truncate -s 32M answer.img
  mkfs.fat -n MBDIAG answer.img >/dev/null
  fw=uefi
  [ "$experiment" != bios ] || fw=bios
  # Keep this firmware's lines between the uefi:/bios: markers.
  awk -v fw="$fw" '/<!-- (uefi|bios): -->/ { sect = substr($2, 1, 4); next }
    /<!-- :(uefi|bios) -->/ { sect = ""; next }
    sect == "" || sect == fw' "$here/autounattend.xml" >autounattend.xml
  multiboot put stick.img autounattend.xml /multiboot/autounattend.xml
  # CRLF (-t): cmd mis-finds labels in LF-only batch files.
  mcopy -t -i answer.img "$here/mb-diag.cmd" ::mb-diag.cmd
  mcopy -t -i answer.img "$here/mb-logcopy.cmd" ::mb-logcopy.cmd
  truncate -s 64G target.img
  qemu+=(-drive if=none,id=answer,format=raw,file=answer.img
    -device usb-storage,bus=usb.0,drive=answer,removable=on
    -drive if=none,id=target,format=raw,cache=unsafe,file=target.img
    -device ide-hd,bus=ide.0,drive=target)
  [ "$experiment" != target-first ] ||
    qemu[-1]=ahci,id=sata1,addr=0x3 qemu+=(-device ide-hd,bus=sata1.0,drive=target)
  fail_re='media driver|Windows could not|Windows cannot|run Windows 1|Load driver|Select the driver|No signed device|failed to start|recovery|0xc0|unable to create|could not create|couldn.t create|can.t be installed|installation was canceled|Select location'
  ;;
esac

mon() { printf '%s\n' "$*" | socat -t 1 - UNIX-CONNECT:mon.sock >/dev/null 2>&1 || true; }
# A monitor command's output, without the echoed command line.
mon_out() {
  echo "--- $*"
  printf '%s\n' "$*" | timeout 10 socat -t 2 - UNIX-CONNECT:mon.sock 2>&1 |
    tr -d '\r' | grep -avE '^\(qemu\)|^QEMU .* monitor' || echo "(no answer)"
}
# As root, without ever asking for a password (local runs).
root() { ${sudo:+sudo -n} "$@"; }
host_info() {
  echo "CPU: $(sed -n 's/^model name[^:]*: //p' /proc/cpuinfo | head -n 1), $(nproc) online"
  echo "kernel: $(uname -r)"
  grep -H . /sys/module/kvm*/parameters/* 2>/dev/null | sed 's|^/sys/module/||'
}
# What the VM is doing, for failures that do not reproduce. Two samples:
# what moves between them tells a halted guest (HLT=1, no exits) from a
# spinning one (same RIPs, QEMU's CPU threads busy) and from one that works
# but whose disks went idle.
vm_state() {
  local i t cpu
  for i in 1 2; do
    echo "=== sample $i at $(date -u +%T)"
    mon_out info status
    mon_out info registers -a
    for ((cpu = 0; cpu < $(nproc); cpu++)); do mon_out info lapic "$cpu"; done
    mon_out info blockstats
    echo "--- QEMU threads: name, state, user and system ticks, waiting in"
    for t in /proc/"$qpid"/task/*; do
      # The name, in parentheses, can hold spaces.
      echo "$(cat "$t/comm"): $(sed 's/.*) //' "$t/stat" | cut -d' ' -f1,12,13) $(root cat "$t/wchan")"
    done
    echo "--- KVM counters (nonzero)"
    # shellcheck disable=SC2016 # expanded by sh
    root sh -c 'cd /sys/kernel/debug/kvm/"$1"-* && grep -s . *' sh "$qpid" | grep -v ':0$'
    [ "$i" = 2 ] || sleep 10
  done
  echo "=== host"
  uptime
  free -m
  df -h "$work"
  root dmesg | tail -n 60
}
n=0
shot() { # take a screenshot, OCR it into ocr.txt
  n=$((n + 1))
  local f
  f=$(printf '%s/shots/%03d-%04ds.png' "$out" "$n" "$1")
  mon "screendump $f -f png"
  sleep 1
  if [ -s "$f" ]; then
    tesseract "$f" - 2>/dev/null | grep -v '^\s*$' >ocr.txt || true
    cp ocr.txt "$out/ocr-last.txt"
  fi
}
dhcp_seen() {
  local p
  for p in net*.pcap; do
    [ -s "$p" ] && tcpdump -nr "$p" 'udp port 67 or udp port 68' 2>/dev/null | grep . >/dev/null && return 0
  done
  return 1
}

case ${VIEW:-} in
"") qemu+=(-display none) ;;
gtk) qemu+=(-display gtk) ;;
vnc)
  qemu+=(-display none -vnc "127.0.0.1:${VNC_DISPLAY:-0}")
  log "VM screen: VNC on 127.0.0.1:$((5900 + ${VNC_DISPLAY:-0}))"
  ;;
*) echo "VIEW=$VIEW: use gtk or vnc" >&2; exit 2 ;;
esac

host_info >"$out/host.txt"
head -n 2 "$out/host.txt"
log "booting under QEMU/KVM${interactive:+ (interactive: the verdict comes when the VM stops)}"
"${qemu[@]}" &
qpid=$!
start=$SECONDS
verdict=""
reason=""
strikes=0
next_shot=0
same_since=0
prev_ocr=""
while kill -0 $qpid 2>/dev/null; do
  t=$((SECONDS - start))
  if [ -n "$interactive" ]; then
    # Screenshots only (for the report); the person drives the VM.
    if [ $t -ge $next_shot ]; then
      shot $t
      next_shot=$((t + 30))
    fi
    sleep 2
    continue
  fi
  # Windows' "Press any key to boot from CD or DVD" (a few seconds): press
  # for 10 s right after multiboot starts the ISO's loader (its serial
  # line), never blindly later: key presses reach Setup's UI (one opened
  # Setup's "Support" link dialog; they can dismiss error dialogs).
  if [ -n "$press_key" ] && [ -z "${pressed:-}" ] &&
    grep -qaE 'starting \\EFI\\BOOT|starting the El Torito' serial.log; then
    pressed=$t
    log "boot loader started after $t s: pressing a key for 10 s"
    (for _ in $(seq 20); do mon "sendkey spc"; sleep 0.5; done) &
  fi
  if [ -n "$serial_enter" ] && [ -z "${answered:-}" ] &&
    tail -c 200 serial.log | tr -d '\r' | grep -qaE "$serial_enter"; then
    answered=$t
    log "serial prompt after $t s: pressing Enter"
    mon "sendkey ret"
  fi
  if [ "$kind" != windows ] && [ $t -ge 10 ] && [ $t -lt $enter_until ] && [ $((t % 4)) -lt 2 ]; then mon "sendkey ret"; fi
  if grep -qa 'boot failed:' serial.log; then
    verdict=FAIL reason="multiboot reported a boot failure"
    break
  fi
  if [ "$kind" != windows ] && dhcp_seen; then
    verdict=PASS reason="the booted system requested a DHCP lease after $t s"
    sleep 20
    shot $((SECONDS - start))
    break
  fi
  if [ "$kind" = windows ] && [ "$experiment" = secure-boot ] && [ $((t % 20)) -lt 2 ] &&
    mtype -i answer.img ::diag.txt 2>/dev/null | grep . >/dev/null; then
    verdict=PASS reason="Windows PE runs under Secure Boot (answer file executed after $t s)"
    sleep 10
    shot $((SECONDS - start))
    break
  fi
  if [ $t -ge $next_shot ]; then
    shot $t
    next_shot=$((t + 30))
    if [ -n "$pass_re" ] && grep -qiE "$pass_re" ocr.txt 2>/dev/null; then
      verdict=PASS reason="its own screen after $t s ($(grep -m 1 -iE "$pass_re" ocr.txt | cut -c1-80))"
      break
    fi
    # Windows Boot Manager's menu (Windows Server: "Windows Setup [EMS
    # Enabled]"): its countdown stops at the first key press, such as the
    # ones for "Press any key to boot from CD or DVD"; Enter starts Setup.
    if [ "$kind" = windows ] && grep -qi 'Choose an operating system to start' ocr.txt 2>/dev/null; then
      log "Windows Boot Manager menu after $t s: pressing Enter"
      mon "sendkey ret"
    fi
    cur_ocr=$(cat ocr.txt 2>/dev/null || true)
    # Windows Setup's progress page barely changes on screen (the answer
    # file's console window covers the percentage): writes to the target
    # disk count as progress too.
    [ "$kind" != windows ] || cur_ocr+=" $(du -k target.img | cut -f1)"
    if [ "$cur_ocr" != "$prev_ocr" ]; then
      prev_ocr=$cur_ocr
      same_since=$t
    elif [ $((t - same_since)) -ge 720 ]; then
      verdict=FAIL reason="screen unchanged for $((t - same_since)) s (stuck)"
      break
    fi
    if grep -qiE "$fail_re" ocr.txt 2>/dev/null; then
      strikes=$((strikes + 1))
      if [ $strikes -ge 2 ]; then
        verdict=FAIL reason="failure on screen: $(grep -iE "$fail_re" ocr.txt | head -n 1)"
        break
      fi
    else
      strikes=0
    fi
  fi
  if [ $t -ge "$limit" ]; then
    shot $t
    verdict=FAIL reason="timeout after $t s"
    break
  fi
  sleep 2
done
elapsed=$((SECONDS - start))
if kill -0 $qpid 2>/dev/null; then
  if [ "$verdict" = FAIL ]; then
    log "$reason: recording the VM's state"
    vm_state >"$out/vm-state.txt" 2>&1 || true
  fi
  # Let mb-logcopy.cmd make a last full pass (every 10th pass, ~2 s each).
  [ "$kind" != windows ] || sleep 30
  kill $qpid
  wait $qpid || true
else
  wait $qpid || true
  log "QEMU exited after $elapsed s"
fi
tr -d '\r' <serial.log | sed 's/\x1b\[[0-9;?]*[A-Za-z]//g' >"$out/serial.log"
multiboot logs stick.img -n 0 >"$out/boot-log.txt" 2>&1 || true

if [ "$kind" = windows ]; then
  for f in diag.txt setupact.log setuperr.log setupact2.log setupact3.log logpaths.txt; do
    mtype -i answer.img "::$f" 2>/dev/null | tr -d '\r' >"$out/$f" || true
  done
  for f in $(mdir -b -i answer.img ::/ 2>/dev/null | grep -io 'found[0-9]*\.log'); do
    mtype -i answer.img "::$f" 2>/dev/null | tr -d '\r' >"$out/$f" || true
  done
  # When (guest time) the guest last wrote each of them.
  mdir -i answer.img ::/ >"$out/answer-files.txt" 2>&1 || true
  # The temporary answer file as Setup read it (the helper moves it once
  # Setup has read it; otherwise it is removed at the next boot).
  multiboot cat stick.img /multiboot/windows/autounattend.used.xml >"$out/autounattend-merged.xml" 2>&1 ||
    multiboot cat stick.img /autounattend.xml >"$out/autounattend-merged.xml" 2>&1 || true
  du -h target.img | tee "$out/target-usage.txt"
  if [ -z "$verdict" ] && [ "$experiment" = secure-boot ] &&
    { [ -s "$out/diag.txt" ] || [ -s "$out/setupact.log" ]; }; then
    # Setup can fail fast (Windows handoff) and reboot between two polls.
    verdict=PASS reason="Windows PE ran under Secure Boot (Setup logs on the answer drive; QEMU exited after $elapsed s)"
  fi
  if [ -z "$verdict" ]; then
    # Setup rebooted (QEMU exits on reboot): did it install Windows?
    loop=$($sudo losetup -f -P -r --show target.img)
    sleep 1
    for p in "$loop"p*; do
      # The kernel, read by path (its PE header), or listed: ntfsls alone
      # missed it after win10 installs whose logs below say they completed;
      # ntfscat alone after win11 and Windows Server 2025 ones. grep reads
      # the whole listing (no -q): stopping at the match would end ntfsls
      # with SIGPIPE, and pipefail would make the match a failure.
      if [ "$($sudo "$tools/bin/ntfscat" "$p" Windows/System32/ntoskrnl.exe 2>/dev/null | head -c 2)" = MZ ] ||
        $sudo "$tools/bin/ntfsls" -p /Windows/System32 "$p" 2>/dev/null | grep -ix 'ntoskrnl.exe' >/dev/null; then
        verdict=PASS reason="Setup applied the image to the target disk ($p) and rebooted after $elapsed s"
      fi
      # Setup's logs, wherever they ended up on the target disk.
      # shellcheck disable=SC2016 # $WINDOWS.~BT is a directory name
      for f in setupact.log setuperr.log \
        '$WINDOWS.~BT/Sources/Panther/setupact.log' '$WINDOWS.~BT/Sources/Panther/setuperr.log' \
        Windows/Panther/setupact.log Windows/Panther/setuperr.log; do
        n="target-$(basename "$p")-$(echo "$f" | tr '/$~' '___')"
        $sudo "$tools/bin/ntfscat" "$p" "$f" 2>/dev/null | tr -d '\r' >"$out/$n" || true
        [ -s "$out/$n" ] || rm -f "$out/$n"
      done
    done
    $sudo "$tools/bin/sgdisk" -p "$loop" >"$out/target-partitions.txt" 2>&1 || true
    $sudo losetup -d "$loop"
    # Setup's own word, in its logs on the target disk: the older engine's
    # (Windows 10), or the newer one's end of its install phase (Windows 11
    # 24H2, Windows Server 2025), after which it asks for the reboot.
    if [ -z "$verdict" ] &&
      grep -qaE 'Setup has completed phase 2|Setup phase change: \[SetupPhaseInstall\] -> \[SetupPhasePostFinalize\]' \
        "$out"/target-* 2>/dev/null; then
      verdict=PASS reason="Setup completed its Windows PE phase (image applied, its log on the target disk) and rebooted after $elapsed s"
    fi
    [ -n "$verdict" ] || verdict=FAIL reason="QEMU exited after $elapsed s without Windows on the target disk"
  fi
fi
if [ -z "$verdict" ] && [ "$kind" != windows ] && dhcp_seen; then
  verdict=PASS reason="the booted system requested a DHCP lease (VM stopped after $elapsed s)"
fi
if [ -z "$verdict" ] && [ -n "$pass_re" ] && grep -qiE "$pass_re" ocr.txt 2>/dev/null; then
  verdict=PASS reason="its own screen (VM stopped after $elapsed s)"
fi
[ -n "$verdict" ] || verdict=FAIL reason="the VM stopped after $elapsed s"

{
  echo "=== SUMMARY: $name ($kind): $verdict: $reason"
  echo "iso: $url"
  if [ -s "$out/vm-state.txt" ]; then
    echo "--- VM when it failed (two samples; all of it in vm-state.txt):"
    sed -n 's/^CPU: /host CPU: /p' "$out/host.txt"
    awk '/^=== sample/ { s = $3 } /^CPU#/ { c = $1 }
      /^[RE]IP=/ { print s, c, $1, $NF }
      /^[a-z0-9-]+: idle_time_ns=/ { split($2, idle, "="); d = $1 }
      /^Read:/ { reads = $3 }
      /^Write:/ && d ~ /^(stick|target|answer):/ {
        printf "%s %s idle for %d s, %d reads, %d writes\n", s, d, idle[2] / 1e9, reads, $3 }' "$out/vm-state.txt"
  fi
  echo "--- multiboot boot log (persisted on the stick):"
  grep -aE 'firmware:|BIOS|booting|window|quirk|RAM disk|starting|shim|Windows|helper|attach|disk order|swapped|HKLM|WARN|ERROR' "$out/boot-log.txt" | cut -c1-160 | head -n 30 || true
  if [ -s "$out/setuperr.log" ] || [ -s "$out/setupact.log" ]; then
    echo "--- Setup errors (setuperr.log, setupact.log, logs found on the target disk):"
    cat "$out/setuperr.log" "$out/setupact.log" "$out"/setupact[23].log "$out"/found*.log "$out"/target-*err* 2>/dev/null | grep -aiE 'error|fail|cannot|could not|source|install\.(wim|esd)' |
      sed -E 's/^[0-9-]+ [0-9:]+, //' | cut -c1-150 | tail -n 12 || true
  fi
  if [ -s "$out/diag.txt" ]; then
    echo "--- Windows Setup view (diag.txt):"
    sed -e '/^== mountvol/,/Possible values/d' "$out/diag.txt" |
      grep -vE '^\s*$|Microsoft|Copyright|On computer|^Leaving|DiskPart' | cut -c1-110 | head -n 30 || true
  fi
  echo "--- last screen (OCR):"
  cut -c1-120 "$out/ocr-last.txt" 2>/dev/null | tail -n 25
} | tee "$out/summary.txt"

if [ "$verdict" = PASS ]; then
  if [ -n "${GITHUB_ACTIONS:-}" ]; then
    body=$(head -c 3800 "$out/summary.txt" | sed -e 's/%/%25/g' | awk 'BEGIN{ORS="%0A"} {print}')
    echo "::notice title=$name passed::$body"
  fi
  exit 0
fi
exit 1
