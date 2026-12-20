#!/usr/bin/env bash
# Deletes old GitHub releases, keeping (stable releases, by SemVer):
#   - the newest release of each of the 8 newest major versions;
#   - the newest release of each of the 4 newest minor versions;
#   - the 2 newest releases (hotfixes of the newest minor, usually);
#   - pre-releases newer than the newest stable release.
# Only the releases go: their tags stay (a tag of an immutable release can
# never be reused anyway). Releases whose tag is not vX.Y.Z[-PRE] and drafts
# are left alone.
#
# Usage:
#   ci/release-prune.sh [--dry-run]   (GH_TOKEN, GITHUB_REPOSITORY)
#   ci/release-prune.sh --select      tags on stdin, those to delete on stdout
#   ci/release-prune.sh --self-test
set -euo pipefail
keep_majors=8 keep_minors=4 keep_latest=2

# The tags in $all (one per line) -> the tags to delete.
select_old() {
  local stable pre newest
  # MAJOR MINOR PATCH TAG, newest first.
  stable=$(sed -nE 's/^(v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*))$/\2 \3 \4 \1/p' <<<"$all" |
    sort -k1,1nr -k2,2nr -k3,3nr)
  pre=$(sed -nE 's/^(v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)-[0-9A-Za-z.-]+)$/\2 \3 \4 \1/p' <<<"$all")
  newest=$(head -n 1 <<<"$stable")
  if [ -n "$stable" ]; then
    awk -v km="$keep_majors" -v kn="$keep_minors" -v kl="$keep_latest" '
      { maj = $1; min = $1 "." $2; keep = NR <= kl
        if (!(maj in seen_maj)) { seen_maj[maj] = 1; if (++nmaj <= km) keep = 1 }
        if (!(min in seen_min)) { seen_min[min] = 1; if (++nmin <= kn) keep = 1 }
        if (!keep) print $4 }' <<<"$stable"
  fi
  # A pre-release of X.Y.Z precedes X.Y.Z: kept only above the newest stable.
  [ -n "$pre" ] || return 0
  awk -v n="${newest:-}" 'BEGIN { split(n, s, " ") }
    { newer = (n == "") || $1 > s[1] || ($1 == s[1] && ($2 > s[2] || ($2 == s[2] && $3 > s[3])))
      if (!newer) print $4 }' <<<"$pre"
}

self_test() {
  local got want
  all=$(printf '%s\n' v0.9.0 v1.0.0 v1.0.1 v1.1.0 v2.0.0 v2.1.0 v2.1.1 v2.2.0 v2.3.0 v2.3.1 v2.3.2 \
    v3.0.0-rc.1 v2.3.3-rc.1 v2.4.0-beta v10.0.0 v10.0.1 v10.0.2 latest v1.2)
  got=$(select_old | sort)
  # Majors 10 2 1 0 kept by their newest (v10.0.2 v2.3.2 v1.1.0 v0.9.0);
  # minors 10.0 2.3 2.2 2.1 (v10.0.2 v2.3.2 v2.2.0 v2.1.1); 2 newest:
  # v10.0.2 v10.0.1. Every pre-release is older than v10.0.2.
  want=$(printf '%s\n' v1.0.0 v1.0.1 v10.0.0 v2.0.0 v2.1.0 v2.3.0 v2.3.1 v2.3.3-rc.1 v2.4.0-beta v3.0.0-rc.1 | sort)
  [ "$got" = "$want" ] || { printf 'self-test 1 failed:\n%s\n--- want:\n%s\n' "$got" "$want" >&2; exit 1; }
  all=$(printf '%s\n' v1.0.0 v1.0.1 v1.0.2 v1.1.0-rc.1 v1.0.3-rc.2)
  got=$(select_old | sort)
  want=$(printf '%s\n' v1.0.0)
  [ "$got" = "$want" ] || { printf 'self-test 2 failed:\n%s\n--- want:\n%s\n' "$got" "$want" >&2; exit 1; }
  all=v2.0.0-rc.1
  [ -z "$(select_old)" ] || { echo 'self-test 3 failed' >&2; exit 1; }
  echo "release-prune: self-test passed"
}

case ${1:-} in
--self-test) self_test ;;
--select) all=$(cat); select_old ;;
"" | --dry-run)
  : "${GITHUB_REPOSITORY:?}"
  # Published releases only (drafts belong to runs in progress).
  releases=$(for page in $(seq 1 20); do
    r=$(gh api "repos/$GITHUB_REPOSITORY/releases?per_page=100&page=$page" --jq '.[] | select(.draft | not) | "\(.id) \(.tag_name)"')
    [ -n "$r" ] || break
    printf '%s\n' "$r"
  done)
  all=$(cut -d' ' -f2 <<<"$releases")
  old=$(select_old)
  [ -n "$old" ] || { echo "no release to delete"; exit 0; }
  while read -r tag; do
    id=$(awk -v t="$tag" '$2 == t {print $1; exit}' <<<"$releases")
    if [ "${1:-}" = --dry-run ]; then
      echo "would delete release $tag"
    else
      gh api -X DELETE "repos/$GITHUB_REPOSITORY/releases/$id"
      echo "deleted release $tag (tag kept)"
    fi
  done <<<"$old"
  ;;
*) sed -n '2,14p' "$0" >&2; exit 2 ;;
esac
