# ISO images used by the VM tests, built from scratch.
{
  pkgs,
  nixpkgs,
  payload,
  # The payload for every UEFI architecture (BOOTX64, BOOTAA64, BOOTIA32,
  # BOOTARM).
  payloadAll,
}:
let
  inherit (pkgs) lib;
  # Tiny CD with an El Torito EFI image holding the test payload (every
  # \EFI\BOOT\BOOT*.EFI of the PAYLOAD directory).
  mkPayloadIso =
    payload:
    pkgs.runCommand "mb-payload.iso"
      {
        nativeBuildInputs = with pkgs; [
          xorriso
          mtools
          dosfstools
        ];
      }
      ''
        mkdir -p root/EFI/BOOT
        cp ${payload}/*.EFI root/EFI/BOOT/
        echo multiboot-test > root/marker.txt
        # A live system's layout and boot configuration, for persistence.
        mkdir root/casper
        printf 'menuentry "Live" {\n\tlinux\t/casper/vmlinuz boot=casper quiet ---\n}\n' > root/mbtest.cfg
        truncate -s 4M root/efiboot.img
        mkfs.vfat -n EFIBOOT root/efiboot.img
        mmd -i root/efiboot.img ::/EFI ::/EFI/BOOT
        mcopy -i root/efiboot.img ${payload}/*.EFI ::/EFI/BOOT/
        xorriso -as mkisofs -V MB_PAYLOAD -J -R \
          -e efiboot.img -no-emul-boot -o $out root
      '';
  # The payload posing as a Windows boot manager: multiboot recognizes one
  # by the UTF-16 "\Microsoft\Boot\" path in it (trailing data, ignored
  # by the PE loader).
  windowsLikePayload = pkgs.runCommand "mb-payload-windows-like" { } ''
    mkdir $out
    cp ${payload}/BOOTX64.EFI $out/
    chmod +w $out/BOOTX64.EFI
    s='\Microsoft\Boot\'
    for ((i = 0; i < ''${#s}; i++)); do printf '%s\0' "''${s:i:1}"; done >>$out/BOOTX64.EFI
  '';
  mkBiosPayloadIso =
    windowsLike:
    pkgs.runCommand "mb-bios-payload.iso"
      {
        nativeBuildInputs = with pkgs; [
          nasm
          xorriso
        ];
      }
      (
        ''
          mkdir root
          nasm -f bin -o root/boot.bin ${../tests/bios-payload/boot.asm}
        ''
        # Like etfsboot.com, which names BOOTMGR (in the 2048-byte padding).
        + lib.optionalString windowsLike ''
          printf BOOTMGR | dd of=root/boot.bin bs=1 seek=2040 conv=notrunc status=none
        ''
        + ''
          echo multiboot-test > root/marker.txt
          mkdir root/casper
          printf 'LABEL live\n  KERNEL /casper/vmlinuz\n  APPEND initrd=/casper/initrd boot=casper\nlinux /casper/vmlinuz boot=casper\n' > root/mbtest.cfg
          xorriso -as mkisofs -V MB_BIOS -J -R \
            -b boot.bin -no-emul-boot -boot-load-size 4 -o $out root
        ''
      );
  # A 16 MiB GPT disk image (.img) bootable both ways: BIOS code in the
  # protective MBR (tests/bios-disk-payload) and an ESP holding the test
  # payload, plus a Linux partition; markers at LBAs 41 and 107 for the
  # payloads, fixed partition GUIDs for the window checks.
  diskPayload =
    pkgs.runCommand "mb-disk-payload.img"
      {
        nativeBuildInputs = with pkgs; [
          nasm
          gptfdisk
          mtools
          dosfstools
        ];
      }
      ''
        truncate -s 16M $out
        sgdisk -n 1:2048:+6M -t 1:ef00 -c 1:EFI -u 1:5a5a0001-6d62-4d62-8000-000000000001 \
          -n 2:0:0 -t 2:8300 -c 2:MBTESTROOT -u 2:5a5a0002-6d62-4d62-8000-000000000002 $out
        nasm -f bin -o mbr.bin ${../tests/bios-disk-payload/mbr.asm}
        [ "$(stat -c %s mbr.bin)" = 440 ]
        dd if=mbr.bin of=$out conv=notrunc status=none
        printf MBDISK41 | dd of=$out bs=512 seek=41 conv=notrunc status=none
        printf MBDISK07 | dd of=$out bs=512 seek=107 conv=notrunc status=none
        truncate -s 6M esp.img
        mkfs.vfat -n IMGESP esp.img
        mmd -i esp.img ::/EFI ::/EFI/BOOT
        mcopy -i esp.img ${payload}/BOOTX64.EFI ::/EFI/BOOT/BOOTX64.EFI
        dd if=esp.img of=$out bs=512 seek=2048 conv=notrunc status=none
        sgdisk -v $out
      '';
in
{
  inherit mkPayloadIso diskPayload;
  # The test payload as a plain UEFI application file (.efi).
  efiPayload = "${payload}/BOOTX64.EFI";
  payload = mkPayloadIso payload;
  # For the other architectures' boot tests (aarch64, arm, ia32).
  payloadAll = mkPayloadIso payloadAll;
  windowsPayload = mkPayloadIso windowsLikePayload;
  biosWindowsPayload = mkBiosPayloadIso true;

  # Tiny CD with an El Torito BIOS (no emulation) boot image that checks
  # the CD-ROM drive it was started from (tests/bios-payload).
  biosPayload = mkBiosPayloadIso false;

  # Tiny CD with a 1.44 MB El Torito diskette image (floppy emulation) whose
  # boot sector checks the emulated drive 0x00 (tests/bios-floppy-payload);
  # each sector of the image starts with its LBA.
  biosFloppy =
    pkgs.runCommand "mb-bios-floppy.iso"
      {
        nativeBuildInputs = with pkgs; [
          nasm
          python3
          xorriso
        ];
      }
      ''
        mkdir root
        nasm -f bin -o boot.bin ${../tests/bios-floppy-payload/boot.asm}
        python3 -c 'import sys; sys.stdout.buffer.write(b"".join(i.to_bytes(4, "little") + bytes(508) for i in range(2880)))' > root/floppy.img
        dd if=boot.bin of=root/floppy.img conv=notrunc status=none
        xorriso -as mkisofs -V MB_FLOPPY -b floppy.img -o $out root
      '';

  # A real distribution ISO (NixOS, El Torito + isohybrid). After boot a
  # service reports which device holds the ISO, then powers off.
  nixos =
    let
      sys = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          "${nixpkgs}/nixos/modules/installer/cd-dvd/iso-image.nix"
          "${nixpkgs}/nixos/modules/profiles/minimal.nix"
          ./test-iso-nixos.nix
        ];
      };
      iso = sys.config.system.build.isoImage;
    in
    pkgs.runCommand "mb-nixos.iso" { } ''
      cp ${iso}/iso/*.iso $out
    '';
}
