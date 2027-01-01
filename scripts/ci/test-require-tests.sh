#!/usr/bin/env bash
# Check require-tests.sh against a real Rust test binary.
set -euo pipefail

guard="$(cd "$(dirname "$0")" && pwd)/require-tests.sh"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT

cat >"$fixture/fixture.rs" <<'RUST'
#[test]
fn plain() {}
#[test]
#[ignore]
fn database() {}
#[test]
fn broken() {
    panic!("fixture failure");
}
RUST
rustc --test -o "$fixture/tests" "$fixture/fixture.rs"

# expect <exit status> <test arguments...>
expect() {
  local wanted=$1 status=0
  shift
  bash "$guard" "$fixture/tests" "$@" >"$fixture/log" 2>&1 || status=$?
  if [ "$status" -ne "$wanted" ]; then
    cat "$fixture/log"
    echo "FAIL: '$*' ended with $status, expected $wanted" >&2
    exit 1
  fi
}

# The trap: without the guard, a filter that matches nothing passes.
"$fixture/tests" moved::away >/dev/null

expect 0 plain
expect 0 database --ignored
expect 1 moved::away
expect 1 moved::away --ignored
expect 1 database      # matches, but is skipped without --ignored
expect 101 broken      # a real failure keeps its own status
echo "require-tests.sh: all checks passed"
