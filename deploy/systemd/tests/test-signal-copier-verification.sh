#!/usr/bin/env bash
# The Home Node verification of the signal copier, with fake systemd answers:
# off is fine, enabled without running only warns, and a running service with a
# wrong identity or socket fails.
set -euo pipefail
trap 'echo "test-signal-copier-verification: failed at line $LINENO" >&2' ERR
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
verify=$repo/deploy/systemd/verify-home-node.sh
[[ $(grep -c '^check_copier_service ' "$verify") == 2 ]]

functions=$(for name in check expect_mode unit_in_use copier_identity_valid copier_groups_valid \
    copier_socket_valid check_copier_service; do
    sed -n -e "/^$name() {.*}\$/p" -e "/^$name() {\$/,/^}\$/p" "$verify"
done)
eval "$functions"
ui_success() { echo "ok: $*"; }
ui_error() { echo "error: $*"; }
ui_warning() { echo "warning: $*"; }
ui_detail() { echo "detail: $*"; }
id() { echo "$groups"; }
systemctl() {
    case $1 in
        is-active) [[ $active == true ]] ;;
        is-enabled) echo "$enabled"; [[ $enabled == enabled ]] ;;
        show) echo "$identity" ;;
    esac
}
result() {
    failures=0 passed=0
    check_copier_service 'Fixture' jarvis-copier-fixture jarvis-fixture fixture.sock 'nothing is watched'
    echo "failures: $failures"
}

active=false enabled=disabled identity=jarvis-fixture groups=jarvis-fixture
[[ $(result) == $'detail: Fixture: inactive (optional)\nfailures: 0' ]]
enabled=not-found
[[ $(result) == $'detail: Fixture: inactive (optional)\nfailures: 0' ]]

enabled=enabled
[[ $(result) == $'warning: Fixture is enabled but does not run: nothing is watched. See: systemctl status jarvis-copier-fixture.service\nfailures: 0' ]]

# Running, but there is no socket on this machine: exactly that fails.
active=true
output=$(result)
grep -Fxq "error: Fixture socket is private to Core's group" <<< "$output"
grep -Fxq 'failures: 1' <<< "$output"
identity=root groups='jarvis-fixture docker'
output=$(result)
grep -Fxq 'error: Fixture uses its own identity and group' <<< "$output"
grep -Fxq 'error: Fixture identity has no extra group access' <<< "$output"
grep -Fxq 'failures: 3' <<< "$output"
echo 'Signal copier verification tests passed'
