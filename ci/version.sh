#!/usr/bin/env bash
# multiboot's version. Its single source is `version` under
# [workspace.package] in Cargo.toml: every crate inherits it, Nix reads it
# (nix/default.nix), the binaries embed it (CARGO_PKG_VERSION: --version,
# boot log, SBAT). This script keeps the files that copy it in step:
# Cargo.lock (workspace packages), fuzz/Cargo.lock (the same packages, from
# the fuzz crate's own workspace) and the AppStream metainfo (newest
# <release>).
#
# Usage:
#   ci/version.sh                 print the version
#   ci/version.sh set X.Y.Z[-PRE] set it everywhere (then commit, and tag vX.Y.Z)
#   ci/version.sh check [TAG]     fail unless every copy agrees (and TAG, a
#                                 SemVer tag such as v1.2.3, names it)
#   ci/version.sh bump major|minor|patch
#   ci/version.sh commit|cmt      commit the version files
#   ci/version.sh tag             create annotated tag vX.Y.Z
# Commands chain, run in order, stopping at the first failure:
#   ci/version.sh bump patch cmt tag
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
version_files=(
  Cargo.toml
  Cargo.lock
  fuzz/Cargo.lock
  packaging/flatpak/io.github.gfauredev.multiboot.metainfo.xml
)
toml=$repo/${version_files[0]}
locks=("${version_files[@]:1:2}")
meta=$repo/${version_files[3]}
# SemVer 2.0.0 without build metadata (tags must be unique per version).
semver_re='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'

current() {
  awk '/^\[workspace\.package\]/ {p = 1; next} /^\[/ {p = 0}
    p && /^version *=/ {gsub(/[" ]/, "", $3); print $3; exit}' "$toml"
}

# Versions of the workspace packages in lock file $1 (no `source` line);
# mb-fuzz, never released, has its own.
lock_versions() {
  awk '/^\[\[package\]\]/ {if (v != "" && !s) print v; v = ""; s = 0; p = 1}
    /^name = "mb-fuzz"$/ {s = 1}
    p && /^version = / {v = $3; gsub(/"/, "", v)} /^source = / {s = 1}
    END {if (v != "" && !s) print v}' "$1" | sort -u
}

meta_version() {
  sed -n 's/.*<release version="\([^"]*\)".*/\1/p' "$meta" | head -n 1
}

set_version() {
  local new=$1 tmp f
  [[ $new =~ $semver_re ]] || {
    echo "not a SemVer version: $new" >&2
    exit 2
  }
  tmp=$(mktemp)
  awk -v new="$new" '/^\[workspace\.package\]/ {p = 1} /^\[/ && !/^\[workspace\.package\]/ {p = 0}
    p && /^version *=/ {print "version = \"" new "\""; next} {print}' "$toml" >"$tmp"
  cat "$tmp" >"$toml"
  # Each [[package]] block is buffered until we know whether it has a source.
  for f in "${locks[@]}"; do
    awk -v new="$new" '
      function flush() { if (n) { for (i = 1; i <= n; i++) { l = b[i]
            if (!s && l ~ /^version = /) l = "version = \"" new "\""; print l } } n = 0; s = 0 }
      /^\[\[package\]\]/ {flush(); blk = 1}
      /^\[/ && !/^\[\[package\]\]/ {flush(); blk = 0}
      blk {b[++n] = $0; if ($0 ~ /^source = / || $0 == "name = \"mb-fuzz\"") s = 1; next}
      {print}
      END {flush()}' "$repo/$f" >"$tmp"
    cat "$tmp" >"$repo/$f"
  done
  if [ "$(meta_version)" != "$new" ]; then
    awk -v new="$new" -v date="$(date -u +%F)" '
      /<releases>/ {print; print "    <release version=\"" new "\" date=\"" date "\"/>"; done = 1; next}
      /<\/component>/ && !done {print "  <releases>"; print "    <release version=\"" new "\" date=\"" date "\"/>"; print "  </releases>"}
      {print}' "$meta" >"$tmp"
    cat "$tmp" >"$meta"
  fi
  rm -f "$tmp"
  echo "version $new: Cargo.toml, ${locks[*]}, $(basename "$meta")"
}

check() {
  local v ok=1 l f
  v=$(current)
  [[ $v =~ $semver_re ]] || {
    echo "Cargo.toml: version $v is not SemVer" >&2
    ok=0
  }
  for f in "${locks[@]}"; do
    l=$(lock_versions "$repo/$f")
    [ "$l" = "$v" ] || {
      echo "$f: workspace version(s) $(echo "$l" | tr '\n' ' ')!= $v (run ci/version.sh set $v)" >&2
      ok=0
    }
  done
  [ "$(meta_version)" = "$v" ] || {
    echo "$(basename "$meta"): newest release $(meta_version) != $v (run ci/version.sh set $v)" >&2
    ok=0
  }
  if [ -n "${1:-}" ] && [ "$1" != "v$v" ]; then
    echo "tag $1 does not name version $v (Cargo.toml): set it with ci/version.sh set, commit, then tag v$v" >&2
    ok=0
  fi
  [ $ok = 1 ] && echo "version $v${1:+ (tag $1)}: consistent"
  [ $ok = 1 ]
}

bump() {
  local v core major minor patch
  v=$(current)
  core=${v%%-*}
  IFS=. read -r major minor patch <<<"$core"
  case $1 in
  major) echo "$((major + 1)).0.0" ;;
  minor) echo "$major.$((minor + 1)).0" ;;
  # A pre-release of X.Y.Z is followed by X.Y.Z itself.
  patch) if [ "$v" != "$core" ]; then echo "$core"; else echo "$major.$minor.$((patch + 1))"; fi ;;
  *)
    echo "bump major|minor|patch" >&2
    exit 2
    ;;
  esac
}

commit_version() {
  local v
  v=$(current)
  check
  if git -C "$repo" diff --quiet HEAD -- "${version_files[@]}"; then
    echo "nothing to commit: version files already match HEAD ($v)" >&2
    exit 1
  fi
  git -C "$repo" commit --only -m "chore(release): v$v" -- "${version_files[@]}"
}

tag_version() {
  local v tag
  v=$(current)
  check
  if ! git -C "$repo" diff --quiet HEAD -- "${version_files[@]}"; then
    echo "uncommitted changes in version files; run ci/version.sh commit first" >&2
    exit 1
  fi
  tag="v$v"
  git -C "$repo" tag -a "$tag" -m "$tag"
  echo "tagged $tag at $(git -C "$repo" rev-parse --short HEAD)"
}

usage() {
  [ $# = 0 ] || echo "$*" >&2
  sed -n '/^# Usage:/,/^[^#]/{/^#/p}' "$0" >&2
  exit 2
}

[ -n "${1:-}" ] || {
  current
  exit
}

# Parse the whole chain first: a mistake late in it must not leave the
# earlier commands done. Each step is a command and its argument.
steps=()
while [ $# -gt 0 ]; do
  cmd=$1 arg=
  shift
  case $cmd in
  set)
    [[ ${1:-} =~ $semver_re ]] || usage "set: not a SemVer version: ${1:-(none)}"
    arg=$1
    shift
    ;;
  bump)
    case ${1:-} in
    major | minor | patch) arg=$1 ;;
    *) usage "bump: not major, minor or patch: ${1:-(none)}" ;;
    esac
    shift
    ;;
  check)
    # TAG is optional: a command name here is the next step.
    case ${1-set} in
    set | check | bump | commit | cmt | tag) ;;
    *)
      arg=$1
      shift
      ;;
    esac
    ;;
  commit | cmt | tag) ;;
  *) usage "unknown command: $cmd" ;;
  esac
  steps+=("$cmd" "$arg")
done

for ((i = 0; i < ${#steps[@]}; i += 2)); do
  arg=${steps[i + 1]}
  case ${steps[i]} in
  set) set_version "$arg" ;;
  check) check "$arg" ;;
  bump) set_version "$(bump "$arg")" ;;
  commit | cmt) commit_version ;;
  tag) tag_version ;;
  esac
done
