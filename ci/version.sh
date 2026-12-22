#!/usr/bin/env bash
# multiboot's version. Its single source is `version` under
# [workspace.package] in Cargo.toml: every crate inherits it, Nix reads it
# (nix/default.nix), the binaries embed it (CARGO_PKG_VERSION: --version,
# boot log, SBAT). This script keeps the two files that copy it in step:
# Cargo.lock (workspace packages) and the AppStream metainfo (newest
# <release>).
#
# Usage:
#   ci/version.sh                 print the version
#   ci/version.sh set X.Y.Z[-PRE] set it everywhere (then commit, and tag vX.Y.Z)
#   ci/version.sh check [TAG]     fail unless every copy agrees (and TAG, a
#                                 SemVer tag such as v1.2.3, names it)
#   ci/version.sh bump major|minor|patch
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
toml=$repo/Cargo.toml
lock=$repo/Cargo.lock
meta=$repo/packaging/flatpak/io.github.gfauredev.multiboot.metainfo.xml
# SemVer 2.0.0 without build metadata (tags must be unique per version).
semver_re='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'

current() {
  awk '/^\[workspace\.package\]/ {p = 1; next} /^\[/ {p = 0}
    p && /^version *=/ {gsub(/[" ]/, "", $3); print $3; exit}' "$toml"
}

# Versions of the workspace packages in Cargo.lock (no `source` line).
lock_versions() {
  awk '/^\[\[package\]\]/ {if (v != "" && !s) print v; v = ""; s = 0; p = 1}
    p && /^version = / {v = $3; gsub(/"/, "", v)} /^source = / {s = 1}
    END {if (v != "" && !s) print v}' "$lock" | sort -u
}

meta_version() {
  sed -n 's/.*<release version="\([^"]*\)".*/\1/p' "$meta" | head -n 1
}

set_version() {
  local new=$1 tmp
  [[ $new =~ $semver_re ]] || {
    echo "not a SemVer version: $new" >&2
    exit 2
  }
  tmp=$(mktemp)
  awk -v new="$new" '/^\[workspace\.package\]/ {p = 1} /^\[/ && !/^\[workspace\.package\]/ {p = 0}
    p && /^version *=/ {print "version = \"" new "\""; next} {print}' "$toml" >"$tmp"
  cat "$tmp" >"$toml"
  # Each [[package]] block is buffered until we know whether it has a source.
  awk -v new="$new" '
    function flush() { if (n) { for (i = 1; i <= n; i++) { l = b[i]
          if (!s && l ~ /^version = /) l = "version = \"" new "\""; print l } } n = 0; s = 0 }
    /^\[\[package\]\]/ {flush(); blk = 1}
    /^\[/ && !/^\[\[package\]\]/ {flush(); blk = 0}
    blk {b[++n] = $0; if ($0 ~ /^source = /) s = 1; next}
    {print}
    END {flush()}' "$lock" >"$tmp"
  cat "$tmp" >"$lock"
  if [ "$(meta_version)" != "$new" ]; then
    awk -v new="$new" -v date="$(date -u +%F)" '
      /<releases>/ {print; print "    <release version=\"" new "\" date=\"" date "\"/>"; done = 1; next}
      /<\/component>/ && !done {print "  <releases>"; print "    <release version=\"" new "\" date=\"" date "\"/>"; print "  </releases>"}
      {print}' "$meta" >"$tmp"
    cat "$tmp" >"$meta"
  fi
  rm -f "$tmp"
  echo "version $new: Cargo.toml, Cargo.lock, $(basename "$meta")"
}

check() {
  local v ok=1 l
  v=$(current)
  [[ $v =~ $semver_re ]] || {
    echo "Cargo.toml: version $v is not SemVer" >&2
    ok=0
  }
  l=$(lock_versions)
  [ "$l" = "$v" ] || {
    echo "Cargo.lock: workspace version(s) $(echo "$l" | tr '\n' ' ')!= $v (run ci/version.sh set $v)" >&2
    ok=0
  }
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

case ${1:-} in
"") current ;;
set) set_version "${2:?usage: ci/version.sh set X.Y.Z}" ;;
check) check "${2:-}" ;;
bump) set_version "$(bump "${2:-}")" ;;
*)
  sed -n '9,15p' "$0" >&2
  exit 2
  ;;
esac
