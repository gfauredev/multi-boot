#!/usr/bin/env bash
# Waits, while the real-image jobs of this CI run go on, until THRESHOLD
# percent of the real images in scope have passed, so that what needs
# only enough of them (the release dry run) starts before the slowest
# (Windows Setup: hours) end. Succeeds then; fails as soon as so many have
# failed (or will not run) that the threshold is out of reach.
#
# A real image counts as passed when its unit's key (ci/plan.sh: its
# inputs) is recorded as passed (.github/actions/passed): before this run,
# with the same inputs, or by its job in this run, which records it as soon
# as it passes. It counts as failed when its job of this run ended
# otherwise, and as not run when ci/plan.sh leaves it out (heavy units off
# the default branch). The real-image planner failing fails this too.
#
# Usage: ci/real-image/gate.sh SCOPE   (ci/real-image/plan.sh's SCOPE)
# Environment: THRESHOLD (percent, default 80); POLL (seconds between
#   looks, default 60); MSG (the commit message, for the scope's tags);
#   GH_TOKEN, GITHUB_REPOSITORY, GITHUB_RUN_ID, GITHUB_RUN_ATTEMPT; HEAVY
#   and DEFAULT_BRANCH as the real-image workflow gives ci/plan.sh. A unit
#   forced to run again (FORCE) counts as passed by its earlier record.
set -euo pipefail
cd "$(dirname "$0")/../.."
scope=${1:?usage: gate.sh SCOPE}
threshold=${THRESHOLD:-80}
poll=${POLL:-60}
repo=${GITHUB_REPOSITORY:?}
jobs_url="repos/$repo/actions/runs/${GITHUB_RUN_ID:?}/attempts/${GITHUB_RUN_ATTEMPT:-1}/jobs"
summary() { [ -z "${GITHUB_STEP_SUMMARY:-}" ] || echo "$*" >>"$GITHUB_STEP_SUMMARY"; }

mapfile -t ids < <(ci/real-image/plan.sh "$scope" | jq -r '.[].id')
total=${#ids[@]}
need=$(((total * threshold + 99) / 100))
echo "$total real images in scope; $need ($threshold%) must pass"
if [ "$total" = 0 ]; then
  summary "### Real images: none in scope"
  exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# Each unit's key and what ci/plan.sh decided (as the real-image
# workflow's planner does): passed before, to run, or not run.
GITHUB_OUTPUT=/dev/null GITHUB_STEP_SUMMARY=/dev/null ci/plan.sh "${ids[@]/#/real-}" >"$tmp/plan.json"
jq -r 'to_entries[] | "\(.key | sub("^real-"; ""))\t\(.value.key)\t\(if .value.run then "run"
  elif (.value.why | startswith("passed")) then "passed" else "skipped" end)"' "$tmp/plan.json" >"$tmp/units"
not_run=$(awk -F'\t' '$3 == "skipped"' "$tmp/units" | wc -l)
echo "$(awk -F'\t' '$3 == "passed"' "$tmp/units" | wc -l) passed before this run, $not_run will not run"

# Keys recorded as passed: the "pass-real-" cache entries (any ref, as for
# ci/plan.sh), with those found before this run (some only as artifacts).
recorded() {
  local page=1 n
  awk -F'\t' '$3 == "passed" { print $2 }' "$tmp/units" >"$tmp/recorded"
  while :; do
    gh api "repos/$repo/actions/caches?key=pass-real-&per_page=100&page=$page" >"$tmp/page.json" || return 1
    jq -r '.actions_caches[].key' "$tmp/page.json" >>"$tmp/recorded"
    n=$(jq '.actions_caches | length' "$tmp/page.json")
    [ "$n" = 100 ] || break
    page=$((page + 1))
  done
}
# This run's real-image jobs that ended otherwise than passing, by id
# ("real images / boot (ID)", "ci / real images / boot (ID)" from cd.yml);
# the planner's job is "real images / choose the images".
ended_badly() {
  local page=1 n
  : >"$tmp/bad"
  while :; do
    gh api "$jobs_url?per_page=100&page=$page" >"$tmp/page.json" || return 1
    jq -r '.jobs[] | select(.status == "completed" and (.conclusion == "failure"
      or .conclusion == "cancelled" or .conclusion == "timed_out")) | .name
      | select(test("(^|/ )real images / ")) | sub("^(.*/ )?real images / "; "")
      | if startswith("boot (") and endswith(")") then .[6:-1] else . end' "$tmp/page.json" >>"$tmp/bad"
    n=$(jq '.jobs | length' "$tmp/page.json")
    [ "$n" = 100 ] || break
    page=$((page + 1))
  done
}

start=$SECONDS
last=""
while :; do
  # A failed request (GitHub's API) is tried again at the next look.
  if ! recorded || ! ended_badly; then
    echo "[$(date +%T)] GitHub's API did not answer: trying again in $poll s"
    sleep "$poll"
    continue
  fi
  if grep -qx 'choose the images' "$tmp/bad"; then
    echo "::error title=real images::the real-image planner failed"
    summary "### ❌ Real images: the planner failed"
    exit 1
  fi
  passed=0 failed=0
  while IFS=$'\t' read -r id key _; do
    if grep -qxF "$key" "$tmp/recorded"; then
      passed=$((passed + 1))
    elif grep -qxF "$id" "$tmp/bad"; then
      failed=$((failed + 1))
    fi
  done <"$tmp/units"
  if [ "$passed" -ge "$need" ]; then
    echo "$passed of $total real images passed ($need needed) after $(((SECONDS - start) / 60)) min"
    summary "### ✅ Real images: $passed of $total passed ($need, $threshold%, needed); the release dry run goes ahead"
    exit 0
  fi
  if [ $((total - failed - not_run)) -lt "$need" ]; then
    echo "::error title=real images::$failed failed and $not_run will not run of $total: fewer than $need ($threshold%) can pass"
    summary "### ❌ Real images: $failed of $total failed, $not_run not run; $need ($threshold%) out of reach"
    exit 1
  fi
  now="$passed passed, $failed failed, $((total - passed - failed - not_run)) to go (need $need)"
  [ "$now" = "$last" ] || echo "[$(date +%T)] $now"
  last=$now
  sleep "$poll"
done
