#!/usr/bin/env bash
# Combined line coverage of the host crates: the unit tests, the oracles
# and the power-loss test (all three run by the Nix check
# coverage-combined, with an instrumented build), and the command line's
# end-to-end tests (ci/e2e/cli.sh with that build's CLI, on image files and
# on a loop device), as one report: ci/coverage.sh's, informational (no
# minimum, no allowed drop: the unit test coverage is the gate), then what
# each kind of test covers alone.
#
# A few functions are built differently in the binaries measured (e.g.
# with the fault-injection feature): llvm-cov keeps one build's counts for
# each ("N functions have mismatched data").
#
# Usage: ci/coverage-combined.sh [BASELINE]
#   Writes coverage-combined/ (summary.json, lcov.info with paths relative
#   to the repository, report.txt) and, with BASELINE (a file holding the
#   previous total), the new total to BASELINE.out.
# Environment: NO_DEVICE=1 skips the loop device (which needs sudo).
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
baseline=${1:-}
out=$root/coverage-combined
title="Combined coverage (unit tests, oracles, power loss, end-to-end)"

cov=$(nix build --no-link --print-out-paths .#checks.x86_64-linux.coverage-combined)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# End-to-end tests, with the test data of the e2e workflow.
td=$tmp/testdata
mkdir -p "$td" "$tmp/prof"
build() { nix build --no-link --print-out-paths ".#$1"; }
cp "$(build test-iso-payload)" "$td/test.iso"
cp "$(build test-disk-payload)" "$td/test.img"
cp "$(build payload)/BOOTX64.EFI" "$td/tool.efi"
cp -r "$(build sb-test-bundle)" "$td/secure-boot"
chmod -R u+w "$td"
LLVM_PROFILE_FILE="$tmp/prof/e2e-file-%m.profraw" \
  ci/run.sh coverage-e2e-file ci/e2e/cli.sh "$cov/bin/multiboot" "$td" file
if [ "${NO_DEVICE:-}" != 1 ]; then
  LLVM_PROFILE_FILE="$tmp/prof/e2e-device-%m.profraw" \
    ci/run.sh coverage-e2e-device ci/e2e/cli.sh "$cov/bin/multiboot" "$td" device
fi

profdata=$cov/tools/llvm-profdata
llvm_cov=$cov/tools/llvm-cov
"$profdata" merge -sparse "$tmp"/prof/*.profraw -o "$tmp/e2e.profdata"
for kind in unit oracles power-loss; do cp "$cov/profiles/$kind.profdata" "$tmp/"; done
"$profdata" merge -sparse "$tmp"/{unit,oracles,power-loss,e2e}.profdata -o "$tmp/all.profdata"

# Every instrumented binary: the first one is llvm-cov's positional
# argument, the others -object.
objects=()
for f in "$cov"/objects/*; do
  if [ ${#objects[@]} = 0 ]; then objects=("$f"); else objects+=(-object "$f"); fi
done
args=(-ignore-filename-regex '/src/tests\.rs$|^/nix/store/|^/rustc/')
llvm() { # COMMAND PROFDATA [OPTION...]
  local cmd=$1 prof=$2
  shift 2
  "$llvm_cov" "$cmd" -instr-profile "$prof" "$@" "${args[@]}" "${objects[@]}"
}
total() { llvm export "$1" -format=text -summary-only | jq -r '.data[0].totals.lines | "\(.percent)\t\(.covered)\t\(.count)"'; }

rm -rf "$out"
mkdir -p "$out"
llvm export "$tmp/all.profdata" -format=text -summary-only > "$out/summary.json"
# Paths relative to the repository in the LCOV file (the build's sources
# were under a sandbox directory).
build_root=$(jq -r '[.data[0].files[].filename | select(test("/crates/")) | sub("/crates/.*$"; "")] | first // ""' "$out/summary.json")
llvm export "$tmp/all.profdata" -format=lcov | sed "s|^SF:$build_root/|SF:|" > "$out/lcov.info"
llvm report "$tmp/all.profdata" > "$out/report.txt"

TITLE=$title MIN=0 MAX_DROP=100 ci/coverage.sh "$out" "$baseline"

# What each kind of test covers on its own.
by_kind=$(
  for kind in unit oracles power-loss e2e; do
    printf '%s\t%s\n' "$kind" "$(total "$tmp/$kind.profdata")"
  done
)
names() { sed -e 's/^unit\t/unit tests\t/' -e 's/^e2e\t/end-to-end (CLI)\t/' -e 's/^power-loss\t/power loss\t/'; }
echo "--- each kind of test alone:"
printf '%s\n' "$by_kind" | names | awk -F'\t' '{ printf "%-24s %8d %8d %7.2f%%\n", $1, $4, $3, $2 }'
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo
    echo "Each kind of test alone:"
    echo
    echo "| Tests | Lines | Covered | Coverage |"
    echo "|---|---:|---:|---:|"
    printf '%s\n' "$by_kind" | names | awk -F'\t' '{ printf "| %s | %d | %d | %.2f%% |\n", $1, $4, $3, $2 }'
  } >> "$GITHUB_STEP_SUMMARY"
fi
