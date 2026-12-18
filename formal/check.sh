#!/bin/sh
# Model-check Herder's protected work-order lifecycle (formal/run_lifecycle.tla).
# Usage: formal/check.sh [SPEC.tla]   (default: the model beside this script)
# Exits non-zero when TLC fails, a rule breaks, or a rule goes unchecked.
# STATECHART overrides the path to the statechart command; OUT keeps the report folder.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
spec=${1:-$here/run_lifecycle.tla}
config=${spec%.tla}.cfg
view=${spec%.tla}.view.mjs
[ -f "$view" ] || view=$here/run_lifecycle.view.mjs
statechart=${STATECHART:-$HOME/.ai-skills/skills/statechart/scripts/statechart}
[ -x "$statechart" ] || { echo "check.sh: statechart not found at $statechart; set STATECHART" >&2; exit 2; }
out=${OUT:-$(mktemp -d "${TMPDIR:-/tmp}/herder-formal.XXXXXX")}

status=0
"$statechart" "$spec" --config "$config" --view "$view" --out "$out" || status=$?
echo "statechart output: $out"
if [ "$status" -ne 0 ]; then
  echo "FAIL: statechart exited $status (1 = a rule breaks, 2 = TLC error)" >&2
  exit 1
fi
if grep -q -e "Rules that break" -e "^## .* breaks$" -e "Rules not checked" "$out/report.md"; then
  echo "FAIL: the report lists a rule that breaks or was not checked" >&2
  exit 1
fi
echo "PASS: every rule holds"
