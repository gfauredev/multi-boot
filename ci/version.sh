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
#   ci/version.sh bump [major|minor|patch]
#                                 without a level: the last SemVer tag's
#                                 version, raised as the commits since ask
#                                 (Conventional Commits): major for a
#                                 breaking change in a commit of any type
#                                 (`!:`, or a BREAKING CHANGE: line), minor
#                                 for `feat:`, else patch
#   ci/version.sh commit|cmt      commit the version files
#   ci/version.sh tag             create annotated tag vX.Y.Z
#   ci/version.sh blank           set 0.0.0 and drop the metainfo's releases:
#                                 the same files whatever the version (for
#                                 ci/plan.sh, in a throwaway checkout)
#   ci/version.sh --self-test
# Commands chain, run in order, stopping at the first failure:
#   ci/version.sh bump cmt tag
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

# The highest SemVer tag among HEAD and its ancestors (a pre-release comes
# before its release).
last_tag() {
  local tags t
  tags=$(git -C "$repo" -c versionsort.suffix=- tag --merged HEAD --sort=-v:refname --list 'v*')
  while read -r t; do
    if [[ ${t#v} =~ $semver_re ]]; then
      echo "$t"
      return
    fi
  done <<<"$tags"
  echo "bump: no SemVer tag in HEAD's history (git fetch --tags?): say major, minor or patch" >&2
  return 1
}

# What the commits since tag $1 ask for: major, minor or patch.
level_since() {
  local subjects bodies
  subjects=$(git -C "$repo" log --format=%s "$1..HEAD") || return 1
  bodies=$(git -C "$repo" log --format=%b "$1..HEAD") || return 1
  [ -n "$subjects" ] || {
    echo "bump: no commit since $1" >&2
    return 1
  }
  # Whatever comes before the `!`: this repository's types are often areas
  # (`nix, ci!: ...`).
  if grep -qE '^[^:()]+(\([^()]+\))?!: ' <<<"$subjects" ||
    grep -qE '^BREAKING[ -]CHANGE: ' <<<"$bodies"; then
    echo major
  elif grep -qiE '^feat(\([^()]+\))?: ' <<<"$subjects"; then
    echo minor
  else
    echo patch
  fi
}

# The version after the last tag, by the commits since. Relative to the tag,
# not to Cargo.toml: a second run changes nothing.
auto_bump() {
  local tag level v core new major minor patch cmajor cminor cpatch
  # `set -e` does not reach into $(...).
  tag=$(last_tag) || return 1
  level=$(level_since "$tag") || return 1
  v=${tag#v}
  core=${v%%-*}
  IFS=. read -r major minor patch <<<"$core"
  case $level in
  major) new=$((major + 1)).0.0 ;;
  minor) new=$major.$((minor + 1)).0 ;;
  patch) new=$major.$minor.$((patch + 1)) ;;
  esac
  # A pre-release is followed by its release, if that is enough of a change.
  if [ "$v" != "$core" ]; then
    case $level:$minor.$patch in
    major:0.0 | minor:*.0 | patch:*) new=$core ;;
    esac
  fi
  # Never back from a higher version, set by hand and not tagged yet.
  v=$(current)
  IFS=. read -r major minor patch <<<"$new"
  IFS=. read -r cmajor cminor cpatch <<<"${v%%-*}"
  if ((cmajor > major || (cmajor == major && (cminor > minor || (cminor == minor && cpatch > patch))))); then
    echo "bump: $level since $tag gives $new: keeping $v, which is higher" >&2
    new=$v
  else
    echo "bump: $level since $tag" >&2
  fi
  echo "$new"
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

# Undoes all that set_version writes: two commits that differ only by a
# version bump are then the same.
blank_version() {
  local tmp
  set_version 0.0.0 >/dev/null
  tmp=$(mktemp)
  sed '/^ *<release version="[^"]*"[^>]*\/>$/d' "$meta" >"$tmp"
  cat "$tmp" >"$meta"
  rm -f "$tmp"
}

usage() {
  [ $# = 0 ] || echo "$*" >&2
  sed -n '/^# Usage:/,/^[^#]/{/^#/p}' "$0" >&2
  exit 2
}

# In a repository of its own, with a copy of this script.
self_test() {
  local tmp f got
  tmp=$(mktemp -d)
  # shellcheck disable=SC2064 # expanded now: $tmp is local
  trap "rm -rf '$tmp'" EXIT
  export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
  export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@localhost GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@localhost
  mkdir -p "$tmp/ci" "$tmp/fuzz" "$(dirname "$tmp/${version_files[3]}")"
  cp "$0" "$tmp/ci/version.sh"
  printf '[workspace.package]\nversion = "0.0.0"\n' >"$tmp/Cargo.toml"
  for f in "${locks[@]}"; do printf '[[package]]\nname = "a"\nversion = "0.0.0"\n' >"$tmp/$f"; done
  printf '<component>\n  <releases>\n    <release version="0.0.0"/>\n  </releases>\n</component>\n' >"$tmp/${version_files[3]}"
  git -C "$tmp" init -q
  git -C "$tmp" add .
  git -C "$tmp" commit -qm init

  run() { bash "$tmp/ci/version.sh" "$@" >"$tmp/.git/out" 2>&1; }
  # START WANT MESSAGE...: tagged vSTART, then these commits, `bump` gives WANT.
  t() {
    local start=$1 want=$2 got m
    shift 2
    git -C "$tmp" checkout -qf --detach "$(git -C "$tmp" rev-list --max-parents=0 HEAD)"
    git -C "$tmp" tag -l | xargs -r git -C "$tmp" tag -d >/dev/null
    run set "$start" cmt tag || fail "set $start cmt tag"
    for m; do git -C "$tmp" commit -q --allow-empty -m "$m"; done
    run bump || fail "bump from $start"
    got=$(run && cat "$tmp/.git/out")
    [ "$got" = "$want" ] || fail "$start, then $(printf '"%s" ' "$@"): $got, not $want"
  }
  fail() {
    echo "version: self-test failed: $1" >&2
    cat "$tmp/.git/out" >&2
    exit 1
  }

  t 0.3.1 0.3.2 "fix: a" "menus: b" "feature: not a type" "docs: about feat: c"
  t 0.3.1 0.4.0 "fix: a" "feat: b" "chore: c"
  t 0.3.1 0.4.0 "feat(menu): a"
  t 1.2.3 2.0.0 "feat: a" "fix(cli)!: b" "fix: c"
  for f in refactor chore docs 'ci(vm)' 'nix, ci' flake.lock; do
    t 0.3.1 1.0.0 "feat: a" "$f!: b" "fix: c"
  done
  for f in 'chore: a' 'docs(readme): a' 'nix, ci: a' 'No type at all'; do
    t 1.2.3 2.0.0 "$f"$'\n\nWhy.\n\nBREAKING CHANGE: b' "fix: c"
  done
  t 0.3.1 0.3.2 "fix: it works!" "docs: say hello!: b"
  t 1.2.3 2.0.0 $'fix: a\n\nWhy.\n\nBREAKING CHANGE: b'
  t 1.2.3 2.0.0 $'fix: a\n\nBREAKING-CHANGE: b'
  t 1.2.3 1.2.4 $'fix: a\n\nNot a breaking change: b, nor feat!: c'
  # Pre-releases, and numbers that do not sort as text.
  t 1.3.0-rc.1 1.3.0 "feat: a"
  t 1.3.0-rc.1 2.0.0 "feat!: a"
  t 2.0.0-rc.1 2.0.0 "feat!: a"
  t 1.3.1-rc.1 1.3.1 "fix: a"
  t 1.3.1-rc.1 1.4.0 "feat: a"
  t 0.9.0 0.10.0 "feat: a"
  # Older than v0.9.0, not versions, or not in HEAD's history: ignored.
  for f in v0.9.0-rc.1 not-a-version v7; do git -C "$tmp" tag "$f" v0.9.0; done
  git -C "$tmp" tag v8.0.0 "$(git -C "$tmp" commit-tree -m other "HEAD^{tree}")"
  # Twice, committed or not: the same version.
  run set 0.9.0 bump cmt || fail "set 0.9.0 bump cmt"
  run bump && [ "$(run && cat "$tmp/.git/out")" = 0.10.0 ] || fail "second bump"
  # An explicit level counts from Cargo.toml; a higher version is kept.
  run bump minor bump && [ "$(run && cat "$tmp/.git/out")" = 0.11.0 ] || fail "bump minor bump"
  run bump cmt tag || fail "bump cmt tag"
  # Blanked, a bump changes nothing, but any other change still shows.
  blank_tree() {
    git -C "$tmp" checkout -qf --detach "$1"
    run blank || fail "blank $1"
    git -C "$tmp" add -u
    git -C "$tmp" write-tree
    git -C "$tmp" reset -q --hard
  }
  f=$(git -C "$tmp" rev-parse HEAD)
  got=$(blank_tree "$f") || exit 1
  [ -n "$got" ] && [ "$got" = "$(blank_tree "$f~1")" ] || fail "blank: a bump shows"
  git -C "$tmp" checkout -qf --detach "$f"
  echo '# other' >>"$tmp/Cargo.toml"
  git -C "$tmp" commit -qam "fix: a"
  f=$(blank_tree HEAD) || exit 1
  [ -n "$f" ] && [ "$f" != "$got" ] || fail "blank: hides another change"
  git -C "$tmp" checkout -qf --detach v0.11.0
  # Nothing to release: the chain stops there.
  run bump cmt tag && fail "bump without a commit"
  grep -q 'no commit since v0.11.0' "$tmp/.git/out" || fail "bump without a commit: message"
  run bump huge && fail "bump huge"
  git -C "$tmp" tag -l | xargs git -C "$tmp" tag -d >/dev/null
  run bump && fail "bump without a tag"
  grep -q 'no SemVer tag' "$tmp/.git/out" || fail "bump without a tag: message"
  echo "version: self-test passed"
}

[ -n "${1:-}" ] || {
  current
  exit
}
[ "$1" != --self-test ] || {
  self_test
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
    major | minor | patch)
      arg=$1
      shift
      ;;
    # The level is optional: a command name here is the next step.
    "" | set | check | bump | commit | cmt | tag | blank) ;;
    *) usage "bump: not major, minor or patch: $1" ;;
    esac
    ;;
  check)
    # TAG is optional: a command name here is the next step.
    case ${1-set} in
    set | check | bump | commit | cmt | tag | blank) ;;
    *)
      arg=$1
      shift
      ;;
    esac
    ;;
  commit | cmt | tag | blank) ;;
  *) usage "unknown command: $cmd" ;;
  esac
  steps+=("$cmd" "$arg")
done

for ((i = 0; i < ${#steps[@]}; i += 2)); do
  arg=${steps[i + 1]}
  case ${steps[i]} in
  set) set_version "$arg" ;;
  check) check "$arg" ;;
  bump)
    # An assignment of its own: a failure stops here.
    if [ -n "$arg" ]; then new=$(bump "$arg"); else new=$(auto_bump); fi
    set_version "$new"
    ;;
  commit | cmt) commit_version ;;
  tag) tag_version ;;
  blank) blank_version ;;
  esac
done
