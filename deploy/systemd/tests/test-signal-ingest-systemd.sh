#!/usr/bin/env bash
# Root-only CI regression: start the real ingest binary under the real
# jarvis-signal-ingest.service (only ExecStart, ExecPaths and the credential
# source replaced) with a disposable test-only token. Proves that the hardened
# unit starts, that the LoadCredential= file passes the service's checks, that
# the socket is Core-group connectable while the service is not in Core's
# group, that the allowlist is private and survives a restart, that root may
# only read the status, and that the peer uid check refuses other callers.
# Never contacts Discord: with a token the allowlist stays empty, and channels
# are only set without one.
set -Eeuo pipefail
trap 'echo "test-signal-ingest-systemd: failed at line $LINENO" >&2
      ls -ld /run/jarvis-signal-ingest /run/jarvis-signal-ingest/ingest.sock /var/lib/jarvis-signal-ingest >&2 || true
      systemctl status --no-pager jarvis-signal-ingest.service >&2 || true
      journalctl --no-pager -n 30 -u jarvis-signal-ingest.service >&2 || true' ERR

[[ ${GITHUB_ACTIONS:-} == true && ${EUID} -eq 0 ]] || {
    echo "refusing to run outside GitHub Actions as root" >&2
    exit 1
}
binary=${JARVIS_SIGNAL_INGEST_BINARY:?set JARVIS_SIGNAL_INGEST_BINARY to the built service}
[[ -x $binary ]]

repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
unit=jarvis-signal-ingest.service
socket=/run/jarvis-signal-ingest/ingest.sock
state=/var/lib/jarvis-signal-ingest
[[ -z $(systemctl list-unit-files --no-legend "$unit") && ! -e /run/jarvis-signal-ingest && ! -e $state ]] || {
    echo "refusing to run on a host with an ingest install" >&2
    exit 1
}
# /tmp and /home are hidden from the unit, so the fixture lives below /run.
fixture=$(mktemp -d /run/jarvis-ingest-ci.XXXXXX)
chmod 0755 "$fixture"
created=()
created_dirs=()
cleanup() {
    systemctl stop "$unit" 2>/dev/null || true
    rm -rf -- "/run/systemd/system/$unit" "$fixture" /run/jarvis-signal-ingest "$state"
    systemctl daemon-reload
    for user in "${created[@]}"; do userdel "$user" 2>/dev/null || true; done
    for ((i = ${#created_dirs[@]} - 1; i >= 0; i--)); do rmdir -- "${created_dirs[i]}" 2>/dev/null || true; done
}
trap cleanup EXIT

for user in jarvis jarvis-ingest; do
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

token=ci-fake-discord-token-5d1c
(umask 077 && printf '%s\n' "$token" > "$fixture/discord-token")
install -m 0755 "$binary" "$fixture/jarvis-signal-ingest"
sed -e "s#^ExecStart=/opt/jarvis/current/jarvis-signal-ingest\$#ExecStart=$fixture/jarvis-signal-ingest#" \
    -e "s#^ExecPaths=/opt/jarvis/releases #ExecPaths=$fixture #" \
    -e "s#^LoadCredential=discord-token:/etc/jarvis/secrets/discord-token\$#LoadCredential=discord-token:$fixture/discord-token#" \
    "$repo_dir/deploy/systemd/$unit" > "/run/systemd/system/$unit"
# Nothing else in the unit differs from the packaged one.
# (diff exits 1 on a difference; || true keeps the inherited ERR trap quiet.)
[[ $({ diff "$repo_dir/deploy/systemd/$unit" "/run/systemd/system/$unit" || true; } | grep -c '^>') == 3 ]]
systemctl daemon-reload

start() {
    systemctl restart "$unit"
    for _ in $(seq 1 50); do
        [[ -S $socket ]] && systemctl is-active --quiet "$unit" && return 0
        sleep 0.2
    done
    return 1
}
start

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

# The hardening and the credential let it start and stay up.
sleep 2
systemctl is-active --quiet "$unit"
[[ $(systemctl show -p NRestarts --value "$unit") == 0 ]]
journal_has 'signal ingest ready'
[[ $(stat -c '%U:%G:%a' /run/jarvis-signal-ingest) == jarvis-ingest:jarvis:2750 ]]
[[ $(stat -c '%U:%G:%a' "$socket") == jarvis-ingest:jarvis:660 ]]
[[ $(stat -c '%U:%G:%a' "$state") == jarvis-ingest:jarvis-ingest:700 ]]

# The hardening the service manager actually applied.
prop() { systemctl show -p "$1" --value "$unit"; }
[[ $(prop NoNewPrivileges) == yes ]]
[[ -z $(prop CapabilityBoundingSet) ]]
[[ $(prop ProtectSystem) == strict ]]
[[ $(prop ProtectHome) == yes ]]
[[ $(prop PrivateTmp) == yes ]]
[[ $(prop PrivateDevices) == yes ]]
[[ $(prop MemoryDenyWriteExecute) == yes ]]
[[ $(prop RestrictAddressFamilies | tr ' ' '\n' | LC_ALL=C sort | tr '\n' ' ') == 'AF_INET AF_INET6 AF_UNIX ' ]]
[[ $(prop SocketBindDeny) == any ]]
[[ $(prop LimitCORE) == 0 ]]
[[ $(prop UMask) == 0117 ]]
[[ $(prop ReadWritePaths) == -/run/jarvis-signal-ingest ]]

# Exactly the one credential, not in Core's group, no listener on an IP.
[[ $(ls "/run/credentials/$unit") == discord-token ]]
pid=$(prop MainPID)
jarvis_gid=$(getent group jarvis | cut -d: -f3)
read -r -a groups < <(awk '/^Groups:/ { $1 = ""; print }' "/proc/$pid/status")
for gid in "${groups[@]}" "$(awk '/^Gid:/ { print $2 }' "/proc/$pid/status")"; do
    [[ $gid != "$jarvis_gid" ]]
done
[[ -z $(ss -Hltunp | grep -F "pid=$pid," || true) ]]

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
check_status() {
    python3 -c '
import json, sys
status = json.loads(sys.argv[1])["ok"]
assert status["state"] == sys.argv[2], status
assert status["issues"] == json.loads(sys.argv[3]), status
assert status["channels"] == json.loads(sys.argv[4]), status
assert sys.argv[5] not in sys.argv[1]
' "$1" "$2" "$3" "$4" "$token"
}
# With a token and no channel: ready, but not connected.
check_status "$(ask '{"kind":"status"}' "${core[@]}")" idle '[]' '[]'
check_status "$(ask '{"kind":"status"}' "${root[@]}")" idle '[]' '[]'
refused='{"error":{"code":"peer_not_allowed"}}'
[[ $(ask '{"kind":"list_guilds"}' "${root[@]}") == "$refused" ]]
[[ $(ask '{"kind":"set_channels","channels":[]}' "${root[@]}") == "$refused" ]]
[[ $(ask '{"kind":"send_message"}' "${core[@]}") == '{"error":{"code":"invalid_request"}}' ]]
# Another uid that can open the socket through the group gets nothing.
[[ -z $(ask '{"kind":"status"}' --reuid=nobody --regid=jarvis --clear-groups) ]]
journal_has '"outcome":"peer_refused"'

# An empty token file: the unit still starts and says so. Now channels can be
# set without a connection; they are stored privately and survive a restart.
: > "$fixture/discord-token"
start
check_status "$(ask '{"kind":"status"}' "${core[@]}")" no_credentials '["no_credentials"]' '[]'
[[ $(ask '{"kind":"list_guilds"}' "${core[@]}") == '{"error":{"code":"no_credentials"}}' ]]
channels='[{"guild_id":"500","channel_id":"600"}]'
[[ $(ask "{\"kind\":\"set_channels\",\"channels\":$channels}" "${core[@]}") == "{\"ok\":{\"channels\":$channels}}" ]]
[[ $(stat -c '%U:%a' "$state/channels.json") == jarvis-ingest:600 ]]
start
check_status "$(ask '{"kind":"status"}' "${core[@]}")" no_credentials '["no_credentials"]' "$channels"

systemctl stop "$unit"
[[ ! -e $socket ]]
journalctl --no-pager -u "$unit" > "$fixture/journal"
if grep -Fq -- "$token" "$fixture/journal"; then
    echo "the token reached the journal" >&2
    exit 1
fi
echo 'Signal ingest systemd regression passed'
