# End-to-end boots under QEMU/KVM with OVMF (x86_64; also aarch64, 32-bit ARM
# and ia32 UEFI with QEMU's own edk2 builds). Each test builds a drive image with the
# host tool, boots it from an emulated USB stick and checks the serial
# console. These need the `kvm` system feature, unless `tcg` is set: then
# QEMU emulates the CPU in software (10-50x slower; fine for the small
# payloads, too slow for real installers). ARM is always emulated, and so is a CPU model
# asked for (`cpu`).
{
  pkgs,
  lib ? pkgs.lib,
  tcg ? false,
  cli,
  ovmf,
  isos,
  sb,
}:
let
  mkTest =
    {
      name,
      iso ? null,
      # Name of the image on the stick (in /isos).
      file ? "test.iso",
      config ? { },
      expect,
      mem ? 2048,
      direct ? false,
      # Secure Boot variable store (enforcing, Microsoft keys enrolled);
      # the stick then gets the test-signed Secure Boot bundle.
      sbVars ? null,
      # MBR partition table instead of GPT.
      mbr ? false,
      # FAT32 data partition instead of exFAT.
      fat32 ? false,
      # FAT32 ESP (64 MiB) instead of FAT16 (16 MiB).
      espFat32 ? false,
      # Legacy BIOS (SeaBIOS) instead of UEFI.
      bios ? false,
      # UEFI architecture: x86_64; aarch64 and arm (virt machine, emulated
      # CPU, QEMU's edk2 AAVMF); ia32 (QEMU's edk2 OVMF IA32, 32-bit firmware
      # on the 64-bit machine).
      arch ? "x86_64",
      # A 32-bit x86 CPU model for legacy BIOS (emulated).
      cpu ? null,
      # Keys typed in the menu, once it shows (QEMU's names).
      keys ? [ ],
      # Screen resolution the firmware picks, "WIDTHxHEIGHT" (default:
      # OVMF's 1280x800).
      display ? null,
      # Creates disk.img and makes it a multiboot drive (default: a fresh
      # install with the options above).
      prepare ? null,
      # Shell commands run on the prepared drive (disk.img) before booting.
      setup ? "",
      after ? "",
    }:
    let
      isArm = arch == "aarch64" || arch == "arm";
      emulated = tcg || isArm || cpu != null;
      edk2 = "${pkgs.qemu}/share/qemu";
      code =
        if isArm then
          "${edk2}/edk2-${arch}-code.fd"
        else if arch == "ia32" then
          "${edk2}/edk2-i386-code.fd"
        else if sbVars == null then
          "${ovmf}/FV/OVMF_CODE.fd"
        else
          "${sb.ovmf}/FV/OVMF_CODE.fd";
      vars =
        if isArm then
          "${edk2}/edk2-arm-vars.fd"
        else if arch == "ia32" then
          "${edk2}/edk2-i386-vars.fd"
        else if sbVars == null then
          "${ovmf}/FV/OVMF_VARS.fd"
        else
          sbVars;
      qemu =
        if isArm then
          "qemu-system-${arch}"
        else if cpu != null then
          "qemu-system-i386"
        else
          "qemu-system-x86_64";
      # Secure Boot OVMF needs SMM, with the flash only writable from it.
      machine =
        if arch == "arm" then
          # Everything below 4 GiB: 32-bit firmware maps nothing else.
          "-machine virt,highmem=off"
        else if arch == "aarch64" then
          "-machine virt"
        else if sbVars == null then
          "-machine q35"
        else
          "-machine q35,smm=on -global driver=cfi.pflash01,property=secure,value=on";
      fwArgs =
        if bios then
          ""
        else
          "-drive if=pflash,format=raw,unit=0,readonly=on,file=${code} -drive if=pflash,format=raw,unit=1,file=vars.fd";
      cpuModel =
        if cpu != null then
          cpu
        else if arch == "arm" then
          "cortex-a15"
        else
          "max";
      accel = if emulated then "-accel tcg -cpu ${cpuModel}" else "-enable-kvm -cpu host";
      vga = lib.optionalString (display != null) (
        let
          wh = lib.splitString "x" display;
        in
        "-vga none -device VGA,edid=on,xres=${builtins.elemAt wh 0},yres=${builtins.elemAt wh 1}"
      );
      installArgs =
        lib.optionalString (sbVars != null) "--secure-boot --efi-dir ${sb.testBundle}"
        + lib.optionalString mbr " --mbr"
        + lib.optionalString fat32 " --fs fat32"
        + lib.optionalString espFat32 " --esp-fs fat32";
    in
    pkgs.runCommand "vm-${name}"
      {
        nativeBuildInputs = [
          cli
          (if isArm then pkgs.qemu else pkgs.qemu_kvm)
          pkgs.gnugrep
          pkgs.coreutils
          pkgs.gptfdisk
          pkgs.exfatprogs
          pkgs.dosfstools
          pkgs.mtools
          pkgs.util-linux
          pkgs.e2fsprogs
        ];
        requiredSystemFeatures = lib.optional (!emulated) "kvm";
        passAsFile = [ "configJson" ];
        configJson = builtins.toJSON ({ timeout = 0; } // config);
      }
      ''
        set -euo pipefail
        ${
          if direct then
            ''
              cp ${iso} disk.img; chmod +w disk.img
            ''
          else
            ''
              ${
                if prepare == null then
                  ''
                    truncate -s 4G disk.img
                    multiboot install disk.img --yes --seed 1 ${installArgs}
                  ''
                else
                  prepare
              }
              cp ${iso} ${file}
              multiboot add disk.img ${file} --dest /isos
              multiboot put disk.img "$configJsonPath" /multiboot/config.json
              ${setup}
              multiboot explain disk.img
            ''
        }
        cp ${vars} vars.fd; chmod +w vars.fd
        touch serial.log
        ${lib.optionalString (keys != [ ]) "mkfifo keys"}
        ${qemu} ${accel} ${machine} -m ${toString mem} -smp 2 ${vga} \
          -display none -monitor ${
            if keys == [ ] then "none" else "stdio"
          } -serial file:serial.log -no-reboot \
          ${fwArgs} \
          -device qemu-xhci -drive if=none,id=stick,format=raw,file=disk.img \
          -device usb-storage,drive=stick,removable=on ${lib.optionalString (keys != [ ]) "< keys"} &
        qemu=$!
        ${lib.optionalString (keys != [ ]) ''
          (
            trap "" PIPE
            exec 3> keys
            until grep -qa 'type to search' serial.log; do
              kill -0 $qemu || exit 0
              sleep 1
            done
            sleep 2
            for k in ${lib.concatStringsSep " " keys}; do
              echo "sendkey $k" >&3
              sleep 1
            done
            # The monitor stays open until QEMU stops.
            while kill -0 $qemu 2>/dev/null; do sleep 1; done
          ) &
        ''}
        # Stop early on success or on a terminal failure in the guest.
        for _ in $(seq 1 ${toString (if emulated then 1800 else 450)}); do
          kill -0 $qemu 2>/dev/null || break
          if grep -qaE '${expect}|You are in emergency mode|Kernel panic|boot failed:|error:' serial.log; then
            sleep 5; break
          fi
          sleep 2
        done
        kill $qemu 2>/dev/null || true
        wait $qemu || true
        mkdir -p $out
        tr -d '\r' < serial.log | sed 's/\x1b\[[0-9;]*[A-Za-z]//g' > $out/serial.log
        if ! grep -aE '${expect}' $out/serial.log; then
          echo "=== serial log tail (spinners removed):"
          grep -av 'A start job is running' $out/serial.log | tail -n 40
          echo "=== SUMMARY: expected /${expect}/ not found; key lines:"
          grep -aE 'MB-|multiboot|handoff|RAM disk|partition window|ACPI: (NFIT|SSDT)|nfit|pmem|nvdimm|ACPI0012|Timed out|boot failed|error:' \
            $out/serial.log | grep -av 'A start job' | cut -c1-160 | head -n 30
          ${lib.optionalString (!direct) ''
            echo "=== boot log (persisted on the stick):"
            multiboot logs disk.img -n 1 | cut -c1-160 | tail -n 25 || true
          ''}
          exit 1
        fi
        ${after}
      '';
  # A user answer file, merged into the temporary one (after its command).
  userAnswer = pkgs.writeText "autounattend.xml" ''
    <?xml version="1.0" encoding="utf-8"?>
    <unattend xmlns="urn:schemas-microsoft-com:unattend" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State">
      <settings pass="windowsPE">
        <component name="Microsoft-Windows-Setup" processorArchitecture="amd64">
          <RunSynchronous>
            <RunSynchronousCommand wcm:action="add">
              <Order>1</Order>
              <Path>user-step.cmd</Path>
            </RunSynchronousCommand>
          </RunSynchronous>
        </component>
      </settings>
    </unattend>
  '';
  # Checks on the temporary answer file a Windows-like boot left behind.
  answerChecks = ''
    multiboot logs disk.img -n 0 | tee $out/boot-log.txt
    grep -q 'Windows boot manager: wrote /autounattend.xml (merged with yours)' $out/boot-log.txt
    grep -q 'Windows boot manager: no partition window' $out/boot-log.txt
    multiboot cat disk.img /autounattend.xml | tee $out/autounattend.xml
    grep -q 'multiboot: temporary answer file' $out/autounattend.xml
    grep -q 'multiboot.windows.mbwin-x64.exe [0-9a-f]\{16\} ' $out/autounattend.xml
    grep -A1 '<Order>2</Order>' $out/autounattend.xml | grep -q user-step.cmd
    multiboot cat disk.img /multiboot/windows.txt | tee $out/windows.txt
    grep -qF 'iso \isos\test.iso' $out/windows.txt
    [ "$(multiboot cat disk.img /multiboot/windows/mbwin-x64.exe | head -c 2)" = MZ ]
    # Left for Windows Setup until the next menu start or `check --fix`.
    if multiboot check disk.img; then echo "expected the pending answer file"; exit 1; fi
    multiboot check disk.img --fix
    multiboot check disk.img
    if multiboot cat disk.img /autounattend.xml >/dev/null 2>&1; then echo "answer file not removed"; exit 1; fi
    multiboot cat disk.img /multiboot/autounattend.xml | grep user-step.cmd > /dev/null
  '';
  # A 2 GiB stick as another tool leaves it: TABLE (gpt, mbr), one FS
  # (exfat, fat32) partition from 1 MiB to the end, a file on it.
  nondestructivePrepare = table: fs: ''
    truncate -s 2G disk.img
    ${
      if table == "gpt" then
        "sgdisk -n1:2048:0 -t1:0700 disk.img"
      else
        "echo '2048,,${if fs == "exfat" then "7" else "c"}' | sfdisk -q disk.img"
    }
    end=${if table == "gpt" then "$(( 2 * 1024 * 2048 - 34 ))" else "$(( 2 * 1024 * 2048 - 1 ))"}
    truncate -s $(( (end - 2048 + 1) * 512 )) part.img
    ${
      if fs == "exfat" then "mkfs.exfat -L USERSTICK part.img" else "mkfs.fat -F 32 -n USERSTICK part.img"
    }
    dd if=part.img of=disk.img bs=1M seek=1 conv=notrunc status=none
    rm part.img
    head -c 2000000 /dev/urandom > keep.bin
    mcopy -i disk.img@@1M keep.bin ::/keep.bin 2>/dev/null || multiboot put disk.img keep.bin /keep.bin --any-drive
    multiboot install disk.img --non-destructive --yes --seed 1 | tee install.log
    grep 'shrinking the' install.log > /dev/null
  '';
  nondestructiveChecks = table: fs: ''
    multiboot cat disk.img /keep.bin | cmp - keep.bin
    # The boot's partition window, then nothing.
    multiboot check disk.img --fix
    multiboot check disk.img
    ${
      if table == "gpt" then
        "sgdisk -v disk.img | grep 'No problems found'"
      else
        "sfdisk --verify disk.img"
    }
  '';
  # Partition windows of a disk image (both firmwares): the image's
  # partitions, with their GPT unique GUIDs, are on the stick while the
  # payload runs; `check --fix` removes them.
  imgWindowChecks = ''
    multiboot logs disk.img -n 0 | tee $out/boot-log.txt
    grep -q 'partition window "EFI"' $out/boot-log.txt
    grep -q 'partition window "MBTESTROOT"' $out/boot-log.txt
    sgdisk -p disk.img | tee $out/partitions.txt
    grep -q 'mb-window:EFI' $out/partitions.txt
    grep -q 'mb-window:MBTESTROOT' $out/partitions.txt
    n=$(sgdisk -p disk.img | awk '/mb-window:MBTESTROOT/ { print $1 }')
    sgdisk -i "$n" disk.img | grep -qi 'unique GUID: 5A5A0002-6D62-4D62-8000-000000000002'
    sgdisk -i "$n" disk.img | grep -qi 'Linux filesystem'
    multiboot check disk.img --fix
    if sgdisk -p disk.img | grep -q mb-window; then echo "windows not removed"; exit 1; fi
  '';
  # The boot log of another architecture's menu.
  archChecks = arch: loader: ''
    multiboot logs disk.img -n 0 | tee $out/boot-log.txt
    for want in '=== multiboot session [0-9]* === .* (${arch})' 'booting /isos/test.iso' \
        'starting .EFI.BOOT.${loader}.EFI'; do
      grep -q -- "$want" $out/boot-log.txt || { echo "boot log lacks: $want"; exit 1; }
    done
  '';
  defaultConfig = {
    default = "/isos/test.iso";
    timeout = 2;
  };
  defaultSetup = other: ''
    cp ${other} first.iso
    multiboot add disk.img first.iso --dest /a
  '';
  defaultChecks = ''
    multiboot logs disk.img -n 0 | tee $out/boot-log.txt
    grep 'timeout.* booting /isos/test.iso' $out/boot-log.txt > /dev/null
    if grep 'booting /a/first.iso' $out/boot-log.txt; then exit 1; fi
  '';
  # Typed in the menu, which starts on /a/first.iso: "tst" is in this order
  # in test.iso only; "x" matches nothing and is erased.
  searchConfig.timeout = null;
  searchKeys = [
    "t"
    "s"
    "x"
    "backspace"
    "t"
    "ret"
  ];
  searchChecks = ''
    grep -q 'search: tsx_  (0 of 2' $out/serial.log
    grep -q 'search: tst_  (1 of 2' $out/serial.log
    multiboot logs disk.img -n 0 | tee $out/boot-log.txt
    grep 'selected /isos/test.iso' $out/boot-log.txt > /dev/null
    if grep 'booting /a/first.iso' $out/boot-log.txt; then exit 1; fi
  '';
  # Read some seconds after the warning (see the wait loop).
  defaultMissingChecks = ''
    multiboot logs disk.img -n 0 | tee $out/boot-log.txt
    if grep 'booting ' $out/boot-log.txt; then echo "booted another image"; exit 1; fi
  '';
  persistenceSetup = ''
    multiboot persistence disk.img /isos/test.iso --size 16M
    multiboot cat disk.img /multiboot/config.json | grep '"persistence": "/persistence/test.dat"' > /dev/null
  '';
  persistenceChecks = bios: ''
    ${
      if bios then
        ''
          grep -a 'MB-BIOS cfg: linux /casper/vmlinuz boot=casper persistent' serial.log > /dev/null
        ''
      else
        ''
          grep -a 'MB-PAYLOAD cfg: linux.*/casper/vmlinuz boot=casper quiet --- persistent' serial.log > /dev/null
          grep -a 'MB-PAYLOAD persistence window: ext2 label casper-rw' serial.log > /dev/null
        ''
    }
    multiboot logs disk.img -n 0 | tee $out/boot-log.txt
    grep 'persistence: /persistence/test.dat' $out/boot-log.txt > /dev/null
    grep 'persistence window: blocks' $out/boot-log.txt > /dev/null
    sgdisk -p disk.img | tee $out/partitions.txt
    n=$(sgdisk -p disk.img | awk '/mb-window:persistence/ { print $1 }')
    sgdisk -i "$n" disk.img | grep -i 'Linux filesystem' > /dev/null
    sgdisk -i "$n" disk.img | grep 'Attribute flags: 0000000000000000' > /dev/null
    # The window is the file, an ext2 file system fsck accepts.
    first=$(sgdisk -i "$n" disk.img | awk '/First sector/ { print $3 }')
    last=$(sgdisk -i "$n" disk.img | awk '/Last sector/ { print $3 }')
    dd if=disk.img of=pers.img bs=512 skip="$first" count=$((last - first + 1)) status=none
    e2fsck -fn pers.img
    multiboot check disk.img --fix
    if sgdisk -p disk.img | grep mb-window > /dev/null; then echo "windows not removed"; exit 1; fi
  '';
in
{
  # Windows-like loader (UEFI): the temporary answer file is written before
  # the loader starts, merged with the user's.
  vm-windows-answer = mkTest {
    name = "windows-answer";
    iso = isos.windowsPayload;
    setup = "multiboot put disk.img ${userAnswer} /multiboot/autounattend.xml";
    expect = "MB-PAYLOAD-OK";
    after = answerChecks;
  };

  # The same from the BIOS loader (etfsboot.com-like El Torito image).
  vm-bios-windows-answer = mkTest {
    name = "bios-windows-answer";
    iso = isos.biosWindowsPayload;
    bios = true;
    setup = "multiboot put disk.img ${userAnswer} /multiboot/autounattend.xml";
    expect = "MB-BIOS-PAYLOAD-OK";
    after = answerChecks;
  };

  # Non-destructive install on a stick formatted elsewhere (one exFAT or
  # FAT32 partition filling the disk, with a file on it): the partition is
  # shrunk, the ESP added; the stick boots and the file is intact.
  vm-nondestructive = mkTest {
    name = "nondestructive";
    iso = isos.payload;
    prepare = nondestructivePrepare "gpt" "exfat";
    expect = "MB-PAYLOAD-OK";
    after = nondestructiveChecks "gpt" "exfat";
  };
  vm-bios-nondestructive = mkTest {
    name = "bios-nondestructive";
    iso = isos.biosPayload;
    bios = true;
    prepare = nondestructivePrepare "mbr" "fat32";
    expect = "MB-BIOS-PAYLOAD-OK";
    after = nondestructiveChecks "mbr" "fat32";
  };

  # A disk image (.img, GPT with an ESP) as a virtual disk (UEFI).
  vm-img-payload = mkTest {
    name = "img-payload";
    iso = isos.diskPayload;
    file = "test.img";
    expect = "MB-PAYLOAD medium: disk image";
    after = imgWindowChecks;
  };

  # The same image under legacy BIOS: its boot sector on the emulated hard
  # disk (CHS, extended reads and writes, bounds).
  vm-bios-img-payload = mkTest {
    name = "bios-img-payload";
    iso = isos.diskPayload;
    file = "test.img";
    bios = true;
    expect = "MB-BIOS-DISK-OK";
    after = imgWindowChecks;
  };

  # A UEFI application (.efi) loaded from the data partition and started.
  vm-efi-payload = mkTest {
    name = "efi-payload";
    iso = isos.efiPayload;
    file = "tool.efi";
    expect = "MB-PAYLOAD-FILE .*isos.tool.efi";
  };

  # Directories with .ventoyignore / .multibootignore are not searched:
  # /a/first.iso would sort first and be booted.
  vm-ignore = mkTest {
    name = "ignore";
    iso = isos.payload;
    setup = ''
      cp ${isos.biosPayload} first.iso
      multiboot add disk.img first.iso --dest /a
      echo > empty
      multiboot put disk.img empty /a/.ventoyignore
      multiboot list disk.img | tee list.txt
      if grep -q first.iso list.txt; then echo "ignored directory listed"; exit 1; fi
    '';
    expect = "MB-PAYLOAD-OK";
    after = ''
      multiboot logs disk.img -n 0 | grep 'booting /isos/test.iso' > /dev/null
    '';
  };

  # The configured default is booted, not the first image (/a/first.iso).
  vm-default = mkTest {
    name = "default";
    iso = isos.payload;
    config = defaultConfig;
    setup = defaultSetup isos.biosPayload;
    expect = "MB-PAYLOAD-OK";
    after = defaultChecks;
  };
  vm-bios-default = mkTest {
    name = "bios-default";
    iso = isos.biosPayload;
    bios = true;
    config = defaultConfig;
    setup = defaultSetup isos.payload;
    expect = "MB-BIOS-PAYLOAD-OK";
    after = defaultChecks;
  };

  # Typing in the menu searches the images' file names.
  vm-search = mkTest {
    name = "search";
    iso = isos.payload;
    config = searchConfig;
    keys = searchKeys;
    setup = defaultSetup isos.biosPayload;
    expect = "MB-PAYLOAD-OK";
    after = searchChecks;
  };
  vm-bios-search = mkTest {
    name = "bios-search";
    iso = isos.biosPayload;
    bios = true;
    config = searchConfig;
    keys = searchKeys;
    setup = defaultSetup isos.payload;
    expect = "MB-BIOS-PAYLOAD-OK";
    after = searchChecks;
  };

  # A default that is not on the stick: the menu waits, whatever the
  # timeout, instead of booting another image.
  vm-default-missing = mkTest {
    name = "default-missing";
    iso = isos.payload;
    config.default = "/isos/gone.iso";
    expect = "default image /isos/gone.iso not found";
    after = defaultMissingChecks;
  };
  vm-bios-default-missing = mkTest {
    name = "bios-default-missing";
    iso = isos.biosPayload;
    bios = true;
    config.default = "/isos/gone.iso";
    expect = "default image /isos/gone.iso not found";
    after = defaultMissingChecks;
  };

  # Persistence (casper family): the boot configuration on the virtual CD
  # gets the kernel argument (overlay), the persistence file a writable
  # partition window with its ext2 file system.
  vm-persistence = mkTest {
    name = "persistence";
    iso = isos.payload;
    setup = persistenceSetup;
    expect = "MB-PAYLOAD-OK";
    after = persistenceChecks false;
  };
  vm-bios-persistence = mkTest {
    name = "bios-persistence";
    iso = isos.biosPayload;
    bios = true;
    setup = persistenceSetup;
    expect = "MB-BIOS-PAYLOAD-OK";
    after = persistenceChecks true;
  };

  # Firmware phase only: our virtual CD + El Torito + the ISO's own loader.
  vm-payload = mkTest {
    name = "payload";
    iso = isos.payload;
    expect = "MB-PAYLOAD-OK";
    after = ''
      # The boot menu persisted its log before starting the loader.
      multiboot logs disk.img -n 0 | tee $out/boot-log.txt
      for want in '=== multiboot session [0-9]* === .* (x86_64)' '(host: install)' 'firmware: ' 'block: ' \
          'booting /isos/test.iso' 'partition window added' 'starting .EFI.BOOT.BOOTX64.EFI'; do
        grep -q -- "$want" $out/boot-log.txt || { echo "boot log lacks: $want"; exit 1; }
      done
    '';
  };

  # The other UEFI architectures: the menu built for aarch64 and 32-bit ARM
  # (AAVMF, on the emulated virt machine) and for ia32 (32-bit OVMF) finds
  # the ISO and starts its loader for that architecture through the virtual
  # CD.
  vm-aa64-payload = mkTest {
    name = "aa64-payload";
    iso = isos.payloadAll;
    arch = "aarch64";
    expect = "MB-PAYLOAD-OK";
    after = archChecks "aarch64" "BOOTAA64";
  };
  vm-arm-payload = mkTest {
    name = "arm-payload";
    iso = isos.payloadAll;
    arch = "arm";
    mem = 1024;
    expect = "MB-PAYLOAD-OK";
    after = archChecks "arm" "BOOTARM";
  };
  vm-ia32-payload = mkTest {
    name = "ia32-payload";
    iso = isos.payloadAll;
    arch = "ia32";
    expect = "MB-PAYLOAD-OK";
    after = archChecks "ia32" "BOOTIA32";
  };

  # A high-density screen (a 3:2 laptop panel): the menu draws its own,
  # larger text (mb-efi's console.rs), mirrored to the serial console, and
  # gives the screen back before the loader starts.
  vm-hidpi-payload = mkTest {
    name = "hidpi-payload";
    iso = isos.payload;
    display = "2256x1504";
    expect = "MB-PAYLOAD-OK";
    after = ''
      multiboot logs disk.img -n 0 | tee $out/boot-log.txt
      grep -q 'console: 2256x1504, 32 px text' $out/boot-log.txt || { echo "boot log lacks the console line"; exit 1; }
      # Printed while multiboot drew the screen: mirrored to serial.
      grep -q 'booting /isos/test.iso' $out/serial.log || { echo "menu text not mirrored to serial"; exit 1; }
    '';
  };

  # Baseline: the test distro ISO written directly to the stick.
  vm-nixos-direct = mkTest {
    name = "nixos-direct";
    iso = isos.nixos;
    direct = true;
    expect = "MB-OK medium=";
  };

  # Partition window: the OS finds its medium as a GPT partition.
  vm-nixos-window = mkTest {
    name = "nixos-window";
    iso = isos.nixos;
    config.handoff_order = [ "partition-window" ];
    expect = "MB-OK medium=/dev/sd";
    after = ''
      # The OS powered off: the window is still there until the next menu
      # boot or `check --fix`.
      if multiboot check disk.img; then echo "expected a stale window"; exit 1; fi
      multiboot check disk.img --fix
      multiboot check disk.img
      multiboot logs disk.img -n 0 | grep 'starting .EFI.BOOT.BOOTX64.EFI' > /dev/null
    '';
  };

  # RAM disk: the OS finds its medium as an NFIT persistent-memory device.
  vm-nixos-ramdisk = mkTest {
    name = "nixos-ramdisk";
    iso = isos.nixos;
    mem = 4096;
    config.handoff_order = [ "ram-disk" ];
    expect = "MB-OK medium=/dev/pmem";
  };

  # Secure Boot: shim (Microsoft-signed) -> multiboot (test key, enrolled
  # as a MOK) -> the ISO's loader (test key, also in db) runs.
  vm-sb-payload = mkTest {
    name = "sb-payload";
    iso = isos.payloadSigned;
    sbVars = sb.vars.mokDb;
    expect = "MB-PAYLOAD-OK";
    after = ''
      multiboot logs disk.img -n 0 | tee $out/boot-log.txt
      for want in 'Secure Boot on (user mode)' 'started by shim: true' \
          'shim verify of .EFI.BOOT.BOOTX64.EFI: ' 'starting .EFI.BOOT.BOOTX64.EFI'; do
        grep -q -- "$want" $out/boot-log.txt || { echo "boot log lacks: $want"; exit 1; }
      done
    '';
  };

  # Secure Boot: an ISO loader not signed by a db key is refused by the
  # firmware, and multiboot says why.
  vm-sb-unsigned = mkTest {
    name = "sb-unsigned";
    iso = isos.payload;
    sbVars = sb.vars.mok;
    expect = "Secure Boot refused";
    after = ''
      multiboot logs disk.img -n 0 | grep 'Secure Boot refused' > /dev/null
    '';
  };

  # Secure Boot without the MOK enrolled: shim refuses multiboot (and
  # would offer MokManager to enroll ENROLLME.CER).
  vm-sb-not-enrolled = mkTest {
    name = "sb-not-enrolled";
    iso = isos.payload;
    sbVars = sb.vars.plain;
    expect = "Verification failed|MokManager|Shim UEFI key management";
  };

  # Legacy BIOS: stage 1 (MBR code) -> stage 2 (protected mode, menu) -> the
  # ISO's El Torito boot image, on drive 0xE0 emulated over the ISO file.
  vm-bios-payload = mkTest {
    name = "bios-payload";
    iso = isos.biosPayload;
    bios = true;
    expect = "MB-BIOS-PAYLOAD-OK";
    after = ''
      multiboot logs disk.img -n 0 | tee $out/boot-log.txt
      for want in '=== multiboot session [0-9]* === .* (BIOS)' '(host: add)' 'boot disk 0x80' \
          'El Torito BIOS image' 'partition window added' 'starting the El Torito boot image'; do
        grep -q -- "$want" $out/boot-log.txt || { echo "boot log lacks: $want"; exit 1; }
      done
    '';
  };

  # Legacy BIOS, an El Torito diskette image (floppy emulation): drive 0x00
  # with a 1.44 MB diskette's geometry, read-only.
  vm-bios-floppy-payload = mkTest {
    name = "bios-floppy-payload";
    iso = isos.biosFloppy;
    bios = true;
    expect = "MB-FLOPPY-PAYLOAD-OK";
    after = ''
      multiboot logs disk.img -n 0 | tee $out/boot-log.txt
      grep -q 'starting the El Torito floppy image (1440 KiB) as drive 0x00' $out/boot-log.txt ||
        { echo "boot log lacks the floppy image start"; exit 1; }
    '';
  };

  # Legacy BIOS on 32-bit CPUs: the first Pentium, without the instructions
  # added since (CMOV, SSE...).
  vm-bios-i586-payload = mkTest {
    name = "bios-i586-payload";
    iso = isos.biosPayload;
    bios = true;
    cpu = "pentium";
    mem = 256;
    expect = "MB-BIOS-PAYLOAD-OK";
  };

  vm-bios-mbr-payload = mkTest {
    name = "bios-mbr-payload";
    iso = isos.biosPayload;
    bios = true;
    mbr = true;
    expect = "MB-BIOS-PAYLOAD-OK";
  };

  # Legacy BIOS, a real distribution (isolinux): Linux finds its medium
  # through the partition window.
  vm-bios-nixos-window = mkTest {
    name = "bios-nixos-window";
    iso = isos.nixos;
    bios = true;
    expect = "MB-OK medium=/dev/sd";
    after = ''
      multiboot check disk.img --fix
      multiboot check disk.img
    '';
  };

  # FAT32 data partition: the UEFI menu finds the ISO there and NixOS its
  # medium through the partition window.
  vm-fat32-nixos-window = mkTest {
    name = "fat32-nixos-window";
    iso = isos.nixos;
    fat32 = true;
    config.handoff_order = [ "partition-window" ];
    expect = "MB-OK medium=/dev/sd";
    after = ''
      multiboot logs disk.img -n 0 | grep 'data partition: .* FAT32' > /dev/null
      multiboot check disk.img --fix
      multiboot check disk.img
    '';
  };

  # FAT32 on an MBR drive (type 0x0C), legacy BIOS.
  vm-bios-fat32-mbr-payload = mkTest {
    name = "bios-fat32-mbr-payload";
    iso = isos.biosPayload;
    bios = true;
    mbr = true;
    fat32 = true;
    expect = "MB-BIOS-PAYLOAD-OK";
    after = ''
      multiboot logs disk.img -n 0 | grep 'data partition: .* FAT32' > /dev/null
    '';
  };

  # The Windows answer file on an all-FAT32 drive (data partition and
  # ESP, as drives installed before FAT16 ESPs have it).
  vm-fat32-windows-answer = mkTest {
    name = "fat32-windows-answer";
    iso = isos.windowsPayload;
    fat32 = true;
    espFat32 = true;
    setup = "multiboot put disk.img ${userAnswer} /multiboot/autounattend.xml";
    expect = "MB-PAYLOAD-OK";
    after = answerChecks + ''
      multiboot check disk.img | grep 'ESP: .* FAT32' > /dev/null
    '';
  };

  # MBR drive: firmware, menu and El Torito as on GPT.
  vm-mbr-payload = mkTest {
    name = "mbr-payload";
    iso = isos.payload;
    mbr = true;
    expect = "MB-PAYLOAD-OK";
  };

  # MBR drive, partition window: the OS finds its medium as an MBR entry.
  vm-mbr-nixos-window = mkTest {
    name = "mbr-nixos-window";
    iso = isos.nixos;
    mbr = true;
    config.handoff_order = [ "partition-window" ];
    expect = "MB-OK medium=/dev/sd";
    after = ''
      if multiboot check disk.img; then echo "expected a stale window"; exit 1; fi
      multiboot check disk.img --fix
      multiboot check disk.img
    '';
  };
}
