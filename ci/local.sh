#!/usr/bin/env bash
# Runs this repository's tests on your own machine: the same builds, boot
# tests and real-image runs as CI (.github/workflows/), with results kept in
# one directory. See docs/TESTING.md.
#
# Usage: ci/local.sh COMMAND [ARGS]    (ci/local.sh help for the list)
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
dir=${MB_TEST_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/multiboot-tests}
sys=x86_64-linux
jobs_file=$repo/ci/real-image/jobs.txt

if [ -t 1 ]; then
  bold=$'\e[1m' red=$'\e[31m' green=$'\e[32m' yellow=$'\e[33m' off=$'\e[0m'
else
  bold="" red="" green="" yellow="" off=""
fi
say() { printf '%s\n' "${bold}== $*${off}"; }
ok() { printf '  %sok%s    %s\n' "$green" "$off" "$*"; }
warn() { printf '  %swarn%s  %s\n' "$yellow" "$off" "$*"; }
bad() { printf '  %sFAIL%s  %s\n' "$red" "$off" "$*"; }
die() { printf '%s\n' "${red}error:${off} $*" >&2; exit 2; }

usage() {
  cat <<EOF
Usage: ci/local.sh COMMAND [ARGS]

  doctor             check this machine (KVM, Nix, disk space, sudo)
  list               list the boot tests and real-image jobs
  check              build everything, lint, unit tests, oracles (CI's build job)
  coverage           combined line coverage: unit tests, oracles, power loss and the
                     CLI's end-to-end tests (on a loop device too: sudo; --no-device skips it)
  vm [TEST...]       QEMU/KVM boot tests (default: all); --again reruns passed ones;
                     --tcg emulates the CPU in software (no /dev/kvm needed, 10-50x slower)
  image NAME [EXP]   boot one real image (EXP: bios, secure-boot, ...); options:
                       --file FILE      use this image (ISO, disk image, EFI application)
                                        instead of downloading
                       --kind K         linux | bsd | tool | windows (for --file outside the catalogue)
                       --view gtk|vnc   show the VM while it runs
                       --interactive    you drive the VM (no key presses, no time limit)
                       --limit SECONDS  stop after this long
                       --refresh        download the image again
  images [SET...]    run several real-image jobs one after the other; SET: all (default),
                     linux (every non-Windows job), windows, bios, secure-boot, uefi, or job names (win10-bios)
                     (iso, isos and --iso: former names, still accepted)
  ci                 check, then vm (everything CI runs on each push)
  results            summarize the latest results
  pack               archive the results (logs, screenshots) into one .tar.gz to share
  help               this text

Results go to $dir (MB_TEST_DIR overrides).
EOF
}

# --- helpers ---------------------------------------------------------------

vm_tests() {
  nix eval --json "$repo#checks.$sys" --apply builtins.attrNames 2>/dev/null |
    tr -d '[]"' | tr ',' '\n' | grep '^vm-'
}

# Real-image jobs of the CI matrix, one "NAME EXPERIMENT" per line (the
# plain UEFI job has experiment "uefi").
image_jobs() {
  awk '!/^#/ && NF { print $1, $2 }' "$jobs_file"
}

need_kvm() {
  [ -r /dev/kvm ] && [ -w /dev/kvm ] ||
    die "/dev/kvm is missing or not accessible to you (see ci/local.sh doctor)"
}

# Windows jobs read the target disk through a loop device at the end (hours
# later): ask for the password now and keep sudo's timestamp fresh.
sudo_keepalive() {
  [ "$(id -u)" != 0 ] || return 0
  [ -z "${keepalive:-}" ] || return 0
  echo "Windows runs need sudo at the end (losetup, to read the target disk):"
  sudo -v || die "sudo failed"
  (while kill -0 $$ 2>/dev/null; do sudo -n -v 2>/dev/null; sleep 60; done) &
  keepalive=$!
}

cleanup() { [ -z "${keepalive:-}" ] || kill "$keepalive" 2>/dev/null || true; }
trap cleanup EXIT

# --- commands --------------------------------------------------------------

cmd_doctor() {
  local fail=0 features avail mem
  say "machine"
  if [ "$(uname -s)" = Linux ] && [ "$(uname -m)" = x86_64 ]; then
    ok "x86_64 Linux"
  else
    bad "x86_64 Linux needed (this is $(uname -s) $(uname -m))"; fail=1
  fi
  if [ ! -e /dev/kvm ]; then
    bad "/dev/kvm missing: enable virtualization (VT-x/AMD-V) in the firmware setup, load kvm_intel or kvm_amd"; fail=1
  elif [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
    ok "/dev/kvm usable"
  else
    bad "/dev/kvm not accessible: sudo usermod -aG kvm $USER, then log in again"; fail=1
  fi
  mem=$(awk '/MemTotal/ { print int($2 / 1048576) }' /proc/meminfo)
  if [ "$mem" -ge 8 ]; then ok "${mem} GiB RAM"; else warn "${mem} GiB RAM: real-image VMs take 4 GiB"; fi
  ok "$(nproc) CPUs (real-image VMs use all of them)"

  say "Nix"
  if ! command -v nix >/dev/null; then
    bad "nix not found: https://nixos.org/download"; fail=1
  else
    ok "$(nix --version)"
    if nix eval --expr 1 >/dev/null 2>&1 && nix flake metadata "$repo" >/dev/null 2>&1; then
      ok "flakes enabled"
    else
      bad "flakes disabled: add 'experimental-features = nix-command flakes' to nix.conf"; fail=1
    fi
    features=$(nix config show system-features 2>/dev/null || nix show-config 2>/dev/null | sed -n 's/^system-features = //p')
    for f in kvm nixos-test; do
      if [[ " $features " == *" $f "* ]]; then
        ok "system feature $f"
      else
        bad "system feature $f missing (boot tests need it): add 'system-features = nixos-test benchmark big-parallel kvm' to /etc/nix/nix.conf, restart nix-daemon"
        fail=1
      fi
    done
  fi

  say "tools"
  for t in curl tar; do
    if command -v $t >/dev/null; then ok "$t"; else bad "$t not found"; fail=1; fi
  done
  if [ "$(id -u)" = 0 ]; then
    ok "root (Windows runs read the target disk directly)"
  elif command -v sudo >/dev/null; then
    ok "sudo (Windows runs ask for it once, at the start)"
  else
    warn "no sudo: Windows runs cannot check the target disk at the end"
  fi
  if [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]; then
    ok "display (--view gtk, --interactive)"
  else
    warn "no display: use --view vnc to watch a VM"
  fi

  say "space in $dir"
  mkdir -p "$dir"
  avail=$(df -Pk "$dir" | awk 'NR == 2 { print int($4 / 1048576) }')
  if [ "$avail" -ge 60 ]; then
    ok "${avail} GiB free"
  elif [ "$avail" -ge 25 ]; then
    warn "${avail} GiB free: enough for Linux ISOs; a Windows run needs ~40 GiB (ISO, stick, target)"
  else
    warn "${avail} GiB free: real-image runs need 10-40 GiB each (MB_TEST_DIR elsewhere?)"
  fi
  return $fail
}

cmd_list() {
  say "boot tests (ci/local.sh vm TEST...; nix/vm-tests.nix)"
  vm_tests | sed 's/^/  /'
  say "real-image jobs (ci/local.sh image NAME [EXPERIMENT]; ci/real-image/jobs.txt)"
  image_jobs | awk '{ printf "  %-20s %s\n", $1, $2 }'
  echo "  (the experiment gap-window, and any NAME with --file FILE --kind K, also work)"
}

cmd_check() {
  local attrs=() t
  for t in $(nix eval --json "$repo#checks.$sys" --apply builtins.attrNames | tr -d '[]"' | tr ',' ' '); do
    # The combined coverage reruns the slow tests: ci/local.sh coverage.
    [[ $t == vm-* || $t == coverage-combined ]] || attrs+=("$repo#checks.$sys.$t")
  done
  say "build, lint, unit tests, oracles"
  nix build -L --keep-going --no-link "$repo#cli" "$repo#efiAll" "$repo#test-iso-payload" \
    "$repo#test-iso-bios-payload" "${attrs[@]}"
  say "unit test coverage (CI fails below 80%)"
  cov=$(nix build --no-link --print-out-paths "$repo#checks.$sys.coverage")
  if command -v jq >/dev/null; then
    MAX_DROP=100 "$repo/ci/coverage.sh" "$cov"
  else
    cat "$cov/report.txt"
  fi
  say "reproducibility (rebuild and compare)"
  nix build -L --no-link --rebuild "$repo#efiAll" "$repo#cli"
  say "check passed"
}

cmd_coverage() {
  case ${1:-} in
    --no-device) export NO_DEVICE=1 ;;
    "") ;;
    *) die "coverage: unknown option $1" ;;
  esac
  say "combined coverage (report in $repo/coverage-combined/)"
  "$repo/ci/coverage-combined.sh"
}

cmd_vm() {
  local again="" tests=() t link logf rc pass=0 failed=() set="checks.$sys" tag=""
  while [ $# -gt 0 ]; do
    case $1 in
      --again) again=1 ;;
      --tcg) set="legacyPackages.$sys.tcg" tag="-tcg" ;;
      -*) die "vm: unknown option $1" ;;
      *) tests+=("${1#checks."$sys".}") ;;
    esac
    shift
  done
  [ -n "$tag" ] || need_kvm
  [ ${#tests[@]} -gt 0 ] || mapfile -t tests < <(vm_tests)
  mkdir -p "$dir/vm" "$dir/logs"
  for t in "${tests[@]}"; do
    [[ $t == vm-* ]] || t=vm-$t
    link=$dir/vm/$t$tag logf=$dir/logs/$t$tag.log
    if [ -n "$again" ] && [ -L "$link" ]; then
      # Nix keeps a passed test's result; delete it to boot again.
      local p
      p=$(readlink -f "$link")
      rm "$link"
      nix store delete "$p" >/dev/null 2>&1 ||
        warn "$t: could not delete $p (another GC root, e.g. ./result?): its cached result stays"
    fi
    say "$t"
    set +e
    nix build -L --out-link "$link" "$repo#$set.$t" 2>&1 | tee "$logf"
    rc=${PIPESTATUS[0]}
    set -e
    if [ "$rc" = 0 ]; then
      pass=$((pass + 1))
      ok "$t (serial console: $link/serial.log)"
    else
      failed+=("$t")
      bad "$t (log: $logf)"
    fi
  done
  say "boot tests: $pass passed, ${#failed[@]} failed${failed:+: ${failed[*]}}"
  [ ${#failed[@]} = 0 ]
}

run_image() { # NAME EXPERIMENT [run.sh environment...]
  local name=$1 exp=$2 job logf rc
  shift 2
  [ "$exp" != uefi ] || exp=""
  job=$name${exp:+-$exp}
  mkdir -p "$dir/real-image" "$dir/logs"
  logf=$dir/logs/real-$job.log
  say "real image $job (log: $logf)"
  set +e
  # Downloads: images/ (isos/ before the rename: moved once).
  [ ! -d "$dir/isos" ] || [ -e "$dir/images" ] || mv "$dir/isos" "$dir/images"
  env WORK="$dir/real-image" IMAGE_CACHE="$dir/images" "$@" \
    "$repo/ci/real-image/run.sh" "$name" ${exp:+"$exp"} 2>&1 | tee "$logf"
  rc=${PIPESTATUS[0]}
  set -e
  echo "  results: $dir/real-image/$job/out (summary.txt, screenshots in shots/)"
  return "$rc"
}

is_windows() { # NAME [KIND]
  [ "${2:-}" = windows ] || { [ -z "${2:-}" ] && [[ $1 == win* ]]; }
}

cmd_image() {
  local name="" exp="" envs=() kind="" refresh=""
  while [ $# -gt 0 ]; do
    case $1 in
      --file | --iso) envs+=("IMAGE_FILE=$(realpath "${2:?$1 needs a file}")"); shift ;;
      --kind) kind=${2:?--kind needs linux, bsd, tool or windows}; envs+=("KIND=$kind"); shift ;;
      --view) envs+=("VIEW=${2:?--view needs gtk or vnc}"); shift ;;
      --interactive) envs+=(INTERACTIVE=1) ;;
      --limit) envs+=("LIMIT=${2:?--limit needs seconds}"); shift ;;
      --refresh) refresh=1 ;;
      -*) die "image: unknown option $1" ;;
      *) if [ -z "$name" ]; then name=$1; elif [ -z "$exp" ]; then exp=$1; else die "image: too many arguments"; fi ;;
    esac
    shift
  done
  [ -n "$name" ] || die "image: which image? (ci/local.sh list)"
  need_kvm
  [ -z "$refresh" ] || rm -f "$dir/images/$name".{iso,img,efi} "$dir/images/$name".{iso,img,efi}.url
  ! is_windows "$name" "$kind" || sudo_keepalive
  run_image "$name" "${exp:-uefi}" "${envs[@]}"
}

cmd_images() {
  local sets=("$@") jobs=() name exp s want results=() rc
  [ ${#sets[@]} -gt 0 ] || sets=(all)
  while read -r name exp; do
    want=""
    for s in "${sets[@]}"; do
      case $s in
        all) want=1 ;;
        windows) [[ $name != win* ]] || want=1 ;;
        linux) [[ $name == win* ]] || want=1 ;;
        uefi | bios | secure-boot) [ "$exp" != "$s" ] || want=1 ;;
        "$name" | "$name-$exp") want=1 ;;
      esac
    done
    [ -z "$want" ] || jobs+=("$name $exp")
  done < <(image_jobs)
  [ ${#jobs[@]} -gt 0 ] || die "images: no job matches ${sets[*]} (ci/local.sh list)"
  need_kvm
  printf '%s\n' "${jobs[@]}" | grep -q '^win' && sudo_keepalive
  say "${#jobs[@]} real-image jobs: $(printf '%s, ' "${jobs[@]}" | sed 's/, $//')"
  for j in "${jobs[@]}"; do
    # shellcheck disable=SC2086 # "NAME EXPERIMENT"
    if run_image $j; then rc=PASS; else rc=FAIL; fi
    results+=("$rc  $j")
  done
  say "real images"
  printf '  %s\n' "${results[@]}"
  ! printf '%s\n' "${results[@]}" | grep -q '^FAIL'
}

cmd_results() {
  local d s
  say "boot tests ($dir/vm, logs in $dir/logs)"
  for d in "$dir"/vm/vm-*; do
    [ -e "$d" ] || continue
    printf '  %spass%s  %s\n' "$green" "$off" "$(basename "$d")"
  done
  for d in "$dir"/logs/vm-*.log; do
    [ -e "$d" ] || continue
    s=$(basename "$d" .log)
    [ -e "$dir/vm/$s" ] || printf '  %sFAIL%s  %s (%s)\n' "$red" "$off" "$s" "$d"
  done
  say "real images ($dir/real-image/*/out)"
  for d in "$dir"/real-image/*/out/summary.txt; do
    [ -e "$d" ] || continue
    printf '  %s  (%s)\n' "$(head -n 1 "$d" | sed 's/^=== SUMMARY: //')" "$(date -r "$d" '+%F %R')"
  done
}

cmd_pack() {
  local f
  f=$PWD/multiboot-test-results-$(date +%Y%m%d-%H%M).tar.gz
  [ -d "$dir" ] || die "no results in $dir yet"
  # Logs and screenshots only: not the ISOs, sticks or target disks.
  (
    cd "$dir"
    shopt -s nullglob
    paths=()
    for p in logs real-image/*/out vm/*; do [ ! -e "$p" ] || paths+=("$p"); done
    [ ${#paths[@]} -gt 0 ] || die "no results in $dir yet"
    tar --exclude='*.img' --exclude='*.iso' -czhf "$f" "${paths[@]}"
  )
  echo "$f ($(du -h "$f" | cut -f1))"
}

cmd=${1:-help}
[ $# = 0 ] || shift
case $cmd in
  doctor) cmd_doctor ;;
  list) cmd_list ;;
  check) cmd_check ;;
  coverage) cmd_coverage "$@" ;;
  vm) cmd_vm "$@" ;;
  image | iso) cmd_image "$@" ;;
  images | isos) cmd_images "$@" ;;
  ci) cmd_check && cmd_vm ;;
  results) cmd_results ;;
  pack) cmd_pack ;;
  help | -h | --help) usage ;;
  *) usage >&2; exit 2 ;;
esac
