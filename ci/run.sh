#!/usr/bin/env bash
# Runs a command, mirroring its output; on failure, publishes the tail of the
# output as a GitHub annotation (readable through the checks API).
# Usage: ci/run.sh NAME COMMAND...
set -uo pipefail
name=$1
shift
log=$(mktemp)
"$@" 2>&1 | tee "$log"
status=${PIPESTATUS[0]}
annotate() { # level title file
  local body src
  # Prefer the test's own summary; GitHub keeps only ~4 KB per annotation.
  if grep -q '=== SUMMARY' "$3"; then
    src=$(sed -n '/=== SUMMARY/,$p' "$3")
  else
    src=$(tail -n 40 "$3")
  fi
  body=$(printf '%s\n' "$src" | sed -e 's/^[a-z0-9-]*> //' | cut -c1-200 | head -c 3800 | sed -e 's/%/%25/g' -e 's/\r//g' | awk 'BEGIN{ORS="%0A"} {print}')
  echo "::$1 title=$2::$body"
}
if [ "$status" -ne 0 ]; then
  annotate error "$name failed" "$log"
fi
exit "$status"
