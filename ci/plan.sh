#!/usr/bin/env bash
# Decides which test units of a CI run to run: a unit runs only if no run
# passed with the same inputs, and a heavy unit (more than ~10 minutes)
# only when HEAVY=1 (default: on pull requests, the default branch and
# tags; draft pull requests pass HEAVY=0).
#
# Usage: ci/plan.sh UNIT...
#   Prints {"UNIT": {"run": true|false, "key": "pass-UNIT-HASH", "why": ...}}
#   and, in GitHub Actions, writes the outputs run ({"UNIT": bool}), keys
#   ({"UNIT": key}) and units (the units to run, a JSON array), and a table
#   to the job summary.
#
# A unit's key hashes its inputs (see inputs() below): the Nix store paths
# of what it builds or runs (which change with any source they depend on),
# the Git trees of the files it reads, and some values. The version is not
# one of them (it is blanked first: ci/version.sh blank), so that a version
# bump alone, which touches every build, does not run everything again; it
# is for the units it matters to (VERSIONED below), all quick. Once the unit
# passes, the job records it twice (.github/actions/passed): an empty cache
# entry and an artifact, both named after the key. A later run (of any
# branch, pull request or tag; never trusted from a fork) finding either
# skips the unit:
# - the cache entries, all listed in one request, are the fast path within
#   the same PR or on branches/tags, but GitHub evicts them after 7 days
#   unused (and PR caches are scoped per PR to prevent fork poisoning);
# - the artifacts last 90 days (the repository's retention) and carry
#   head_repository_id == repository_id, so same-repo PRs safely reuse
#   passes from earlier PRs. Candidate keys not in the cache are looked up
#   in parallel.
#
# Environment:
#   FORCE     "all", or units (separated by spaces or commas) to run anyway,
#             heavy ones included (workflow_dispatch);
#   HEAVY     1 to allow heavy units (default: pull requests, default branch
#             and tags), 0 to refuse them (draft pull requests);
#   GH_TOKEN, GITHUB_REPOSITORY, GITHUB_REF: to find passed runs (without
#             a token, every unit runs: nothing is known to have passed);
#   DEFAULT_BRANCH (default: asked to GitHub);
#   RECORDS   1 or 0: look up the artifacts (default: 1 when GH_TOKEN set);
#   SECONDS_PER_TARGET (fuzz-*), PR_DIFF_FILE (mutants-diff: the change's
#             diff).
set -euo pipefail
cd "$(dirname "$0")/.."

# Bump to make every unit run once more (e.g. after a change of what a key
# covers).
SALT=1

[ $# -gt 0 ] || { echo "usage: ci/plan.sh UNIT..." >&2; exit 2; }

linux=x86_64-linux
# The files every host build reads.
rust=(git:crates git:Cargo.toml git:Cargo.lock git:rust-toolchain.toml git:.cargo)
# The command line's test data (built by Nix).
testdata=("nix:packages.$linux.test-iso-payload" "nix:packages.$linux.test-disk-payload"
  "nix:packages.$linux.payload" "nix:packages.$linux.sb-test-bundle")

# inputs UNIT: sets HEAVY_UNIT (0|1), VERSIONED (0|1: runs again for a new
# version) and IN (the unit's inputs).
inputs() {
  HEAVY_UNIT=0
  VERSIONED=0
  case $1 in
  # What is built, checked or shown with the version, packages included
  # (e2e-linux also upgrades from the previous release), then one boot per
  # loader that embeds it: UEFI, BIOS (whose size is limited), and signed
  # (SBAT, which shim reads).
  format | lint | build | reproducibility | unit-tests | cli-arches | e2e-* | flatpak | \
    vm-payload | vm-bios-payload | vm-sb-payload) VERSIONED=1 ;;
  esac
  IN=(git:ci/run.sh)
  case $1 in
  format) IN+=("nix:checks.$linux.fmt" "nix:checks.$linux.nixfmt") ;;
  lint)
    IN+=("nix:checks.$linux.clippy" "nix:checks.$linux.clippy-uefi"
      "nix:checks.$linux.clippy-uefi-arm"
      "nix:checks.$linux.clippy-bios" "nix:checks.$linux.lint-scripts" "nix:checks.$linux.deny") ;;
  build)
    IN+=("nix:packages.$linux.cli" "nix:packages.$linux.efiAll"
      "nix:packages.$linux.test-iso-payload" "nix:packages.$linux.test-iso-bios-payload") ;;
  reproducibility) IN+=("nix:packages.$linux.efiAll" "nix:packages.$linux.cli") ;;
  unit-tests) IN+=("nix:checks.$linux.tests") ;;
  coverage) IN+=("nix:checks.$linux.coverage" git:ci/coverage.sh) ;;
  coverage-combined)
    # Runs the power-loss test too (~15 minutes in all).
    HEAVY_UNIT=1
    IN+=("nix:checks.$linux.coverage-combined" git:ci/coverage-combined.sh git:ci/coverage.sh
      git:ci/e2e/cli.sh "${testdata[@]}") ;;
  oracles) IN+=("nix:checks.$linux.oracles") ;;
  cli-arches) IN+=("nix:checks.$linux.static-cli" "nix:checks.$linux.windows-cli") ;;
  power-loss) HEAVY_UNIT=1 IN+=("nix:checks.$linux.power-loss") ;;
  vm-*)
    # The longest boot test (~25 minutes).
    [ "$1" = vm-bios-nixos-window ] && HEAVY_UNIT=1
    IN+=("nix:checks.$linux.$1" git:ci/report-vm.sh) ;;
  e2e-linux)
    IN+=(git:ci/e2e git:.github/workflows/e2e.yml "nix:packages.$linux.cli-static"
      "nix:packages.$linux.ovmf" "${testdata[@]}" release:latest) ;;
  e2e-linux-arm)
    IN+=(git:ci/e2e git:.github/workflows/e2e.yml "nix:packages.$linux.cli-static-aarch64"
      "${testdata[@]}") ;;
  e2e-macos)
    IN+=(git:ci/e2e git:.github/workflows/e2e.yml "${rust[@]}"
      "nix:packages.$linux.efiAll" "${testdata[@]}") ;;
  e2e-windows)
    IN+=(git:ci/e2e git:.github/workflows/e2e.yml "${rust[@]}"
      "nix:packages.$linux.cli-windows" "nix:packages.$linux.cli-windows-x86" "${testdata[@]}") ;;
  e2e-windows-arm)
    IN+=(git:ci/e2e git:.github/workflows/e2e.yml "nix:packages.$linux.cli-windows-arm64"
      "${testdata[@]}") ;;
  macos-nix)
    # Built from source on macOS (no binary cache for it outside releases).
    HEAVY_UNIT=1
    IN+=(git:ci/e2e git:.github/workflows/e2e.yml "${testdata[@]}"
      nix:packages.aarch64-darwin.default nix:packages.aarch64-darwin.efiAll
      nix:devShells.aarch64-darwin.default) ;;
  flatpak)
    IN+=(git:packaging/flatpak git:.github/workflows/e2e.yml
      "nix:packages.$linux.cli-static" "nix:packages.$linux.sb-test-bundle") ;;
  fuzz-*)
    local s=${SECONDS_PER_TARGET:-60}
    # Nightly runs last 10 minutes per target.
    [ "$s" -gt 300 ] && HEAVY_UNIT=1
    IN+=(git:fuzz "${rust[@]}" git:.github/workflows/fuzz.yml "value:seconds=$s") ;;
  mutants-diff)
    IN+=("${rust[@]}" git:.github/workflows/mutants.yml
      "value:diff=$(sha256sum < "${PR_DIFF_FILE:-/dev/null}" | cut -c1-16)") ;;
  mutants-shard-*) HEAVY_UNIT=1 IN+=("${rust[@]}" git:.github/workflows/mutants.yml) ;;
  real-*)
    # Real images: from minutes to hours; the image's current download URL
    # (which names its version) is an input.
    HEAVY_UNIT=1
    local id=${1#real-} name="" exp=""
    read -r name exp < <(awk -v id="$id" '!/^#/ && NF { e = ($2 == "uefi" ? "" : "-" $2); if ($1 e == id) { print $1, $2; exit } }' ci/real-image/jobs.txt)
    [ -n "$name" ] || { echo "unknown real-image job: $id" >&2; exit 2; }
    IN+=(git:ci/real-image/run.sh git:.github/workflows/real-images.yml "image:$name"
      "nix:packages.$linux.real-image-tools" "nix:packages.$linux.cli")
    case $name in
    win*) IN+=(git:ci/real-image/autounattend.xml git:ci/real-image/mb-diag.cmd git:ci/real-image/mb-logcopy.cmd) ;;
    esac
    case $exp in
    uefi) IN+=("nix:packages.$linux.ovmf") ;;
    secure-boot) IN+=("nix:packages.$linux.ovmf-sb" "nix:packages.$linux.ovmf-sb-vars-mok" "nix:packages.$linux.sb-test-bundle") ;;
    esac ;;
  *) echo "unknown unit: $1" >&2; exit 2 ;;
  esac
}

tmp=$(mktemp -d)
cleanup() {
  [ ! -e "$tmp/blank" ] || git worktree remove --force "$tmp/blank" || true
  rm -rf "$tmp"
}
trap cleanup EXIT

# HEAD with its version blanked: a checkout of its own, and its Git tree.
blank_tree=""
make_blank() {
  git worktree add -q --detach "$tmp/blank" HEAD
  "$tmp/blank/ci/version.sh" blank
  git -C "$tmp/blank" add -u
  blank_tree=$(git -C "$tmp/blank" write-tree)
}
for unit in "$@"; do
  inputs "$unit"
  if [ "$VERSIONED" = 0 ]; then
    make_blank
    break
  fi
done

# The functions below read HEAD if VERSIONED=1, else the blanked tree.
# Store paths, one evaluation per attribute set (e.g. checks.x86_64-linux).
nix_path() { # SET.ATTR
  local set=${1%.*} attr=${1##*.} f dir=.
  [ "$VERSIONED" = 1 ] || dir=$tmp/blank
  f="$tmp/nix-$VERSIONED-${set//\//_}.json"
  if [ ! -e "$f" ]; then
    # From the directory: Nix then reads the files Git tracks there.
    (cd "$dir" && nix eval --json ".#$set" --apply 'builtins.mapAttrs (_: d: d.outPath)') > "$f" 2> "$tmp/nix.err" ||
      { cat "$tmp/nix.err" >&2; echo "nix eval .#$set failed" >&2; exit 1; }
  fi
  jq -er --arg a "$attr" '.[$a]' "$f" || { echo "no $set.$attr" >&2; exit 1; }
}

value() { # INPUT -> its current value
  local tree=HEAD
  [ "$VERSIONED" = 1 ] || tree=$blank_tree
  case $1 in
  nix:*) nix_path "${1#nix:}" ;;
  git:*) git rev-parse "$tree:${1#git:}" 2>/dev/null || echo none ;;
  value:*) echo "${1#value:}" ;;
  release:latest)
    if [ -n "${GH_TOKEN:-}" ] && [ -n "${GITHUB_REPOSITORY:-}" ]; then
      # A 404 (no release) prints its JSON body on stdout.
      local tag
      tag=$(gh api "repos/$GITHUB_REPOSITORY/releases/latest" --jq .tag_name 2>/dev/null) || tag=none
      echo "$tag"
    else
      echo none
    fi ;;
  image:*) cat "$tmp/image-${1#image:}" ;;
  esac
}

# Units passed earlier: the keys of the "pass-" cache entries visible here.
default_branch=${DEFAULT_BRANCH:-}
passed=$tmp/passed
: > "$passed"
if [ -n "${GH_TOKEN:-}" ] && [ -n "${GITHUB_REPOSITORY:-}" ]; then
  [ -n "$default_branch" ] || default_branch=$(gh api "repos/$GITHUB_REPOSITORY" --jq .default_branch)
  page=1
  while :; do
    if ! gh api "repos/$GITHUB_REPOSITORY/actions/caches?key=pass-&per_page=100&page=$page" > "$tmp/page.json"; then
      echo "::warning title=plan::cannot list the cache entries (actions: read permission?): running every unit" >&2
      : > "$passed"
      break
    fi
    jq -r --arg ref "${GITHUB_REF:-}" '.actions_caches[]
      | select(.ref == $ref or (.ref | startswith("refs/heads/")) or (.ref | startswith("refs/tags/")))
      | .key' "$tmp/page.json" >> "$passed"
    [ "$(jq '.actions_caches | length' "$tmp/page.json")" -eq 100 ] || break
    page=$((page + 1))
  done
fi
heavy=${HEAVY:-}
if [ -z "$heavy" ]; then
  heavy=0
  case ${GITHUB_REF:-} in
  refs/pull/* | refs/tags/*) heavy=1 ;;
  "refs/heads/$default_branch") [ -n "$default_branch" ] && heavy=1 ;;
  esac
fi
force=" ${FORCE:-} "
force=${force//,/ }
records=${RECORDS:-1}
[ -n "${GH_TOKEN:-}" ] && [ -n "${GITHUB_REPOSITORY:-}" ] || records=0

# Real images' download URLs, resolved in parallel from the publishers'
# listings; unresolvable: a fresh value, so the unit runs (and reports the
# failure).
# shellcheck disable=SC2016 # expanded by sh
for unit in "$@"; do
  case $unit in real-*) inputs "$unit" && printf '%s\n' "${IN[@]}" ;; esac
done | sed -n 's/^image://p' | sort -u |
  xargs -r -P 8 -I{} sh -c 'timeout 60 ci/real-image/images.sh "$1" > "$2/image-$1" 2>/dev/null || echo "unresolved $(date +%s%N)" > "$2/image-$1"' sh {} "$tmp"

declare -A unit_key unit_heavy
: > "$tmp/need_record"
for unit in "$@"; do
  inputs "$unit"
  {
    echo "salt $SALT"
    echo "unit $unit"
    for i in "${IN[@]}"; do
      v=$(value "$i")
      echo "$i $v"
    done
  } > "$tmp/inputs"
  key="pass-$unit-$(sha256sum "$tmp/inputs" | cut -c1-20)"
  unit_key[$unit]=$key
  unit_heavy[$unit]=$HEAVY_UNIT
  if [[ "$force" != *" all "* && "$force" != *" $unit "* ]] &&
    ! grep -qxF "$key" "$passed" &&
    ! { [ "$HEAVY_UNIT" = 1 ] && [ "$heavy" != 1 ]; }; then
    echo "$key" >> "$tmp/need_record"
  fi
done

# Artifacts made by a run of this repository (not of a fork), looked up in
# parallel for units not already found in the cache.
if [ "$records" = 1 ] && [ -s "$tmp/need_record" ]; then
  mkdir -p "$tmp/rec"
  # shellcheck disable=SC2016 # expanded by sh
  sort -u "$tmp/need_record" | xargs -r -P 8 -I{} sh -c '
    at=$(gh api "repos/$1/actions/artifacts?name=$2&per_page=30" --jq "[.artifacts[]
      | select((.expired | not) and .workflow_run.head_repository_id == .workflow_run.repository_id)
      | .created_at] | first // empty" 2>/dev/null) || at=""
    [ -z "$at" ] || printf "%s\n" "$at" > "$3/$2"
  ' sh "$GITHUB_REPOSITORY" {} "$tmp/rec"
fi

result='{}'
for unit in "$@"; do
  key=${unit_key[$unit]}
  HEAVY_UNIT=${unit_heavy[$unit]}
  if [[ "$force" == *" all "* || "$force" == *" $unit "* ]]; then
    run=true why="requested"
  elif grep -qxF "$key" "$passed"; then
    run=false why="passed with these inputs"
  elif [ "$HEAVY_UNIT" = 1 ] && [ "$heavy" != 1 ]; then
    run=false why="heavy: skipped on draft PR"
  elif [ "$records" = 1 ] && [ -s "$tmp/rec/$key" ]; then
    at=$(cat "$tmp/rec/$key")
    run=false why="passed with these inputs (recorded ${at%%T*})"
  else
    # Changed inputs, or a run with these inputs that failed or was cancelled.
    run=true why="not passed with these inputs"
  fi
  result=$(jq -c --arg u "$unit" --arg k "$key" --arg w "$why" --argjson r "$run" \
    '.[$u] = {run: $r, key: $k, why: $w}' <<<"$result")
done

jq . <<<"$result"
if [ -n "${GITHUB_OUTPUT:-}" ]; then
  {
    echo "run=$(jq -c 'map_values(.run)' <<<"$result")"
    echo "keys=$(jq -c 'map_values(.key)' <<<"$result")"
    echo "units=$(jq -c '[to_entries[] | select(.value.run) | .key]' <<<"$result")"
  } >> "$GITHUB_OUTPUT"
fi
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "| Test | Runs | Why |"
    echo "| --- | --- | --- |"
    jq -r 'to_entries[] | "| \(.key) | \(if .value.run then "yes" else "no" end) | \(.value.why) |"' <<<"$result"
  } >> "$GITHUB_STEP_SUMMARY"
fi
