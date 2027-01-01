#!/usr/bin/env bash
# Disposable release-format fixture for the signal copier (WEEX broker and
# Discord ingest); no credentials, network or host services.
set -euo pipefail
trap 'echo "test-signal-copier-release: failed at line $LINENO" >&2' ERR
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
units=$repo/deploy/systemd
broker=$units/jarvis-copier-broker.service
ingest=$units/jarvis-signal-ingest.service

# `! grep` does not stop a script under errexit, so absence has its own check.
absent() {
    if grep -Eq -- "$1" "${@:2}"; then
        echo "unexpected match for: $1" >&2
        exit 1
    fi
}

# Both units: own identity, a Core-connectable socket directory and the same
# hardening.
check_unit() {
    local service=$1 name=$2 user=$3 directive
    grep -Fxq "User=$user" "$service"
    grep -Fxq "Group=$user" "$service"
    grep -Fxq "ExecStart=/opt/jarvis/current/$name" "$service"
    grep -Fxq "ExecStartPre=+/usr/bin/install -d -o $user -g jarvis -m 2750 /run/$name" "$service"
    [[ $(grep '^ReadWritePaths=' "$service") == "ReadWritePaths=-/run/$name" ]]
    grep -Fxq "StateDirectory=$name" "$service"
    for directive in StateDirectoryMode=0700 UMask=0117 NoNewPrivileges=true CapabilityBoundingSet= \
        LockPersonality=true RestrictSUIDSGID=true PrivateTmp=true PrivateDevices=true \
        ProtectHome=true ProtectSystem=strict ProtectControlGroups=true ProtectKernelModules=true \
        ProtectKernelTunables=true ProtectKernelLogs=true ProtectClock=true ProtectHostname=true \
        ProtectProc=invisible ProcSubset=pid PrivatePIDs=true RemoveIPC=true RestrictRealtime=true \
        RestrictNamespaces=true SystemCallArchitectures=native SystemCallFilter=@system-service \
        'SystemCallFilter=~@privileged @resources' MemoryDenyWriteExecute=true NoExecPaths=/ \
        'ExecPaths=/opt/jarvis/releases /usr/lib/x86_64-linux-gnu -/usr/lib64' \
        'RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6' IPAddressAllow=127.0.0.53 \
        SocketBindDeny=any LimitCORE=0 TasksMax=64 MemoryMax=256M Restart=on-failure \
        StartLimitIntervalSec=300 StartLimitBurst=5; do
        grep -Fxq -- "$directive" "$service"
    done
    for range in localhost link-local multicast 10.0.0.0/8 100.64.0.0/10 172.16.0.0/12 \
        192.168.0.0/16 fc00::/7; do
        grep -Eq "^IPAddressDeny=(.* )?${range//./\\.}( |\$)" "$service"
    done
    [[ $(grep -c '^IPAddressAllow=' "$service") == 1 ]]
    grep -Eq '^InaccessiblePaths=/etc/jarvis /var/lib/jarvis ' "$service"
    absent '^(SupplementaryGroups|EnvironmentFile|RuntimeDirectory|AmbientCapabilities|DynamicUser|PassEnvironment)=' "$service"
}
check_unit "$broker" jarvis-copier-broker jarvis-copier
check_unit "$ingest" jarvis-signal-ingest jarvis-ingest

# Each unit loads only its own secrets, and neither can reach the other's
# state or socket.
[[ $(grep '^LoadCredential' "$broker" | LC_ALL=C sort) == \
'LoadCredential=trusted_device_keys:/etc/jarvis/trusted-device-keys
LoadCredential=weex-sim:/etc/jarvis/secrets/weex-sim' ]]
[[ $(grep '^LoadCredential' "$ingest") == 'LoadCredential=discord-token:/etc/jarvis/secrets/discord-token' ]]
[[ $(grep '^Environment=' "$broker") == 'Environment=JARVIS_COPIER_BROKER_CORE_PEER=jarvis' ]]
[[ $(grep '^Environment=' "$ingest") == 'Environment=JARVIS_SIGNAL_INGEST_CORE_PEER=jarvis' ]]
for path in /run/jarvis-signal-ingest /var/lib/jarvis-signal-ingest; do
    grep -Eq "^InaccessiblePaths=.* -$path( |\$)" "$broker"
done
for path in /run/jarvis-copier-broker /var/lib/jarvis-copier-broker; do
    grep -Eq "^InaccessiblePaths=.* -$path( |\$)" "$ingest"
done

# Simulation only: no directive loads a live key or turns live trading on.
absent '^[^#].*(weex-live|weex-prod|JARVIS_COPIER_LIVE_ENABLED)' "$broker" "$ingest"

# Install and update create the identities but never enable or start a copier
# service; `try-restart` of a running one is allowed. This sees only a literal
# unit name on the same line as systemctl; the updater, which uses a variable,
# is also checked by what it runs in test-update-core-release.sh.
grep -Fq 'for copier_user in jarvis-copier jarvis-ingest; do' "$units/install-home-node-core.sh"
starts='systemctl (.* )?(enable|reenable|start|restart) .*jarvis-(copier-broker|signal-ingest)'
for command in 'enable --now' start restart '--no-block start'; do
    grep -Eq "$starts" <<< "systemctl $command jarvis-copier-broker.service"
done
absent "$starts" <(echo 'systemctl try-restart jarvis-signal-ingest.service')
absent "$starts" \
    "$units/install-home-node-core.sh" "$units/update-core-release.sh" "$units/manage-systemd-units.sh"

fixture=$(mktemp -d /tmp/jarvis-signal-copier-release.XXXXXXXX)
trap 'rm -rf -- "$fixture"' EXIT
stub=$fixture/stub
printf '#!/usr/bin/env bash\nexit 0\n' > "$stub"
chmod 0755 "$stub"
# systemd-analyze also checks that ExecStart exists: verify copies whose only
# change is a disposable executable in place of the release binary.
for name in jarvis-copier-broker jarvis-signal-ingest; do
    sed "s#^ExecStart=/opt/jarvis/current/$name\$#ExecStart=$stub#" \
        "$units/$name.service" > "$fixture/$name.service"
    verified=true
    verification=$(systemd-analyze verify "$fixture/$name.service" 2>&1) || verified=false
    # An ignored directive is only a warning with exit code 0, so any output
    # fails, except two lines of a local sandbox and the one directive that
    # systemd before 257 (the CI runner) does not know; the Home Node has 259.
    residual=$(sed \
        -e "/^[^ ]*\/$name\.service:[0-9]*: Unknown key name 'PrivatePIDs' in section 'Service', ignoring\.\$/d" \
        -e '/^Failed to turn off SO_PASSRIGHTS on user lookup socket, ignoring: Operation not permitted$/d' \
        -e '/^Failed to enable SO_PASSCRED on handoff timestamp socket: Operation not permitted$/d' <<< "$verification")
    [[ -z $residual && ( $verified == true || -n $verification ) ]] || {
        printf 'systemd-analyze verify failed for %s:\n%s\n' "$name" "$verification" >&2
        exit 1
    }
    [[ $verified == true ]] ||
        echo 'systemd-analyze verify restricted by local sandbox; static unit checks completed'
done

release=$fixture/release
mkdir -p "$release"
install -m 0755 "$units/manage-systemd-units.sh" "$release/manage-systemd-units"
for helper in verify-home-node install-home-node-core jarvis-copier-broker jarvis-signal-ingest; do
    install -m 0755 "$stub" "$release/$helper"
done
printf '# fixture\n' > "$release/ui.sh"
for unit in jarvis-core.service jarvis-config-broker.service jarvis-codex-broker.service \
    jarvis-codex.service jarvis-opensandbox.service jarvis-surrealdb.service \
    jarvis-updater.service jarvis-updater.timer jarvis-private-agent-updater.service \
    jarvis-private-agent-updater.timer jarvis-copier-broker.service jarvis-signal-ingest.service; do
    install -m 0644 "$units/$unit" "$release/systemd-$unit"
done
# Bind whatever is present, so a missing file is refused for being missing.
checksums() {
    (
        cd "$release"
        files=(manage-systemd-units verify-home-node install-home-node-core ui.sh systemd-*)
        for name in jarvis-copier-broker jarvis-signal-ingest; do
            [[ ! -e $name ]] || files+=("$name")
        done
        sha256sum "${files[@]}" > artifact-binaries.sha256
    )
}
rejected() {
    if "$release/manage-systemd-units" validate-artifacts "$release" >"$fixture/log" 2>&1; then
        echo "$1 was accepted" >&2; exit 1
    fi
    grep -Fq -- "$2" "$fixture/log" || {
        echo "$1 was rejected for the wrong reason" >&2
        cat "$fixture/log" >&2
        exit 1
    }
}
declared='{"tooling":{"systemd_units":1,"signal_copier":1}}'
checksums
printf '%s\n' "$declared" > "$release/release.json"
"$release/manage-systemd-units" validate-artifacts "$release"

printf '{"tooling":{"systemd_units":1}}\n' > "$release/release.json"
rejected 'an undeclared signal copier' 'unexpected managed unit artifact: systemd-jarvis-copier-broker.'
for tooling in '"systemd_units":1,"signal_copier":2' '"systemd_units":1,"signal_copier":"1"' '"signal_copier":1'; do
    printf '{"tooling":{%s}}\n' "$tooling" > "$release/release.json"
    rejected "the capability $tooling" 'unsupported signal copier capability'
done

printf '%s\n' "$declared" > "$release/release.json"
for name in jarvis-copier-broker jarvis-signal-ingest; do
    printf '# tamper\n' >> "$release/$name"
    rejected "a tampered $name" 'release artifact checksum verification failed'
    install -m 0755 "$stub" "$release/$name"
    chmod 0777 "$release/$name"
    checksums
    rejected "a world-writable $name" "signal copier binary permissions are unsafe: $name"
    rm -- "$release/$name"
    checksums
    rejected "a missing $name" "signal copier binary is missing or unsafe: $name"
    install -m 0755 "$stub" "$release/$name"
    mv -- "$release/systemd-$name.service" "$fixture/saved-service"
    checksums
    rejected "a missing $name unit" "managed unit is missing or unsafe: $name.service"
    mv -- "$fixture/saved-service" "$release/systemd-$name.service"
    checksums
done
"$release/manage-systemd-units" validate-artifacts "$release"

# A release from before the copier stays valid without it.
for name in jarvis-copier-broker jarvis-signal-ingest; do
    rm -- "$release/$name" "$release/systemd-$name.service"
done
checksums
printf '{"tooling":{"systemd_units":1}}\n' > "$release/release.json"
"$release/manage-systemd-units" validate-artifacts "$release"
echo 'Signal copier release tests passed'
