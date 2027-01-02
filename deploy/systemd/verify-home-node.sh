#!/usr/bin/env bash
# Read-only post-install verification for the first, local-only Home Node run.
# It never changes firewall, router, service state, configuration, or releases.
set -euo pipefail
if [[ -r /usr/local/libexec/jarvis/ui.sh ]]; then
    # shellcheck disable=SC1091 # installed root-owned helper
    source /usr/local/libexec/jarvis/ui.sh
else
    repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
    # shellcheck disable=SC1091 # dynamic repository root
    source "$repo_dir/deploy/lib/ui.sh"
fi

failures=0
passed=0
check() {
    local label=$1
    shift
    if "$@"; then
        ui_success "$label"
        passed=$((passed + 1))
    else
        ui_error "$label"
        failures=$((failures + 1))
    fi
}
expect_mode() {
    local path=$1 expected=$2 actual
    actual=$(stat -c '%U:%G:%a' "$path" 2>/dev/null || true)
    [[ $actual == "$expected" ]]
}
# Owner opt-in or running; `is-enabled` alone also accepts static units.
unit_in_use() {
    systemctl is-active --quiet "$1" && return 0
    case $(systemctl is-enabled "$1" 2>/dev/null) in
        enabled|enabled-runtime) return 0 ;;
    esac
    return 1
}
copier_identity_valid() {
    [[ $(systemctl show -p User --value "$1") == "$2" && $(systemctl show -p Group --value "$1") == "$2" ]]
}
copier_run=/run
copier_groups_valid() { [[ $(id -nG "$1") == "$1" ]]; }
copier_socket_valid() {
    local socket=$1 user=$2
    [[ -d ${socket%/*} && ! -L ${socket%/*} && -S $socket && ! -L $socket ]] &&
        expect_mode "${socket%/*}" "$user:jarvis:2750" && expect_mode "$socket" "$user:jarvis:660"
}
# Optional and owner-enabled. Not enabled is fine; a running service must keep
# its identity and socket boundary; enabled without running is a warning,
# because the rest of the Home Node is not affected.
check_copier_service() {
    local label=$1 name=$2 user=$3 socket=$copier_run/$2/$4 stopped=$5 credential=$6
    if systemctl is-active --quiet "$name.service"; then
        check "$label uses its own identity and group" copier_identity_valid "$name.service" "$user"
        check "$label identity has no extra group access" copier_groups_valid "$user"
        check "$label socket is private to Core's group" copier_socket_valid "$socket" "$user"
        ui_detail "$label: active (optional; simulation only)"
    elif unit_in_use "$name.service" && ! getent passwd "$user" >/dev/null; then
        ui_warning "$label is enabled but cannot run: the service account $user does not exist. Create it with: sudo /opt/jarvis/current/jarvis-credentials set $credential"
    elif unit_in_use "$name.service"; then
        ui_warning "$label is enabled but does not run: $stopped. See: systemctl status $name.service"
    else
        ui_detail "$label: inactive (optional)"
    fi
}
codex_chat_and_coding_apart() {
    local chat=false unit
    for unit in jarvis-codex-chat.socket jarvis-codex-chat.service; do
        unit_in_use "$unit" && chat=true
    done
    $chat || return 0
    for unit in jarvis-codex.service jarvis-codex-broker.service; do
        unit_in_use "$unit" && return 1
    done
    return 0
}
managed_units_match_active_release() {
    local active manifest capability manager expected actual matches
    [[ -L /opt/jarvis/current ]] || return 1
    active=$(readlink -f /opt/jarvis/current) || return 1
    [[ $active == /opt/jarvis/releases/v* && -d $active && ! -L $active ]] || return 1
    manifest=$active/release.json
    [[ -f $manifest && ! -L $manifest ]] || return 1
    capability=$(jq -er '.tooling.systemd_units // empty' "$manifest" 2>/dev/null || true)
    if [[ -z $capability ]]; then
        printf 'legacy release: managed unit integrity is unavailable\n'
        return 0
    fi
    [[ $capability == 1 ]] || return 1
    manager=$active/manage-systemd-units
    [[ -x $manager && ! -L $manager ]] || return 1
    [[ -f $active/artifact-binaries.sha256 && ! -L $active/artifact-binaries.sha256 ]] || return 1
    LC_ALL=C awk '
        NF != 2 || $1 !~ /^[0-9a-f]{64}$/ || $2 !~ /^[A-Za-z0-9][A-Za-z0-9._-]*$/ { exit 1 }
        seen[$2]++ { if (seen[$2] > 1) exit 1 }
        END { if (NR == 0) exit 1 }
    ' "$active/artifact-binaries.sha256" || return 1
    matches=$(awk '$2 == "manage-systemd-units" { count++ } END { print count + 0 }' \
        "$active/artifact-binaries.sha256")
    [[ $matches == 1 ]] || return 1
    expected=$(awk '$2 == "manage-systemd-units" { print $1 }' \
        "$active/artifact-binaries.sha256")
    actual=$(sha256sum "$manager" | awk '{print $1}')
    [[ $actual == "$expected" ]] || return 1
    if ! "$manager" check-installed "$active"; then
        printf 'Hint: sudo jarvis update --version %s\n' "${active##*/}" >&2
        return 1
    fi
}
config_broker_runtime_valid() {
    expect_mode /run/jarvis-config-broker root:jarvis:750
}
config_broker_state_valid() {
    expect_mode /var/lib/jarvis-config-broker root:jarvis:700
}
codex_broker_state_valid() {
    expect_mode /var/lib/jarvis-codex-broker jarvis-codex:jarvis:700
}
config_broker_socket_valid() {
    local socket=/run/jarvis-config-broker/broker.sock
    [[ -S $socket && ! -L $socket ]] || return 1
    expect_mode "$socket" root:jarvis:660
}
loopback_only() {
    local port=$1 line local_address
    while IFS= read -r line; do
        local_address=$(awk '{print $4}' <<<"$line")
        [[ $local_address =~ ^127\.0\.0\.1: ]] || [[ $local_address =~ ^\[::1\]: ]] || return 1
    done < <(ss -ltnH "sport = :$port")
    return 0
}
agent_bundle_valid() {
    local bundle count
    [[ -L /var/lib/jarvis/agents/current ]] || return 1
    bundle=$(readlink -f /var/lib/jarvis/agents/current) || return 1
    [[ $bundle == /var/lib/jarvis/agents/releases/* && -f $bundle/manifest.json && ! -L $bundle/manifest.json ]] || return 1
    [[ $(stat -c '%U:%G:%a' "$bundle") == root:jarvis:750 ]] || return 1
    [[ $(stat -c '%U:%G:%a' "$bundle/agents") == root:jarvis:750 ]] || return 1
    [[ $(stat -c '%U:%G:%a' "$bundle/manifest.json") == root:jarvis:640 ]] || return 1
    count=$(jq -er '.agents | length | select(. > 0)' "$bundle/manifest.json") || return 1
    printf 'agent bundle: %s (%s agents)\n' "${bundle##*/}" "$count"
}
active_bundle() {
    readlink -f /var/lib/jarvis/agents/current
}
first_agent_definition() {
    local bundle
    bundle=$(active_bundle) || return 1
    find "$bundle/agents" -maxdepth 1 -type f -name '*.json' -print -quit
}
jarvis_reads() { runuser -u jarvis -- test -r "$1"; }
jarvis_cannot_write() { runuser -u jarvis -- test ! -w "$1"; }
jarvis_cannot_create_in() {
    # shellcheck disable=SC2016 # $1 is expanded by the child shell.
    runuser -u jarvis -- bash -c '! touch -- "$1/.jarvis-permission-probe" 2>/dev/null' _ "$1"
}
# Core's TCP listener serves only health probes, so a TCP upstream is broken.
# The adapted config also covers imported files; the hostnames only need to be
# non-empty for adapt. Without caddy (or if adapt fails) fall back to the file.
caddy_not_on_core_tcp() {
    local caddyfile=/etc/caddy/Caddyfile adapted
    [[ -f $caddyfile ]] || return 1
    if command -v caddy >/dev/null 2>&1 &&
        adapted=$(env JARVIS_PUBLIC_HOSTNAME=verify.invalid JARVIS_NTFY_HOSTNAME=ntfy.invalid \
            caddy adapt --config "$caddyfile" --adapter caddyfile 2>/dev/null); then
        ! grep -Eq '"dial":"(127\.0\.0\.1|localhost|\[::1\])?:8080"' <<<"$adapted"
    else
        ! grep -Eq '^\s*(reverse_proxy|to)\s.*(127\.0\.0\.1|localhost|\[::1\]):8080(\s|$)' "$caddyfile"
    fi
}
core_tcp_serves_only_health() {
    [[ $(curl --silent --output /dev/null --write-out '%{http_code}' --max-time 5 http://127.0.0.1:8080/) == 404 ]]
}
caddy_uses_core_socket() {
    grep -Eqs '^\s*reverse_proxy\s+unix//run/jarvis-core/api\.sock(\s|$)' /etc/caddy/Caddyfile
}
jarvis_cannot_replace_current() {
    # shellcheck disable=SC2016 # $1 is expanded by the child shell.
    runuser -u jarvis -- bash -c '! ln -s releases/not-a-bundle "$1/.current-permission-probe" 2>/dev/null' _ /var/lib/jarvis/agents
}

[[ ${EUID} -eq 0 ]] || { echo "must run as root" >&2; exit 1; }
command -v ss >/dev/null 2>&1 || { echo "ss is required" >&2; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "jq is required" >&2; exit 1; }

ui_heading "Jarvis Home Node security verification"
ui_step "Identities and permissions"
check "jarvis service identity exists" getent passwd jarvis
check "jarvis has no Docker access" bash -c '! id -nG jarvis | tr " " "\\n" | grep -qx docker'
check "Jarvis state directory permissions" expect_mode /var/lib/jarvis jarvis:jarvis:750
check "Protected configuration permissions" expect_mode /etc/jarvis root:jarvis:750
check "Provider secret directory permissions" expect_mode /etc/jarvis/secrets root:jarvis:750
check "Protected persona permissions" expect_mode /etc/jarvis/Jarvis.md root:jarvis:640
check "Agent bundle is valid and immutable" agent_bundle_valid
ui_step "Services and network"
check "Installed Jarvis systemd units match active release" managed_units_match_active_release
check "Docker active" systemctl is-active --quiet docker.service
check "SurrealDB service active" systemctl is-active --quiet jarvis-surrealdb.service
check "Jarvis Core active" systemctl is-active --quiet jarvis-core.service
check "Updater timer enabled" systemctl is-enabled --quiet jarvis-updater.timer
check "SurrealDB is loopback-only" loopback_only 8000
check "Jarvis API is loopback-only" loopback_only 8080
check "Core API socket is protected" expect_mode /run/jarvis-core/api.sock jarvis:caddy:660
check "Caddy does not proxy to Core over TCP" caddy_not_on_core_tcp
if caddy_uses_core_socket; then
    check "Caddy reaches Core through its API socket" true
else
    ui_warning "Public ingress not configured: Caddy does not proxy to /run/jarvis-core/api.sock (deploy/caddy/README.md)"
fi
ui_step "Health and protected inputs"
check "/livez responds" curl --fail --silent --show-error --max-time 5 http://127.0.0.1:8080/livez
check "/readyz responds" curl --fail --silent --show-error --max-time 5 http://127.0.0.1:8080/readyz
check "Core TCP listener serves no API" core_tcp_serves_only_health
check "Persona readable by Core" jarvis_reads /etc/jarvis/Jarvis.md
check "Persona is read-only to Core" jarvis_cannot_write /etc/jarvis/Jarvis.md
if [[ -e /etc/jarvis/model-policy/policy.json ]]; then
    check "Model policy directory permissions" expect_mode /etc/jarvis/model-policy root:jarvis:750
    check "Model policy permissions" expect_mode /etc/jarvis/model-policy/policy.json root:jarvis:640
    check "Model policy readable by Core" jarvis_reads /etc/jarvis/model-policy/policy.json
    check "Model policy read-only to Core" jarvis_cannot_write /etc/jarvis/model-policy/policy.json
fi
if [[ -e /etc/jarvis/model-policy/routing.json ]]; then
    check "Model routing permissions" expect_mode /etc/jarvis/model-policy/routing.json root:jarvis:640
    check "Model routing readable by Core" jarvis_reads /etc/jarvis/model-policy/routing.json
    check "Model routing read-only to Core" jarvis_cannot_write /etc/jarvis/model-policy/routing.json
fi
if [[ -e /etc/jarvis/huggingface-catalog.json ]]; then
    check "Hugging Face catalog permissions" expect_mode /etc/jarvis/huggingface-catalog.json root:jarvis:640
    check "Hugging Face catalog readable by Core" jarvis_reads /etc/jarvis/huggingface-catalog.json
    check "Hugging Face catalog read-only to Core" jarvis_cannot_write /etc/jarvis/huggingface-catalog.json
fi
if [[ -e /etc/jarvis/trusted-device-keys || -L /etc/jarvis/trusted-device-keys ]]; then
    check "Trusted device keys permissions" expect_mode /etc/jarvis/trusted-device-keys root:jarvis:640
    check "Trusted device keys read-only to Core" jarvis_cannot_write /etc/jarvis/trusted-device-keys
fi
check "Pricing registry permissions" expect_mode /etc/jarvis/pricing-registry.json root:jarvis:640
check "Pricing registry readable by Core" jarvis_reads /etc/jarvis/pricing-registry.json
check "Pricing registry read-only to Core" jarvis_cannot_write /etc/jarvis/pricing-registry.json
check "Agent manifest readable by Core" jarvis_reads /var/lib/jarvis/agents/current/manifest.json
check "Agent bundle is not writable by jarvis" jarvis_cannot_create_in "$(active_bundle)"
check "Agent activation cannot be replaced by jarvis" jarvis_cannot_replace_current
ui_step "Secrets and optional services"
check "Docker socket is unreadable by jarvis" runuser -u jarvis -- test ! -r /var/run/docker.sock
check "Root SurrealDB credentials are unreadable" runuser -u jarvis -- test ! -r /etc/jarvis/surrealdb.env
check "Privileged broker service is active" systemctl is-active --quiet jarvis-config-broker.service
check "Config broker runtime directory is systemd-managed" config_broker_runtime_valid
check "Config broker persistent state directory is protected" config_broker_state_valid
check "Config broker Unix socket is present and protected" config_broker_socket_valid
check "Privileged broker has no public TCP listener" bash -c '! ss -ltnp 2>/dev/null | grep -Fq jarvis-config-broker'
for provider_secret in /etc/jarvis/secrets/*.env; do
    [[ -e $provider_secret ]] || continue
    check "Provider credential permissions (${provider_secret##*/})" expect_mode "$provider_secret" root:jarvis:640
done
if [[ -e /etc/jarvis/updater.env ]]; then
    check "Updater credentials permissions" expect_mode /etc/jarvis/updater.env root:root:600
    check "Updater credentials are unreadable" runuser -u jarvis -- test ! -r /etc/jarvis/updater.env
fi
check "OpenSandbox remains disabled" bash -c '! systemctl is-enabled --quiet jarvis-opensandbox.service'
check "OpenSandbox remains inactive" bash -c '! systemctl is-active --quiet jarvis-opensandbox.service'

# Optional System-1 service is not a Core readiness dependency. If it runs,
# its local IPC/identity boundary is still mandatory; reachability degrades to
# Jev/ordinary Auto without making the Home Node unhealthy.
if systemctl is-active --quiet jarvis-laya.service; then
    check "Laya service uses its dedicated identity" bash -c \
        '[[ $(systemctl show -p User --value jarvis-laya.service) == jarvis-laya ]]'
    check "Laya socket is systemd-owned and private" bash -c \
        '[[ -S /run/jarvis-laya.sock && ! -L /run/jarvis-laya.sock && $(stat -c "%u:%G:%a" /run/jarvis-laya.sock) == 0:jarvis:660 ]]'
    check "Laya socket unit is active" systemctl is-active --quiet jarvis-laya.socket
    laya_health=$(curl --fail --silent --show-error --max-time 2 --max-filesize 4096 \
        --unix-socket /run/jarvis-laya.sock http://jarvis-laya.local/health 2>/dev/null) || laya_health=
    if jq -e '.status == "ok" and (.loaded | type) == "array" and (.device | type) == "string"' <<<"$laya_health" >/dev/null 2>&1; then
        loaded=$(jq -r '.loaded | map(select(. == "english" or . == "multilingual")) | join(",")' <<<"$laya_health")
        ui_detail "Laya classifier: running, reachable, CPU checkpoint(s): ${loaded:-none} (optional)"
    else
        ui_warning "Laya classifier is not reachable; Jev/Auto fallback remains available"
    fi
else
    ui_detail "Laya classifier: inactive (optional; Jev/Auto fallback remains available)"
fi

# The chat worker and the coding path share the one Codex login; until the
# shared-token design is re-reviewed they must never be enabled together.
check "Codex chat worker and Codex coding units are not enabled together" codex_chat_and_coding_apart
if unit_in_use jarvis-codex-broker.service; then
    check "Codex broker persistent state directory is protected" codex_broker_state_valid
fi
# Optional owner-enabled Codex chat worker: when its socket is on, the local
# IPC and identity boundary is mandatory.
if systemctl is-active --quiet jarvis-codex-chat.socket; then
    check "Codex chat worker uses the jarvis-codex login identity" bash -c \
        '[[ $(systemctl show -p User --value jarvis-codex-chat.service) == jarvis-codex ]]'
    check "Codex identity has no Docker or extra group access" bash -c \
        '[[ $(id -nG jarvis-codex) == jarvis-codex ]]'
    check "Codex login home is private" bash -c \
        '[[ -d /var/lib/jarvis-codex && ! -L /var/lib/jarvis-codex && $(stat -c "%U:%G:%a" /var/lib/jarvis-codex) == jarvis-codex:jarvis-codex:700 ]]'
    check "Codex chat socket is systemd-owned and private" bash -c \
        '[[ -S /run/jarvis-codex-chat.sock && ! -L /run/jarvis-codex-chat.sock && $(stat -c "%u:%G:%a" /run/jarvis-codex-chat.sock) == 0:jarvis:660 ]]'
    ui_detail "Codex chat worker: socket enabled (optional; subscription only)"
else
    ui_detail "Codex chat worker: inactive (optional)"
fi
# Optional owner-enabled IBKR broker: when it runs, its identity and socket
# boundary are mandatory.
if systemctl is-active --quiet jarvis-ibkr-broker.service; then
    check "IBKR broker uses its own identity and group" bash -c \
        '[[ $(systemctl show -p User --value jarvis-ibkr-broker.service) == jarvis-ibkr && $(systemctl show -p Group --value jarvis-ibkr-broker.service) == jarvis-ibkr ]]'
    check "IBKR identity has no extra group access" bash -c \
        '[[ $(id -nG jarvis-ibkr) == jarvis-ibkr ]]'
    check "IBKR broker socket is private to Core's group" bash -c \
        '[[ -d /run/jarvis-ibkr-broker && ! -L /run/jarvis-ibkr-broker && $(stat -c "%U:%G:%a" /run/jarvis-ibkr-broker) == jarvis-ibkr:jarvis:2750 && -S /run/jarvis-ibkr-broker/broker.sock && ! -L /run/jarvis-ibkr-broker/broker.sock && $(stat -c "%U:%G:%a" /run/jarvis-ibkr-broker/broker.sock) == jarvis-ibkr:jarvis:660 ]]'
    check "IBKR credential directory is root-only" bash -c \
        'dir=/etc/jarvis/secrets/ibkr-oauth; [[ -d $dir && ! -L $dir && $(stat -c "%u" "$dir") == 0 ]] && (( (8#$(stat -c "%a" "$dir") & 077) == 0 ))'
    ui_detail "IBKR broker: active (optional; read-only)"
else
    ui_detail "IBKR broker: inactive (optional)"
fi
# Optional owner-enabled page reader: when it runs, its identity and socket
# boundary are mandatory.
if systemctl is-active --quiet jarvis-page-reader.service; then
    check "Page reader uses its own identity and group" bash -c \
        '[[ $(systemctl show -p User --value jarvis-page-reader.service) == jarvis-reader && $(systemctl show -p Group --value jarvis-page-reader.service) == jarvis-reader ]]'
    check "Page reader identity has no extra group access" bash -c \
        '[[ $(id -nG jarvis-reader) == jarvis-reader ]]'
    check "Page reader socket is private to Core's group" bash -c \
        '[[ -d /run/jarvis-page-reader && ! -L /run/jarvis-page-reader && $(stat -c "%U:%G:%a" /run/jarvis-page-reader) == jarvis-reader:jarvis:2750 && -S /run/jarvis-page-reader/reader.sock && ! -L /run/jarvis-page-reader/reader.sock && $(stat -c "%U:%G:%a" /run/jarvis-page-reader/reader.sock) == jarvis-reader:jarvis:660 ]]'
    ui_detail "Page reader: active (optional; public pages only)"
else
    ui_detail "Page reader: inactive (optional)"
fi
check_copier_service 'Signal copier broker' jarvis-copier-broker jarvis-copier broker.sock \
    'open copied trades are not watched' weex-sim
check_copier_service 'Signal ingest' jarvis-signal-ingest jarvis-ingest ingest.sock \
    'no new signals are read' discord-token
# Never removed automatically: the owner deletes the retired chat login.
if getent passwd jarvis-codex-chat >/dev/null || [[ -e /var/lib/jarvis-codex-chat || -L /var/lib/jarvis-codex-chat ]]; then
    ui_warning "legacy jarvis-codex-chat identity or /var/lib/jarvis-codex-chat is no longer used and can be removed (docs/SUBSCRIPTION_WORKERS.md)"
fi

# Optional owner-enabled disk housekeeping: its record is root-written and
# world-readable so the unprivileged Core Admin App can show the last run.
if [[ -e /var/lib/jarvis-housekeeping || -L /var/lib/jarvis-housekeeping ]]; then
    check "Housekeeping state directory permissions" bash -c \
        '[[ -d /var/lib/jarvis-housekeeping && ! -L /var/lib/jarvis-housekeeping && $(stat -c "%U:%G:%a" /var/lib/jarvis-housekeeping) == root:root:755 ]]'
    if [[ -e /var/lib/jarvis-housekeeping/last-run.json || -L /var/lib/jarvis-housekeeping/last-run.json ]]; then
        check "Housekeeping last-run record permissions" bash -c \
            '[[ -f /var/lib/jarvis-housekeeping/last-run.json && ! -L /var/lib/jarvis-housekeeping/last-run.json && $(stat -c "%U:%G:%a" /var/lib/jarvis-housekeeping/last-run.json) == root:root:644 ]]'
    fi
fi
if systemctl is-enabled --quiet jarvis-housekeeping.timer 2>/dev/null; then
    ui_detail "Disk housekeeping: daily timer enabled (sudo jarvis housekeeping status)"
else
    ui_detail "Disk housekeeping: timer disabled (optional; sudo jarvis housekeeping status)"
fi

if ((failures)); then
    ui_error "Security verification: $passed passed, $failures failed. Do not enable public ingress."
    exit 1
fi
ui_success "Security verification: $passed passed, 0 failed"
ui_success "Home Node verification PASSED"
