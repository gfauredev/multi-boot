# Secure Boot: Microsoft-signed shim (from Debian), the bundle signer, test
# keys and firmware variable stores for the Secure Boot VM tests.
#
# Chain on the stick: firmware (db: Microsoft UEFI CA) -> shim as
# \EFI\BOOT\BOOTX64.EFI -> multiboot signed with our key as grubx64.efi
# (trusted once its certificate, \ENROLLME.CER, is enrolled as a MOK) ->
# the ISO's loader through the firmware's LoadImage (checked against db).
{
  pkgs,
  efiAll,
}:
let
  inherit (pkgs) lib;
  deb =
    name: path: hash:
    pkgs.fetchurl {
      name = "${name}.deb";
      url = "https://deb.debian.org/debian/pool/main/s/${path}";
      inherit hash;
    };
  # Debian trixie, shim 16.1 (SBAT shim,4), signed by the Microsoft UEFI CA.
  debs = [
    (deb "shim-signed-amd64" "shim-signed/shim-signed_1.51~1+deb13u1+16.1-2~deb13u1_amd64.deb"
      "sha256-PIAvowPA5r8Sat7nQCjRBC4xIDYNFZwsBRgdybL2EAU="
    )
    (deb "shim-helpers-amd64-signed"
      "shim-helpers-amd64-signed/shim-helpers-amd64-signed_1+16.1+2~deb13u1_amd64.deb"
      "sha256-fpUNddWkDswKmfcnRSzjV4C0egTZosw7H/fCuzFsAz4="
    )
    (deb "shim-signed-arm64" "shim-signed/shim-signed_1.51~1+deb13u1+16.1-2~deb13u1_arm64.deb"
      "sha256-4iimiymIZeDxs1+T2sj8lkSke940h0Ge/jBXd+LUofA="
    )
    (deb "shim-helpers-arm64-signed"
      "shim-helpers-arm64-signed/shim-helpers-arm64-signed_1+16.1+2~deb13u1_arm64.deb"
      "sha256-BWOpCvH5mQpZKnn1KEV0fa/1HB00V2mtwHgw0lR9oyU="
    )
  ];

  shim = pkgs.runCommand "shim-signed-debian-16.1" { nativeBuildInputs = [ pkgs.dpkg ]; } ''
    for d in ${lib.concatStringsSep " " debs}; do dpkg-deb -x $d x; done
    mkdir -p $out
    # Not fbx64.efi: next to shim it would make shim run the fallback
    # (boot entry creation) instead of multiboot.
    for f in shimx64 mmx64 shimaa64 mmaa64; do
      cp x/usr/lib/shim/$f.efi.signed $out/$f.efi
    done
  '';

  # `multiboot-sign-bundle KEY.pem CERT.pem OUTDIR`: the ESP tree for
  # `multiboot install --secure-boot --efi-dir OUTDIR`.
  signBundle = pkgs.writeShellApplication {
    name = "multiboot-sign-bundle";
    runtimeInputs = [
      pkgs.sbsigntool
      pkgs.openssl
      pkgs.coreutils
    ];
    text = ''
      key=''${1:?usage: multiboot-sign-bundle KEY.pem CERT.pem OUTDIR}
      cert=''${2:?usage: multiboot-sign-bundle KEY.pem CERT.pem OUTDIR}
      out=''${3:?usage: multiboot-sign-bundle KEY.pem CERT.pem OUTDIR}
      mkdir -p "$out/EFI/BOOT"
      install -m644 ${shim}/shimx64.efi "$out/EFI/BOOT/BOOTX64.EFI"
      install -m644 ${shim}/mmx64.efi "$out/EFI/BOOT/MMX64.EFI"
      install -m644 ${shim}/shimaa64.efi "$out/EFI/BOOT/BOOTAA64.EFI"
      install -m644 ${shim}/mmaa64.efi "$out/EFI/BOOT/MMAA64.EFI"
      sbsign --key "$key" --cert "$cert" --output "$out/EFI/BOOT/GRUBX64.EFI" ${efiAll}/BOOTX64.EFI
      sbsign --key "$key" --cert "$cert" --output "$out/EFI/BOOT/GRUBAA64.EFI" ${efiAll}/BOOTAA64.EFI
      # No Microsoft-signed 32-bit shim exists: unsigned, for machines
      # without Secure Boot.
      install -m644 ${efiAll}/BOOTIA32.EFI "$out/EFI/BOOT/BOOTIA32.EFI"
      install -m644 ${efiAll}/BOOTARM.EFI "$out/EFI/BOOT/BOOTARM.EFI"
      openssl x509 -in "$cert" -outform DER -out "$out/ENROLLME.CER"
      chmod 755 "$out" "$out/EFI" "$out/EFI/BOOT"
      chmod 644 "$out/ENROLLME.CER" "$out"/EFI/BOOT/*
    '';
  };

  # `multiboot-sb-keygen DIR [NAME]`: a signing key pair of your own, for
  # sign-bundle and sign-efi: DIR/key.pem (private: keep it off the stick),
  # DIR/cert.pem, and DIR/cert.der (what MokManager or a firmware's key
  # manager enrolls).
  keygen = pkgs.writeShellApplication {
    name = "multiboot-sb-keygen";
    runtimeInputs = [
      pkgs.openssl
      pkgs.coreutils
    ];
    text = ''
      dir=''${1:?usage: multiboot-sb-keygen DIR [NAME]}
      name=''${2:-multiboot Secure Boot key}
      mkdir -p "$dir"
      if [ -e "$dir/key.pem" ]; then
        echo "$dir/key.pem exists: not overwritten" >&2
        exit 1
      fi
      (
        umask 077
        openssl req -new -x509 -newkey rsa:2048 -nodes -sha256 -days 3650 \
          -subj "/CN=$name/" -keyout "$dir/key.pem" -out "$dir/cert.pem"
      )
      chmod 644 "$dir/cert.pem"
      openssl x509 -in "$dir/cert.pem" -outform DER -out "$dir/cert.der"
      echo "private key: $dir/key.pem (keep it secret, off the stick)"
      echo "certificate: $dir/cert.pem, $dir/cert.der (enroll this one)"
    '';
  };

  # `multiboot-sign-efi KEY.pem CERT.pem IN.efi OUT.efi`: signs an EFI
  # application (a tool or loader booted as a .efi image from the stick).
  signEfi = pkgs.writeShellApplication {
    name = "multiboot-sign-efi";
    runtimeInputs = [ pkgs.sbsigntool ];
    text = ''
      key=''${1:?usage: multiboot-sign-efi KEY.pem CERT.pem IN.efi OUT.efi}
      cert=''${2:?usage: multiboot-sign-efi KEY.pem CERT.pem IN.efi OUT.efi}
      in=''${3:?usage: multiboot-sign-efi KEY.pem CERT.pem IN.efi OUT.efi}
      out=''${4:?usage: multiboot-sign-efi KEY.pem CERT.pem IN.efi OUT.efi}
      sbsign --key "$key" --cert "$cert" --output "$out" "$in"
      sbverify --cert "$cert" "$out"
    '';
  };

  # Test-only key pair (committed on purpose; never trust it).
  testKey = ./secureboot/test-key.pem;
  testCert = ./secureboot/test-cert.pem;
  testBundle = pkgs.runCommand "multiboot-sb-test-bundle" { } ''
    ${lib.getExe signBundle} ${testKey} ${testCert} $out
  '';
  signTest =
    name: file:
    pkgs.runCommand name { nativeBuildInputs = [ pkgs.sbsigntool ]; } ''
      mkdir -p $out
      sbsign --key ${testKey} --cert ${testCert} --output $out/${baseNameOf file} ${file}
    '';

  # Firmware with Secure Boot enforced and Microsoft's keys enrolled.
  ovmf = pkgs.OVMFFull.fd;
  owner = "6d756c74-6962-6f6f-7400-000000000001";
  mkVars =
    {
      mok ? false,
      db ? false,
      # shim prints what it verifies (and why it refuses) on the console.
      verbose ? false,
    }:
    pkgs.runCommand "ovmf-vars-sb${lib.optionalString mok "-mok"}${lib.optionalString db "-db"}.fd"
      { nativeBuildInputs = [ pkgs.python3Packages.virt-firmware ]; }
      ''
        virt-fw-vars -i ${ovmf}/FV/OVMF_VARS.ms.fd -o $out \
          ${lib.optionalString mok "--add-mok ${owner} ${testCert}"} \
          ${lib.optionalString db "--add-db ${owner} ${testCert}"} \
          ${lib.optionalString verbose "--set-shim-verbose"}
      '';
in
{
  inherit
    shim
    keygen
    signEfi
    signBundle
    testBundle
    signTest
    ovmf
    ;
  vars = {
    plain = mkVars { };
    mok = mkVars { mok = true; };
    mokDb = mkVars {
      mok = true;
      db = true;
      verbose = true;
    };
  };
}
