# Minimal NixOS live ISO for the VM tests.
{ lib, pkgs, ... }:
{
  system.stateVersion = lib.trivial.release;
  isoImage = {
    volumeID = "MBTEST_NIXOS";
    makeEfiBootable = true;
    makeUsbBootable = true;
    squashfsCompression = "zstd -Xcompression-level 3";
  };
  boot.loader.timeout = lib.mkForce 1;
  boot.kernelParams = [
    "console=ttyS0,115200"
  ];
  boot.consoleLogLevel = 7;
  # Load the persistent-memory stack early (RAM disk handoff via ACPI NFIT).
  # libnvdimm needs encrypted_keys, whose init allocates cbc(aes): without
  # cbc in the initrd the whole stack fails with ENOENT.
  boot.extraModprobeConfig = "softdep encrypted_keys pre: cbc";
  boot.initrd.kernelModules = [
    "cbc"
    "nfit"
    "nd_pmem"
  ];
  boot.initrd.availableKernelModules = [
    "cbc"
    "nfit"
    "nd_pmem"
    "xhci_pci"
    "usb_storage"
    "uas"
    "sd_mod"
    "isofs"
  ];
  documentation.enable = false;

  systemd.services.mb-report = {
    wantedBy = [ "multi-user.target" ];
    serviceConfig.Type = "oneshot";
    path = [
      pkgs.util-linux
      pkgs.systemd
    ];
    script = ''
      # Keep kernel messages from interleaving with the report line.
      dmesg -n 1 || true
      src=$(readlink -f /dev/disk/by-label/MBTEST_NIXOS || echo unknown)
      echo "MB-OK medium=$src iso=$(findmnt -no SOURCE /iso)" > /dev/ttyS0
      lsblk -o NAME,SIZE,TYPE,FSTYPE,LABEL > /dev/ttyS0 || true
      systemctl poweroff --no-block
    '';
  };
}
