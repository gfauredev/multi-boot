#!/usr/bin/env bash
# Boots a multiboot drive image under QEMU (UEFI, OVMF) from an emulated
# USB stick and waits for EXPECT (an extended regex) on the serial console.
# Uses KVM when /dev/kvm is usable, else emulates the CPU.
#
#   ci/e2e/boot.sh IMG OVMF_DIR EXPECT [SECONDS]
#
# OVMF_DIR holds OVMF_CODE.fd and OVMF_VARS.fd (`nix build .#ovmf`, FV/).
# The serial log is kept as IMG.serial.log.
set -euo pipefail
[ $# -ge 3 ] || { sed -n '2,/^set /p' "$0" | sed '$d'; exit 2; }
img=$1 fw=$2 expect=$3 limit=${4:-300}
log=$img.serial.log
vars=$(mktemp)
trap 'rm -f "$vars"' EXIT
cp "$fw/OVMF_VARS.fd" "$vars"
chmod u+w "$vars"
if [ -w /dev/kvm ]; then accel="-enable-kvm -cpu host"; else accel="-accel tcg -cpu max"; fi
: > "$log"
# shellcheck disable=SC2086 # $accel is several arguments
qemu-system-x86_64 $accel -machine q35 -m 2048 -smp 2 \
  -display none -monitor none -serial "file:$log" -no-reboot \
  -drive "if=pflash,format=raw,unit=0,readonly=on,file=$fw/OVMF_CODE.fd" \
  -drive "if=pflash,format=raw,unit=1,file=$vars" \
  -device qemu-xhci -drive "if=none,id=stick,format=raw,file=$img" \
  -device usb-storage,drive=stick,removable=on &
qemu=$!
end=$((SECONDS + limit))
while [ $SECONDS -lt $end ] && kill -0 $qemu 2> /dev/null; do
  grep -qaE "$expect|boot failed:" "$log" && break
  sleep 2
done
sleep 2
kill $qemu 2> /dev/null || true
wait $qemu 2> /dev/null || true
if grep -aE "$expect" "$log"; then
  echo "booted: /$expect/ on the serial console"
else
  tr -d '\r' < "$log" | tail -n 40
  echo "::error title=boot::/$expect/ not on the serial console of $img"
  exit 1
fi
