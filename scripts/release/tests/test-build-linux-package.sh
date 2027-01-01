#!/usr/bin/env bash
# Rootless behavioral coverage for the canonical release packager. The costly
# canonical-builder stage is covered by release CI; this fixture proves that
# package mode publishes only a complete, checksum-bound admin-helper bundle.
set -euo pipefail

repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
builder="$repo_dir/scripts/release/build-linux.sh"
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT

revision=0123456789abcdef0123456789abcdef01234567

write_candidate() {
    local tag=$1 release="$fixture/candidate/jarvis-core-$1" helper unit
    mkdir -p "$release"
    for helper in jarvis-models jarvis-credentials jarvis-backup jarvis-housekeeping jarvis-model-policy-storage jarvis-claude-worker jarvis-codex-chat-worker jarvis-codex-runtime jarvis-ibkr-broker jarvis-page-reader jarvis-copier-broker jarvis-signal-ingest; do
        printf '#!/usr/bin/env bash\nprintf "%s fixture\\n"\n' "$helper" > "$release/$helper"
        chmod 0755 "$release/$helper"
    done
    cp "$repo_dir/deploy/systemd/manage-systemd-units.sh" "$release/manage-systemd-units"
    chmod 0755 "$release/manage-systemd-units"
    install -m 0755 "$repo_dir/deploy/systemd/schema-backup.sh" "$release/schema-backup"
    printf '#!/usr/bin/env bash\nexit 0\n' > "$release/verify-home-node"
    chmod 0755 "$release/verify-home-node"
    printf '#!/usr/bin/env bash\nexit 0\n' > "$release/install-home-node-core"
    chmod 0755 "$release/install-home-node-core"
    printf '# fixture terminal presentation\n' > "$release/ui.sh"
    chmod 0644 "$release/ui.sh"
    install -m 0644 "$repo_dir/deploy/systemd/laya-offline.py" "$release/laya-offline.py"
    install -m 0755 "$repo_dir/deploy/systemd/provision-laya.sh" "$release/provision-laya"
    cp "$repo_dir/jarvis-core-admin/packaging/com.hawkeynl.jarvis.devices.policy" "$release/com.hawkeynl.jarvis.devices.policy"
    chmod 0644 "$release/com.hawkeynl.jarvis.devices.policy"
    for unit in jarvis-core.service jarvis-config-broker.service jarvis-codex-broker.service \
        jarvis-codex.service jarvis-opensandbox.service jarvis-surrealdb.service \
        jarvis-updater.service jarvis-updater.timer \
        jarvis-private-agent-updater.service jarvis-private-agent-updater.timer \
        jarvis-model-catalog.service jarvis-model-catalog.timer jarvis-laya.service jarvis-laya.socket \
        jarvis-claude.service jarvis-claude.socket jarvis-codex-chat.service jarvis-codex-chat.socket \
        jarvis-backup.service jarvis-backup.timer jarvis-housekeeping.service jarvis-housekeeping.timer \
        jarvis-ibkr-broker.service jarvis-page-reader.service \
        jarvis-copier-broker.service jarvis-signal-ingest.service; do
        cp "$repo_dir/deploy/systemd/$unit" "$release/systemd-$unit"
        chmod 0644 "$release/systemd-$unit"
    done
    install -m 0644 "$repo_dir/deploy/systemd/pricing-registry.json" "$release/pricing-registry.json"
    install -m 0644 "$repo_dir/deploy/systemd/core.env.template" "$release/core.env.template"
    jq -n --arg tag "$tag" --arg revision "$revision" \
        '{tag:$tag,revision:$revision,schema_sha256:("b" * 64),schema_migration:{version:1,target:10,from_sha256:[range(9) | "a" * 64]},components:{core:"0.1.0",cli:"0.1.1",core_admin:"0.1.1"},tooling:{private_agents:1,admin_helpers:1,systemd_units:1,local_devices:1,model_policy_directory:1,model_catalog:1,laya_runtime:1,subscription_workers:1,codex_chat_worker:1,ibkr_broker:1,page_reader:1,signal_copier:1,codex_runtime:1,backup_timer:1,housekeeping_timer:1,persona_validate:1,core_env_template:1}}' \
        > "$release/release.json"
    (
        cd "$release"
        sha256sum jarvis-models jarvis-credentials jarvis-backup jarvis-housekeeping jarvis-model-policy-storage jarvis-claude-worker jarvis-codex-chat-worker jarvis-codex-runtime jarvis-ibkr-broker jarvis-page-reader jarvis-copier-broker jarvis-signal-ingest pricing-registry.json core.env.template \
            com.hawkeynl.jarvis.devices.policy \
            schema-backup laya-offline.py provision-laya \
            manage-systemd-units verify-home-node install-home-node-core ui.sh \
            systemd-*.service systemd-*.timer systemd-*.socket \
            > artifact-binaries.sha256
    )
}

tag=v9.8.7
write_candidate "$tag"
bash "$builder" package "$tag" "$revision" "$fixture"
archive="$fixture/jarvis-core-$tag-linux-x86_64.tar.gz"
[[ -f $archive ]]
# Consume the complete listing before assertions: grep -q on a pipe can close
# early and make a healthy tar fail with SIGPIPE/write error under pipefail.
tar -tzf "$archive" > "$fixture/archive-members.txt"
for member in jarvis-models jarvis-credentials jarvis-backup jarvis-housekeeping jarvis-model-policy-storage jarvis-claude-worker jarvis-codex-chat-worker jarvis-codex-runtime jarvis-ibkr-broker jarvis-page-reader jarvis-copier-broker jarvis-signal-ingest pricing-registry.json core.env.template laya-offline.py provision-laya \
    systemd-jarvis-ibkr-broker.service systemd-jarvis-page-reader.service \
    systemd-jarvis-copier-broker.service systemd-jarvis-signal-ingest.service \
    systemd-jarvis-model-catalog.service systemd-jarvis-model-catalog.timer \
    systemd-jarvis-codex-chat.service systemd-jarvis-codex-chat.socket \
    systemd-jarvis-laya.service systemd-jarvis-laya.socket \
    systemd-jarvis-claude.service systemd-jarvis-claude.socket \
    systemd-jarvis-backup.service systemd-jarvis-backup.timer \
    systemd-jarvis-housekeeping.service systemd-jarvis-housekeeping.timer \
    systemd-jarvis-config-broker.service com.hawkeynl.jarvis.devices.policy; do
    grep -Fxq "jarvis-core-$tag/$member" "$fixture/archive-members.txt" || {
        echo "release archive is missing required member: $member" >&2
        exit 1
    }
done
extracted="$fixture/extracted"
mkdir -p "$extracted"
tar -xzf "$archive" -C "$extracted"
cmp "$fixture/candidate/jarvis-core-$tag/jarvis-models" \
    "$extracted/jarvis-core-$tag/jarvis-models"
cmp "$fixture/candidate/jarvis-core-$tag/jarvis-credentials" \
    "$extracted/jarvis-core-$tag/jarvis-credentials"
cmp "$fixture/candidate/jarvis-core-$tag/jarvis-backup" \
    "$extracted/jarvis-core-$tag/jarvis-backup"
cmp "$repo_dir/deploy/systemd/pricing-registry.json" \
    "$extracted/jarvis-core-$tag/pricing-registry.json"
jq -e 'any(.models[]; .provider == "openai-api" and .model == "gpt-6-astra" and .input_per_million_usd == 10)' \
    "$extracted/jarvis-core-$tag/pricing-registry.json" >/dev/null
jq -e '.tooling.admin_helpers == 1' \
    "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.systemd_units == 1' \
    "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.model_catalog == 1' "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.laya_runtime == 1' "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.subscription_workers == 1' "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.codex_chat_worker == 1' "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.ibkr_broker == 1' "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.page_reader == 1' "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.signal_copier == 1' "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.backup_timer == 1' "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.housekeeping_timer == 1' "$extracted/jarvis-core-$tag/release.json" >/dev/null
jq -e '.tooling.core_env_template == 1' "$extracted/jarvis-core-$tag/release.json" >/dev/null
cmp "$repo_dir/deploy/systemd/core.env.template" "$extracted/jarvis-core-$tag/core.env.template"
cmp "$fixture/candidate/jarvis-core-$tag/jarvis-housekeeping" \
    "$extracted/jarvis-core-$tag/jarvis-housekeeping"
components="$fixture/jarvis-core-$tag-components.json"
(cd "$fixture" && sha256sum --check --strict "jarvis-core-$tag-components.json.sha256" >/dev/null)
jq -e --slurpfile release "$extracted/jarvis-core-$tag/release.json" \
    '.schema_sha256 == $release[0].schema_sha256 and .schema_migration == $release[0].schema_migration and
     .components == $release[0].components and (keys == ["components","revision","schema_migration","schema_sha256","tag"])' \
    "$components" >/dev/null || {
    echo "published component manifest does not carry the release schema fields" >&2
    exit 1
}

bad_tag=v9.8.8
write_candidate "$bad_tag"
rm -f -- "$fixture/candidate/jarvis-core-$bad_tag/jarvis-credentials"
if bash "$builder" package "$bad_tag" "$revision" "$fixture" \
    >"$fixture/bad.stdout" 2>"$fixture/bad.stderr"; then
    echo "release packager accepted a missing declared admin helper" >&2
    exit 1
fi
grep -Fq 'release candidate is missing executable jarvis-credentials' "$fixture/bad.stderr" || {
    echo "release packager did not explain the missing admin helper" >&2
    cat "$fixture/bad.stderr" >&2
    exit 1
}

backup_tag=v9.8.6
write_candidate "$backup_tag"
rm -f -- "$fixture/candidate/jarvis-core-$backup_tag/jarvis-backup"
if bash "$builder" package "$backup_tag" "$revision" "$fixture" \
    >"$fixture/backup.stdout" 2>"$fixture/backup.stderr"; then
    echo "release packager accepted a release without the backup helper" >&2
    exit 1
fi
grep -Fq 'release candidate is missing executable jarvis-backup' "$fixture/backup.stderr" || {
    echo "release packager did not explain the missing backup helper" >&2
    cat "$fixture/backup.stderr" >&2
    exit 1
}

bad_unit_tag=v9.8.9
write_candidate "$bad_unit_tag"
rm -f -- "$fixture/candidate/jarvis-core-$bad_unit_tag/systemd-jarvis-config-broker.service"
if bash "$builder" package "$bad_unit_tag" "$revision" "$fixture" \
    >"$fixture/bad-unit.stdout" 2>"$fixture/bad-unit.stderr"; then
    echo "release packager accepted a missing declared managed unit" >&2
    exit 1
fi
grep -Fq 'managed unit is missing or unsafe: jarvis-config-broker.service' \
    "$fixture/bad-unit.stderr"

for defect in missing tampered symlink capability missing-backup unsupported-schema oversized-migration-sources missing-migration unsafe-migration unsupported-layout missing-catalog-service missing-catalog-timer unsupported-catalog missing-laya-unit missing-laya-socket missing-laya-wrapper unsupported-laya missing-claude-worker missing-claude-socket unsupported-subscription missing-codex-chat-worker tampered-codex-chat-worker missing-codex-chat-socket unsupported-codex-chat undeclared-codex-chat missing-ibkr-broker tampered-ibkr-broker missing-ibkr-unit unsupported-ibkr-broker undeclared-ibkr-broker missing-page-reader tampered-page-reader missing-page-reader-unit unsupported-page-reader undeclared-page-reader missing-copier-broker missing-signal-ingest missing-copier-broker-unit missing-signal-ingest-unit tampered-copier-broker tampered-signal-ingest unsafe-copier-broker unsupported-signal-copier undeclared-signal-copier missing-codex-runtime tampered-codex-runtime symlink-codex-runtime unsupported-codex-runtime missing-backup-service missing-backup-timer unsupported-backup-timer undeclared-backup-timer unsafe-backup-helper missing-housekeeping-helper missing-housekeeping-service missing-housekeeping-timer unsupported-housekeeping-timer undeclared-housekeeping-timer unsafe-housekeeping-helper tampered-housekeeping-helper; do
    write_candidate v9.8.10
    policy="$fixture/candidate/jarvis-core-v9.8.10/com.hawkeynl.jarvis.devices.policy"
    case $defect in
        missing) rm -- "$policy" ;;
        tampered) printf '\n<!-- tampered -->\n' >> "$policy" ;;
        symlink) rm -- "$policy"; ln -s /dev/null "$policy" ;;
        capability)
            jq '.tooling.local_devices = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        missing-backup) rm -- "$fixture/candidate/jarvis-core-v9.8.10/schema-backup" ;;
        missing-migration) rm -- "$fixture/candidate/jarvis-core-v9.8.10/jarvis-model-policy-storage" ;;
        missing-catalog-service) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-model-catalog.service" ;;
        missing-catalog-timer) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-model-catalog.timer" ;;
        missing-laya-unit) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-laya.service" ;;
        missing-laya-socket) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-laya.socket" ;;
        missing-laya-wrapper) rm -- "$fixture/candidate/jarvis-core-v9.8.10/laya-offline.py" ;;
        missing-claude-worker) rm -- "$fixture/candidate/jarvis-core-v9.8.10/jarvis-claude-worker" ;;
        missing-codex-chat-worker) rm -- "$fixture/candidate/jarvis-core-v9.8.10/jarvis-codex-chat-worker" ;;
        tampered-codex-chat-worker) printf 'tamper\n' >> "$fixture/candidate/jarvis-core-v9.8.10/jarvis-codex-chat-worker" ;;
        missing-codex-chat-socket) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-codex-chat.socket" ;;
        unsupported-codex-chat)
            jq '.tooling.codex_chat_worker = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        undeclared-codex-chat)
            jq 'del(.tooling.codex_chat_worker)' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        missing-ibkr-broker) rm -- "$fixture/candidate/jarvis-core-v9.8.10/jarvis-ibkr-broker" ;;
        tampered-ibkr-broker) printf 'tamper\n' >> "$fixture/candidate/jarvis-core-v9.8.10/jarvis-ibkr-broker" ;;
        missing-ibkr-unit) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-ibkr-broker.service" ;;
        unsupported-ibkr-broker)
            jq '.tooling.ibkr_broker = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        undeclared-ibkr-broker)
            jq 'del(.tooling.ibkr_broker)' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        missing-page-reader) rm -- "$fixture/candidate/jarvis-core-v9.8.10/jarvis-page-reader" ;;
        tampered-page-reader) printf 'tamper\n' >> "$fixture/candidate/jarvis-core-v9.8.10/jarvis-page-reader" ;;
        missing-page-reader-unit) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-page-reader.service" ;;
        unsupported-page-reader)
            jq '.tooling.page_reader = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        undeclared-page-reader)
            jq 'del(.tooling.page_reader)' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        missing-copier-broker) rm -- "$fixture/candidate/jarvis-core-v9.8.10/jarvis-copier-broker" ;;
        missing-signal-ingest) rm -- "$fixture/candidate/jarvis-core-v9.8.10/jarvis-signal-ingest" ;;
        missing-copier-broker-unit) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-copier-broker.service" ;;
        missing-signal-ingest-unit) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-signal-ingest.service" ;;
        tampered-copier-broker) printf 'tamper\n' >> "$fixture/candidate/jarvis-core-v9.8.10/jarvis-copier-broker" ;;
        tampered-signal-ingest) printf 'tamper\n' >> "$fixture/candidate/jarvis-core-v9.8.10/jarvis-signal-ingest" ;;
        unsafe-copier-broker) chmod 0777 "$fixture/candidate/jarvis-core-v9.8.10/jarvis-copier-broker" ;;
        unsupported-signal-copier)
            jq '.tooling.signal_copier = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        undeclared-signal-copier)
            jq 'del(.tooling.signal_copier)' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        missing-codex-runtime) rm -- "$fixture/candidate/jarvis-core-v9.8.10/jarvis-codex-runtime" ;;
        tampered-codex-runtime) printf 'tamper\n' >> "$fixture/candidate/jarvis-core-v9.8.10/jarvis-codex-runtime" ;;
        symlink-codex-runtime)
            rm -- "$fixture/candidate/jarvis-core-v9.8.10/jarvis-codex-runtime"
            ln -s /dev/null "$fixture/candidate/jarvis-core-v9.8.10/jarvis-codex-runtime"
            ;;
        unsupported-codex-runtime)
            jq '.tooling.codex_runtime = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        missing-backup-service) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-backup.service" ;;
        missing-backup-timer) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-backup.timer" ;;
        unsupported-backup-timer)
            jq '.tooling.backup_timer = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        undeclared-backup-timer)
            # Unit artifacts without the declared capability are unexpected.
            jq 'del(.tooling.backup_timer)' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        unsafe-backup-helper) chmod 0777 "$fixture/candidate/jarvis-core-v9.8.10/jarvis-backup" ;;
        missing-housekeeping-helper) rm -- "$fixture/candidate/jarvis-core-v9.8.10/jarvis-housekeeping" ;;
        missing-housekeeping-service) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-housekeeping.service" ;;
        missing-housekeeping-timer) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-housekeeping.timer" ;;
        unsupported-housekeeping-timer)
            jq '.tooling.housekeeping_timer = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        undeclared-housekeeping-timer)
            jq 'del(.tooling.housekeeping_timer)' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        unsafe-housekeeping-helper) chmod 0777 "$fixture/candidate/jarvis-core-v9.8.10/jarvis-housekeeping" ;;
        tampered-housekeeping-helper) printf 'tamper\n' >> "$fixture/candidate/jarvis-core-v9.8.10/jarvis-housekeeping" ;;
        missing-claude-socket) rm -- "$fixture/candidate/jarvis-core-v9.8.10/systemd-jarvis-claude.socket" ;;
        unsupported-subscription)
            jq '.tooling.subscription_workers = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        unsupported-laya)
            jq '.tooling.laya_runtime = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        unsupported-catalog)
            jq '.tooling.model_catalog = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        unsafe-migration) chmod 0777 "$fixture/candidate/jarvis-core-v9.8.10/jarvis-model-policy-storage" ;;
        unsupported-layout)
            jq '.tooling.model_policy_directory = 2' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        unsupported-schema)
            jq '.schema_migration.target = 99' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
        oversized-migration-sources)
            # A migration to 10 has at most nine earlier schema fingerprints.
            jq '.schema_migration.from_sha256 += ["a" * 64]' "$fixture/candidate/jarvis-core-v9.8.10/release.json" > "$fixture/manifest"
            cp "$fixture/manifest" "$fixture/candidate/jarvis-core-v9.8.10/release.json"
            ;;
    esac
    if bash "$builder" package v9.8.10 "$revision" "$fixture" >"$fixture/policy.log" 2>&1; then
        echo "packager accepted device policy defect: $defect" >&2
        exit 1
    fi
    expected=
    case $defect in
        unsupported-schema|oversized-migration-sources) expected='unsupported schema migration declaration' ;;
        missing-backup-service) expected='managed unit is missing or unsafe: jarvis-backup.service' ;;
        missing-backup-timer) expected='managed unit is missing or unsafe: jarvis-backup.timer' ;;
        unsupported-backup-timer|undeclared-backup-timer) expected='release candidate does not declare backup-timer capability 1' ;;
        unsafe-backup-helper) expected='backup helper permissions are unsafe' ;;
        missing-housekeeping-helper) expected='release candidate is missing executable jarvis-housekeeping' ;;
        missing-housekeeping-service) expected='managed unit is missing or unsafe: jarvis-housekeeping.service' ;;
        missing-housekeeping-timer) expected='managed unit is missing or unsafe: jarvis-housekeeping.timer' ;;
        unsupported-housekeeping-timer|undeclared-housekeeping-timer) expected='release candidate does not declare housekeeping-timer capability 1' ;;
        unsafe-housekeeping-helper) expected='housekeeping helper permissions are unsafe' ;;
        tampered-housekeeping-helper) expected='release artifact checksum verification failed' ;;
        missing-codex-chat-worker) expected='Codex chat worker is missing or unsafe' ;;
        tampered-codex-chat-worker) expected='release artifact checksum verification failed' ;;
        missing-codex-chat-socket) expected='managed unit is missing or unsafe: jarvis-codex-chat.socket' ;;
        unsupported-codex-chat|undeclared-codex-chat) expected='release candidate does not declare Codex chat worker capability 1' ;;
        missing-ibkr-broker) expected='IBKR broker is missing or unsafe' ;;
        tampered-ibkr-broker) expected='release artifact checksum verification failed' ;;
        missing-ibkr-unit) expected='managed unit is missing or unsafe: jarvis-ibkr-broker.service' ;;
        unsupported-ibkr-broker|undeclared-ibkr-broker) expected='release candidate does not declare IBKR broker capability 1' ;;
        missing-page-reader) expected='page reader is missing or unsafe' ;;
        tampered-page-reader) expected='release artifact checksum verification failed' ;;
        missing-page-reader-unit) expected='managed unit is missing or unsafe: jarvis-page-reader.service' ;;
        missing-copier-broker) expected='signal copier binary is missing or unsafe: jarvis-copier-broker' ;;
        missing-signal-ingest) expected='signal copier binary is missing or unsafe: jarvis-signal-ingest' ;;
        missing-copier-broker-unit) expected='managed unit is missing or unsafe: jarvis-copier-broker.service' ;;
        missing-signal-ingest-unit) expected='managed unit is missing or unsafe: jarvis-signal-ingest.service' ;;
        tampered-copier-broker|tampered-signal-ingest) expected='release artifact checksum verification failed' ;;
        unsafe-copier-broker) expected='signal copier binary permissions are unsafe: jarvis-copier-broker' ;;
        unsupported-signal-copier|undeclared-signal-copier) expected='release candidate does not declare signal copier capability 1' ;;
        unsupported-page-reader|undeclared-page-reader) expected='release candidate does not declare page reader capability 1' ;;
    esac
    if [[ -n $expected ]] && ! grep -Fq "$expected" "$fixture/policy.log"; then
        echo "packager rejected $defect for the wrong reason" >&2
        cat "$fixture/policy.log" >&2
        exit 1
    fi
    # Remove the fixture symlink before constructing the next candidate.
    [[ ! -L $policy ]] || rm -- "$policy"
    runtime="$fixture/candidate/jarvis-core-v9.8.10/jarvis-codex-runtime"
    [[ ! -L $runtime ]] || rm -- "$runtime"
done
# The packager's capability check stops these before the unit manager, so
# exercise the manager directly: backup units without the declared
# capability are unexpected, and an unknown capability version is refused.
for defect in undeclared unsupported undeclared-housekeeping unsupported-housekeeping undeclared-copier unsupported-copier; do
    write_candidate v9.8.12
    candidate="$fixture/candidate/jarvis-core-v9.8.12"
    case $defect in
        undeclared) jq 'del(.tooling.backup_timer)' "$candidate/release.json" > "$fixture/manifest"
            expected='unexpected managed unit artifact: systemd-jarvis-backup.' ;;
        unsupported) jq '.tooling.backup_timer = 2' "$candidate/release.json" > "$fixture/manifest"
            expected='unsupported backup-timer capability' ;;
        undeclared-housekeeping) jq 'del(.tooling.housekeeping_timer)' "$candidate/release.json" > "$fixture/manifest"
            expected='unexpected managed unit artifact: systemd-jarvis-housekeeping.' ;;
        unsupported-housekeeping) jq '.tooling.housekeeping_timer = 2' "$candidate/release.json" > "$fixture/manifest"
            expected='unsupported housekeeping-timer capability' ;;
        undeclared-copier) jq 'del(.tooling.signal_copier)' "$candidate/release.json" > "$fixture/manifest"
            expected='unexpected managed unit artifact: systemd-jarvis-copier-broker.' ;;
        unsupported-copier) jq '.tooling.signal_copier = 2' "$candidate/release.json" > "$fixture/manifest"
            expected='unsupported signal copier capability' ;;
    esac
    cp "$fixture/manifest" "$candidate/release.json"
    if bash "$candidate/manage-systemd-units" validate-artifacts "$candidate" 2>"$fixture/manager.log"; then
        echo "unit manager accepted capability defect: $defect" >&2
        exit 1
    fi
    grep -Fq "$expected" "$fixture/manager.log" || {
        echo "unit manager rejected $defect for the wrong reason" >&2
        cat "$fixture/manager.log" >&2
        exit 1
    }
done
# A previously verified release without the new capability remains inspectable.
write_candidate v9.8.11
legacy="$fixture/candidate/jarvis-core-v9.8.11"
jq 'del(.tooling.model_catalog, .tooling.laya_runtime, .tooling.subscription_workers, .tooling.codex_chat_worker, .tooling.codex_runtime, .tooling.backup_timer, .tooling.housekeeping_timer)' "$legacy/release.json" > "$fixture/manifest"
cp "$fixture/manifest" "$legacy/release.json"
rm -- "$legacy/systemd-jarvis-model-catalog.service" "$legacy/systemd-jarvis-model-catalog.timer" \
    "$legacy/systemd-jarvis-laya.service" "$legacy/systemd-jarvis-laya.socket" "$legacy/laya-offline.py" "$legacy/provision-laya" \
    "$legacy/systemd-jarvis-claude.service" "$legacy/systemd-jarvis-claude.socket" "$legacy/jarvis-claude-worker" "$legacy/jarvis-codex-runtime" \
    "$legacy/systemd-jarvis-codex-chat.service" "$legacy/systemd-jarvis-codex-chat.socket" "$legacy/jarvis-codex-chat-worker" \
    "$legacy/systemd-jarvis-backup.service" "$legacy/systemd-jarvis-backup.timer" \
    "$legacy/systemd-jarvis-housekeeping.service" "$legacy/systemd-jarvis-housekeeping.timer"
sed -e '/systemd-jarvis-model-catalog[.]/d' -e '/systemd-jarvis-backup[.]/d' -e '/systemd-jarvis-housekeeping[.]/d' -e '/systemd-jarvis-laya[.]service/d' -e '/systemd-jarvis-laya[.]socket/d' \
    -e '/ laya-offline[.]py$/d' -e '/ provision-laya$/d' -e '/jarvis-claude/d' -e '/jarvis-codex-runtime/d' -e '/jarvis-codex-chat/d' \
    "$legacy/artifact-binaries.sha256" > "$fixture/checksums"
cp "$fixture/checksums" "$legacy/artifact-binaries.sha256"
bash "$legacy/manage-systemd-units" validate-artifacts "$legacy"
echo "Canonical release package fixture tests passed"
