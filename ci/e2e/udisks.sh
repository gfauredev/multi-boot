#!/usr/bin/env bash
# Opens a disk through UDisks2, as a user who may not open its device node
# (as the Flatpak does): reads, writes, and what must be refused. The disk
# is a loop device on a temporary file.
# For CI: needs root, UDisks2 and polkit running, python3, and authorizes
# the user `nobody` in polkit while it runs.
# Usage: sudo ci/e2e/udisks.sh MULTIBOOT
set -euo pipefail
[ "$(id -u)" = 0 ] && [ $# = 1 ] || { sed -n '2,8p' "$0" >&2; exit 2; }
rule=/etc/polkit-1/rules.d/00-multiboot-e2e.rules
dev="" holder=""
work=$(mktemp -d)
cleanup() {
  [ -z "$holder" ] || kill "$holder" 2>/dev/null || true
  [ -z "$dev" ] || losetup -d "$dev" || true
  rm -rf "$rule" "$work"
}
trap cleanup EXIT
step() { echo "=== $*"; }
fail() { echo "udisks: $*" >&2; exit 1; }
# Where any user can run it.
chmod 755 "$work"
install -m755 "$1" "$work/multiboot"
cd "$work"
# USER COMMAND...: without root's groups (`disk` may open device nodes).
as() { local u=$1; shift; setpriv --reuid="$u" --regid="$(id -g "$u")" --clear-groups timeout 60 "$@"; }
# USER PATTERN COMMAND...: the command fails, saying so.
refused() {
  local user=$1 want=$2
  shift 2
  if as "$user" ./multiboot "$@" >out.txt 2>&1; then
    cat out.txt
    fail "not refused: $*"
  fi
  grep -E "$want" out.txt || { cat out.txt; fail "refused for another reason: $*"; }
}

step "drive"
truncate -s 1G disk.img
./multiboot install disk.img --yes --seed 1
dev=$(losetup -fP --show disk.img)
chown root:root "$dev"
chmod 600 "$dev"
cat >"$rule" <<EOF
polkit.addRule(function(action, subject) {
  if (action.id.indexOf("org.freedesktop.udisks2.") == 0 && subject.user == "nobody")
    return polkit.Result.YES;
});
EOF
chmod 644 "$rule"
# UDisks2 learns of the device, and polkit of the rule, a moment later.
for _ in $(seq 20); do
  if as nobody ./multiboot list "$dev" >out.txt 2>&1; then break; fi
  sleep 1
done

step "read"
if as nobody head -c 1 "$dev" >/dev/null 2>&1; then fail "nobody can open $dev directly"; fi
as nobody ./multiboot list "$dev"

step "write"
head -c 3000000 /dev/urandom >file
chmod 644 file
as nobody ./multiboot put "$dev" file /file.bin
as nobody ./multiboot cat "$dev" /file.bin | cmp - file
as nobody ./multiboot check "$dev"

step "refused: without authorization"
refused daemon 'NotAuthorized' list "$dev"

step "refused: unknown device"
refused nobody 'UDisks2 does not know' list /dev/multiboot-none

step "refused: partition"
# Nodes for its partitions, where the kernel does not make them by itself.
[ -e "${dev}p1" ] || partx -a "$dev"
for _ in $(seq 50); do [ ! -e "${dev}p1" ] || break; sleep 0.1; done
chown root:root "${dev}p1"
chmod 600 "${dev}p1"
# UDisks2 learns of it a moment later.
for _ in $(seq 20); do
  as nobody ./multiboot list "${dev}p1" >out.txt 2>&1 || true
  if ! grep -q 'does not know' out.txt; then break; fi
  sleep 1
done
refused nobody 'is a partition, not a whole disk' list "${dev}p1"

step "refused: writing to a disk in use"
python3 -c 'import os, sys, time
os.open(sys.argv[1], os.O_RDONLY | os.O_EXCL)
open("held", "w").close()
time.sleep(600)' "$dev" &
holder=$!
for _ in $(seq 50); do [ ! -e held ] || break; sleep 0.1; done
[ -e held ] || fail "cannot hold $dev"
refused nobody 'UDisks2 refused to open the device.*busy' put "$dev" file /other.bin
kill "$holder"
wait "$holder" 2>/dev/null || true
holder=""
as nobody ./multiboot put "$dev" file /other.bin

echo "udisks: passed"
