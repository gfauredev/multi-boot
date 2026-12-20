#!/usr/bin/env bash
# Boots one real, unmodified ISO (see isos.sh) from a multiboot drive under
# QEMU/KVM + OVMF and decides whether it reached its own environment:
#   linux:   the live system came up far enough to ask for a DHCP lease
#            (only userspace does that; the NIC has no option ROM, so the
#            firmware never touches the network);
#   windows: unattended Setup found its install image (the ISO, attached by
#            multiboot's temporary answer file and helper) and applied it to
#            an empty target disk (checked on the disk after Setup's first
#            reboot). The test's answer file is the user answer file that
#            multiboot merges; a FAT drive holds diagnostics and Setup logs.
# Screenshots are taken periodically and OCR'd for the report.
# Usage: ci/real-iso/run.sh NAME [EXPERIMENT]   (needs /dev/kvm, nix, and
#        sudo, unless run as root, for the Windows disk check)
# Environment (ci/local.sh sets these for local runs, see docs/TESTING.md):
#   WORK         scratch directory (default /mnt/real-iso)
#   ISO_FILE     boot this ISO instead of downloading NAME's
#   KIND         linux | windows, for an ISO_FILE whose NAME isos.sh lacks
#   ISO_CACHE    keep downloads in this directory and reuse them
#   VIEW         gtk | vnc: show the VM (vnc: 127.0.0.1:5900+VNC_DISPLAY)
#   INTERACTIVE  1: no key presses and no verdict until the VM stops (you
#                drive it; implies VIEW=gtk unless VIEW is set)
#   LIMIT        seconds before the run is stopped (default: 900 for Linux,
#                18000 for Windows)
# shellcheck disable=SC2054 # commas are QEMU option syntax
set -euo pipefail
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
work=${WORK:-/mnt/real-iso}/$name${experiment:+-$experiment}
out=$work/out
mkdir -p "$out/shots"
cd "$work"

log() { echo "[$(date +%T)] $*"; }

if [ -n "${ISO_FILE:-}" ]; then
  [ -f "$ISO_FILE" ] || { echo "ISO_FILE $ISO_FILE: no such file" >&2; exit 2; }
  ISO_FILE=$(realpath "$ISO_FILE")
  kind=${KIND:-$("$here/isos.sh" "$name" 2>/dev/null | cut -d' ' -f1 || true)}
  url="local file $ISO_FILE"
else
  read -r kind url < <("$here/isos.sh" "$name") || true
fi
case $kind in linux | windows) ;; *)
  echo "$name: unknown ISO (see ci/real-iso/isos.sh; with ISO_FILE, set KIND=linux|windows)" >&2
  exit 2 ;;
esac
interactive=${INTERACTIVE:-}
[ -z "$interactive" ] || VIEW=${VIEW:-gtk}
sudo=sudo
[ "$(id -u)" != 0 ] || sudo=""
tools=$(nix build --no-link --print-out-paths "$repo#real-iso-tools")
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

[ -n "${ISO_FILE:-}" ] || log "downloading $url (unless cached)"
fetch() { curl -fL --retry 5 --retry-delay 10 --no-progress-meter -o "$1" "$url"; }
rm -f "$name.iso"
if [ -n "${ISO_FILE:-}" ]; then
  log "using $ISO_FILE"
  ln -s "$ISO_FILE" "$name.iso"
elif [ -n "${ISO_CACHE:-}" ]; then
  mkdir -p "$ISO_CACHE"
  cached=$ISO_CACHE/$name.iso
  # A new release (another URL) replaces the cached file.
  if [ -s "$cached" ] && [ "$(cat "$cached.url" 2>/dev/null)" = "$url" ]; then
    log "using the cached $cached"
  else
    fetch "$cached.part"
    mv "$cached.part" "$cached"
    printf '%s\n' "$url" >"$cached.url"
  fi
  ln -s "$cached" "$name.iso"
else
  fetch "$name.iso"
fi
size=$(stat -L -c %s "$name.iso")
log "ISO: $((size >> 20)) MiB"
sha256sum "$name.iso" | tee "$out/sha256.txt"

# The multiboot drive: the ISO plus room for the file system and the ESP.
if [ "$experiment" = gap-window ]; then
  truncate -s $((2 * (size >> 30) + 4))G stick.img
  multiboot install stick.img --yes --seed 1 --data-size $(((size >> 30) + 2))G
else
  truncate -s $(((size >> 30) + 2))G stick.img
  multiboot install stick.img --yes --seed 1 "${install_args[@]}"
fi
multiboot add stick.img "$name.iso" --dest /isos
echo '{"timeout": 0}' >config.json
if [ "$experiment" = gap-window ]; then
  data_end=$(sgdisk -i 1 stick.img | sed -n 's/^Last sector: \([0-9]*\).*/\1/p')
  first=$(((data_end / 2048 + 1) * 2048))
  last=$((first + (size + 511) / 512 - 1))
  dd if="$name.iso" of=stick.img bs=4M seek=$((first * 512)) oflag=seek_bytes conv=notrunc status=none
  sgdisk -a 1 -n "3:$first:$last" -t 3:0700 -c 3:isowindow -A 3:set:60 stick.img
  sgdisk -p stick.img
  echo '{"timeout": 0, "handoff_order": ["firmware-only"]}' >config.json
fi
rm "$name.iso"
multiboot put stick.img config.json /multiboot/config.json
multiboot explain stick.img | tee "$out/explain.txt"

[ -z "$ovmf" ] || { cp "$vars" vars.fd && chmod +w vars.fd; }
: >serial.log
qemu=(qemu-system-x86_64 -enable-kvm -machine "$machine" -cpu host -smp "$(nproc)" -m 4096
  -vga std -serial file:serial.log -no-reboot
  -monitor unix:mon.sock,server=on,wait=off
  -device qemu-xhci,id=xhci
  -drive if=none,id=stick,format=raw,cache=unsafe,file=stick.img
  -device usb-storage,bus=xhci.0,drive=stick,removable=on)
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
case $name in debian-netinst) enter_until=150 ;; esac
case $kind in
linux)
  limit=${LIMIT:-900}
  qemu+=(-netdev user,id=n0 -device e1000,netdev=n0,romfile=
    -object filter-dump,id=d0,netdev=n0,file=net.pcap)
  fail_re='emergency|Kernel panic|initramfs\)|Unable to find a medium|did not show up|Dropping to|rootfs ?\]|dracut:/#'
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
    -device usb-storage,bus=xhci.0,drive=answer,removable=on
    -drive if=none,id=target,format=raw,cache=unsafe,file=target.img
    -device ide-hd,bus=ide.0,drive=target)
  [ "$experiment" != target-first ] ||
    qemu[-1]=ahci,id=sata1,addr=0x3 qemu+=(-device ide-hd,bus=sata1.0,drive=target)
  fail_re='media driver|Windows could not|Windows cannot|run Windows 1|Load driver|Select the driver|No signed device|failed to start|recovery|0xc0|unable to create|could not create|couldn.t create|can.t be installed|installation was canceled|Select location'
  ;;
esac

mon() { printf '%s\n' "$*" | socat -t 1 - UNIX-CONNECT:mon.sock >/dev/null 2>&1 || true; }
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
  [ -s net.pcap ] && tcpdump -nr net.pcap 'udp port 67 or udp port 68' 2>/dev/null | grep -q .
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
  if [ "$kind" = windows ] && [ -z "${pressed:-}" ] &&
    grep -qaE 'starting \\EFI\\BOOT|starting the El Torito' serial.log; then
    pressed=$t
    log "boot loader started after $t s: pressing a key for 10 s"
    (for _ in $(seq 20); do mon "sendkey spc"; sleep 0.5; done) &
  fi
  if [ "$kind" = linux ] && [ $t -ge 10 ] && [ $t -lt $enter_until ] && [ $((t % 4)) -lt 2 ]; then mon "sendkey ret"; fi
  if grep -qa 'boot failed:' serial.log; then
    verdict=FAIL reason="multiboot reported a boot failure"
    break
  fi
  if [ "$kind" = linux ] && dhcp_seen; then
    verdict=PASS reason="the booted system requested a DHCP lease after $t s"
    sleep 20
    shot $((SECONDS - start))
    break
  fi
  if [ "$kind" = windows ] && [ "$experiment" = secure-boot ] && [ $((t % 20)) -lt 2 ] &&
    mtype -i answer.img ::diag.txt 2>/dev/null | grep -q .; then
    verdict=PASS reason="Windows PE runs under Secure Boot (answer file executed after $t s)"
    sleep 10
    shot $((SECONDS - start))
    break
  fi
  if [ $t -ge $next_shot ]; then
    shot $t
    next_shot=$((t + 30))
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
      if $sudo "$tools/bin/ntfsls" -p /Windows/System32 "$p" 2>/dev/null | grep -qix 'ntoskrnl.exe'; then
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
    [ -n "$verdict" ] || verdict=FAIL reason="QEMU exited after $elapsed s without Windows on the target disk"
  fi
fi
if [ -z "$verdict" ] && [ "$kind" = linux ] && dhcp_seen; then
  verdict=PASS reason="the booted system requested a DHCP lease (VM stopped after $elapsed s)"
fi
[ -n "$verdict" ] || verdict=FAIL reason="the VM stopped after $elapsed s"

{
  echo "=== SUMMARY: $name ($kind): $verdict: $reason"
  echo "iso: $url"
  echo "--- multiboot boot log (persisted on the stick):"
  grep -aE 'firmware:|BIOS|booting|window|RAM disk|starting|shim|Windows|helper|attach|disk order|swapped|HKLM|WARN|ERROR' "$out/boot-log.txt" | cut -c1-160 | head -n 30 || true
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
