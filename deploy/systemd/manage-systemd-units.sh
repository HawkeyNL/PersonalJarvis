#!/usr/bin/env bash
# Validate, install, compare and restore the fixed set of release-owned Jarvis
# systemd units. This root-only helper never accepts a unit name from a caller.
set -euo pipefail

readonly systemd_root=${JARVIS_SYSTEMD_ROOT:-/etc/systemd/system}
readonly releases_root=${JARVIS_RELEASES_ROOT:-/opt/jarvis/releases}
readonly polkit_root=${JARVIS_POLKIT_ROOT:-/usr/share/polkit-1/actions}
readonly device_policy=com.hawkeynl.jarvis.devices.policy
readonly policy_storage_helper="$(cd -- "$(dirname -- "$0")" && pwd)/jarvis-model-policy-storage"
readonly -a managed_units=(
    jarvis-core.service
    jarvis-config-broker.service
    jarvis-codex-broker.service
    jarvis-codex.service
    jarvis-opensandbox.service
    jarvis-surrealdb.service
    jarvis-updater.service
    jarvis-updater.timer
    jarvis-private-agent-updater.service
    jarvis-private-agent-updater.timer
    jarvis-model-catalog.service
    jarvis-model-catalog.timer
    jarvis-laya.service
    jarvis-laya.socket
    jarvis-claude.service
    jarvis-claude.socket
    jarvis-codex-chat.service
    jarvis-codex-chat.socket
    jarvis-backup.service
    jarvis-backup.timer
    jarvis-housekeeping.service
    jarvis-housekeeping.timer
    jarvis-ibkr-broker.service
    jarvis-page-reader.service
    jarvis-copier-broker.service
    jarvis-signal-ingest.service
)
# One capability: Core needs both services, so a release ships both or neither.
readonly -a copier_binaries=(jarvis-copier-broker jarvis-signal-ingest)

subscription_capability() {
    local release=$1
    if ! jq -e '.tooling | has("subscription_workers")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.subscription_workers == 1 and (.tooling.subscription_workers | type) == "number" and .tooling.systemd_units == 1' "$release/release.json" >/dev/null ||
        fail "unsupported subscription-worker capability"
    echo 1
}

codex_chat_capability() {
    local release=$1
    if ! jq -e '.tooling | has("codex_chat_worker")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.codex_chat_worker == 1 and (.tooling.codex_chat_worker | type) == "number" and .tooling.systemd_units == 1' "$release/release.json" >/dev/null ||
        fail "unsupported Codex chat worker capability"
    echo 1
}

ibkr_broker_capability() {
    local release=$1
    if ! jq -e '.tooling | has("ibkr_broker")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.ibkr_broker == 1 and (.tooling.ibkr_broker | type) == "number" and .tooling.systemd_units == 1' "$release/release.json" >/dev/null ||
        fail "unsupported IBKR broker capability"
    echo 1
}

page_reader_capability() {
    local release=$1
    if ! jq -e '.tooling | has("page_reader")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.page_reader == 1 and (.tooling.page_reader | type) == "number" and .tooling.systemd_units == 1' "$release/release.json" >/dev/null ||
        fail "unsupported page reader capability"
    echo 1
}

signal_copier_capability() {
    local release=$1
    if ! jq -e '.tooling | has("signal_copier")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.signal_copier == 1 and (.tooling.signal_copier | type) == "number" and .tooling.systemd_units == 1' "$release/release.json" >/dev/null ||
        fail "unsupported signal copier capability"
    echo 1
}

laya_capability() {
    local release=$1
    if ! jq -e '.tooling | has("laya_runtime")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.laya_runtime == 1 and (.tooling.laya_runtime | type) == "number" and .tooling.systemd_units == 1' "$release/release.json" >/dev/null ||
        fail "unsupported Laya runtime capability"
    echo 1
}

catalog_capability() {
    local release=$1
    if ! jq -e '.tooling | has("model_catalog")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.model_catalog == 1 and (.tooling.model_catalog | type) == "number" and .tooling.admin_helpers == 1 and .tooling.model_policy_directory == 1 and .tooling.systemd_units == 1' "$release/release.json" >/dev/null ||
        fail "unsupported model-catalog capability"
    echo 1
}

backup_capability() {
    local release=$1
    if ! jq -e '.tooling | has("backup_timer")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.backup_timer == 1 and (.tooling.backup_timer | type) == "number" and .tooling.admin_helpers == 1 and .tooling.systemd_units == 1' "$release/release.json" >/dev/null ||
        fail "unsupported backup-timer capability"
    echo 1
}

housekeeping_capability() {
    local release=$1
    if ! jq -e '.tooling | has("housekeeping_timer")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.housekeeping_timer == 1 and (.tooling.housekeeping_timer | type) == "number" and .tooling.admin_helpers == 1 and .tooling.systemd_units == 1' "$release/release.json" >/dev/null ||
        fail "unsupported housekeeping-timer capability"
    echo 1
}

unit_required() {
    case $2 in
        jarvis-backup.service|jarvis-backup.timer)
            [[ $(backup_capability "$1") == 1 ]] ;;
        jarvis-housekeeping.service|jarvis-housekeeping.timer)
            [[ $(housekeeping_capability "$1") == 1 ]] ;;
        jarvis-model-catalog.service|jarvis-model-catalog.timer)
            [[ $(catalog_capability "$1") == 1 ]] ;;
        jarvis-laya.service|jarvis-laya.socket)
            [[ $(laya_capability "$1") == 1 ]] ;;
        jarvis-claude.service|jarvis-claude.socket)
            [[ $(subscription_capability "$1") == 1 ]] ;;
        jarvis-codex-chat.service|jarvis-codex-chat.socket)
            [[ $(codex_chat_capability "$1") == 1 ]] ;;
        jarvis-ibkr-broker.service)
            [[ $(ibkr_broker_capability "$1") == 1 ]] ;;
        jarvis-page-reader.service)
            [[ $(page_reader_capability "$1") == 1 ]] ;;
        jarvis-copier-broker.service|jarvis-signal-ingest.service)
            [[ $(signal_copier_capability "$1") == 1 ]] ;;
        *) return 0 ;;
    esac
}

fail() { echo "jarvis systemd units: $*" >&2; exit 1; }
usage() {
    echo "usage: $0 validate-artifacts|validate-release|check-installed|install|restore RELEASE [BACKUP_DIR]" >&2
    exit 64
}

policy_capability() {
    local release=$1
    if ! jq -e '.tooling | has("model_policy_directory")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.model_policy_directory == 1 and (.tooling.model_policy_directory | type) == "number"' \
        "$release/release.json" >/dev/null || fail "unsupported model-policy directory capability"
    echo directory
}

validate_policy_storage_artifact() {
    local release=$1 mode matches
    [[ $(policy_capability "$release") == directory ]] || return 0
    [[ -f $release/jarvis-model-policy-storage && ! -L $release/jarvis-model-policy-storage && -x $release/jarvis-model-policy-storage ]] ||
        fail "model-policy migration helper is missing or unsafe"
    mode=$(stat -c '%a' "$release/jarvis-model-policy-storage")
    (( (8#$mode & 0022) == 0 )) || fail "model-policy migration helper is writable by non-owner"
    matches=$(awk '$2 == "jarvis-model-policy-storage" {n++} END {print n+0}' "$release/artifact-binaries.sha256")
    [[ $matches == 1 ]] || fail "model-policy migration helper is not uniquely checksum-bound"
}

prepare_policy_layout() {
    local release=$1 backup=$2 target previous active expected=legacy
    target=$(policy_capability "$release") || return 1
    # Historical managers/releases did not ship this helper. Do not invent a
    # migration for them. The new updater selects the current verified manager
    # when downgrading to such a release.
    if [[ ! -e $policy_storage_helper ]]; then
        [[ $target == legacy ]] || fail "policy migration tooling is unavailable"
        return 0
    fi
    [[ -f $policy_storage_helper && ! -L $policy_storage_helper && $(stat -c '%u' "$policy_storage_helper") == 0 ]] ||
        fail "unsafe policy migration helper"
    if [[ $target == directory && ! -e /opt/jarvis/current && ! -L /opt/jarvis/current && ! -e /etc/jarvis/model-policy.json && ! -L /etc/jarvis/model-policy.json ]]; then
        "$policy_storage_helper" initialize || return 1
    fi
    previous=$("$policy_storage_helper" layout) || return 1
    if [[ -e /opt/jarvis/current || -L /opt/jarvis/current ]]; then
        [[ -L /opt/jarvis/current ]] || fail "active release is not a managed link"
        active=$(readlink -f /opt/jarvis/current) || return 1
        [[ $active == "$releases_root/"* && -d $active ]] || fail "active release escapes managed releases"
        validate_release "$active"
        expected=$(policy_capability "$active") || return 1
    fi
    [[ $previous == "$expected" ]] || fail "policy layout disagrees with active release; interrupted migration requires owner recovery"
    printf '%s\n' "$previous" > "$backup/model-policy-layout"
    # Stop both writers/readers before changing the policy location. The
    # activation caller restarts them after the complete release switch.
    if ! systemctl stop jarvis-config-broker.service jarvis-core.service; then
        systemctl start jarvis-config-broker.service jarvis-core.service || true
        return 1
    fi
    if ! "$policy_storage_helper" "select-$target"; then
        systemctl start jarvis-config-broker.service jarvis-core.service || true
        return 1
    fi
}

restore_policy_layout() {
    local backup=$1 previous
    [[ -e $backup/model-policy-layout ]] || return 0
    [[ -f $backup/model-policy-layout && ! -L $backup/model-policy-layout ]] || fail "unsafe policy rollback state"
    previous=$(<"$backup/model-policy-layout")
    [[ $previous == legacy || $previous == directory ]] || fail "invalid policy rollback layout"
    systemctl stop jarvis-config-broker.service jarvis-core.service || return 1
    "$policy_storage_helper" "select-$previous" || fail "policy rollback failed; services remain stopped"
}

test_override_allowed() {
    [[ ${JARVIS_SYSTEMD_TEST_MODE:-false} == true && ${GITHUB_ACTIONS:-false} == true ]] ||
        fail "systemd path overrides are test-only"
}

if [[ $systemd_root != /etc/systemd/system || $releases_root != /opt/jarvis/releases || $polkit_root != /usr/share/polkit-1/actions ]]; then
    test_override_allowed
fi

device_capability() {
    local release=$1
    if ! jq -e '.tooling | has("local_devices")' "$release/release.json" >/dev/null; then
        echo legacy
        return
    fi
    jq -e '.tooling.local_devices == 1 and (.tooling.local_devices | type) == "number"' \
        "$release/release.json" >/dev/null || fail "unsupported local-device capability"
    echo 1
}

validate_device_policy() {
    local release=$1 metadata matches device_version
    device_version=$(device_capability "$release") || return 1
    [[ $device_version == 1 ]] || return 0
    [[ -f $release/$device_policy && ! -L $release/$device_policy ]] || fail "device policy is missing or unsafe"
    metadata=$(stat -c '%a' "$release/$device_policy")
    (( (8#$metadata & 0022) == 0 )) || fail "device policy is writable by non-owner"
    matches=$(awk -v name="$device_policy" '$2 == name { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
    [[ $matches == 1 ]] || fail "device policy is not uniquely checksum-bound"
}

validate_policy_target() {
    local metadata target="$polkit_root/$device_policy"
    [[ ! -L $polkit_root ]] || fail "unsafe PolicyKit directory"
    if [[ -e $polkit_root ]]; then
        [[ -d $polkit_root ]] || fail "unsafe PolicyKit directory"
        metadata=$(stat -c '%u:%g:%a' "$polkit_root")
        [[ $metadata == 0:0:* ]] && (( (8#${metadata##*:} & 0022) == 0 )) || fail "unsafe PolicyKit directory ownership/mode"
    fi
    if [[ -e $target || -L $target ]]; then
        [[ -f $target && ! -L $target ]] || fail "unsafe installed device policy"
        metadata=$(stat -c '%u:%g:%a' "$target")
        [[ $metadata == 0:0:* ]] && (( (8#${metadata##*:} & 0022) == 0 )) || fail "unsafe installed device policy ownership/mode"
    fi
}

capability() {
    local release=$1
    [[ -f $release/release.json && ! -L $release/release.json ]] || fail "release manifest is missing or unsafe"
    if ! jq -e '((.tooling? | type) == "object") and (.tooling | has("systemd_units"))' \
        "$release/release.json" >/dev/null 2>&1; then
        printf 'legacy\n'
        return
    fi
    jq -e '(.tooling.systemd_units | type) == "number" and .tooling.systemd_units == 1' \
        "$release/release.json" >/dev/null 2>&1 || fail "unsupported managed-systemd capability"
    printf '1\n'
}

validate_checksum_manifest() {
    local release=$1
    [[ -f $release/artifact-binaries.sha256 && ! -L $release/artifact-binaries.sha256 ]] ||
        fail "artifact checksum manifest is missing or unsafe"
    LC_ALL=C awk '
        NF != 2 || $1 !~ /^[0-9a-f]{64}$/ ||
          $2 !~ /^[A-Za-z0-9][A-Za-z0-9._-]*$/ { exit 1 }
        seen[$2]++ { if (seen[$2] > 1) exit 1 }
        END { if (NR == 0) exit 1 }
    ' "$release/artifact-binaries.sha256" || fail "artifact checksum manifest is malformed or duplicated"
}

validate_artifacts() {
    local release=$1 unit binary path mode matches packaged expected managed_version device_version policy_version laya_version subscription_version codex_chat_version ibkr_broker_version page_reader_version signal_copier_version backup_version housekeeping_version
    managed_version=$(capability "$release") || return 1
    device_version=$(device_capability "$release") || return 1
    policy_version=$(policy_capability "$release") || return 1
    laya_version=$(laya_capability "$release") || return 1
    subscription_version=$(subscription_capability "$release") || return 1
    codex_chat_version=$(codex_chat_capability "$release") || return 1
    ibkr_broker_version=$(ibkr_broker_capability "$release") || return 1
    page_reader_version=$(page_reader_capability "$release") || return 1
    signal_copier_version=$(signal_copier_capability "$release") || return 1
    backup_version=$(backup_capability "$release") || return 1
    housekeeping_version=$(housekeeping_capability "$release") || return 1
    if jq -e '.tooling | has("codex_runtime")' "$release/release.json" >/dev/null; then
        jq -e '.tooling.codex_runtime == 1' "$release/release.json" >/dev/null || fail "unsupported Codex runtime capability"
        [[ -f $release/jarvis-codex-runtime && ! -L $release/jarvis-codex-runtime && -x $release/jarvis-codex-runtime ]] ||
            fail "Codex sandbox runtime is missing or unsafe"
        mode=$(stat -c '%a' "$release/jarvis-codex-runtime")
        (( (8#$mode & 0022) == 0 )) || fail "Codex sandbox runtime permissions are unsafe"
        matches=$(awk '$2 == "jarvis-codex-runtime" { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "Codex sandbox runtime is not uniquely checksum-bound"
    fi
    if [[ $subscription_version == 1 ]]; then
        [[ -f $release/jarvis-claude-worker && ! -L $release/jarvis-claude-worker && -x $release/jarvis-claude-worker ]] ||
            fail "Claude subscription worker is missing or unsafe"
        mode=$(stat -c '%a' "$release/jarvis-claude-worker")
        (( (8#$mode & 0022) == 0 )) || fail "Claude subscription worker permissions are unsafe"
        matches=$(awk '$2 == "jarvis-claude-worker" { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "Claude subscription worker is not uniquely checksum-bound"
    fi
    if [[ $codex_chat_version == 1 ]]; then
        [[ -f $release/jarvis-codex-chat-worker && ! -L $release/jarvis-codex-chat-worker && -x $release/jarvis-codex-chat-worker ]] ||
            fail "Codex chat worker is missing or unsafe"
        mode=$(stat -c '%a' "$release/jarvis-codex-chat-worker")
        (( (8#$mode & 0022) == 0 )) || fail "Codex chat worker permissions are unsafe"
        matches=$(awk '$2 == "jarvis-codex-chat-worker" { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "Codex chat worker is not uniquely checksum-bound"
    fi
    if [[ $ibkr_broker_version == 1 ]]; then
        [[ -f $release/jarvis-ibkr-broker && ! -L $release/jarvis-ibkr-broker && -x $release/jarvis-ibkr-broker ]] ||
            fail "IBKR broker is missing or unsafe"
        mode=$(stat -c '%a' "$release/jarvis-ibkr-broker")
        (( (8#$mode & 0022) == 0 )) || fail "IBKR broker permissions are unsafe"
        matches=$(awk '$2 == "jarvis-ibkr-broker" { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "IBKR broker is not uniquely checksum-bound"
    fi
    if [[ $page_reader_version == 1 ]]; then
        [[ -f $release/jarvis-page-reader && ! -L $release/jarvis-page-reader && -x $release/jarvis-page-reader ]] ||
            fail "page reader is missing or unsafe"
        mode=$(stat -c '%a' "$release/jarvis-page-reader")
        (( (8#$mode & 0022) == 0 )) || fail "page reader permissions are unsafe"
        matches=$(awk '$2 == "jarvis-page-reader" { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "page reader is not uniquely checksum-bound"
    fi
    if [[ $signal_copier_version == 1 ]]; then
        for binary in "${copier_binaries[@]}"; do
            [[ -f $release/$binary && ! -L $release/$binary && -x $release/$binary ]] ||
                fail "signal copier binary is missing or unsafe: $binary"
            mode=$(stat -c '%a' "$release/$binary")
            (( (8#$mode & 0022) == 0 )) || fail "signal copier binary permissions are unsafe: $binary"
            matches=$(awk -v name="$binary" '$2 == name { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
            [[ $matches == 1 ]] || fail "signal copier binary is not uniquely checksum-bound: $binary"
        done
    fi
    if [[ $laya_version == 1 ]]; then
        [[ -f $release/laya-offline.py && ! -L $release/laya-offline.py ]] || fail "Laya runtime wrapper is missing or unsafe"
        mode=$(stat -c '%a' "$release/laya-offline.py")
        (( (8#$mode & 0022) == 0 )) || fail "Laya runtime wrapper permissions are unsafe"
        matches=$(awk '$2 == "laya-offline.py" { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "Laya runtime wrapper is not uniquely checksum-bound"
        [[ -f $release/provision-laya && ! -L $release/provision-laya && -x $release/provision-laya ]] || fail "Laya provisioner is missing or unsafe"
        matches=$(awk '$2 == "provision-laya" { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "Laya provisioner is not uniquely checksum-bound"
    fi
    if [[ $backup_version == 1 ]]; then
        [[ -f $release/jarvis-backup && ! -L $release/jarvis-backup && -x $release/jarvis-backup ]] ||
            fail "backup helper is missing or unsafe"
        mode=$(stat -c '%a' "$release/jarvis-backup")
        (( (8#$mode & 0022) == 0 )) || fail "backup helper permissions are unsafe"
        matches=$(awk '$2 == "jarvis-backup" { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "backup helper is not uniquely checksum-bound"
    fi
    if [[ $housekeeping_version == 1 ]]; then
        [[ -f $release/jarvis-housekeeping && ! -L $release/jarvis-housekeeping && -x $release/jarvis-housekeeping ]] ||
            fail "housekeeping helper is missing or unsafe"
        mode=$(stat -c '%a' "$release/jarvis-housekeeping")
        (( (8#$mode & 0022) == 0 )) || fail "housekeeping helper permissions are unsafe"
        matches=$(awk '$2 == "jarvis-housekeeping" { count++ } END { print count + 0 }' "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "housekeeping helper is not uniquely checksum-bound"
    fi
    catalog_capability "$release" >/dev/null || return 1
    if [[ $managed_version != 1 ]]; then
        [[ $device_version == legacy ]] || fail "local-device capability requires managed systemd policy"
        [[ $policy_version == legacy ]] || fail "model-policy directory capability requires managed systemd policy"
        [[ $subscription_version == legacy ]] || fail "subscription workers require managed systemd policy"
        [[ $codex_chat_version == legacy ]] || fail "Codex chat worker requires managed systemd policy"
        [[ $ibkr_broker_version == legacy ]] || fail "IBKR broker requires managed systemd policy"
        [[ $page_reader_version == legacy ]] || fail "page reader requires managed systemd policy"
        [[ $signal_copier_version == legacy ]] || fail "signal copier requires managed systemd policy"
        return 0
    fi
    validate_checksum_manifest "$release"
    validate_device_policy "$release"
    validate_policy_storage_artifact "$release"
    if jq -e 'has("schema_migration")' "$release/release.json" >/dev/null; then
        # Each source fingerprint names a distinct earlier schema version, so
        # a migration to N has at most N - 1 of them. The bound grows with
        # every migration instead of a fixed cap needing a bump each time,
        # and stays small because the target itself is allowlisted.
        # Version 2 (schema 27-30) also switches the database engine between
        # exactly two immutable digests of the official SurrealDB image.
        # Version 1 (schema only) may target 28-30 without an `engine` key.
        # Regexes anchor with \A/\z (`$` matches before a trailing newline);
        # versions compare as JSON text, so only the integers 1 and 2 qualify.
        jq -e 'def sha256_hex: type == "string" and test("\\A[0-9a-f]{64}\\z");
            def surrealdb_digest: type == "string" and test("\\Asurrealdb/surrealdb@sha256:[0-9a-f]{64}\\z");
            .schema_migration | (((.version | tojson) == "2" and ((.target | tojson) as $t | ["27", "28", "29", "30"] | index($t) != null) and
            (.engine | type) == "object" and (.engine | keys) == ["from_image", "to_image"] and
            (.engine.from_image | surrealdb_digest) and (.engine.to_image | surrealdb_digest) and .engine.from_image != .engine.to_image) or
            ((.version | tojson) == "1" and (((has("engine") | not) and ((.target | tojson) as $t | ["28", "29", "30"] | index($t) != null)) or .target == 8 or .target == 9 or .target == 10 or .target == 11 or .target == 12 or .target == 13 or .target == 14 or .target == 15 or .target == 16 or .target == 17 or .target == 18 or .target == 19 or .target == 20 or .target == 21 or .target == 22 or .target == 23 or .target == 24 or .target == 25 or .target == 26))) and
            (.from_sha256 | type == "array" and length > 0) and (.from_sha256 | length) < .target and
            (.from_sha256 | all(sha256_hex))' "$release/release.json" >/dev/null || fail "unsupported schema migration declaration"
        [[ -f $release/schema-backup && ! -L $release/schema-backup && -x $release/schema-backup ]] || fail "schema backup helper is missing or unsafe"
        mode=$(stat -c '%a' "$release/schema-backup")
        (( (8#$mode & 0022) == 0 )) || fail "schema backup helper permissions are unsafe"
        matches=$(awk '$2 == "schema-backup" {n++} END {print n+0}' "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "schema backup helper is not uniquely checksum-bound"
        # An engine switch also ships its converter and the new compose file.
        if jq -e '(.schema_migration.version | tojson) == "2"' "$release/release.json" >/dev/null; then
            [[ -f $release/surrealdb-engine-migrate && ! -L $release/surrealdb-engine-migrate && -x $release/surrealdb-engine-migrate ]] ||
                fail "engine migration helper is missing or unsafe"
            [[ -f $release/surrealdb-compose.yml && ! -L $release/surrealdb-compose.yml ]] || fail "SurrealDB compose file is missing or unsafe"
            local engine_entry
            for engine_entry in surrealdb-engine-migrate surrealdb-compose.yml; do
                mode=$(stat -c '%a' "$release/$engine_entry")
                (( (8#$mode & 0022) == 0 )) || fail "$engine_entry permissions are unsafe"
                matches=$(awk -v f="$engine_entry" '$2 == f {n++} END {print n+0}' "$release/artifact-binaries.sha256")
                [[ $matches == 1 ]] || fail "$engine_entry is not uniquely checksum-bound"
            done
        fi
    fi
    [[ -f $release/manage-systemd-units && ! -L $release/manage-systemd-units && -x $release/manage-systemd-units ]] ||
        fail "managed-systemd helper is missing or unsafe"
    for helper in verify-home-node install-home-node-core; do
        [[ -f $release/$helper && ! -L $release/$helper && -x $release/$helper ]] ||
            fail "versioned Home Node helper is missing or unsafe: $helper"
    done
    [[ -f $release/ui.sh && ! -L $release/ui.sh ]] || fail "versioned terminal UI helper is missing or unsafe"
    for packaged in "$release"/systemd-*.service "$release"/systemd-*.timer "$release"/systemd-*.socket; do
        [[ -e $packaged || -L $packaged ]] || continue
        expected=false
        for unit in "${managed_units[@]}"; do
            unit_required "$release" "$unit" || continue
            [[ ${packaged##*/} == "systemd-$unit" ]] && expected=true
        done
        [[ $expected == true ]] || fail "unexpected managed unit artifact: ${packaged##*/}"
    done
    for unit in "${managed_units[@]}"; do
        unit_required "$release" "$unit" || continue
        path="$release/systemd-$unit"
        [[ -f $path && ! -L $path ]] || fail "managed unit is missing or unsafe: $unit"
        mode=$(stat -c '%a' "$path")
        (( (8#$mode & 0022) == 0 )) || fail "managed unit permissions are unsafe: $unit"
        matches=$(awk -v name="systemd-$unit" '$2 == name { count++ } END { print count + 0 }' \
            "$release/artifact-binaries.sha256")
        [[ $matches == 1 ]] || fail "managed unit is not uniquely checksum-bound: $unit"
    done
    matches=$(awk '$2 == "manage-systemd-units" { count++ } END { print count + 0 }' \
        "$release/artifact-binaries.sha256")
    [[ $matches == 1 ]] || fail "managed-systemd helper is not uniquely checksum-bound"
    matches=$(awk '$2 == "verify-home-node" { count++ } END { print count + 0 }' \
        "$release/artifact-binaries.sha256")
    [[ $matches == 1 ]] || fail "Home Node verifier is not uniquely checksum-bound"
    matches=$(awk '$2 == "install-home-node-core" { count++ } END { print count + 0 }' \
        "$release/artifact-binaries.sha256")
    [[ $matches == 1 ]] || fail "Home Node installer is not uniquely checksum-bound"
    matches=$(awk '$2 == "ui.sh" { count++ } END { print count + 0 }' \
        "$release/artifact-binaries.sha256")
    [[ $matches == 1 ]] || fail "terminal UI helper is not uniquely checksum-bound"
    (cd "$release" && sha256sum --check --strict artifact-binaries.sha256 >/dev/null) ||
        fail "release artifact checksum verification failed"
}

validate_release() {
    local release=$1 entry helper binary metadata
    validate_artifacts "$release"
    if [[ $(policy_capability "$release") == directory ]]; then
        [[ $(stat -c '%u:%g' "$release/jarvis-model-policy-storage") == 0:0 ]] || fail "policy migration helper is not root-owned"
    fi
    if [[ $(device_capability "$release") == 1 ]]; then
        [[ $(stat -c '%u:%g' "$release/$device_policy") == 0:0 ]] || fail "device policy is not root-owned"
    fi
    if [[ $(laya_capability "$release") == 1 ]]; then
        [[ $(stat -c '%u:%g' "$release/laya-offline.py") == 0:0 ]] || fail "Laya runtime wrapper is not root-owned"
        metadata=$(stat -c '%u:%g:%a' "$release/provision-laya")
        [[ $metadata == 0:0:* ]] && (( (8#${metadata##*:} & 0022) == 0 && (8#${metadata##*:} & 0111) != 0 )) || fail "Laya provisioner permissions are unsafe"
    fi
    if [[ $(backup_capability "$release") == 1 ]]; then
        [[ $(stat -c '%u:%g' "$release/jarvis-backup") == 0:0 ]] || fail "backup helper is not root-owned"
    fi
    if [[ $(ibkr_broker_capability "$release") == 1 ]]; then
        [[ $(stat -c '%u:%g' "$release/jarvis-ibkr-broker") == 0:0 ]] || fail "IBKR broker is not root-owned"
    fi
    if [[ $(page_reader_capability "$release") == 1 ]]; then
        [[ $(stat -c '%u:%g' "$release/jarvis-page-reader") == 0:0 ]] || fail "page reader is not root-owned"
    fi
    if [[ $(signal_copier_capability "$release") == 1 ]]; then
        for binary in "${copier_binaries[@]}"; do
            [[ $(stat -c '%u:%g' "$release/$binary") == 0:0 ]] || fail "signal copier binary is not root-owned: $binary"
        done
    fi
    if [[ $(housekeeping_capability "$release") == 1 ]]; then
        [[ $(stat -c '%u:%g' "$release/jarvis-housekeeping") == 0:0 ]] || fail "housekeeping helper is not root-owned"
    fi
    if jq -e 'has("schema_migration")' "$release/release.json" >/dev/null; then
        [[ $(stat -c '%u:%g' "$release/schema-backup") == 0:0 ]] || fail "schema backup helper is not root-owned"
        if jq -e '(.schema_migration.version | tojson) == "2"' "$release/release.json" >/dev/null; then
            [[ $(stat -c '%u:%g' "$release/surrealdb-engine-migrate") == 0:0 && \
                $(stat -c '%u:%g' "$release/surrealdb-compose.yml") == 0:0 ]] || fail "engine switch files are not root-owned"
        fi
    fi
    [[ $(capability "$release") == 1 ]] || return 0
    entry=$(find "$release" -maxdepth 1 -type f -name 'systemd-*' \
        \( ! -user root -o ! -group root -o -perm /022 \) -printf '%f (%y %u:%g %m)\n' -quit)
    [[ -z $entry ]] || fail "managed unit tree has unsafe ownership, permissions, or links: $entry"
    for helper in manage-systemd-units verify-home-node install-home-node-core; do
        metadata=$(stat -c '%u:%g:%a' "$release/$helper")
        [[ $metadata == 0:0:* ]] || fail "versioned systemd tooling is not root-owned: $helper"
        (( (8#${metadata##*:} & 0022) == 0 && (8#${metadata##*:} & 0111) != 0 )) ||
            fail "versioned systemd tooling permissions are unsafe: $helper"
    done
    metadata=$(stat -c '%u:%g:%a' "$release/ui.sh")
    [[ $metadata == 0:0:* ]] || fail "versioned terminal UI helper is not root-owned"
    (( (8#${metadata##*:} & 0022) == 0 )) || fail "versioned terminal UI helper permissions are unsafe"
}

validate_dropins() {
    local unit directory file metadata line key
    local -a files=()
    for unit in "${managed_units[@]}"; do
        directory="$systemd_root/$unit.d"
        [[ ! -e $directory && ! -L $directory ]] && continue
        [[ -d $directory && ! -L $directory ]] || fail "unsafe drop-in directory for $unit"
        metadata=$(stat -c '%u:%g:%a' "$directory")
        [[ $metadata == 0:0:* ]] || fail "drop-in directory is not root-owned: $directory"
        (( (8#${metadata##*:} & 0022) == 0 )) || fail "drop-in directory is group/world writable: $directory"
        files=()
        mapfile -d '' files < <(find "$directory" -mindepth 1 -maxdepth 1 -name '*.conf' -print0 | LC_ALL=C sort -z)
        for file in "${files[@]}"; do
            [[ -f $file && ! -L $file ]] || fail "unsafe drop-in for $unit: $file"
            metadata=$(stat -c '%u:%g:%a' "$file")
            [[ $metadata == 0:0:* ]] || fail "drop-in is not root-owned: $file"
            (( (8#${metadata##*:} & 0022) == 0 )) || fail "drop-in is group/world writable: $file"
            while IFS= read -r line || [[ -n $line ]]; do
                line=${line#${line%%[![:space:]]*}}
                [[ -z $line || $line == \#* || $line == \;* || $line == \[* ]] && continue
                key=${line%%=*}
                key=${key%${key##*[![:space:]]}}
                case $key in
                    Type|RemainAfterExit|ExecStart|ExecStartPre|ExecStartPost|ExecReload|ExecStop|User|Group|SupplementaryGroups|DynamicUser|Environment|EnvironmentFile|WorkingDirectory|RootDirectory|RootImage|NoNewPrivileges|CapabilityBoundingSet|AmbientCapabilities|ProtectSystem|ProtectHome|ProtectControlGroups|ProtectKernelModules|ProtectKernelTunables|PrivateTmp|PrivateDevices|RestrictAddressFamilies|ReadWritePaths|ReadOnlyPaths|InaccessiblePaths|BindPaths|BindReadOnlyPaths|RuntimeDirectory|RuntimeDirectoryMode|StateDirectory|StateDirectoryMode|CacheDirectory|LogsDirectory|UMask|Requires|Wants|After|Before|ConditionPathExists|Unit|OnBootSec|OnUnitActiveSec|OnCalendar|Persistent|RandomizedDelaySec|ListenStream|ListenDatagram|SocketUser|SocketGroup|SocketMode|Accept|Service|RemoveOnStop)
                        fail "conflicting release-owned directive $key in administrator drop-in $file"
                        ;;
                esac
            done < "$file"
        done
    done
}

check_installed() {
    local release=$1 unit source target metadata
    validate_release "$release"
    if [[ $(policy_capability "$release") == directory ]]; then
        "$policy_storage_helper" check-directory || fail "active release model-policy layout is not installed safely"
    fi
    [[ $(capability "$release") == 1 ]] || fail "active release does not manage systemd units"
    validate_dropins
    validate_policy_target
    if [[ $(device_capability "$release") == 1 ]]; then
        [[ $(stat -c '%a' "$polkit_root/$device_policy" 2>/dev/null) == 644 ]] && \
            cmp -s "$release/$device_policy" "$polkit_root/$device_policy" || fail "installed device policy differs from active release"
    else
        [[ ! -e $polkit_root/$device_policy ]] || fail "legacy release has incompatible device policy installed"
    fi
    for unit in "${managed_units[@]}"; do
        source="$release/systemd-$unit"
        target="$systemd_root/$unit"
        if ! unit_required "$release" "$unit"; then
            [[ ! -e $target && ! -L $target ]] || fail "legacy release has incompatible managed unit installed: $unit"
            continue
        fi
        [[ -f $target && ! -L $target ]] || fail "installed managed unit is missing or unsafe: $unit"
        metadata=$(stat -c '%u:%g:%a' "$target")
        [[ $metadata == 0:0:644 ]] || fail "installed managed unit permissions differ from release policy: $unit"
        cmp -s -- "$source" "$target" || fail "installed managed unit differs from active release: $unit"
    done
}

install_units() {
    local release=$1 backup=$2 unit source target staged
    local -a staged_units=()
    validate_release "$release"
    [[ $(capability "$release") == 1 ]] || fail "target release does not manage systemd units"
    validate_dropins
    validate_policy_target
    [[ -d $backup && ! -L $backup && $(stat -c '%u:%g:%a' "$backup") == 0:0:700 ]] ||
        fail "unit rollback directory is unsafe"
    if [[ -f $polkit_root/$device_policy ]]; then
        install -o root -g root -m 0644 "$polkit_root/$device_policy" "$backup/$device_policy"
        printf 'present\n' > "$backup/device-policy-state"
    else
        printf 'absent\n' > "$backup/device-policy-state"
    fi
    install -d -o root -g root -m 0755 "$systemd_root"
    : > "$backup/state"
    chmod 0600 "$backup/state"
    for unit in "${managed_units[@]}"; do
        target="$systemd_root/$unit"
        if [[ -e $target || -L $target ]]; then
            [[ -f $target && ! -L $target ]] || fail "installed managed unit is not a regular file: $unit"
            metadata=$(stat -c '%u:%g:%a' "$target")
            [[ $metadata == 0:0:* ]] || fail "installed managed unit is not root-owned: $unit"
            (( (8#${metadata##*:} & 0022) == 0 )) || fail "installed managed unit permissions are unsafe: $unit"
            install -o root -g root -m 0644 "$target" "$backup/$unit"
            printf '%s present\n' "$unit" >> "$backup/state"
        else
            printf '%s absent\n' "$unit" >> "$backup/state"
        fi
    done
    for unit in "${managed_units[@]}"; do
        unit_required "$release" "$unit" || continue
        source="$release/systemd-$unit"
        staged="$systemd_root/.$unit.jarvis-new"
        rm -f -- "$staged"
        if ! install -o root -g root -m 0644 "$source" "$staged"; then
            ((${#staged_units[@]} == 0)) || rm -f -- "${staged_units[@]}"
            fail "could not stage managed unit: $unit"
        fi
        staged_units+=("$staged")
    done
    if ! prepare_policy_layout "$release" "$backup"; then
        rm -f -- "${staged_units[@]}"
        fail "policy layout preparation failed; release not activated"
    fi
    for unit in "${managed_units[@]}"; do
        if ! unit_required "$release" "$unit"; then
            rm -f -- "$systemd_root/$unit"
            continue
        fi
        if ! mv -Tf "$systemd_root/.$unit.jarvis-new" "$systemd_root/$unit"; then
            rm -f -- "${staged_units[@]}"
            rollback_install "$backup" || fail "managed unit replacement failed; rollback is incomplete"
            fail "managed unit replacement failed; prior units restored"
        fi
    done
    if ! (install_device_policy "$release") || ! (check_installed "$release"); then
        rollback_install "$backup" || fail "installed unit verification failed; rollback is incomplete"
        fail "installed unit verification failed; prior units restored"
    fi
}

# Restore what the backup records, then reload systemd and restart the services
# prepare_policy_layout stopped, even when part of the restore failed. Older
# updaters neither reload nor restart after a failed install.
rollback_install() {
    local backup=$1 status=0
    restore_units "$backup" || status=1
    systemctl daemon-reload || status=1
    if [[ -e $backup/model-policy-layout ]]; then
        systemctl start jarvis-config-broker.service jarvis-core.service || status=1
    fi
    return "$status"
}

# Every step is checked explicitly: callers may run this where errexit is off.
# Identical installed bytes need no write, so a sandbox that cannot write the
# PolicyKit directory does not block a release with an unchanged policy.
install_policy_file() {
    local source=$1 target="$polkit_root/$device_policy" staged
    if [[ -f $target && ! -L $target && $(stat -c '%u:%g:%a' "$target") == 0:0:644 ]] && cmp -s -- "$source" "$target"; then
        return 0
    fi
    [[ -d $polkit_root ]] || install -d -o root -g root -m 0755 "$polkit_root" || return 1
    staged=$(mktemp "$polkit_root/.jarvis-device-policy.XXXXXXXX") || return 1
    if ! install -o root -g root -m 0644 "$source" "$staged" || ! mv -Tf "$staged" "$target"; then
        rm -f -- "$staged"
        return 1
    fi
}

install_device_policy() {
    local release=$1
    if [[ $(device_capability "$release") == 1 ]]; then
        install_policy_file "$release/$device_policy"
    else
        rm -f -- "$polkit_root/$device_policy"
    fi
}

# Units are restored before the device policy, and a device policy failure is
# reported only after every unit has been restored.
restore_units() {
    local backup=$1 unit state staged restored=true
    [[ -d $backup && ! -L $backup && -f $backup/state && ! -L $backup/state ]] ||
        fail "unit rollback state is unavailable"
    restore_policy_layout "$backup" || fail "policy rollback failed; services remain stopped"
    for unit in "${managed_units[@]}"; do
        read -r _ state < <(awk -v unit="$unit" '$1 == unit { print; exit }' "$backup/state")
        case $state in
            present)
                [[ -f $backup/$unit && ! -L $backup/$unit ]] || fail "unit rollback file is missing: $unit"
                staged="$systemd_root/.$unit.jarvis-restore"
                if ! install -o root -g root -m 0644 "$backup/$unit" "$staged" || ! mv -Tf "$staged" "$systemd_root/$unit"; then
                    rm -f -- "$staged"
                    restored=false
                fi
                ;;
            absent) rm -f -- "$systemd_root/$unit" || restored=false ;;
            *) fail "unit rollback state is malformed: $unit" ;;
        esac
    done
    if [[ -f $backup/device-policy-state && ! -L $backup/device-policy-state ]]; then
        case $(<"$backup/device-policy-state") in
            present)
                [[ -f $backup/$device_policy && ! -L $backup/$device_policy ]] && (validate_policy_target) &&
                    install_policy_file "$backup/$device_policy" || restored=false
                ;;
            absent) (validate_policy_target) && rm -f -- "$polkit_root/$device_policy" || restored=false ;;
            *) restored=false ;;
        esac
    fi
    [[ $restored == true ]] || { echo "jarvis systemd units: unit or device policy rollback failed" >&2; return 1; }
}

[[ $# -ge 2 && $# -le 3 ]] || usage
command=$1
release=$2
case $command in
    validate-artifacts) [[ $# == 2 ]] || usage; validate_artifacts "$release" ;;
    validate-release) [[ $# == 2 ]] || usage; validate_release "$release" ;;
    check-installed) [[ $# == 2 ]] || usage; check_installed "$release" ;;
    install) [[ $# == 3 ]] || usage; install_units "$release" "$3" ;;
    restore) [[ $# == 3 ]] || usage; restore_units "$3" ;;
    *) usage ;;
esac
