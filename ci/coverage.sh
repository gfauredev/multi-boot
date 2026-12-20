#!/usr/bin/env bash
# Unit test coverage gate: prints the line coverage report of the
# `coverage` check (nix/default.nix) and fails if the total is below MIN
# percent, or more than MAX_DROP percentage points below the previous
# run's (BASELINE, a file holding that run's percentage; missing on a first
# run). Writes the new total to BASELINE.out, and in GitHub Actions a
# report to the job summary.
# Usage: ci/coverage.sh COVERAGE_OUT [BASELINE]
#   COVERAGE_OUT  output of `nix build .#checks.x86_64-linux.coverage`
# Environment: MIN (default 80), MAX_DROP (default 2), TITLE (default
# "Unit test coverage"; ci/coverage-combined.sh reports with this too).
set -euo pipefail
out=${1:?usage: coverage.sh COVERAGE_OUT [BASELINE]}
baseline=${2:-}
min=${MIN:-80}
max_drop=${MAX_DROP:-2}
title=${TITLE:-Unit test coverage}
summary=$out/summary.json

total=$(jq -r '.data[0].totals.lines.percent' "$summary")
covered=$(jq -r '.data[0].totals.lines.covered' "$summary")
count=$(jq -r '.data[0].totals.lines.count' "$summary")
prev=""
if [ -n "$baseline" ] && [ -s "$baseline" ]; then
  prev=$(tr -d '[:space:]' <"$baseline")
fi

# Per crate: lines, covered lines, percentage (paths are crates/NAME/src/...).
by_crate=$(jq -r '
  [.data[0].files[]
   | {crate: (.filename | capture("(^|/)crates/(?<c>[^/]+)/").c // "other"),
      count: .summary.lines.count, covered: .summary.lines.covered}]
  | group_by(.crate)[]
  | {crate: .[0].crate, count: (map(.count) | add), covered: (map(.covered) | add)}
  | "\(.crate)\t\(.count)\t\(.covered)\t\(if .count > 0 then (.covered * 10000 / .count | floor) / 100 else 100 end)"
' "$summary")
by_file=$(jq -r '
  .data[0].files[]
  | "\(.filename | sub("^.*?/crates/"; ""))\t\(.summary.lines.count)\t\(.summary.lines.covered)\t\(.summary.lines.percent * 100 | floor / 100)"
' "$summary")

pct() { printf '%.2f' "$1"; }
verdict=ok
reasons=()
if awk -v t="$total" -v m="$min" 'BEGIN { exit !(t < m) }'; then
  verdict=FAIL
  reasons+=("total line coverage $(pct "$total")% is below the $min% minimum")
fi
if [ -n "$prev" ] && awk -v t="$total" -v p="$prev" -v d="$max_drop" 'BEGIN { exit !(t < p - d) }'; then
  verdict=FAIL
  reasons+=("total line coverage $(pct "$total")% is more than $max_drop points below the previous run's $(pct "$prev")%")
fi
delta=""
[ -z "$prev" ] || delta=$(awk -v t="$total" -v p="$prev" 'BEGIN { printf "%+.2f", t - p }')

# Text report (the log).
echo "=== $title (lines): $(pct "$total")% ($covered/$count lines)${prev:+, previous run $(pct "$prev")% ($delta)}"
printf '%-24s %8s %8s %8s\n' crate lines covered '%'
printf '%s\n' "$by_crate" | awk -F'\t' '{ printf "%-24s %8d %8d %7.2f%%\n", $1, $2, $3, $4 }'
echo "--- per file (llvm-cov):"
cat "$out/report.txt"

# Job summary (Markdown).
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    if [ "$verdict" = ok ]; then icon="✅"; else icon="❌"; fi
    echo "## $icon $title: $(pct "$total")% of lines"
    echo
    if [ -n "$prev" ]; then was="$(pct "$prev")%, now $delta"; else was="none recorded"; fi
    echo "Minimum $min%; at most $max_drop points below the previous run ($was)."
    for r in "${reasons[@]}"; do echo "- **$r**"; done
    echo
    echo "| Crate | Lines | Covered | Coverage |"
    echo "|---|---:|---:|---:|"
    printf '%s\n' "$by_crate" | awk -F'\t' '{ printf "| %s | %d | %d | %.2f%% |\n", $1, $2, $3, $4 }'
    echo "| **Total** | **$count** | **$covered** | **$(pct "$total")%** |"
    echo
    echo "<details><summary>Per file</summary>"
    echo
    echo "| File | Lines | Covered | Coverage |"
    echo "|---|---:|---:|---:|"
    printf '%s\n' "$by_file" | awk -F'\t' '{ printf "| `%s` | %d | %d | %.2f%% |\n", $1, $2, $3, $4 }'
    echo
    echo "</details>"
  } >>"$GITHUB_STEP_SUMMARY"
fi

if [ "$verdict" != ok ]; then
  for r in "${reasons[@]}"; do
    echo "::error title=coverage::$r"
  done
  exit 1
fi
[ -z "$baseline" ] || printf '%s\n' "$total" >"$baseline.out"
echo "coverage ok"
