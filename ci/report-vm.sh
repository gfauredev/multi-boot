#!/usr/bin/env bash
# Publishes the interesting serial-console lines of VM test results as notices.
set -uo pipefail
for r in result*; do
  [ -f "$r/serial.log" ] || continue
  lines=$(grep -aE 'MB-|multiboot|booting|handoff|window|RAM disk|nfit|pmem|error|warning|Secure Boot|shim|Shim|Verification|refused|Mok' "$r/serial.log" | head -n 40 \
    | sed -e 's/%/%25/g' | awk 'BEGIN{ORS="%0A"} {print}')
  echo "::notice title=$(readlink "$r" | sed 's/.*-vm-//')::$lines"
done
for r in result*; do
  [ -f "$r/boot-log.txt" ] || continue
  lines=$(grep -avE '^ *$' "$r/boot-log.txt" | cut -c1-180 | head -n 40 \
    | sed -e 's/%/%25/g' | awk 'BEGIN{ORS="%0A"} {print}')
  echo "::notice title=boot log $(readlink "$r" | sed 's/.*-vm-//')::$lines"
done
