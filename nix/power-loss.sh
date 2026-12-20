# Power-loss test: each command that writes is cut off at its 1st, 2nd,
# ... write (the multiboot built with the fault-injection feature: half of
# that write reaches the disk, then the process ends at once), and after
# every cut:
#   1. what was on the drive before is intact: the drive is found, its
#      files read back unchanged (a file being replaced has its old or its
#      new content), its boot log is readable;
#   2. the data file system is consistent (fsck) or marked dirty, so that
#      the OS checks it: never "clean" and damaged;
#   3. after the OS's repair (fsck -y), the same command, run again,
#      leaves a drive that fsck and `multiboot check` accept, with the
#      command's result on it.
# Every write is cut for small commands; for long ones (thousands of
# writes) the first and last ones and a sample between.
# $testIso: a live-system-like ISO (persistence needs one).
# shellcheck shell=bash disable=SC2154 # $out, $testIso: set by Nix
set -euo pipefail

mkdir efi && head -c 65536 /dev/zero > efi/BOOTX64.EFI
cp "$testIso" a.iso
chmod u+w a.iso
head -c 5000000 /dev/urandom > b.iso
echo '{"timeout":3}' > c1.json
echo '{"timeout":5,"default":"/isos/a.iso"}' > c2.json
mb() { multiboot "$@"; }
fail() {
  echo "FAIL ($case, write $n): $*" >&2
  exit 1
}

# The partition NUM of disk.img as part.img, and back.
range() { sgdisk -i "$1" disk.img 2> /dev/null | sed -n "s/^$2 sector: \([0-9]*\).*/\1/p"; }
extract() {
  local f l
  f=$(range "$1" First) l=$(range "$1" Last)
  dd if=disk.img of=part.img bs=512 skip="$f" count=$((l - f + 1)) status=none
}
put_back() { dd if=part.img of=disk.img bs=512 seek="$(range "$1" First)" conv=notrunc status=none; }
fsck_n() { if [ "$1" = fat32 ] || [ "$2" = 2 ]; then fsck.fat -n part.img; else fsck.exfat -n part.img; fi; }
fsck_y() { if [ "$1" = fat32 ] || [ "$2" = 2 ]; then fsck.fat -a part.img; else fsck.exfat -y part.img; fi; }

# The command under test, on disk.img; CUT=N cuts its Nth write.
run_op() {
  case $op in
    add) mb add disk.img b.iso --dest /isos --force ;;
    put) mb put disk.img c2.json /multiboot/config.json ;;
    rm) if mb cat disk.img /isos/a.iso > /dev/null 2>&1; then mb rm disk.img /isos/a.iso; fi ;;
    persistence) mb persistence disk.img /isos/a.iso --size 8M ;;
    update) mb update disk.img --efi-dir efi ;;
    install) mb install disk.img --yes --seed 9 --efi-dir efi --no-bios --fs "$fs" ;;
  esac
}
# The command again, as a user would after the cut: a half-made
# persistence file is refused until removed (as the error says).
rerun_op() {
  if [ "$op" = persistence ] && mb cat disk.img /persistence/a.dat > /dev/null 2>&1; then
    mb persistence disk.img /isos/a.iso --remove
  fi
  run_op
}
# The command's result.
check_result() {
  case $op in
    add) mb cat disk.img /isos/b.iso | cmp - b.iso ;;
    put) mb cat disk.img /multiboot/config.json | cmp - c2.json ;;
    rm) if mb cat disk.img /isos/a.iso > /dev/null 2>&1; then fail "a.iso not removed"; fi ;;
    persistence) mb cat disk.img /multiboot/config.json | grep -q '"persistence": "/persistence/a.dat"' ;;
    update | install) mb list disk.img > /dev/null ;;
  esac
}
# What was there before the command and must survive its interruption.
check_kept() {
  [ "$op" != install ] || return 0 # a new drive: nothing to keep
  mb cat disk.img /multiboot/config.json > now.json 2> /dev/null || fail "config.json lost"
  case $op in
    # Replaced at once: the old content or the new one, never none.
    put) cmp -s now.json c1.json || cmp -s now.json c2.json || fail "config.json neither old nor new" ;;
    persistence)
      cmp -s now.json c1.json || {
        grep -q '"timeout": 3' now.json && grep -q '"persistence": "/persistence/a.dat"' now.json
      } || fail "config.json neither old nor new"
      ;;
    *) cmp -s now.json c1.json || fail "config.json changed" ;;
  esac
  [ "$op" = rm ] || mb cat disk.img /isos/a.iso | cmp - a.iso || fail "a.iso changed"
  mb logs disk.img -n 0 > /dev/null || fail "boot log unreadable"
}

total=0
# CASES: a subset, for local runs (e.g. CASES="fat32:put"); CUTS: only
# these writes (e.g. CUTS="57").
for case in ${CASES:-exfat:add exfat:put exfat:rm exfat:persistence exfat:update exfat:install \
  fat32:add fat32:put fat32:rm fat32:persistence fat32:install}; do
  fs=${case%%:*} op=${case#*:}
  rm -f base.img
  truncate -s 320M base.img
  mb install base.img --yes --seed 7 --efi-dir efi --no-bios --fs "$fs" > /dev/null
  mb add base.img a.iso --dest /isos 2> /dev/null
  mb put base.img c1.json /multiboot/config.json
  cp --sparse=always base.img disk.img
  writes=$(MB_FAULT_WRITES=0 run_op 2>&1 > /dev/null | grep -c 'MB_FAULT_WRITES: write' || true)
  [ "$writes" -gt 0 ] || fail "no writes counted"
  # Every write, or 40 first, 40 last and 40 between.
  if [ "$writes" -le 120 ]; then
    cuts=$(seq 1 "$writes")
  else
    cuts=$( (
      seq 1 40
      seq $((writes - 39)) "$writes"
      seq 41 $(((writes - 80) / 40 + 1)) $((writes - 40))
    ) | sort -n | uniq)
  fi
  [ -z "${CUTS:-}" ] || cuts=$CUTS
  echo "== $case: $writes writes, cut at $(echo "$cuts" | wc -l) of them"
  for n in $cuts; do
    cp --sparse=always base.img disk.img
    rc=0
    MB_FAULT_WRITES=$n run_op > /dev/null 2>&1 || rc=$?
    [ "$rc" = 99 ] || fail "exit status $rc, expected the cut (99)"
    # 1. Kept (unless the drive was being created).
    if [ "$op" != install ]; then
      mb list disk.img > /dev/null || fail "drive not found"
      check_kept
    fi
    # 2. The data partition consistent, or marked dirty. Not the ESP that
    # update rewrites: it holds nothing but multiboot's own files, which
    # the next update rewrites.
    # 3. The partitions written repaired as the OS would, then the command
    # again.
    if [ "$op" != install ]; then
      parts=1
      [ "$op" = update ] && parts="1 2"
      for part in $parts; do
        extract "$part"
        if [ "$part" = 1 ] && ! fsck_n "$fs" 1 > fsck.log 2>&1; then
          mb check disk.img > check.log 2>&1 || true
          grep -q 'marked dirty' check.log || {
            cat fsck.log check.log
            fail "fsck finds errors on a volume not marked dirty"
          }
        fi
        fsck_y "$fs" "$part" > /dev/null 2>&1 || true
        put_back "$part"
      done
    fi
    rerun_op > rerun.log 2>&1 || {
      cat rerun.log
      fail "the command failed when run again"
    }
    check_result || fail "the command's result is not on the drive"
    extract 1
    fsck_n "$fs" 1 > fsck.log 2>&1 || {
      cat fsck.log
      fail "fsck rejects the data partition after the command ran again"
    }
    extract 2
    fsck.fat -n part.img > fsck.log 2>&1 || {
      cat fsck.log
      fail "fsck rejects the ESP after the command ran again"
    }
    mb check disk.img > check.log 2>&1 || {
      cat check.log
      fail "multiboot check fails after the command ran again"
    }
    total=$((total + 1))
  done
done
echo "power loss: $total cuts, every one recovered"
mkdir -p "$out"
echo "$total" > "$out/cuts"
