# Per-system builds, checks and dev shell.
{
  pkgs,
  crane,
  nixpkgs,
}:
let
  inherit (pkgs) lib;
  inherit (pkgs.stdenv.hostPlatform) isLinux isx86_64;
  toolchain = pkgs.rust-bin.fromRustupToolchainFile ../rust-toolchain.toml;
  craneLib = (crane.mkLib pkgs).overrideToolchain (_: toolchain);

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../.cargo
      ../rust-toolchain.toml
      ../crates
      ../tests/payload
    ];
  };

  common = {
    inherit src;
    strictDeps = true;
    # The single source: [workspace.package] in Cargo.toml (ci/version.sh).
    version = (lib.importTOML ../Cargo.toml).workspace.package.version;
    # Reproducibility: fixed timestamps for anything embedding one.
    SOURCE_DATE_EPOCH = "1767225600";
  };

  # Host crates (default workspace members).
  hostDeps = craneLib.buildDepsOnly (common // { pname = "multiboot-deps"; });

  # LLVM's objcopy, of the compiler's own version: every architecture's ELF
  # files, on every host.
  objcopy = "${toolchain}/lib/rustlib/${pkgs.stdenv.hostPlatform.rust.rustcTarget}/bin/llvm-objcopy";

  # UEFI binaries: no_std, so build in one step (no dummy-source deps build).
  uefiTargets = {
    x86_64 = "BOOTX64.EFI";
    aarch64 = "BOOTAA64.EFI";
    i686 = "BOOTIA32.EFI";
    # No UEFI target: an ELF file that objcopy makes a PE one (mb-armefi).
    armv7a = "BOOTARM.EFI";
  };
  mkEfi =
    crate: arch: name:
    let
      elf = arch == "armv7a";
      target = if elf then "armv7a-none-eabi" else "${arch}-unknown-uefi";
    in
    craneLib.buildPackage (
      common
      // {
        pname = "${crate}-${arch}";
        cargoArtifacts = null;
        cargoExtraArgs = "-p ${crate} --target ${target}";
        doCheck = false;
        installPhaseCommand = ''
          mkdir -p $out
          ${
            if elf then
              "${objcopy} -O binary target/${target}/release/${crate} $out/${name}"
            else
              "cp target/${target}/release/${crate}.efi $out/${name}"
          }
        '';
      }
    );
  efi = lib.mapAttrs (mkEfi "mb-efi") uefiTargets;
  # Legacy BIOS boot code (x86 only, one for 32-bit and 64-bit CPUs): stage 1
  # (MBR code) and stage 2.
  bios = craneLib.buildPackage (
    common
    // {
      pname = "mb-bios";
      cargoArtifacts = null;
      cargoExtraArgs = "-p mb-bios --target i586-unknown-linux-gnu";
      doCheck = false;
      installPhaseCommand = ''
        mkdir -p $out
        elf=target/i586-unknown-linux-gnu/release/mb-bios
        ${objcopy} -O binary -j .mbr $elf $out/mbr.bin
        ${objcopy} -O binary -R .mbr $elf $out/stage2.bin
        test "$(stat -c %s $out/mbr.bin)" -le 424
      '';
    }
  );
  # Windows programs, by the names Microsoft gives the architectures:
  # cross-compiled with MinGW (static CRT). Reproducible: no timestamp in the
  # PE header, no symbols (some name rustc's random temporary directory).
  windowsTargets = {
    x64 = {
      target = "x86_64-pc-windows-gnu";
      cross = pkgs.pkgsCross.mingw-msvcrt-x86_64;
    };
    x86 = rec {
      target = "i686-pc-windows-gnu";
      cross = pkgs.pkgsCross.mingw-msvcrt-i686;
      # What this GCC's unwinder is built on (statically), and what that uses.
      libs = [
        "-L${cross.windows.mcfgthreads}/lib"
        "-l:libmcfgthread.a"
        "-lmingwex"
        "-lmsvcrt"
        "-lkernel32"
        "-lntdll"
      ];
    };
    arm64 = {
      target = "aarch64-pc-windows-gnullvm";
      cross = pkgs.pkgsCross.mingw-ucrt-aarch64;
    };
  };
  mkWindows =
    {
      crate,
      # Its file in target/ARCH/release, and where it goes in $out.
      exe,
      dest,
      args ? { },
    }:
    {
      target,
      cross,
      libs ? [ ],
    }:
    let
      cargoEnv = "CARGO_TARGET_${lib.toUpper (lib.replaceStrings [ "-" ] [ "_" ] target)}";
    in
    craneLib.buildPackage (
      common
      // {
        pname = "${crate}-windows";
        cargoArtifacts = null;
        cargoExtraArgs = "-p ${crate}";
        CARGO_BUILD_TARGET = target;
        "${cargoEnv}_LINKER" = "${cross.stdenv.cc}/bin/${cross.stdenv.cc.targetPrefix}cc";
        "${cargoEnv}_RUSTFLAGS" =
          "-L native=${cross.windows.pthreads}/lib -C strip=symbols -C link-arg=-Wl,--no-insert-timestamp"
          + lib.concatMapStrings (l: " -C link-arg=${l}") libs;
        # dlltool (windows-sys import libraries) is on PATH through the wrapper.
        depsBuildBuild = [ cross.stdenv.cc ];
        doCheck = false;
        installPhaseCommand = ''
          install -D target/${target}/release/${exe} $out/${dest}
        '';
      }
      // args
    );
  # Helper run by the temporary answer file (mb_image::windows).
  winHelpers = lib.mapAttrs (
    arch:
    mkWindows {
      crate = "mb-winhelper";
      exe = "mbwin.exe";
      dest = "mbwin-${arch}.exe";
    }
  ) windowsTargets;
  efiAll = pkgs.runCommand "multiboot-efi" { } ''
    mkdir -p $out/bios $out/windows
    ${lib.concatMapStringsSep "\n" (d: "cp ${d}/* $out/") (lib.attrValues efi)}
    cp ${bios}/* $out/bios/
    ${lib.concatMapStringsSep "\n" (d: "cp ${d}/* $out/windows/") (lib.attrValues winHelpers)}
  '';

  cli = craneLib.buildPackage (
    common
    // {
      pname = "multiboot";
      cargoArtifacts = hostDeps;
      cargoExtraArgs = "-p mb-cli";
      MB_EFI_DIR = efiAll;
      doCheck = false;
      meta.mainProgram = "multiboot";
    }
  );

  # The CLI with simulated power cuts (MB_FAULT_WRITES, see mb-blockdev),
  # for the power-loss check only.
  cliFaulty = craneLib.buildPackage (
    common
    // {
      pname = "multiboot-fault-injection";
      cargoArtifacts = hostDeps;
      cargoExtraArgs = "-p mb-cli --features fault-injection";
      MB_EFI_DIR = efiAll;
      doCheck = false;
    }
  );

  # Statically linked CLIs (musl), linked with Rust's own lld and C runtime
  # objects: they run on any Linux (32-bit x86: Pentium and later; 32-bit
  # ARM: ARMv6 with hardware floating point, a Raspberry Pi 1, and later),
  # and in the Flatpak.
  linuxTargets = {
    x86_64 = "x86_64-unknown-linux-musl";
    i586 = "i586-unknown-linux-musl";
    aarch64 = "aarch64-unknown-linux-musl";
    armv6 = "arm-unknown-linux-musleabihf";
  };
  cliStatics = lib.mapAttrs (
    arch: target:
    craneLib.buildPackage (
      common
      // {
        pname = "multiboot-static-${arch}";
        cargoExtraArgs = "-p mb-cli";
        CARGO_BUILD_TARGET = target;
        "CARGO_TARGET_${lib.toUpper (lib.replaceStrings [ "-" ] [ "_" ] target)}_LINKER" = "rust-lld";
        CARGO_BUILD_RUSTFLAGS = "-C target-feature=+crt-static -C link-self-contained=yes";
        MB_EFI_DIR = efiAll;
        doCheck = false;
        meta.mainProgram = "multiboot";
      }
    )
  ) linuxTargets;
  cliStatic = cliStatics.${pkgs.stdenv.hostPlatform.parsed.cpu.name};

  # Windows CLIs, one static .exe with everything embedded.
  cliWindows = lib.mapAttrs (
    _:
    mkWindows {
      crate = "mb-cli";
      exe = "multiboot.exe";
      dest = "bin/multiboot.exe";
      args.MB_EFI_DIR = efiAll;
    }
  ) windowsTargets;

  payload = mkEfi "mb-test-payload" "x86_64" "BOOTX64.EFI";
  payloadAll = pkgs.symlinkJoin {
    name = "mb-test-payload-all";
    paths = lib.mapAttrsToList (mkEfi "mb-test-payload") uefiTargets;
  };

  ovmf = pkgs.OVMF.fd;

  sb = import ./secureboot.nix { inherit pkgs efiAll; };

  testIsos = import ./test-isos.nix {
    inherit
      pkgs
      nixpkgs
      payload
      payloadAll
      ;
  };
  mkVmTests =
    tcg:
    import ./vm-tests.nix {
      inherit
        pkgs
        cli
        ovmf
        sb
        tcg
        ;
      isos = testIsos // {
        payloadSigned = testIsos.mkPayloadIso (sb.signTest "payload-signed" "${payload}/BOOTX64.EFI");
      };
    };
  vmTests = mkVmTests false;
in
{
  packages = {
    default = cli;
    inherit
      cli
      efiAll
      payload
      bios
      ;
    win-helper = winHelpers.x64;
    win-helper-x86 = winHelpers.x86;
    win-helper-arm64 = winHelpers.arm64;
    cli-windows = cliWindows.x64;
    cli-windows-x86 = cliWindows.x86;
    cli-windows-arm64 = cliWindows.arm64;
    efi-x86_64 = efi.x86_64;
    efi-aarch64 = efi.aarch64;
    efi-ia32 = efi.i686;
    efi-arm = efi.armv7a;
  }
  # Linux only: the static CLI, test images, firmware, Secure Boot signing
  # (sbsigntool) and the real-image tools (KVM).
  // lib.optionalAttrs isLinux {
    cli-static = cliStatic;
    cli-static-x86_64 = cliStatics.x86_64;
    cli-static-i586 = cliStatics.i586;
    cli-static-aarch64 = cliStatics.aarch64;
    cli-static-armv6 = cliStatics.armv6;
    test-iso-payload = testIsos.payload;
    test-iso-bios-payload = testIsos.biosPayload;
    test-disk-payload = testIsos.diskPayload;
    inherit ovmf;
    # Secure Boot: Microsoft-signed shim, the bundle signer, a test bundle
    # (signed with the committed test key) and the firmware for SB runs.
    inherit (sb) shim;
    sign-bundle = sb.signBundle;
    sb-keygen = sb.keygen;
    sign-efi = sb.signEfi;
    sb-test-bundle = sb.testBundle;
    ovmf-sb = sb.ovmf;
    ovmf-sb-vars-mok = sb.vars.mok;
    # Tools for ci/real-image/run.sh (boots real downloaded ISOs; not hermetic).
    real-image-tools = pkgs.buildEnv {
      name = "real-image-tools";
      paths = with pkgs; [
        qemu_kvm
        (tesseract.override { enableLanguages = [ "eng" ]; })
        tcpdump
        socat
        mtools
        dosfstools
        ntfs3g
        gptfdisk
        python3Packages.virt-firmware
        unzip
        bzip2
        xz
      ];
    };
  }
  // lib.optionalAttrs (isLinux && isx86_64) {
    test-iso-nixos = testIsos.nixos;
  };

  checks = {
    fmt = craneLib.cargoFmt { inherit src; };
    # Nix files formatted with the flake's formatter (nix fmt).
    nixfmt =
      pkgs.runCommand "multiboot-nixfmt"
        {
          nativeBuildInputs = [ pkgs.nixfmt ];
          src = lib.fileset.toSource {
            root = ../.;
            fileset = lib.fileset.fileFilter (f: f.hasExt "nix") ../.;
          };
        }
        ''
          cd $src
          find . -name '*.nix' -print0 | xargs -0 nixfmt --check
          touch $out
        '';
    clippy = craneLib.cargoClippy (
      common
      // {
        pname = "multiboot-clippy";
        cargoArtifacts = hostDeps;
        cargoClippyExtraArgs = "--all-targets -- --deny warnings";
      }
    );
    clippy-uefi = craneLib.cargoClippy (
      common
      // {
        pname = "multiboot-clippy-uefi";
        cargoArtifacts = null;
        cargoExtraArgs = "-p mb-efi -p mb-test-payload --target x86_64-unknown-uefi";
        cargoClippyExtraArgs = "-- --deny warnings";
      }
    );
    # The 32-bit loaders: BIOS and ARM UEFI.
    clippy-bios = craneLib.cargoClippy (
      common
      // {
        pname = "multiboot-clippy-bios";
        cargoArtifacts = null;
        cargoExtraArgs = "-p mb-bios --target i586-unknown-linux-gnu";
        cargoClippyExtraArgs = "-- --deny warnings";
      }
    );
    clippy-uefi-arm = craneLib.cargoClippy (
      common
      // {
        pname = "multiboot-clippy-uefi-arm";
        cargoArtifacts = null;
        cargoExtraArgs = "-p mb-efi -p mb-test-payload --target armv7a-none-eabi";
        cargoClippyExtraArgs = "-- --deny warnings";
      }
    );
    tests = craneLib.cargoTest (
      common
      // {
        pname = "multiboot-tests";
        cargoArtifacts = hostDeps;
      }
    );
    # Dependencies: licenses, where they come from (deny.toml).
    deny = craneLib.cargoDeny (
      common
      // {
        pname = "multiboot";
        src = lib.fileset.toSource {
          root = ../.;
          fileset = lib.fileset.union (lib.fileset.fromSource src) ../deny.toml;
        };
      }
    );
    inherit (efi)
      x86_64
      aarch64
      i686
      armv7a
      ;
    inherit bios;
  }
  # Linux tools (exfatprogs, util-linux, Wine...).
  // lib.optionalAttrs isLinux {
    # CI and test scripts (shellcheck) and GitHub workflows (actionlint,
    # which runs shellcheck on their run: scripts too; zizmor, for their
    # security).
    lint-scripts =
      pkgs.runCommand "multiboot-lint-scripts"
        {
          nativeBuildInputs = [
            pkgs.shellcheck
            pkgs.actionlint
            pkgs.zizmor
            pkgs.gitMinimal
            pkgs.powershell
          ];
          src = lib.fileset.toSource {
            root = ../.;
            fileset = lib.fileset.unions [
              ../ci
              ../.github
              ./oracles.sh
              ./power-loss.sh
            ];
          };
        }
        ''
          cd $src
          find ci -name '*.sh' -print0 | xargs -0 shellcheck nix/oracles.sh nix/power-loss.sh
          # PowerShell (the Windows end-to-end tests): parse errors.
          for f in $(find ci -name '*.ps1'); do
            HOME=$TMPDIR DOTNET_CLI_TELEMETRY_OPTOUT=1 pwsh -NoProfile -NonInteractive -Command \
              "\$e = \$null; [void][Management.Automation.Language.Parser]::ParseFile('$f', [ref]\$null, [ref]\$e); if (\$e) { \$e | Out-String; exit 1 }"
          done
          actionlint .github/workflows/*.yml
          HOME=$TMPDIR zizmor --offline --no-progress --min-severity medium .github
          # Third-party actions: a full commit SHA, then its version tag
          # (Dependabot updates both).
          if grep -nE '^\s*(- )?uses:' .github/workflows/*.yml .github/actions/*/action.yml |
            grep -vE 'uses: \./|uses: [^@ ]+@[0-9a-f]{40} # v[0-9]+(\.[0-9]+)*$'; then
            echo "pin these actions as owner/action@<full commit SHA> # vX.Y.Z" >&2
            exit 1
          fi
          bash ci/release-prune.sh --self-test
          bash ci/version.sh --self-test
          touch $out
        '';
    # Unit test line coverage of the host crates (cargo-llvm-cov): an LCOV
    # file, the llvm-cov JSON summary and a text table, read by
    # ci/coverage.sh (thresholds, CI job summary). Test-only files
    # (src/tests.rs) are left out of the figures.
    coverage = craneLib.mkCargoDerivation (
      common
      // {
        pname = "multiboot-coverage";
        cargoArtifacts = null;
        doInstallCargoArtifacts = false;
        nativeBuildInputs = [ pkgs.cargo-llvm-cov ];
        CARGO_PROFILE = "dev";
        buildPhaseCargoCommand = ''
          cargoWithProfile llvm-cov test --locked --no-report
        '';
        installPhaseCommand = ''
          mkdir -p $out
          report() { cargoWithProfile llvm-cov report --ignore-filename-regex '/src/tests\.rs$' "$@"; }
          report --lcov --output-path $out/lcov.info
          report --json --summary-only --output-path $out/summary.json
          report --summary-only | tee $out/report.txt
        '';
      }
    );
    # Host tool output validated by independent tools.
    oracles = pkgs.runCommand "multiboot-oracles" {
      nativeBuildInputs = [
        cli
        pkgs.exfatprogs
        pkgs.gptfdisk
        pkgs.dosfstools
        pkgs.mtools
        pkgs.util-linux
        pkgs.xorriso
        pkgs.cdrkit
        pkgs.e2fsprogs
      ];
    } (builtins.readFile ./oracles.sh);
    # Power cuts at every write of the commands that change a drive
    # (nix/power-loss.sh), with a CLI that simulates them.
    power-loss = pkgs.runCommand "multiboot-power-loss" {
      nativeBuildInputs = [
        cliFaulty
        pkgs.exfatprogs
        pkgs.gptfdisk
        pkgs.dosfstools
        pkgs.util-linux
      ];
      testIso = testIsos.payload;
    } (builtins.readFile ./power-loss.sh);
    # Combined line coverage, first part: an instrumented build runs the
    # unit tests, then the oracles (nix/oracles.sh) and the power-loss test
    # (nix/power-loss.sh) with its CLI. ci/coverage-combined.sh adds the
    # CLI's end-to-end tests (ci/e2e/cli.sh, which needs a loop device: not
    # here) and reports. Outputs: the instrumented CLI (bin/multiboot), the
    # profile so far (coverage.profdata), every instrumented binary run
    # (objects/) and the LLVM tools matching the compiler (tools/).
    coverage-combined = craneLib.mkCargoDerivation (
      common
      // {
        pname = "multiboot-coverage-combined";
        cargoArtifacts = null;
        doInstallCargoArtifacts = false;
        nativeBuildInputs = [
          pkgs.jq
          pkgs.exfatprogs
          pkgs.gptfdisk
          pkgs.dosfstools
          pkgs.mtools
          pkgs.util-linux
          pkgs.xorriso
          pkgs.cdrkit
          pkgs.e2fsprogs
        ];
        CARGO_PROFILE = "dev";
        RUSTFLAGS = "-C instrument-coverage";
        # bin/multiboot exactly as measured.
        dontStrip = true;
        testIso = testIsos.payload;
        oracles = ./oracles.sh;
        powerLoss = ./power-loss.sh;
        buildPhaseCargoCommand = ''
          prof=$PWD/profiles
          mkdir -p "$prof" objects
          # Unit tests (not doctests: rustdoc builds are not instrumented).
          tests="--locked --lib --bins --tests"
          LLVM_PROFILE_FILE="$prof/unit-%p-%m.profraw" cargoWithProfile test $tests
          cargoWithProfile test $tests --no-run --message-format=json |
            jq -r 'select(.reason == "compiler-artifact" and .profile.test) | .executable' |
            xargs -I{} cp {} objects/
          # The CLI as released (firmware embedded), and with simulated
          # power cuts. %m: one profile per binary, merged at each exit.
          MB_EFI_DIR=${efiAll} cargoWithProfile build --locked -p mb-cli
          cp target/debug/multiboot objects/multiboot
          MB_EFI_DIR=${efiAll} cargoWithProfile build --locked -p mb-cli --features fault-injection
          cp target/debug/multiboot objects/multiboot-fault-injection
          mkdir -p cli/plain cli/faulty
          cp objects/multiboot cli/plain/
          cp objects/multiboot-fault-injection cli/faulty/multiboot
          # The scripts create $out when done: here, a marker of their own.
          (mkdir oracles && cd oracles &&
            PATH=$OLDPWD/cli/plain:$PATH LLVM_PROFILE_FILE="$prof/oracles-%m.profraw" \
            out=$PWD/done bash $oracles)
          (mkdir power-loss && cd power-loss &&
            PATH=$OLDPWD/cli/faulty:$PATH LLVM_PROFILE_FILE="$prof/power-loss-%m.profraw" \
            out=$PWD/done bash $powerLoss)
        '';
        installPhaseCommand = ''
          tools=${toolchain}/lib/rustlib/${pkgs.stdenv.hostPlatform.rust.rustcTarget}/bin
          mkdir -p $out/bin $out/tools $out/profiles
          cp -r objects $out/
          cp objects/multiboot $out/bin/
          ln -s $tools/llvm-profdata $tools/llvm-cov $out/tools/
          for kind in unit oracles power-loss; do
            $tools/llvm-profdata merge -sparse profiles/$kind-*.profraw -o $out/profiles/$kind.profdata
          done
        '';
      }
    );
  }
  // lib.optionalAttrs (isLinux && isx86_64) (
    vmTests
    // {
      # The Windows CLIs (64-bit and 32-bit) under Wine, on image files:
      # install, add an ISO, a disk image and an EFI application, list,
      # explain, check; the Linux CLI must read the result the same way.
      # The ARM64 one runs in CI (.github/workflows/e2e.yml).
      windows-cli =
        pkgs.runCommand "multiboot-windows-cli"
          {
            nativeBuildInputs = [
              pkgs.wineWow64Packages.stable
              cli
            ];
          }
          ''
            export HOME=$PWD WINEPREFIX=$PWD/wine WINEDEBUG=-all
            # Wine's own messages go to stderr: shown only on failure.
            mb() { wine "$exe" "$@" 2>>stderr.log; }
            trap 'echo "=== stderr (Wine and the tool):"; tail -n 30 stderr.log' ERR
            set -euo pipefail
            cp ${testIsos.payload} test.iso
            cp ${testIsos.diskPayload} test.img
            cp ${payload}/BOOTX64.EFI tool.efi
            for exe in ${cliWindows.x64}/bin/multiboot.exe ${cliWindows.x86}/bin/multiboot.exe; do
              echo "=== $exe"
              mb --version > version.txt
              multiboot --version | diff - version.txt
              rm -f stick.img && truncate -s 1G stick.img
              mb install 'Z:'"$(pwd | tr / '\\')"'\stick.img' --yes --seed 1
              for f in test.iso test.img tool.efi; do
                mb add stick.img "$f" --dest /isos
              done
              mb list stick.img | tee list-windows.txt
              multiboot list stick.img | tee list-linux.txt
              diff list-windows.txt list-linux.txt
              grep -q 'disk image (GPT, 2 partitions)' list-linux.txt
              grep -q 'EFI application (x64)' list-linux.txt
              mb explain stick.img > explain.txt
              grep -q 'medium:  Disk (512-byte blocks)' explain.txt
              mb check stick.img > check.txt
              grep -qx ok check.txt
              multiboot check stick.img
              # Without --seed (the OS random source), and persistence, which
              # never takes one.
              rm stick.img && truncate -s 1G stick.img
              mb install stick.img --yes
              mb add stick.img ${testIsos.payload} --dest /isos
              mb check stick.img > check.txt
              grep -qx ok check.txt
            done
            mkdir -p $out && cp list-*.txt $out/
          '';

      # The static CLI of every Linux architecture (QEMU user emulation) must
      # make the drive this machine's CLI makes, byte for byte but the boot
      # log, which names the machine and the command.
      static-cli =
        pkgs.runCommand "multiboot-static-cli"
          {
            nativeBuildInputs = [
              pkgs.qemu-user
              cli
            ];
          }
          ''
            set -euo pipefail
            cp ${testIsos.payload} test.iso
            # COMMAND...: makes stick.img, and plain.img, its copy with the
            # log zeroed; then persistence (its volume has a random UUID).
            drive() {
              rm -f stick.img && truncate -s 1G stick.img
              "$@" install stick.img --yes --seed 1 2>&1
              "$@" add stick.img test.iso --dest /isos 2>&1
              "$@" explain stick.img
              cp --sparse=always stick.img plain.img
              "$@" cat stick.img /multiboot/log.txt > log
              local at
              at=$(grep -obUaF "$(head -n 1 log)" plain.img | head -n 1 | cut -d: -f1)
              head -c "$(stat -c %s log)" /dev/zero |
                dd of=plain.img bs=1M oflag=seek_bytes seek="$at" conv=notrunc status=none
              "$@" persistence stick.img /isos/test.iso --size 16M 2>&1
              "$@" check stick.img
              multiboot check stick.img
            }
            drive multiboot > native.txt
            mv plain.img native.img
            for run in \
              "i586 qemu-i386 -cpu pentium ${cliStatics.i586}" \
              "armv6 qemu-arm -cpu arm1176 ${cliStatics.armv6}" \
              "aarch64 qemu-aarch64 ${cliStatics.aarch64}" \
              "x86_64 qemu-x86_64 ${cliStatics.x86_64}"; do
              read -r arch run <<<"$run"
              echo "=== $arch"
              read -ra run <<<"$run/bin/multiboot"
              [ "$("''${run[@]}" --version)" = "$(multiboot --version)" ]
              drive "''${run[@]}" > "$arch.txt"
              cmp native.img plain.img
            done
            mkdir -p $out && cp ./*.txt $out/
          '';
    }
  );

  # The same boot tests without KVM (software CPU emulation), for machines
  # without /dev/kvm: nix build .#tcg.vm-payload (ci/local.sh vm --tcg).
  legacyPackages = lib.optionalAttrs (isLinux && isx86_64) { tcg = mkVmTests true; };

  # Boot a multiboot drive by hand: nix run .#qemu -- [OPTIONS] DISK.img
  # On macOS: x86 emulated (TCG), QEMU's own edk2 firmware, no Secure Boot.
  apps.qemu =
    let
      qemu = if isLinux then pkgs.qemu_kvm else pkgs.qemu;
      accel = if isLinux then "-enable-kvm -cpu host" else "-accel tcg -cpu max";
      firmware =
        if isLinux then
          {
            code = "${ovmf}/FV/OVMF_CODE.fd";
            vars = "${ovmf}/FV/OVMF_VARS.fd";
          }
        else
          {
            code = "${qemu}/share/qemu/edk2-x86_64-code.fd";
            vars = "${qemu}/share/qemu/edk2-i386-vars.fd";
          };
    in
    {
      type = "app";
      program = toString (
        pkgs.writeShellScript "multiboot-qemu" ''
          set -eu
          usage() {
            echo "usage: nix run .#qemu -- [--bios | --secure-boot] [--target DISK.img] DISK.img [QEMU ARGS...]"
            echo "  --bios         legacy BIOS (SeaBIOS) instead of UEFI (OVMF)"
            echo "  --secure-boot  Secure Boot enforced, Microsoft keys and the test key (MOK) enrolled;"
            echo "                 the drive needs the test-signed bundle (multiboot install --secure-boot"
            echo "                 --efi-dir \$(nix build --print-out-paths .#sb-test-bundle))"
            echo "  --target IMG   a second, internal (AHCI) disk, created empty (64 GiB, sparse) if missing:"
            echo "                 somewhere to install an OS"
            echo "The drive is an emulated USB stick; guest writes to it are kept."
            exit 2
          }
          fw=uefi target=""
          while [ $# -gt 0 ]; do
            case $1 in
              --bios) fw=bios ;;
              --secure-boot) fw=sb ;;
              --target) target=''${2:?--target needs a file}; shift ;;
              -h | --help) usage ;;
              *) break ;;
            esac
            shift
          done
          disk=''${1:-}
          [ -n "$disk" ] || usage
          shift
          args=(${accel} -m 4096 -smp 2 -machine q35)
          case $fw in
            uefi) code=${firmware.code} vars=${firmware.vars} ;;
            sb)
              ${
                if isLinux then
                  ''
                    code=${sb.ovmf}/FV/OVMF_CODE.fd vars=${sb.vars.mok}
                    args=(${accel} -m 4096 -smp 2 -machine q35,smm=on
                      -global driver=cfi.pflash01,property=secure,value=on)''
                else
                  ''echo "--secure-boot needs Linux (Secure Boot firmware build)" >&2; exit 2''
              } ;;
          esac
          if [ "$fw" != bios ]; then
            v=$(mktemp); trap 'rm -f "$v"' EXIT
            cp "$vars" "$v"; chmod +w "$v"
            args+=(-drive "if=pflash,format=raw,unit=0,readonly=on,file=$code"
              -drive "if=pflash,format=raw,unit=1,file=$v")
          fi
          args+=(-device qemu-xhci -drive "if=none,id=stick,format=raw,file=$disk"
            -device usb-storage,drive=stick,removable=on)
          if [ -n "$target" ]; then
            [ -e "$target" ] || ${pkgs.coreutils}/bin/truncate -s 64G "$target"
            args+=(-drive "if=none,id=target,format=raw,file=$target" -device ide-hd,bus=ide.0,drive=target)
          fi
          ${qemu}/bin/qemu-system-x86_64 "''${args[@]}" "$@"
        ''
      );
    };

  # On macOS: no KVM, OVMF build or exfatprogs (QEMU emulates, with its own
  # edk2 firmware under share/qemu).
  devShell = craneLib.devShell (
    {
      packages =
        with pkgs;
        [
          xorriso
          mtools
          dosfstools
          gptfdisk
          cargo-nextest
          cargo-deny
          nixfmt
        ]
        ++ (
          if isLinux then
            [
              qemu_kvm
              OVMF.fd
              exfatprogs
              diffoscope
            ]
          else
            [ qemu ]
        );
    }
    // lib.optionalAttrs isLinux { OVMF_DIR = "${ovmf}/FV"; }
  );
}
