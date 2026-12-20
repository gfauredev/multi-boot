#!/usr/bin/env bash
# Chooses the real-ISO jobs of a CI run (ci/real-iso/jobs.txt) and prints
# them as a JSON matrix: [{"id": ..., "iso": ..., "experiment": ...}].
# Usage: ci/real-iso/plan.sh SCOPE
#   SCOPE: all       every job (default branch);
#          random    one job, picked at random (other branches and pull
#                    requests); a commit message tag narrows the draw:
#                    "[real-iso: windows]", "[real-iso: secure-boot]",
#                    "[real-iso: bios]" (several add up), or runs them all:
#                    "[real-iso: all]";
#          NAMES     these jobs, by id (NAME for the UEFI job,
#                    NAME-EXPERIMENT otherwise), separated by spaces or
#                    commas.
# Environment: MSG, the commit message (for the tags).
set -euo pipefail
scope=${1:?usage: plan.sh all|random|NAMES}
here=$(cd "$(dirname "$0")" && pwd)

# "id iso experiment" lines (experiment "" for the plain UEFI boot).
jobs=$(awk '!/^#/ && NF { e = ($2 == "uefi" ? "" : $2); print $1 (e == "" ? "" : "-" e), $1, e }' "$here/jobs.txt")
msg=${MSG:-}

case $scope in
all) chosen=$jobs ;;
random)
  if [[ "$msg" == *"[real-iso: all]"* ]]; then
    chosen=$jobs
  else
    pool=""
    for tag in windows secure-boot bios; do
      [[ "$msg" == *"[real-iso: $tag]"* ]] || continue
      case $tag in
      windows) pool+=$(awk '$2 ~ /^win/' <<<"$jobs")$'\n' ;;
      *) pool+=$(awk -v t="$tag" '$3 == t' <<<"$jobs")$'\n' ;;
      esac
    done
    [ -n "${pool//[[:space:]]/}" ] || pool=$jobs
    chosen=$(sort -u <<<"$pool" | grep . | shuf -n 1)
  fi
  ;;
*)
  chosen=""
  for id in ${scope//,/ }; do
    line=$(awk -v id="$id" '$1 == id' <<<"$jobs")
    [ -n "$line" ] || { echo "unknown real-ISO job: $id (see ci/real-iso/jobs.txt)" >&2; exit 2; }
    chosen+=$line$'\n'
  done
  ;;
esac

grep . <<<"$chosen" | jq -Rnc '[inputs | split(" ") | {id: .[0], iso: .[1], experiment: (.[2] // "")}]'
