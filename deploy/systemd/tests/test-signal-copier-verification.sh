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
getent() { [[ $account == true ]]; }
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
    check_copier_service 'Fixture' jarvis-copier-fixture jarvis-fixture fixture.sock 'nothing is watched' fixture-key
    echo "failures: $failures"
}

account=true copier_run=/nonexistent
active=false enabled=disabled identity=jarvis-fixture groups=jarvis-fixture
[[ $(result) == $'detail: Fixture: inactive (optional)\nfailures: 0' ]]
enabled=not-found
[[ $(result) == $'detail: Fixture: inactive (optional)\nfailures: 0' ]]

enabled=enabled
[[ $(result) == $'warning: Fixture is enabled but does not run: nothing is watched. See: systemctl status jarvis-copier-fixture.service\nfailures: 0' ]]
account=false
[[ $(result) == $'warning: Fixture is enabled but cannot run: the service account jarvis-fixture does not exist. Create it with: sudo /opt/jarvis/current/jarvis-credentials set fixture-key\nfailures: 0' ]]
account=true

# Running and healthy: a real socket with its real modes; only the owner, which
# needs root to set, comes from the fixture.
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
copier_run=$fixture
mkdir "$copier_run/jarvis-copier-fixture"
chmod 2750 "$copier_run/jarvis-copier-fixture"
socket=$copier_run/jarvis-copier-fixture/fixture.sock
python3 -I -c 'import socket, sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' "$socket"
chmod 0660 "$socket"
stat() { echo "$owner:$(command stat -c %a "${@: -1}")"; }
owner=jarvis-fixture:jarvis
active=true
[[ $(result) == "ok: Fixture uses its own identity and group
ok: Fixture identity has no extra group access
ok: Fixture socket is private to Core's group
detail: Fixture: active (optional; simulation only)
failures: 0" ]]
chmod 0666 "$socket"
result | grep -Fxq 'failures: 1'
chmod 0660 "$socket"
owner=root:root
result | grep -Fxq 'failures: 1'

# Running without a socket: exactly that fails.
copier_run=/nonexistent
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
