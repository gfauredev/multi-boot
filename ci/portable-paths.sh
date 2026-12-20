#!/usr/bin/env bash
# Fails if a tracked path cannot be checked out on Windows or macOS: a
# component named like a Windows device (CON, PRN, AUX, NUL, COM1-9,
# LPT1-9, with any extension), a character Windows forbids, a trailing dot
# or space, or two paths differing only in case.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
bad=$(git ls-files -z | tr '\0' '\n' | awk -F/ '{
  for (i = 1; i <= NF; i++) {
    base = toupper($i); sub(/\..*/, "", base)
    if (base ~ /^(CON|PRN|AUX|NUL|COM[0-9]|LPT[0-9])$/ || $i ~ /[<>:"\\|?*]/ || $i ~ /[. ]$/) { print; next }
  }
}')
dup=$(git ls-files | tr '[:upper:]' '[:lower:]' | sort | uniq -d)
[ -z "$bad$dup" ] && exit 0
[ -z "$bad" ] || while IFS= read -r p; do
  echo "::error title=portable paths::not valid on Windows: $p"
done <<< "$bad"
[ -z "$dup" ] || while IFS= read -r p; do
  echo "::error title=portable paths::differ only in case (Windows, macOS): $p"
done <<< "$dup"
exit 1
