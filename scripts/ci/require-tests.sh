#!/usr/bin/env bash
# Run a Rust test command and fail when no test ran.
#
# A name filter that matches nothing still passes, so renaming a test or moving
# its module can switch it off unnoticed. This sees only a command that runs no
# test at all, not one that runs fewer tests than before.
#
# Usage: require-tests.sh <test command...>
set -euo pipefail

output=$(mktemp)
trap 'rm -f "$output"' EXIT

# pipefail: a failing test command still ends the script with its own status.
"$@" | tee "$output"

# Every test binary prints one such line; one that ran a test is enough.
if ! grep -Eq '^test result: .*[^0-9][1-9][0-9]* passed;' "$output"; then
  echo "error: no test ran; does the name filter still match? $*" >&2
  exit 1
fi
