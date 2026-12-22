# Creates drives with the host tool and checks them with independent tools.
# shellcheck shell=bash disable=SC2154 # $out: set by Nix (runCommand)
set -euo pipefail
mkdir efi && head -c 65536 /dev/zero > efi/BOOTX64.EFI
# fsck for the data partition, by the install arguments.
fsck_data() { case "$1" in fat32 | *"--fs fat32"*) fsck.fat -n "$2" ;; *) fsck.exfat -n "$2" ;; esac; }
# The ESP, by the install arguments: its FAT type (FAT16 unless
# --esp-fs fat32), fsck, and its files as mtools reads them.
check_esp() { # ARGS IMAGE
  local want=FAT16 at=54
  case $1 in *"--esp-fs fat32"*) want=FAT32 at=82 ;; esac
  [ "$(dd if="$2" bs=1 skip=$at count=5 status=none)" = "$want" ] ||
    { echo "ESP: not $want" >&2; exit 1; }
  fsck.fat -n "$2"
  MTOOLS_SKIP_CHECK=1 mlabel -s -i "$2" :: | grep -q '^ Volume label is MBEFI *$'
  MTOOLS_SKIP_CHECK=1 mtype -i "$2" ::/EFI/BOOT/BOOTX64.EFI | cmp - efi/BOOTX64.EFI
}
for spec in "1G:" "3G:--data-size=1G" "256M:--cluster-size=4K" "1G:--fs fat32" "3G:--fs fat32 --data-size=1G" "400M:--fs fat32 --cluster-size=4K" \
  "1G:--esp-fs fat32" "1G:--esp-size=4M" "3G:--esp-fs fat16 --esp-size=1G"; do
  size=${spec%%:*}; args=${spec#*:}
  rm -f disk.img; truncate -s "$size" disk.img
  # shellcheck disable=SC2086
  multiboot install disk.img --yes --seed 7 --efi-dir efi $args
  sgdisk -v disk.img | tee sgdisk.log; grep -q "No problems found" sgdisk.log
  head -c 5000000 /dev/urandom > a.iso
  multiboot add disk.img a.iso --dest /isos
  echo '{"timeout":3}' > config.json
  multiboot put disk.img config.json /multiboot/config.json
  multiboot check disk.img
  first=$(sgdisk -i 1 disk.img | sed -n 's/^First sector: \([0-9]*\).*/\1/p')
  last=$(sgdisk -i 1 disk.img | sed -n 's/^Last sector: \([0-9]*\).*/\1/p')
  dd if=disk.img of=data.img bs=512 skip="$first" count=$((last - first + 1)) status=none
  fsck_data "$args" data.img
  first=$(sgdisk -i 2 disk.img | sed -n 's/^First sector: \([0-9]*\).*/\1/p')
  last=$(sgdisk -i 2 disk.img | sed -n 's/^Last sector: \([0-9]*\).*/\1/p')
  dd if=disk.img of=esp.img bs=512 skip="$first" count=$((last - first + 1)) status=none
  check_esp "$args" esp.img
  # An update keeps the ESP's type.
  multiboot update disk.img --efi-dir efi
  dd if=disk.img of=esp.img bs=512 skip="$first" count=$((last - first + 1)) status=none
  check_esp "$args" esp.img
done
# MBR drives: checked with sfdisk (util-linux) and the same fsck tools.
for spec in "1G:--mbr" "3G:--mbr --data-size=1G" "1G:--mbr --fs fat32" "1G:--mbr --esp-fs fat32"; do
  size=${spec%%:*}; args=${spec#*:}
  rm -f disk.img; truncate -s "$size" disk.img
  # shellcheck disable=SC2086
  multiboot install disk.img --yes --seed 7 --efi-dir efi $args
  sfdisk -d disk.img | tee sfdisk.log
  grep -q '^label: dos' sfdisk.log
  case $args in
  *"--fs fat32"*) grep -q 'disk.img1 : .*type=c' sfdisk.log ;;
  *) grep -q 'disk.img1 : .*type=7' sfdisk.log ;;
  esac
  grep -q 'disk.img2 : .*type=ef' sfdisk.log
  sfdisk --verify disk.img
  multiboot add disk.img a.iso --dest /isos
  multiboot check disk.img
  for n in 1 2; do
    read -r start size < <(sed -n "s/.*disk.img$n : start= *\([0-9]*\), size= *\([0-9]*\).*/\1 \2/p" sfdisk.log)
    dd if=disk.img of=part$n.img bs=512 skip="$start" count="$size" status=none
  done
  fsck_data "$args" part1.img
  check_esp "$args" part2.img
done
# A stick an ISO was written to: nothing of it is seen any more.
rm -f disk.img; truncate -s 1G disk.img
xorriso -as mkisofs -quiet -V OLDISO -o old.iso efi
dd if=old.iso of=disk.img conv=notrunc status=none
blkid -p disk.img | grep -q 'TYPE="iso9660"'
multiboot install disk.img --yes --seed 7 --efi-dir efi --no-bios
if blkid -p disk.img | tee blkid.log | grep -w iso9660; then echo "the old ISO is still seen" >&2; exit 1; fi
grep -q 'PTTYPE="gpt"' blkid.log
# A reader that stops (`| head`) does not stop a command that writes.
rm -f disk.img; truncate -s 1G disk.img
multiboot install disk.img --yes --seed 7 --efi-dir efi 2>&1 | sed '/^writing partition table/q'
multiboot check disk.img
multiboot check disk.img | head -c 1 > /dev/null || [ $? = 141 ]
# File churn (add/put/rm in many sizes and directories, each one also
# appending to the boot log), then fsck and the tool's own reading.
for fs in exfat fat32; do
rm -f disk.img; truncate -s 600M disk.img
multiboot install disk.img --yes --seed 3 --efi-dir efi --cluster-size=4K --fs $fs >/dev/null
for i in $(seq 1 24); do
  head -c $(( (i * 7919) % 9000000 + 1 )) /dev/urandom > "f$i.iso"
  multiboot add disk.img "f$i.iso" --dest "/d$((i % 3))/sub$((i % 2))" >/dev/null
  if [ $((i % 4)) = 0 ]; then
    multiboot rm disk.img "/d$(((i - 2) % 3))/sub$(((i - 2) % 2))/f$((i - 2)).iso"
    rm "f$((i - 2)).iso"
  fi
  multiboot put disk.img "f$i.iso" "/notes/A longer note name $((i % 5)).bin"
done
first=$(sgdisk -i 1 disk.img | sed -n 's/^First sector: \([0-9]*\).*/\1/p')
last=$(sgdisk -i 1 disk.img | sed -n 's/^Last sector: \([0-9]*\).*/\1/p')
dd if=disk.img of=data.img bs=512 skip="$first" count=$((last - first + 1)) status=none
fsck_data "$fs" data.img
for f in f*.iso; do
  i=${f#f}; i=${i%.iso}
  multiboot cat disk.img "/d$((i % 3))/sub$((i % 2))/$f" | cmp - "$f"
done
multiboot check disk.img
test "$(multiboot logs disk.img -n 0 | grep -c '(host: ')" -ge 50
rm -f f*.iso
done
# FAT32 holds files below 4 GiB only: `add` says so before writing.
truncate -s 4G big.iso
if multiboot add disk.img big.iso 2>err.txt; then echo "4 GiB file accepted on FAT32"; exit 1; fi
grep -q 'below 4 GiB' err.txt
rm big.iso
# Reproducible images: same seed, same bytes.
rm -f a.img b.img; truncate -s 512M a.img; truncate -s 512M b.img
multiboot install a.img --yes --seed 1 --efi-dir efi >/dev/null
multiboot install b.img --yes --seed 1 --efi-dir efi >/dev/null
cmp a.img b.img
# Non-destructive install: disks formatted by mkfs.exfat / mkfs.fat with
# files written by mtools or the tool, GPT and MBR, the partition filling
# the disk (it is shrunk) or not (free space at the end is used).
nd_disk() { # TABLE FS SIZE_MIB PART_MIB: one partition at 1 MiB, PART_MIB long (0: to the end)
  rm -f nd.img nd-part.img; truncate -s "$3M" nd.img
  local end=$(( $3 * 2048 - 1 )) ty
  [ "$1" = gpt ] && end=$(( $3 * 2048 - 34 ))
  [ "$4" != 0 ] && end=$(( 2048 + $4 * 2048 - 1 ))
  if [ "$1" = gpt ]; then
    sgdisk -n1:2048:"$end" -t1:0700 nd.img >/dev/null
  else
    if [ "$2" = exfat ]; then ty=7; else ty=c; fi
    echo "2048,$(( end - 2048 + 1 )),$ty" | sfdisk -q nd.img
  fi
  truncate -s $(( (end - 2048 + 1) * 512 )) nd-part.img
  if [ "$2" = exfat ]; then mkfs.exfat -L USERDATA nd-part.img >/dev/null; else mkfs.fat -F 32 -n USERDATA nd-part.img >/dev/null; fi
  dd if=nd-part.img of=nd.img bs=1M seek=1 conv=notrunc status=none
}
nd_part() { # TABLE N: "first last" of partition N
  if [ "$1" = gpt ]; then
    sgdisk -i "$2" nd.img | awk '/First sector/ {f=$3} /Last sector/ {l=$3} END {print f, l}'
  else
    sfdisk -d nd.img | awk -F'[=,]' -v p="nd.img$2" '$1 ~ p" " {print $2+0, $2+$4-1}'
  fi
}
head -c 3000000 /dev/urandom > photo.jpg
for spec in "gpt exfat 1024 0" "gpt fat32 1024 0" "mbr exfat 1024 0" "mbr fat32 1024 0" "gpt exfat 1024 900" "mbr fat32 1024 900"; do
  read -r table fs size part <<< "$spec"
  echo "== non-destructive: $spec"
  nd_disk "$table" "$fs" "$size" "$part"
  if [ "$fs" = fat32 ]; then
    mcopy -i nd.img@@1M photo.jpg ::/photo.jpg
  else
    multiboot put nd.img photo.jpg /photo.jpg --any-drive
  fi
  multiboot install nd.img --non-destructive --dry-run
  multiboot install nd.img --non-destructive --yes --seed 5 --efi-dir efi | tee nd.log
  if [ "$part" = 0 ]; then grep -q 'shrinking the' nd.log; elif grep -q 'shrinking' nd.log; then exit 1; fi
  grep -q 'installing the legacy BIOS boot code' nd.log
  if [ "$table" = gpt ]; then
    sgdisk -v nd.img | tee sgdisk.log; grep -q "No problems found" sgdisk.log
    sgdisk -i 2 nd.img | grep -q 'C12A7328-F81F-11D2-BA4B-00A0C93EC93B'
  else
    sfdisk --verify nd.img
    sfdisk -d nd.img | grep -q 'nd.img2 : .*type=ef'
  fi
  read -r first last < <(nd_part "$table" 1)
  dd if=nd.img of=data.img bs=512 skip="$first" count=$((last - first + 1)) status=none
  if [ "$fs" = exfat ]; then fsck.exfat -n data.img; else fsck.fat -n data.img; fi
  read -r first last < <(nd_part "$table" 2)
  dd if=nd.img of=esp.img bs=512 skip="$first" count=$((last - first + 1)) status=none
  check_esp "" esp.img
  multiboot cat nd.img /photo.jpg | cmp - photo.jpg
  multiboot add nd.img a.iso --dest /isos
  multiboot list nd.img | grep '/isos/a.iso' > /dev/null
  multiboot check nd.img
  multiboot logs nd.img -n 0 | grep 'host: install --non-destructive' > /dev/null
  # A second run is refused: already a multiboot drive.
  if multiboot install nd.img --non-destructive --yes --efi-dir efi 2>err.txt; then exit 1; fi
  grep -q 'already a multiboot drive' err.txt
done
# Refused, and nothing written: files at the end of the partition, where
# a 64 MiB FAT32 ESP would go. The 16 MiB FAT16 one fits.
nd_disk gpt fat32 400 0
head -c 360000000 /dev/zero > fill.bin
mcopy -i nd.img@@1M fill.bin ::/fill.bin
rm fill.bin
cp nd.img nd-before.img
if multiboot install nd.img --non-destructive --yes --efi-dir efi --esp-fs fat32 2>err.txt; then exit 1; fi
grep -q 'not enough free space at the end' err.txt
cmp nd.img nd-before.img
multiboot install nd.img --non-destructive --yes --efi-dir efi
multiboot check nd.img
read -r first last < <(nd_part gpt 2)
dd if=nd.img of=esp.img bs=512 skip="$first" count=$((last - first + 1)) status=none
check_esp "" esp.img
# Refused: no exFAT or FAT32 partition.
rm -f nd.img; truncate -s 256M nd.img; sgdisk -n1:2048:0 -t1:8300 nd.img >/dev/null
if multiboot install nd.img --non-destructive --yes --efi-dir efi 2>err.txt; then exit 1; fi
grep -q 'no exFAT or FAT32 partition' err.txt
rm -f nd*.img data.img esp.img
# Persistence. The overlay (the ISO as the virtual CD shows it): the boot
# configuration files get the kernel argument in every tree (Rock Ridge,
# Joliet, plain ISO 9660), every other file is unchanged.
mkdir -p live/casper live/boot/grub live/isolinux
head -c 300000 /dev/urandom > live/casper/filesystem.squashfs
printf 'menuentry "Try" {\n\tlinux\t/casper/vmlinuz boot=casper quiet ---\n}\n' > live/boot/grub/grub.cfg
printf 'label live\r\n  kernel /casper/vmlinuz\r\n  append initrd=/casper/initrd boot=casper\r\n' > live/isolinux/txt.cfg
xorriso -as mkisofs -V LIVE -J -R -o live.iso live 2>/dev/null
multiboot iso-overlay live.iso live-p.iso
for view in -R -J ""; do
  f=/boot/grub/grub.cfg
  if [ -z "$view" ]; then f='/BOOT/GRUB/GRUB.CFG;1'; fi
  # shellcheck disable=SC2086
  isoinfo -i live-p.iso $view -x "$f" > cfg.txt
  grep -q $'\tlinux\t/casper/vmlinuz boot=casper quiet --- persistent$' cfg.txt
done
xorriso -osirrox on -indev live-p.iso -extract / live-x 2>/dev/null
grep -q $'append initrd=/casper/initrd boot=casper persistent\r$' live-x/isolinux/txt.cfg
cmp live/casper/filesystem.squashfs live-x/casper/filesystem.squashfs
# Persistence files: ext2 that e2fsck accepts, per family and data file
# system; the data partition stays clean; --remove deletes the file.
mkdir -p deb/live; cp live/boot/grub/grub.cfg deb/live/
xorriso -as mkisofs -V DEB -J -R -o deb.iso deb 2>/dev/null
for fs in exfat fat32; do
  rm -f disk.img; truncate -s 1G disk.img
  multiboot install disk.img --yes --seed 7 --efi-dir efi --fs $fs
  multiboot add disk.img live.iso --dest /isos
  multiboot add disk.img deb.iso --dest /isos
  multiboot persistence disk.img /isos/live.iso --size 40M
  multiboot persistence disk.img /isos/deb.iso --size 9M --file /p/deb.dat
  multiboot cat disk.img /persistence/live.dat > p.img
  e2fsck -fn p.img
  dumpe2fs -h p.img 2>/dev/null | grep -q 'volume name: *casper-rw'
  multiboot cat disk.img /p/deb.dat > p.img
  e2fsck -fn p.img
  dumpe2fs -h p.img 2>/dev/null | grep -q 'volume name: *persistence'
  [ "$(debugfs -R 'cat /persistence.conf' p.img 2>/dev/null)" = "/ union" ]
  multiboot cat disk.img /multiboot/config.json | grep -q '"persistence": "/p/deb.dat"'
  if multiboot persistence disk.img /isos/live.iso --size 40M 2>err.txt; then exit 1; fi
  grep -q exists err.txt
  multiboot persistence disk.img /isos/live.iso --remove
  if multiboot cat disk.img /persistence/live.dat > /dev/null 2>&1; then exit 1; fi
  multiboot check disk.img
  first=$(sgdisk -i 1 disk.img | sed -n 's/^First sector: \([0-9]*\).*/\1/p')
  last=$(sgdisk -i 1 disk.img | sed -n 's/^Last sector: \([0-9]*\).*/\1/p')
  dd if=disk.img of=data.img bs=512 skip="$first" count=$((last - first + 1)) status=none
  fsck_data $fs data.img
done
# FAT32 data partitions of sizes whose clusters used to be misaligned: the
# persistence file starts on a 4 KiB boundary of the disk and is used.
for data in 261M 300M 517M; do
  rm -f disk.img; truncate -s 1G disk.img
  multiboot install disk.img --yes --seed 7 --efi-dir efi --fs fat32 --data-size=$data >/dev/null
  multiboot add disk.img live.iso --dest /isos
  multiboot persistence disk.img /isos/live.iso --size 16M
  multiboot explain disk.img /isos/live.iso | tee explain.txt
  grep -q 'persistence: /persistence/live.dat (' explain.txt
  multiboot cat disk.img /persistence/live.dat > p.img
  e2fsck -fn p.img
done
# A replacement that does not fit keeps the old file.
rm -f disk.img; truncate -s 300M disk.img
multiboot install disk.img --yes --seed 7 --efi-dir efi >/dev/null
mkdir -p big1 big2
head -c 150000000 /dev/urandom > big1/x.iso
head -c 295000000 /dev/urandom > big2/x.iso
multiboot add disk.img big1/x.iso
if multiboot add disk.img big2/x.iso --force 2>err.txt; then exit 1; fi
grep -q 'the old file is kept' err.txt
multiboot cat disk.img /x.iso | cmp - big1/x.iso
rm -rf big1 big2
# Commands that change a drive refuse a disk that is not a multiboot drive
# (here: the ESP relabelled, no boot log), and change nothing.
rm -f disk.img; truncate -s 512M disk.img
multiboot install disk.img --yes --seed 2 --efi-dir efi >/dev/null
multiboot rm disk.img /multiboot/log.txt
first=$(sgdisk -i 2 disk.img | sed -n 's/^First sector: \([0-9]*\).*/\1/p')
# (the FAT16 volume label, at byte 43 of its boot sector)
printf 'OTHER      ' | dd of=disk.img bs=1 seek=$((first * 512 + 43)) conv=notrunc status=none
cp disk.img before.img
for cmd in "update disk.img --efi-dir efi" "put disk.img config.json /x.json" "rm disk.img /x" \
  "add disk.img a.iso" "logs disk.img --clear" "persistence disk.img /isos/a.iso"; do
  # shellcheck disable=SC2086
  if multiboot $cmd 2>err.txt; then echo "$cmd: accepted"; exit 1; fi
  grep -q 'not a multiboot drive' err.txt
done
cmp disk.img before.img
rm before.img
# update leaves a gap before the first partition alone when another boot
# loader uses it (a non-destructive install keeps such a gap).
rm -f disk.img; truncate -s 512M disk.img
multiboot install disk.img --yes --seed 2 --efi-dir efi --no-bios >/dev/null
head -c 4096 /dev/urandom > gap.bin
dd if=gap.bin of=disk.img bs=512 seek=64 conv=notrunc status=none
multiboot update disk.img --efi-dir efi | tee up.log
grep -q 'legacy BIOS boot code not installed: the gap before the first partition is in use' up.log
dd if=disk.img bs=512 skip=64 count=8 status=none | cmp - gap.bin
# ... and replaces its own (installed with the drive).
multiboot install disk.img --yes --seed 2 --efi-dir efi >/dev/null
multiboot update disk.img --efi-dir efi > up.log
grep -q 'updated the legacy BIOS boot code' up.log
multiboot check disk.img
rm gap.bin up.log
# Refused: not a live image of a known family.
multiboot add disk.img a.iso --dest /isos
if multiboot persistence disk.img /isos/a.iso 2>err.txt; then exit 1; fi
grep -q 'not an ISO 9660 image' err.txt
rm -rf live live-x deb ./*.iso p.img disk.img data.img
mkdir "$out"
