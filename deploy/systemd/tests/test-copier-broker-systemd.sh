#!/usr/bin/env bash
# Root-only CI regression: start the real broker binary under the real
# jarvis-copier-broker.service (only ExecStart, ExecPaths and the credential
# sources replaced) with disposable test-only credentials. Proves that the
# hardened unit starts, that LoadCredential= files pass the broker's checks,
# that the socket is Core-group connectable while the broker is not in Core's
# group, that the state directory is private and survives a restart, that
# root may only read, halt and resume, and that the peer uid check refuses
# other callers. Never contacts WEEX: with a key the broker reads its balance by
# itself, so the unit runs here in a network namespace with loopback only.
set -Eeuo pipefail
trap 'echo "test-copier-broker-systemd: failed at line $LINENO" >&2
      ls -ld /run/jarvis-copier-broker /run/jarvis-copier-broker/broker.sock /var/lib/jarvis-copier-broker >&2 || true
      systemctl status --no-pager jarvis-copier-broker.service >&2 || true
      journalctl --no-pager -n 30 -u jarvis-copier-broker.service >&2 || true' ERR

[[ ${GITHUB_ACTIONS:-} == true && ${EUID} -eq 0 ]] || {
    echo "refusing to run outside GitHub Actions as root" >&2
    exit 1
}
binary=${JARVIS_COPIER_BROKER_BINARY:?set JARVIS_COPIER_BROKER_BINARY to the built broker}
[[ -x $binary ]]

repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
unit=jarvis-copier-broker.service
socket=/run/jarvis-copier-broker/broker.sock
state=/var/lib/jarvis-copier-broker
# systemd ignores a missing optional path, so two entries fused by a lost
# space would drop both protections without an error.
inaccessible=" $(sed -n 's/^InaccessiblePaths=//p' "$repo_dir/deploy/systemd/$unit") "
for path in -/run/jarvis-page-reader -/run/jarvis-core-db-password; do
    [[ $inaccessible == *" $path "* ]] || { echo "InaccessiblePaths lacks $path" >&2; exit 1; }
done
[[ ! $inaccessible =~ [^\ ]-/ ]] || { echo "InaccessiblePaths has fused entries" >&2; exit 1; }
[[ -z $(systemctl list-unit-files --no-legend "$unit") && ! -e /run/jarvis-copier-broker && ! -e $state ]] || {
    echo "refusing to run on a host with a broker install" >&2
    exit 1
}
# /tmp and /home are hidden from the unit, so the fixture lives below /run.
fixture=$(mktemp -d /run/jarvis-copier-ci.XXXXXX)
chmod 0755 "$fixture"
created=()
created_dirs=()
cleanup() {
    systemctl stop "$unit" 2>/dev/null || true
    rm -rf -- "/run/systemd/system/$unit" "/run/systemd/system/$unit.d" "$fixture" /run/jarvis-copier-broker "$state"
    systemctl daemon-reload
    for user in "${created[@]}"; do userdel "$user" 2>/dev/null || true; done
    for ((i = ${#created_dirs[@]} - 1; i >= 0; i--)); do rmdir -- "${created_dirs[i]}" 2>/dev/null || true; done
}
trap cleanup EXIT

for user in jarvis jarvis-copier; do
    getent passwd "$user" >/dev/null && continue
    useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin "$user"
    created+=("$user")
done
# The required InaccessiblePaths= entries must exist for the unit to start.
for dir in /etc/jarvis /var/lib/jarvis; do
    [[ -e $dir ]] && continue
    install -d -m 0750 "$dir"
    created_dirs+=("$dir")
done

# Disposable credentials in the owner's file layout. The values are unknown
# to WEEX, and no request can reach WEEX.
creds=$fixture/creds
install -d -m 0700 "$creds" "$creds/weex-sim"
(
    umask 077
    printf 'ci-fake-key-7f3a\n' > "$creds/weex-sim/key"
    printf 'ci-fake-secret-91bd\n' > "$creds/weex-sim/secret"
    printf 'ci-fake-pass-c02e\n' > "$creds/weex-sim/passphrase"
    printf '# test-only device\n0190f3a5-1111-7000-8000-000000000001 %s\n' \
        "$(printf 'ab%.0s' {1..32})" > "$creds/trusted-device-keys"
)
install -m 0755 "$binary" "$fixture/jarvis-copier-broker"
sed -e "s#^ExecStart=/opt/jarvis/current/jarvis-copier-broker\$#ExecStart=$fixture/jarvis-copier-broker#" \
    -e "s#^ExecPaths=/opt/jarvis/releases #ExecPaths=$fixture #" \
    -e "s#^LoadCredential=weex-sim:/etc/jarvis/secrets/weex-sim\$#LoadCredential=weex-sim:$creds/weex-sim#" \
    -e "s#^LoadCredential=trusted_device_keys:/etc/jarvis/trusted-device-keys\$#LoadCredential=trusted_device_keys:$creds/trusted-device-keys#" \
    "$repo_dir/deploy/systemd/$unit" > "/run/systemd/system/$unit"
# Nothing else in the unit differs from the packaged one.
# (diff exits 1 on a difference; || true keeps the inherited ERR trap quiet.)
[[ $({ diff "$repo_dir/deploy/systemd/$unit" "/run/systemd/system/$unit" || true; } | grep -c '^>') == 4 ]]
# Live trading stays off: no live setting and no live credential.
if grep -Eq '^[^#]*(JARVIS_COPIER_LIVE_ENABLED|weex-live)' "/run/systemd/system/$unit"; then
    exit 1
fi
# No way out to the network; the socket is a path, so it still works. Checked
# first on a unit that has nothing to send: systemd can go on without a
# namespace it cannot make.
host_net=$(readlink /proc/self/ns/net)
probe_net=$(systemd-run --quiet --wait --pipe --collect -p PrivateNetwork=yes readlink /proc/self/ns/net)
[[ $probe_net == net:* && $probe_net != "$host_net" ]]
install -d -m 0755 "/run/systemd/system/$unit.d"
printf '[Service]\nPrivateNetwork=yes\n' > "/run/systemd/system/$unit.d/no-network.conf"
systemctl daemon-reload
[[ $(systemctl show -p PrivateNetwork --value "$unit") == yes ]]
# After every start: the broker itself has no network of the host.
no_network() {
    local net
    net=$(readlink "/proc/$(systemctl show -p MainPID --value "$unit")/ns/net")
    [[ $net == net:* && $net != "$host_net" ]]
}
systemctl start "$unit"
for _ in $(seq 1 50); do
    [[ -S $socket ]] && break
    sleep 0.2
done
[[ -S $socket ]]

# The journal may lag; read it into a file (grep -q on a pipe can make the
# writer fail under pipefail) and retry briefly.
journal_has() {
    for _ in $(seq 1 25); do
        journalctl --no-pager -u "$unit" > "$fixture/journal" 2>&1 || true
        grep -Fq -- "$1" "$fixture/journal" && return 0
        sleep 0.2
    done
    return 1
}

# The hardening and the credentials let it start and stay up.
sleep 2
systemctl is-active --quiet "$unit"
[[ $(systemctl show -p NRestarts --value "$unit") == 0 ]]
journal_has 'copier broker ready'
[[ $(stat -c '%U:%G:%a' /run/jarvis-copier-broker) == jarvis-copier:jarvis:2750 ]]
[[ $(stat -c '%U:%G:%a' "$socket") == jarvis-copier:jarvis:660 ]]
[[ $(stat -c '%U:%G:%a' "$state") == jarvis-copier:jarvis-copier:700 ]]
for env in simulation production; do
    [[ $(stat -c '%U:%a' "$state/state-$env.json") == jarvis-copier:600 ]]
    [[ $(stat -c '%U:%a' "$state/ledger-$env.json") == jarvis-copier:600 ]]
done
[[ -n $(systemctl show -p IPAddressDeny --value "$unit") ]]

# The hardening the service manager actually applied.
prop() { systemctl show -p "$1" --value "$unit"; }
[[ $(prop NoNewPrivileges) == yes ]]
[[ -z $(prop CapabilityBoundingSet) ]]
[[ $(prop ProtectSystem) == strict ]]
[[ $(prop PrivateTmp) == yes ]]
[[ $(prop RestrictAddressFamilies | tr ' ' '\n' | LC_ALL=C sort | tr '\n' ' ') == 'AF_INET AF_INET6 AF_UNIX ' ]]
[[ $(prop SocketBindDeny) == any ]]
[[ $(prop LimitCORE) == 0 ]]
[[ $(prop UMask) == 0117 ]]

# Exactly the fixed credentials, and the broker is not in Core's group.
pid=$(systemctl show -p MainPID --value "$unit")
no_network
[[ $(ls "/run/credentials/$unit" | LC_ALL=C sort | tr '\n' ' ') == 'trusted_device_keys weex-sim_key weex-sim_passphrase weex-sim_secret ' ]]
jarvis_gid=$(getent group jarvis | cut -d: -f3)
read -r -a broker_groups < <(awk '/^Groups:/ { $1 = ""; print }' "/proc/$pid/status")
for gid in "${broker_groups[@]}" "$(awk '/^Gid:/ { print $2 }' "/proc/$pid/status")"; do
    [[ $gid != "$jarvis_gid" ]]
done

ask() {
    local line=$1
    shift
    setpriv "$@" python3 -c '
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.settimeout(10)
s.connect(sys.argv[1])
data = b""
try:
    s.sendall(sys.argv[2].encode() + b"\n")
    s.shutdown(socket.SHUT_WR)
    while chunk := s.recv(4096):
        data += chunk
except OSError:
    pass
sys.stdout.write(data.decode())
' "$socket" "$line"
}
core=(--reuid=jarvis --regid=jarvis --clear-groups)
root=(--reuid=0 --regid=0 --clear-groups)
# Status: both environments halted on first start, the simulation client
# built from the loaded credentials, live off (no production client), and
# none of the credential values.
check_status() {
    python3 -c '
import json, sys
status = json.loads(sys.argv[1])["ok"]
sim, live = status["simulation"], status["production"]
assert sim["halted"] is True and live["halted"] is True, status
assert status["live_enabled"] is False, status
assert (sim["available"], sim["credentials"]) == (True, True), status
assert (live["available"], live["credentials"]) == (False, False), status
assert status["issues"] == json.loads(sys.argv[2]), status
for secret in ("ci-fake-key-7f3a", "ci-fake-secret-91bd", "ci-fake-pass-c02e"):
    assert secret not in sys.argv[1], secret
' "$1" "$2"
}
check_status "$(ask '{"kind":"status"}' "${core[@]}")" '["state_reset","ledger_reset"]'
check_status "$(ask '{"kind":"status"}' "${root[@]}")" '["state_reset","ledger_reset"]'
# WEEX cannot be reached: not by the balance read at the start, and not when
# Core asks for the contracts.
no_weex() {
    journal_has '"message":"balance not read","error":"WEEX request failed"'
    [[ $(ask '{"kind":"symbols","environment":"simulation"}' "${core[@]}") == '{"error":{"code":"exchange_unavailable"}}' ]]
    journalctl --no-pager -u "$unit" > "$fixture/journal" 2>&1
    # Every way in which the client says that something answered.
    ! grep -Eq 'HTTP [0-9]|API key|credentials_refused|WEEX (rate limit hit|response|outcome unknown|answered)' "$fixture/journal"
}
no_weex
# Root may halt but not change mandates or trade.
halted='{"halted":true,"flatten_pending":false,"persisted":true}'
[[ $(ask '{"kind":"halt","flatten":false}' "${root[@]}") == "{\"ok\":{\"simulation\":$halted,\"production\":$halted}}" ]]
disable='{"kind":"disable","strategy_id":"ci","environment":"simulation"}'
[[ $(ask "$disable" "${root[@]}") == '{"error":{"code":"peer_not_allowed"}}' ]]
[[ $(ask "$disable" "${core[@]}") == '{"error":{"code":"unknown_strategy"}}' ]]
# No mandate and no live client: refused before any request to WEEX.
open_line() {
    printf '{"kind":"open","request":{"strategy_id":"ci","environment":"%s","message_id":"1","posted_at_ms":1,"intent":{"instrument":"BTCUSDT","side":"buy","entry":"market","sl":"1","tps":[]}}}' "$1"
}
[[ $(ask "$(open_line simulation)" "${core[@]}") == '{"error":{"code":"unknown_strategy"}}' ]]
[[ $(ask "$(open_line production)" "${core[@]}") == '{"error":{"code":"environment_not_enabled"}}' ]]
[[ $(ask "$(open_line simulation)" "${root[@]}") == '{"error":{"code":"peer_not_allowed"}}' ]]
followup='{"kind":"followup","request":{"strategy_id":"ci","environment":"simulation","message_id":"2","posted_at_ms":1,"target_message_id":"1","link":"reply","actions":["close_all"]}}'
[[ $(ask "$followup" "${core[@]}") == '{"error":{"code":"unknown_strategy"}}' ]]
[[ $(ask "$followup" "${root[@]}") == '{"error":{"code":"peer_not_allowed"}}' ]]
[[ $(ask '{"kind":"place_order"}' "${core[@]}") == '{"error":{"code":"invalid_request"}}' ]]
# Another uid that can open the socket through the group gets nothing.
[[ -z $(ask '{"kind":"status"}' --reuid=nobody --regid=jarvis --clear-groups) ]]
journal_has '"outcome":"peer_refused"'

# The state survives a restart: no reset the second time, still halted.
systemctl restart "$unit"
for _ in $(seq 1 50); do
    [[ -S $socket ]] && systemctl is-active --quiet "$unit" && break
    sleep 0.2
done
no_network
check_status "$(ask '{"kind":"status"}' "${core[@]}")" '[]'
no_weex

# No API key and no pinned device: the unit still starts (an empty key
# directory and an empty key file are valid sources) and serves Status and
# Halt, reporting both as missing.
systemctl stop "$unit"
rm -f -- "$creds/weex-sim/key" "$creds/weex-sim/secret" "$creds/weex-sim/passphrase"
: > "$creds/trusted-device-keys"
systemctl start "$unit"
for _ in $(seq 1 50); do
    [[ -S $socket ]] && break
    sleep 0.2
done
no_network
[[ $(ls "/run/credentials/$unit" | tr '\n' ' ') == 'trusted_device_keys ' ]]
python3 -c '
import json, sys
status = json.loads(sys.argv[1])["ok"]
for env in ("simulation", "production"):
    assert status[env]["halted"] is True, status
    assert (status[env]["available"], status[env]["credentials"]) == (False, False), status
assert status["issues"] == ["credentials_missing", "trusted_keys_missing"], status
' "$(ask '{"kind":"status"}' "${core[@]}")"
python3 -c '
import json, sys
reply = json.loads(sys.argv[1])["ok"]
assert reply["simulation"] == {"halted": True, "flatten_pending": False, "persisted": True}, reply
assert reply["production"] == {"halted": True, "flatten_pending": True, "persisted": True}, reply
' "$(ask '{"kind":"halt","flatten":true,"environment":"production"}' "${core[@]}")"

systemctl stop "$unit"
[[ ! -e $socket ]]
echo 'Copier broker systemd regression passed'
