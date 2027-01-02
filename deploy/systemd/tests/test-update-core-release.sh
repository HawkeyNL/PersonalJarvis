#!/usr/bin/env bash
# Linux-only CI fixture for the privileged Home Node updater. It runs the real
# updater with fake GitHub/systemd commands and never contacts the network.
set -Eeuo pipefail
trap 'echo "test-update-core-release: failed at line $LINENO" >&2' ERR

[[ ${GITHUB_ACTIONS:-} == true ]] || {
    echo "refusing to run outside GitHub Actions" >&2
    exit 1
}
[[ ${EUID} -eq 0 ]] || {
    echo "must run as root (use sudo in CI)" >&2
    exit 1
}

repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
updater="$repo_dir/deploy/systemd/update-core-release.sh"
fixture_dir=$(mktemp -d)
fake_bin="$fixture_dir/bin"
systemd_fixture="$fixture_dir/systemd"
mkdir -p "$fake_bin" "$systemd_fixture"
v019_revision=223358a47b84075e301d124cb6dc9c8aa27ae987
v019_updater="$fixture_dir/update-core-release-v0.0.19"
git -C "$repo_dir" cat-file -e "$v019_revision^{commit}" 2>/dev/null || {
    echo "v0.0.19 updater commit is unavailable; deployment CI requires full Git history" >&2
    exit 1
}
git -C "$repo_dir" show "$v019_revision:deploy/systemd/update-core-release.sh" > "$v019_updater"
chmod 0755 "$v019_updater"

cleanup() {
    rm -rf -- "$fixture_dir" /opt/jarvis
    rm -f -- /etc/jarvis/updater.env /etc/jarvis/core.env
    rm -rf -- /usr/local/sbin/jarvis
    rm -f -- /usr/local/sbin/jarvis-private-update \
        /usr/local/sbin/jarvis-models /usr/local/sbin/jarvis-credentials \
        /usr/local/libexec/jarvis/update-core-release \
        /usr/local/libexec/jarvis/jarvis-agent-bundle \
        /usr/local/libexec/jarvis/install-agent-bundle \
        /usr/local/libexec/jarvis/private-agent-poll \
        /usr/local/libexec/jarvis/manage-systemd-units \
        /usr/local/libexec/jarvis/verify-home-node
    rm -f -- /usr/bin/jarvis-core-admin \
        /usr/share/applications/com.hawkeynl.jarvis.core.admin.desktop \
        /usr/share/applications/jarvis-core-admin.desktop \
        /usr/share/icons/hicolor/128x128/apps/jarvis-core-admin.png
    rm -rf -- /usr/share/jarvis-core-admin
}
trap cleanup EXIT

cat > "$fake_bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "$JARVIS_UPDATER_FIXTURE/systemctl.log"
if [[ ${JARVIS_LAYA_STATE_FIXTURE:-false} == true || ${JARVIS_CLAUDE_STATE_FIXTURE:-false} == true || \
    ${JARVIS_BACKUP_STATE_FIXTURE:-false} == true ]]; then
    unit=${3:-}
    [[ $unit == jarvis-laya.* || $unit == jarvis-claude.* || $unit == jarvis-backup.* ]] || unit=${2:-}
    if [[ $unit == jarvis-laya.socket || $unit == jarvis-laya.service || $unit == jarvis-claude.socket || $unit == jarvis-claude.service || \
        $unit == jarvis-backup.timer || $unit == jarvis-backup.service ]]; then
        base=${unit%.*}
        state="$JARVIS_UPDATER_FIXTURE/$unit"
        case ${1:-} in
            is-active) [[ -e $state.active ]]; exit ;;
            is-enabled)
                if [[ -e $state.enabled ]]; then echo enabled; exit 0; fi
                # Like systemd: an installed unit without [Install] is "static"
                # (exit 0); an absent unit is not found (exit 4).
                unit_file="${JARVIS_SYSTEMD_ROOT:?}/$unit"
                [[ -f $unit_file ]] || { echo not-found; exit 4; }
                if ! grep -q '^\[Install\]' "$unit_file"; then echo static; exit 0; fi
                echo disabled; exit 1 ;;
            stop)
                # Simulates a stop that fails N times before it works.
                if [[ $unit == jarvis-claude.service ]]; then
                    stops=$(cat "$JARVIS_UPDATER_FIXTURE/stop-failures" 2>/dev/null || echo 0)
                    if ((stops < ${JARVIS_UPDATER_STOP_FAILS:-0})); then
                        echo $((stops + 1)) > "$JARVIS_UPDATER_FIXTURE/stop-failures"
                        echo "Job for $unit failed." >&2
                        exit 1
                    fi
                fi
                rm -f -- "$state.active"
                [[ $unit != *.socket ]] || rm -f -- "$JARVIS_UPDATER_FIXTURE/$base.service.active"
                exit 0 ;;
            restart)
                # Requires=socket means a socket restart can stop a warm service.
                [[ $unit != *.socket ]] || rm -f -- "$JARVIS_UPDATER_FIXTURE/$base.service.active"
                touch "$state.active"
                [[ $unit != *.service ]] || touch "$JARVIS_UPDATER_FIXTURE/$base.socket.active"
                exit 0 ;;
            start)
                touch "$state.active"
                [[ $unit != *.service ]] || touch "$JARVIS_UPDATER_FIXTURE/$base.socket.active"
                exit 0 ;;
        esac
    fi
fi
# Signal copier: JARVIS_COPIER_STATE lists `<unit>:active`, `<unit>:activating` and
# `<unit>:enabled`.
# With JARVIS_COPIER_DIES a running service stops at its first restart.
unit=${!#}
if [[ -n ${JARVIS_COPIER_STATE+set} && ( $unit == jarvis-copier-broker.service || $unit == jarvis-signal-ingest.service ) ]]; then
    case $1 in
        is-active)
            if [[ ${JARVIS_COPIER_DIES:-false} == true ]] && \
                grep -Fxq "try-restart $unit" "$JARVIS_UPDATER_FIXTURE/systemctl.log"; then echo failed; exit 3; fi
            if [[ " $JARVIS_COPIER_STATE " == *" $unit:active "* ]]; then echo active; exit 0; fi
            if [[ " $JARVIS_COPIER_STATE " == *" $unit:activating "* ]]; then echo activating; exit 3; fi
            echo inactive; exit 3 ;;
        is-enabled)
            [[ " $JARVIS_COPIER_STATE " == *" $unit:enabled "* ]] || { echo disabled; exit 1; }
            echo enabled; exit 0 ;;
    esac
fi
if [[ ${JARVIS_MIGRATION_FIXTURE:-false} == true && ( ${1:-} == restart || ${1:-} == start ) && ${2:-} == jarvis-core.service && ! -e $JARVIS_UPDATER_FIXTURE/migrated-once ]]; then
    printf 'candidate database\n' > "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
    touch "$JARVIS_UPDATER_FIXTURE/migrated-once"
fi
if [[ ${1:-} == restart && ${2:-} == "${JARVIS_UPDATER_SYSTEMCTL_FAIL_ONCE:-}" && \
    ! -e $JARVIS_UPDATER_FIXTURE/systemctl-failed-once ]]; then
    : > "$JARVIS_UPDATER_FIXTURE/systemctl-failed-once"
    exit 1
fi
case ${1:-} in
    is-enabled) echo enabled; exit 0 ;;
    daemon-reload|restart|try-restart|stop|start) exit 0 ;;
    *) exit 1 ;;
esac
EOF
chmod 0755 "$fake_bin/systemctl"

cat > "$fake_bin/curl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

all_args="$*"
output=
url=
while (($#)); do
    case "$1" in
        -o)
            output=$2
            shift 2
            ;;
        *)
            [[ $1 == http://* || $1 == https://* ]] && url=$1
            shift
            ;;
    esac
done
[[ -n $url ]] || { echo "curl invocation lacks a URL" >&2; exit 1; }

case "$url" in
    http://jarvis-laya.local/health)
        printf '{"status":"ok","loaded":["english","multilingual"]}\n'
        ;;
    */releases/latest|*/releases/tags/*)
        cat "$JARVIS_UPDATER_FIXTURE/metadata.json"
        ;;
    *.tar.gz.sha256|*-components.json|*-components.json.sha256)
        cp "$JARVIS_UPDATER_FIXTURE/${url##*/}" "$output"
        ;;
    *.tar.gz)
        printf '%s\n' "$all_args" > "$JARVIS_UPDATER_FIXTURE/archive-curl-args"
        cp "$JARVIS_UPDATER_FIXTURE/${url##*/}" "$output"
        ;;
    http://127.0.0.1:8080/readyz)
        # A failed readiness exhausts one full wait (12 polls); the restore
        # that follows then finds the previous release ready.
        if [[ ${JARVIS_UPDATER_READYZ_FAIL:-false} == true ]]; then
            marker=$JARVIS_UPDATER_FIXTURE/readyz-failed-once
            failures=$(cat "$marker" 2>/dev/null || echo 0)
            if ((failures < 12)); then
                echo $((failures + 1)) > "$marker"
                echo "curl: (7) Failed to connect to 127.0.0.1 port 8080" >&2
                exit 7
            fi
        fi
        exit 0
        ;;
    *)
        echo "unexpected curl URL: $url" >&2
        exit 1
        ;;
esac
EOF
chmod 0755 "$fake_bin/curl"

# Readiness and stop retries wait between attempts; the fixture does not.
printf '#!/usr/bin/env bash\nexit 0\n' > "$fake_bin/sleep"
chmod 0755 "$fake_bin/sleep"

write_release() {
    local root=$1
    local tag=$2
    local schema_sha256=$3
    local core_version=${4:-${tag#v}}
    local cli_version=${5:-${tag#v}}
    local app_version=${6:-${tag#v}}
    local admin_helpers=${7:-true}
    local systemd_units=${8:-$admin_helpers}
    local laya_runtime=${9:-false}
    local subscription_workers=${10:-false}
    # An environment toggle keeps the positional call sites unchanged.
    local backup_timer=${JARVIS_FIXTURE_BACKUP_TIMER:-false}
    local core_env_template=${JARVIS_FIXTURE_CORE_ENV:-false}
    local signal_copier=${JARVIS_FIXTURE_SIGNAL_COPIER:-false} name
    mkdir -p "$root/jarvis-core-$tag"
    chmod 0755 "$root/jarvis-core-$tag"
    printf '#!/usr/bin/env bash\nexit 0\n' > "$root/jarvis-core-$tag/jarvis-api"
    chmod 0755 "$root/jarvis-core-$tag/jarvis-api"
    printf '#!/usr/bin/env bash\nexit 0\n' > "$root/jarvis-core-$tag/jarvis-config-broker"
    chmod 0755 "$root/jarvis-core-$tag/jarvis-config-broker"
    printf '#!/usr/bin/env bash\nexit 0\n' > "$root/jarvis-core-$tag/jarvis-codex-broker"
    chmod 0755 "$root/jarvis-core-$tag/jarvis-codex-broker"
    printf '#!/usr/bin/env bash\nexit 0\n' > "$root/jarvis-core-$tag/jarvis-agent-bundle"
    chmod 0755 "$root/jarvis-core-$tag/jarvis-agent-bundle"
    {
        printf '#!/usr/bin/env bash\n'
        # `jarvis env merge` is logged beside systemctl calls so the test can
        # check its order; a marker file makes it refuse.
        cat <<'EOF'
if [[ ${1:-} == env ]]; then
    printf 'jarvis %s\n' "$*" >> "$JARVIS_UPDATER_FIXTURE/systemctl.log"
    if [[ -e $JARVIS_UPDATER_FIXTURE/core-env-refused ]]; then
        echo 'jarvis: core.env line 2 has a carriage return (CRLF); convert the file to LF by hand' >&2
        exit 1
    fi
    echo 'core.env: added 1 settings (commented, off): JARVIS_MEMORY_ENABLED'
    exit 0
fi
EOF
        printf 'printf "Jarvis admin %s\\n"\n' "$tag"
    } > "$root/jarvis-core-$tag/jarvis"
    chmod 0755 "$root/jarvis-core-$tag/jarvis"
    printf '#!/usr/bin/env bash\n[[ ${1:-} == --component-version ]] && { printf "%%s\\n" "%s"; exit 0; }\nexit 0\n' \
        "$app_version" > "$root/jarvis-core-$tag/jarvis-core-admin"
    chmod 0755 "$root/jarvis-core-$tag/jarvis-core-admin"
    printf '[Desktop Entry]\nType=Application\nName=Jarvis Core Administration\nExec=/usr/bin/jarvis-core-admin\n' \
        > "$root/jarvis-core-$tag/jarvis-core-admin.desktop"
    printf 'synthetic png fixture\n' > "$root/jarvis-core-$tag/jarvis-core-admin.png"
    printf '%s\n' "$app_version" > "$root/jarvis-core-$tag/jarvis-core-admin.version"
    chmod 0644 "$root/jarvis-core-$tag/jarvis-core-admin.desktop" \
        "$root/jarvis-core-$tag/jarvis-core-admin.png" \
        "$root/jarvis-core-$tag/jarvis-core-admin.version"
    cp "$updater" "$root/jarvis-core-$tag/update-core-release"
    printf '\n# verified release tooling: %s\n' "$tag" >> "$root/jarvis-core-$tag/update-core-release"
    chmod 0755 "$root/jarvis-core-$tag/update-core-release"
    for helper in install-agent-bundle private-agent-poll jarvis-private-update; do
        printf '#!/usr/bin/env bash\n# verified %s tooling: %s\nexit 0\n' "$helper" "$tag" \
            > "$root/jarvis-core-$tag/$helper"
        chmod 0755 "$root/jarvis-core-$tag/$helper"
    done
    if [[ $admin_helpers == true ]]; then
        for helper in jarvis-models jarvis-credentials; do
            printf '#!/usr/bin/env bash\nprintf "versioned %s tooling: %s\\n"\n' "$helper" "$tag" \
                > "$root/jarvis-core-$tag/$helper"
            chmod 0755 "$root/jarvis-core-$tag/$helper"
        done
    fi
    if [[ $systemd_units == true ]]; then
        cp "$repo_dir/deploy/systemd/manage-systemd-units.sh" \
            "$root/jarvis-core-$tag/manage-systemd-units"
        if [[ ${JARVIS_FIXTURE_NO_COPIER_UNITS:-false} == true ]]; then
            # A release from before the copier: its manager does not know the units.
            sed -i -e '/^    jarvis-copier-broker\.service$/d' -e '/^    jarvis-signal-ingest\.service$/d' \
                "$root/jarvis-core-$tag/manage-systemd-units"
        fi
        chmod 0755 "$root/jarvis-core-$tag/manage-systemd-units"
        cp "$repo_dir/deploy/systemd/verify-home-node.sh" \
            "$root/jarvis-core-$tag/verify-home-node"
        chmod 0755 "$root/jarvis-core-$tag/verify-home-node"
        cp "$repo_dir/deploy/systemd/install-home-node-core.sh" \
            "$root/jarvis-core-$tag/install-home-node-core"
        chmod 0755 "$root/jarvis-core-$tag/install-home-node-core"
        cp "$repo_dir/deploy/lib/ui.sh" "$root/jarvis-core-$tag/ui.sh"
        chmod 0644 "$root/jarvis-core-$tag/ui.sh"
        for unit in jarvis-core.service jarvis-config-broker.service jarvis-codex-broker.service \
            jarvis-codex.service jarvis-opensandbox.service jarvis-surrealdb.service \
            jarvis-updater.service jarvis-updater.timer \
            jarvis-private-agent-updater.service jarvis-private-agent-updater.timer; do
            cp "$repo_dir/deploy/systemd/$unit" "$root/jarvis-core-$tag/systemd-$unit"
            chmod 0644 "$root/jarvis-core-$tag/systemd-$unit"
        done
        if [[ ${JARVIS_FIXTURE_NO_SURREAL_ENV:-false} == true ]]; then
            # A release from before the password moved to surreal.env.
            sed -i '\|^EnvironmentFile=-/etc/jarvis/secrets/surreal.env$|d' \
                "$root/jarvis-core-$tag/systemd-jarvis-core.service"
        fi
    fi
    if [[ $laya_runtime == true ]]; then
        cp "$repo_dir/deploy/systemd/laya-offline.py" "$root/jarvis-core-$tag/laya-offline.py"
        cp "$repo_dir/deploy/systemd/provision-laya.sh" "$root/jarvis-core-$tag/provision-laya"
        cp "$repo_dir/deploy/systemd/jarvis-laya.service" "$root/jarvis-core-$tag/systemd-jarvis-laya.service"
        cp "$repo_dir/deploy/systemd/jarvis-laya.socket" "$root/jarvis-core-$tag/systemd-jarvis-laya.socket"
        chmod 0644 "$root/jarvis-core-$tag/laya-offline.py" "$root/jarvis-core-$tag/systemd-jarvis-laya.service" \
            "$root/jarvis-core-$tag/systemd-jarvis-laya.socket"
        chmod 0755 "$root/jarvis-core-$tag/provision-laya"
    fi
    if [[ $subscription_workers == true ]]; then
        printf '#!/usr/bin/env bash\nexit 0\n' > "$root/jarvis-core-$tag/jarvis-claude-worker"
        chmod 0755 "$root/jarvis-core-$tag/jarvis-claude-worker"
        for unit in jarvis-claude.service jarvis-claude.socket; do
            cp "$repo_dir/deploy/systemd/$unit" "$root/jarvis-core-$tag/systemd-$unit"
            chmod 0644 "$root/jarvis-core-$tag/systemd-$unit"
        done
    fi
    if [[ $backup_timer == true ]]; then
        printf '#!/usr/bin/env bash\nexit 0\n' > "$root/jarvis-core-$tag/jarvis-backup"
        chmod 0755 "$root/jarvis-core-$tag/jarvis-backup"
        for unit in jarvis-backup.service jarvis-backup.timer; do
            cp "$repo_dir/deploy/systemd/$unit" "$root/jarvis-core-$tag/systemd-$unit"
            chmod 0644 "$root/jarvis-core-$tag/systemd-$unit"
        done
    fi
    if [[ $signal_copier == true ]]; then
        for name in jarvis-copier-broker jarvis-signal-ingest; do
            printf '#!/usr/bin/env bash\nexit 0\n' > "$root/jarvis-core-$tag/$name"
            chmod 0755 "$root/jarvis-core-$tag/$name"
            cp "$repo_dir/deploy/systemd/$name.service" "$root/jarvis-core-$tag/systemd-$name.service"
            chmod 0644 "$root/jarvis-core-$tag/systemd-$name.service"
        done
    fi
    if [[ $core_env_template == true ]]; then
        cp "$repo_dir/deploy/systemd/core.env.template" "$root/jarvis-core-$tag/core.env.template"
        chmod 0644 "$root/jarvis-core-$tag/core.env.template"
    fi
    jq -n \
        --arg tag "$tag" \
        --arg schema_sha256 "$schema_sha256" \
        --arg core_version "$core_version" \
        --arg cli_version "$cli_version" \
        --arg app_version "$app_version" \
        --argjson admin_helpers "$admin_helpers" \
        --argjson systemd_units "$systemd_units" \
        --argjson laya_runtime "$laya_runtime" \
        --argjson subscription_workers "$subscription_workers" \
        --argjson backup_timer "$backup_timer" \
        --argjson core_env_template "$core_env_template" \
        --argjson signal_copier "$signal_copier" \
        '{tag: $tag, revision: "0123456789abcdef0123456789abcdef01234567", schema_sha256: $schema_sha256, components: {core: $core_version, cli: $cli_version, core_admin: $app_version}, tooling: ({private_agents: 1} + if $admin_helpers then {admin_helpers: 1} else {} end + if $systemd_units then {systemd_units: 1} else {} end + if $laya_runtime then {laya_runtime: 1} else {} end + if $subscription_workers then {subscription_workers: 1} else {} end + if $backup_timer then {backup_timer: 1} else {} end + if $core_env_template then {core_env_template: 1} else {} end + if $signal_copier then {signal_copier: 1} else {} end)}' \
        > "$root/jarvis-core-$tag/release.json"
    chmod 0644 "$root/jarvis-core-$tag/release.json"
    local -a checksummed=(
        jarvis-api jarvis-config-broker jarvis-codex-broker jarvis-agent-bundle
        jarvis jarvis-core-admin jarvis-core-admin.desktop jarvis-core-admin.png
        jarvis-core-admin.version update-core-release install-agent-bundle
        private-agent-poll jarvis-private-update
    )
    if [[ $admin_helpers == true ]]; then
        checksummed+=(jarvis-models jarvis-credentials)
    fi
    if [[ $systemd_units == true ]]; then
        checksummed+=(manage-systemd-units verify-home-node install-home-node-core ui.sh)
        for unit in jarvis-core.service jarvis-config-broker.service jarvis-codex-broker.service \
            jarvis-codex.service jarvis-opensandbox.service jarvis-surrealdb.service \
            jarvis-updater.service jarvis-updater.timer \
            jarvis-private-agent-updater.service jarvis-private-agent-updater.timer; do
            checksummed+=("systemd-$unit")
        done
    fi
    if [[ $laya_runtime == true ]]; then
        checksummed+=(laya-offline.py provision-laya systemd-jarvis-laya.service systemd-jarvis-laya.socket)
    fi
    if [[ $subscription_workers == true ]]; then
        checksummed+=(jarvis-claude-worker systemd-jarvis-claude.service systemd-jarvis-claude.socket)
    fi
    if [[ $backup_timer == true ]]; then
        checksummed+=(jarvis-backup systemd-jarvis-backup.service systemd-jarvis-backup.timer)
    fi
    if [[ $core_env_template == true ]]; then
        checksummed+=(core.env.template)
    fi
    if [[ $signal_copier == true ]]; then
        checksummed+=(jarvis-copier-broker jarvis-signal-ingest
            systemd-jarvis-copier-broker.service systemd-jarvis-signal-ingest.service)
    fi
    (
        cd "$root/jarvis-core-$tag"
        sha256sum "${checksummed[@]}" > artifact-binaries.sha256
    )
    chmod 0644 "$root/jarvis-core-$tag/artifact-binaries.sha256"
    printf '%064d  jarvis-core-%s-linux-x86_64.tar.gz\n' 0 "$tag" \
        > "$root/jarvis-core-$tag/release.verification"
    chmod 0644 "$root/jarvis-core-$tag/release.verification"
}

seed_active_release() {
    local tag=$1
    local schema_sha256=$2
    local admin_helpers=${3:-true}
    local laya_runtime=${4:-false}
    local subscription_workers=${5:-false}
    rm -rf -- /opt/jarvis
    install -d -o root -g root -m 0755 /opt/jarvis/releases
    write_release /opt/jarvis/releases "$tag" "$schema_sha256" \
        "${tag#v}" "${tag#v}" "${tag#v}" "$admin_helpers" "$admin_helpers" "$laya_runtime" "$subscription_workers"
    mv "/opt/jarvis/releases/jarvis-core-$tag" "/opt/jarvis/releases/$tag"
    ln -s "/opt/jarvis/releases/$tag" /opt/jarvis/current
    rm -f -- "$systemd_fixture"/jarvis-*.service "$systemd_fixture"/jarvis-*.timer "$systemd_fixture"/jarvis-*.socket
    if [[ $admin_helpers == true ]]; then
        cp /opt/jarvis/releases/$tag/systemd-*.service \
            /opt/jarvis/releases/$tag/systemd-*.timer "$systemd_fixture/"
        if [[ $laya_runtime == true || $subscription_workers == true ]]; then
            cp /opt/jarvis/releases/$tag/systemd-*.socket "$systemd_fixture/"
        fi
        for installed in "$systemd_fixture"/systemd-*; do
            mv "$installed" "$systemd_fixture/${installed##*/systemd-}"
        done
        chmod 0644 "$systemd_fixture"/jarvis-*.service "$systemd_fixture"/jarvis-*.timer
    fi
    install -d -o root -g root -m 0750 /etc/jarvis
    printf 'synthetic protected persona\n' > /etc/jarvis/Jarvis.md
    chown root:root /etc/jarvis/Jarvis.md
    chmod 0600 /etc/jarvis/Jarvis.md
    install -d -o root -g root -m 0755 /usr/share/jarvis-core-admin \
        /usr/share/applications /usr/share/icons/hicolor/128x128/apps
    install -o root -g root -m 0755 "/opt/jarvis/releases/$tag/jarvis-core-admin" /usr/bin/jarvis-core-admin
    install -o root -g root -m 0644 "/opt/jarvis/releases/$tag/jarvis-core-admin.desktop" \
        /usr/share/applications/jarvis-core-admin.desktop
    install -o root -g root -m 0644 "/opt/jarvis/releases/$tag/jarvis-core-admin.png" \
        /usr/share/icons/hicolor/128x128/apps/jarvis-core-admin.png
    install -o root -g root -m 0644 "/opt/jarvis/releases/$tag/jarvis-core-admin.version" \
        /usr/share/jarvis-core-admin/version
    install -d -o root -g root -m 0755 /usr/local/libexec/jarvis /usr/local/sbin
    install -o root -g root -m 0755 "/opt/jarvis/releases/$tag/jarvis-agent-bundle" \
        /usr/local/libexec/jarvis/jarvis-agent-bundle
    install -o root -g root -m 0755 "/opt/jarvis/releases/$tag/install-agent-bundle" \
        /usr/local/libexec/jarvis/install-agent-bundle
    install -o root -g root -m 0755 "/opt/jarvis/releases/$tag/private-agent-poll" \
        /usr/local/libexec/jarvis/private-agent-poll
    install -o root -g root -m 0755 "/opt/jarvis/releases/$tag/jarvis-private-update" \
        /usr/local/sbin/jarvis-private-update
}

write_components() {
    local manifest=$1 tag=$2 fields=${3:-'{tag, revision, components, schema_sha256, schema_migration}'}
    jq "$fields" "$manifest" > "$fixture_dir/jarvis-core-$tag-components.json"
    (
        cd "$fixture_dir"
        sha256sum "jarvis-core-$tag-components.json" > "jarvis-core-$tag-components.json.sha256"
    )
}

prepare_candidate() {
    local tag=$1
    local schema_sha256=$2
    local core_version=${3:-${tag#v}}
    local cli_version=${4:-${tag#v}}
    local app_version=${5:-${tag#v}}
    local admin_helpers=${6:-true}
    local omitted_helper=${7:-}
    local laya_runtime=${8:-false}
    local subscription_workers=${9:-false}
    local asset_root="$fixture_dir/asset"
    local artifact="jarvis-core-$tag-linux-x86_64.tar.gz"
    rm -rf -- "$asset_root"
    mkdir -p "$asset_root"
    write_release "$asset_root" "$tag" "$schema_sha256" "$core_version" "$cli_version" \
        "$app_version" "$admin_helpers" "$admin_helpers" "$laya_runtime" "$subscription_workers"
    if [[ -n $omitted_helper ]]; then
        rm -f -- "$asset_root/jarvis-core-$tag/$omitted_helper"
    fi
    # Published artifacts do not carry an installation marker. The updater
    # must create it only after validating the downloaded archive checksum.
    rm -f -- "$asset_root/jarvis-core-$tag/release.verification"
    rm -f -- "$fixture_dir"/*.tar.gz "$fixture_dir"/*.tar.gz.sha256 \
        "$fixture_dir"/*-components.json "$fixture_dir"/*-components.json.sha256
    tar -C "$asset_root" -czf "$fixture_dir/$artifact" "jarvis-core-$tag"
    (
        cd "$fixture_dir"
        sha256sum "$artifact" > "$artifact.sha256"
    )
    write_components "$asset_root/jarvis-core-$tag/release.json" "$tag"
    jq -n --arg tag "$tag" '
        {
          tag_name: $tag,
          draft: false,
          prerelease: false,
          assets: [
            {
              name: ("jarvis-core-" + $tag + "-linux-x86_64.tar.gz"),
              browser_download_url: ("https://github.com/HawkeyNL/PersonalJarvis/releases/download/" + $tag + "/jarvis-core-" + $tag + "-linux-x86_64.tar.gz")
            },
            {
              name: ("jarvis-core-" + $tag + "-linux-x86_64.tar.gz.sha256"),
              browser_download_url: ("https://github.com/HawkeyNL/PersonalJarvis/releases/download/" + $tag + "/jarvis-core-" + $tag + "-linux-x86_64.tar.gz.sha256")
            },
            {
              name: ("jarvis-core-" + $tag + "-components.json"),
              browser_download_url: ("https://github.com/HawkeyNL/PersonalJarvis/releases/download/" + $tag + "/jarvis-core-" + $tag + "-components.json")
            },
            {
              name: ("jarvis-core-" + $tag + "-components.json.sha256"),
              browser_download_url: ("https://github.com/HawkeyNL/PersonalJarvis/releases/download/" + $tag + "/jarvis-core-" + $tag + "-components.json.sha256")
            }
          ]
        }
    ' > "$fixture_dir/metadata.json"
}

run_updater() {
    PATH="$fake_bin:$PATH" \
        JARVIS_UPDATER_FIXTURE="$fixture_dir" \
        JARVIS_SYSTEMD_ROOT="$systemd_fixture" \
        JARVIS_POLKIT_ROOT="$fixture_dir/polkit" \
        JARVIS_RELEASES_ROOT=/opt/jarvis/releases \
        JARVIS_SYSTEMD_TEST_MODE=true \
        JARVIS_UPDATER_READYZ_FAIL="${JARVIS_UPDATER_READYZ_FAIL:-false}" \
        JARVIS_UPDATER_SYSTEMCTL_FAIL_ONCE="${JARVIS_UPDATER_SYSTEMCTL_FAIL_ONCE:-}" \
        JARVIS_UPDATER_STOP_FAILS="${JARVIS_UPDATER_STOP_FAILS:-0}" \
        JARVIS_LAYA_STATE_FIXTURE="${JARVIS_LAYA_STATE_FIXTURE:-false}" \
        bash "${JARVIS_UPDATER_UNDER_TEST:-$updater}" "$@"
}

same_migrations=$(printf 'a%.0s' {1..64})
changed_migrations=$(printf 'b%.0s' {1..64})
unrelated_migrations=$(printf 'c%.0s' {1..64})

# Publish a schema-changing candidate that authorizes migration from $2 to
# target $3 (default: the newest supported target).
prepare_migration_candidate() {
    local tag=$1 from=$2 target=${3:-26} asset="$fixture_dir/asset/jarvis-core-$1"
    prepare_candidate "$tag" "$changed_migrations"
    install -m 0755 "$repo_dir/deploy/systemd/schema-backup.sh" "$asset/schema-backup"
    install -m 0644 "$repo_dir/jarvis-core-admin/packaging/com.hawkeynl.jarvis.devices.policy" \
        "$asset/com.hawkeynl.jarvis.devices.policy"
    jq --arg previous "$from" --argjson target "$target" '.tooling.local_devices = 1 | .schema_migration = {version:1,target:$target,from_sha256:[$previous]}' \
        "$asset/release.json" > "$fixture_dir/migration-manifest"
    install -m 0644 "$fixture_dir/migration-manifest" "$asset/release.json"
    (cd "$asset" && sha256sum schema-backup com.hawkeynl.jarvis.devices.policy >> artifact-binaries.sha256)
    tar -C "$fixture_dir/asset" -czf "$fixture_dir/jarvis-core-$tag-linux-x86_64.tar.gz" "jarvis-core-$tag"
    (cd "$fixture_dir" && sha256sum "jarvis-core-$tag-linux-x86_64.tar.gz" > "jarvis-core-$tag-linux-x86_64.tar.gz.sha256")
    write_components "$asset/release.json" "$tag"
}

# First managed-unit activation starts with no canonical Jarvis units (the same
# relevant condition as a fresh host/legacy install) and installs the complete
# checksum-bound set before starting services.
seed_active_release v0.8.0 "$same_migrations" false
prepare_candidate v0.8.1 "$same_migrations"
run_updater --version v0.8.1
# Archive downloads abort on a stall, not after a fixed short wall-clock cap.
grep -Fq -- '--speed-limit 16384 --speed-time 60 --max-time 1800' \
    "$fixture_dir/archive-curl-args"
for unit in jarvis-core.service jarvis-config-broker.service jarvis-codex-broker.service \
    jarvis-codex.service jarvis-opensandbox.service jarvis-surrealdb.service \
    jarvis-updater.service jarvis-updater.timer \
    jarvis-private-agent-updater.service jarvis-private-agent-updater.timer; do
    cmp "/opt/jarvis/current/systemd-$unit" "$systemd_fixture/$unit"
done
grep -Fq 'RuntimeDirectory=jarvis-config-broker' \
    "$systemd_fixture/jarvis-config-broker.service"

# Existing markers are validated, not trusted merely because the filename is
# present. A corrupted marker blocks a privileged mutation.
seed_active_release v0.9.0 "$same_migrations"
printf 'forged marker\n' > /opt/jarvis/releases/v0.9.0/release.verification
prepare_candidate v0.9.1 "$same_migrations"
if run_updater; then
    echo "corrupted release marker unexpectedly succeeded" >&2
    exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v0.9.0 ]]

# A realistic legacy layout has an old shell dispatcher/updater outside the
# active release. A successful activation must replace both from the already
# verified candidate, never from a checkout or inherited environment.
install -d -o root -g root -m 0755 /usr/local/libexec/jarvis
printf 'legacy admin tooling\n' > /usr/local/sbin/jarvis
printf 'legacy updater tooling\n' > /usr/local/libexec/jarvis/update-core-release
chmod 0755 /usr/local/sbin/jarvis /usr/local/libexec/jarvis/update-core-release
seed_active_release v1.0.0 "$same_migrations"
prepare_candidate v1.0.1 "$same_migrations"
run_updater
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v1.0.1 ]]
[[ -f /opt/jarvis/releases/v1.0.1/release.json ]]
[[ -f /opt/jarvis/releases/v1.0.1/release.verification ]]
grep -Eq "^[0-9a-f]{64}  jarvis-core-v1.0.1-linux-x86_64.tar.gz$" /opt/jarvis/releases/v1.0.1/release.verification
cmp /opt/jarvis/releases/v1.0.1/jarvis /usr/local/sbin/jarvis
cmp /opt/jarvis/releases/v1.0.1/update-core-release /usr/local/libexec/jarvis/update-core-release
cmp /opt/jarvis/releases/v1.0.1/jarvis-agent-bundle /usr/local/libexec/jarvis/jarvis-agent-bundle
cmp /opt/jarvis/releases/v1.0.1/install-agent-bundle /usr/local/libexec/jarvis/install-agent-bundle
cmp /opt/jarvis/releases/v1.0.1/private-agent-poll /usr/local/libexec/jarvis/private-agent-poll
cmp /opt/jarvis/releases/v1.0.1/jarvis-private-update /usr/local/sbin/jarvis-private-update
cmp /opt/jarvis/releases/v1.0.1/jarvis-core-admin /usr/bin/jarvis-core-admin
cmp /opt/jarvis/releases/v1.0.1/jarvis-core-admin.desktop \
    /usr/share/applications/com.hawkeynl.jarvis.core.admin.desktop
[[ ! -e /usr/share/applications/jarvis-core-admin.desktop ]]
cmp /opt/jarvis/releases/v1.0.1/jarvis-core-admin.version /usr/share/jarvis-core-admin/version
[[ -x /opt/jarvis/releases/v1.0.1/jarvis-models ]]
[[ -x /opt/jarvis/releases/v1.0.1/jarvis-credentials ]]
[[ $(stat -c '%U:%G:%a' /opt/jarvis/releases/v1.0.1/jarvis-models) == root:root:755 ]]
[[ $(stat -c '%U:%G:%a' /opt/jarvis/releases/v1.0.1/jarvis-credentials) == root:root:755 ]]
jq -e '.tooling.admin_helpers == 1' /opt/jarvis/releases/v1.0.1/release.json >/dev/null
grep -Eq '^[0-9a-f]{64}  jarvis-models$' /opt/jarvis/releases/v1.0.1/artifact-binaries.sha256
grep -Eq '^[0-9a-f]{64}  jarvis-credentials$' /opt/jarvis/releases/v1.0.1/artifact-binaries.sha256
[[ $(stat -c '%U:%G:%a' /etc/jarvis/updater.env) == root:root:600 ]]
grep -qx 'JARVIS_UPDATE_REPOSITORY=HawkeyNL/PersonalJarvis' /etc/jarvis/updater.env
grep -qx 'JARVIS_UPDATE_CHANNEL=stable' /etc/jarvis/updater.env

# Same-version execution is a repair operation when a canonical unit drifted.
# The replacement comes only from the already verified active release.
printf '# stale legacy unit\n' > "$systemd_fixture/jarvis-config-broker.service"
prepare_candidate v1.0.1 "$same_migrations"
run_updater --version v1.0.1
cmp /opt/jarvis/current/systemd-jarvis-config-broker.service \
    "$systemd_fixture/jarvis-config-broker.service"
grep -Fq 'RuntimeDirectory=jarvis-config-broker' \
    "$systemd_fixture/jarvis-config-broker.service"

# Benign administrator-owned tuning remains in place. A drop-in that overrides
# release-owned execution/sandbox policy blocks activation and is named.
mkdir -p "$systemd_fixture/jarvis-core.service.d"
printf '[Service]\nRestartSec=10s\n' > \
    "$systemd_fixture/jarvis-core.service.d/50-local-tuning.conf"
chmod 0644 "$systemd_fixture/jarvis-core.service.d/50-local-tuning.conf"
prepare_candidate v1.0.2 "$same_migrations"
run_updater --version v1.0.2
[[ -f $systemd_fixture/jarvis-core.service.d/50-local-tuning.conf ]]
printf '[Service]\nProtectSystem=false\n' > \
    "$systemd_fixture/jarvis-core.service.d/90-unsafe.conf"
chmod 0644 "$systemd_fixture/jarvis-core.service.d/90-unsafe.conf"
prepare_candidate v1.0.3 "$same_migrations"
if run_updater --version v1.0.3 2>"$fixture_dir/dropin-error"; then
    echo "security-breaking systemd drop-in unexpectedly succeeded" >&2
    exit 1
fi
grep -Fq 'ProtectSystem' "$fixture_dir/dropin-error"
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v1.0.2 ]]
rm -rf -- "$systemd_fixture/jarvis-core.service.d"

seed_active_release v1.0.2 "$same_migrations"
rm -f -- "$systemd_fixture/jarvis-config-broker.service"
ln -s /etc/passwd "$systemd_fixture/jarvis-config-broker.service"
prepare_candidate v1.0.2 "$same_migrations"
if run_updater --version v1.0.2; then
    echo "same-version repair accepted a symlinked canonical unit" >&2
    exit 1
fi
[[ -L $systemd_fixture/jarvis-config-broker.service ]]

# A pre-admin-helper active release reaches the self-contained architecture
# through the normal update path. The deliberately stale global compatibility
# copies remain untouched: the activated CLI must use /opt/jarvis/current.
seed_active_release v0.0.19 "$same_migrations" false
printf '#!/usr/bin/env bash\necho stale global model helper\n' > /usr/local/sbin/jarvis-models
printf '#!/usr/bin/env bash\necho stale global credential helper\n' > /usr/local/sbin/jarvis-credentials
chmod 0755 /usr/local/sbin/jarvis-models /usr/local/sbin/jarvis-credentials
prepare_candidate v0.0.20 "$same_migrations"
JARVIS_UPDATER_UNDER_TEST="$v019_updater" run_updater --version v0.0.20
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v0.0.20 ]]
grep -Fq 'versioned jarvis-models tooling: v0.0.20' /opt/jarvis/current/jarvis-models
grep -Fq 'versioned jarvis-credentials tooling: v0.0.20' /opt/jarvis/current/jarvis-credentials
grep -Fq 'stale global model helper' /usr/local/sbin/jarvis-models
grep -Fq 'stale global credential helper' /usr/local/sbin/jarvis-credentials
# The legacy updater cannot know a future unit capability, but it installs the
# new updater in the same normal transaction. Repeating the same canonical
# command is therefore a checksum-bound same-version reconciliation, with no
# checkout, manual copy, or caller-selected root path.
JARVIS_UPDATER_UNDER_TEST=/usr/local/libexec/jarvis/update-core-release \
    run_updater --version v0.0.20
for unit in jarvis-core.service jarvis-config-broker.service jarvis-codex-broker.service \
    jarvis-codex.service jarvis-opensandbox.service jarvis-surrealdb.service \
    jarvis-updater.service jarvis-updater.timer \
    jarvis-private-agent-updater.service jarvis-private-agent-updater.timer; do
    cmp "/opt/jarvis/current/systemd-$unit" "$systemd_fixture/$unit"
done

# Declaring the capability is fail-closed: either helper being absent rejects
# the candidate before activation and leaves the prior release selected.
seed_active_release v1.0.2 "$same_migrations"
for missing_case in 'v1.0.3 jarvis-models' 'v1.0.4 jarvis-credentials'; do
    read -r missing_tag missing_helper <<< "$missing_case"
    prepare_candidate "$missing_tag" "$same_migrations" "${missing_tag#v}" \
        "${missing_tag#v}" "${missing_tag#v}" true "$missing_helper"
    if run_updater --version "$missing_tag"; then
        echo "release missing $missing_helper unexpectedly succeeded" >&2
        exit 1
    fi
    [[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v1.0.2 ]]
    [[ ! -e /opt/jarvis/releases/$missing_tag ]]
done

# A release that declares managed units cannot activate with a missing unit,
# even though the outer archive checksum itself is valid.
seed_active_release v1.0.4 "$same_migrations"
prepare_candidate v1.0.5 "$same_migrations" 1.0.5 1.0.5 1.0.5 true \
    systemd-jarvis-config-broker.service
if run_updater --version v1.0.5; then
    echo "release missing a declared managed systemd unit unexpectedly succeeded" >&2
    exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v1.0.4 ]]
[[ ! -e /opt/jarvis/releases/v1.0.5 ]]

# The updater unit cannot use RestrictSUIDSGID= (tar extracts with openat2), so
# a checksummed archive with a setuid entry is refused before extraction.
seed_active_release v1.0.6 "$same_migrations"
prepare_candidate v1.0.7 "$same_migrations"
chmod 4755 "$fixture_dir/asset/jarvis-core-v1.0.7/jarvis-api"
tar -C "$fixture_dir/asset" -czf "$fixture_dir/jarvis-core-v1.0.7-linux-x86_64.tar.gz" jarvis-core-v1.0.7
(
    cd "$fixture_dir"
    sha256sum jarvis-core-v1.0.7-linux-x86_64.tar.gz > jarvis-core-v1.0.7-linux-x86_64.tar.gz.sha256
)
if run_updater --version v1.0.7; then
    echo "archive with a setuid entry unexpectedly succeeded" >&2
    exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v1.0.6 ]]
[[ ! -e /opt/jarvis/releases/v1.0.7 ]]

# A shell-supplied repository must not redirect a configured root update.
seed_active_release v1.1.0 "$same_migrations"
prepare_candidate v1.1.1 "$same_migrations"
JARVIS_UPDATE_REPOSITORY=attacker/redirect run_updater
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v1.1.1 ]]

# Malformed trusted configuration fails closed rather than falling back to an
# inherited environment. Restore the canonical config for later fixtures.
printf 'JARVIS_UPDATE_REPOSITORY=attacker/redirect;id\n' > /etc/jarvis/updater.env
chmod 0600 /etc/jarvis/updater.env
seed_active_release v1.2.0 "$same_migrations"
prepare_candidate v1.2.1 "$same_migrations"
if run_updater; then
    echo "corrupted updater config unexpectedly succeeded" >&2
    exit 1
fi
printf 'JARVIS_UPDATE_REPOSITORY=HawkeyNL/PersonalJarvis\nJARVIS_UPDATE_CHANNEL=stable\n' > /etc/jarvis/updater.env
chmod 0600 /etc/jarvis/updater.env

seed_active_release v2.0.0 "$same_migrations"
prepare_candidate v2.0.1 "$changed_migrations"
if run_updater; then
    echo "migration-changing update unexpectedly succeeded" >&2
    exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v2.0.0 ]]
[[ ! -e /opt/jarvis/releases/v2.0.1 ]]

# A locally built initial release is not a safe baseline for the timer because
# it cannot prove migration compatibility with a future binary.
seed_active_release v3.0.0 "$same_migrations"
rm /opt/jarvis/releases/v3.0.0/release.json
prepare_candidate v3.0.1 "$same_migrations"
if run_updater; then
    echo "manifest-less baseline unexpectedly updated" >&2
    exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v3.0.0 ]]
[[ ! -e /opt/jarvis/releases/v3.0.1 ]]

# A readiness failure after activation must restore the previous Core binary.
seed_active_release v4.0.0 "$same_migrations"
prepare_candidate v4.0.1 "$same_migrations"
cp "$systemd_fixture/jarvis-config-broker.service" "$fixture_dir/unit-before-readiness-failure"
# Make the candidate unit observably different while keeping its inner
# checksum valid, then rebuild its outer artifact.
printf '# candidate-only unit change\n' >> \
    "$fixture_dir/asset/jarvis-core-v4.0.1/systemd-jarvis-config-broker.service"
(
    cd "$fixture_dir/asset/jarvis-core-v4.0.1"
    sha256sum systemd-jarvis-config-broker.service > "$fixture_dir/unit-checksum"
    awk '$2 != "systemd-jarvis-config-broker.service"' artifact-binaries.sha256 \
        > "$fixture_dir/artifact-checksums"
    cat "$fixture_dir/unit-checksum" >> "$fixture_dir/artifact-checksums"
    mv "$fixture_dir/artifact-checksums" artifact-binaries.sha256
)
tar -C "$fixture_dir/asset" -czf "$fixture_dir/jarvis-core-v4.0.1-linux-x86_64.tar.gz" jarvis-core-v4.0.1
(cd "$fixture_dir" && sha256sum jarvis-core-v4.0.1-linux-x86_64.tar.gz > jarvis-core-v4.0.1-linux-x86_64.tar.gz.sha256)
cp /usr/local/sbin/jarvis "$fixture_dir/admin-before-readiness-failure"
cp /usr/local/libexec/jarvis/update-core-release "$fixture_dir/updater-before-readiness-failure"
rm -f -- "$fixture_dir/readyz-failed-once"
if JARVIS_UPDATER_READYZ_FAIL=true run_updater 2>"$fixture_dir/readiness-failure.err"; then
    echo "update with failed readiness unexpectedly succeeded" >&2
    exit 1
fi
# Start-up polls stay quiet: one notice after the third failure, then the
# final error; never one curl line per attempt.
[[ $(grep -c 'Core is not ready yet' "$fixture_dir/readiness-failure.err") == 1 ]]
grep -Fq 'Core did not become ready' "$fixture_dir/readiness-failure.err"
if grep -q '^curl:' "$fixture_dir/readiness-failure.err"; then
    echo "readiness polling printed raw curl errors" >&2; exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v4.0.0 ]]
[[ -e /opt/jarvis/releases/v4.0.1 ]]
cmp "$fixture_dir/admin-before-readiness-failure" /usr/local/sbin/jarvis
cmp "$fixture_dir/updater-before-readiness-failure" /usr/local/libexec/jarvis/update-core-release
cmp "$fixture_dir/unit-before-readiness-failure" "$systemd_fixture/jarvis-config-broker.service"
grep -Fq 'daemon-reload' "$fixture_dir/systemctl.log"
# The kept directory stops timer retries and names the manual recovery; it is
# not a release staged for a schema migration.
if run_updater 2>"$fixture_dir/leftover-release.err"; then
    echo "update retried over a failed activation's release directory" >&2
    exit 1
fi
grep -Fq 'kept after a failed activation or a rollback' "$fixture_dir/leftover-release.err"
if grep -Fq -- '--migrate' "$fixture_dir/leftover-release.err"; then
    echo "failed activation was reported as a staged migration" >&2
    exit 1
fi

# A config-broker activation failure restores the old link and unit bytes, then
# successfully restarts the previous service set.
seed_active_release v4.0.2 "$same_migrations"
prepare_candidate v4.0.3 "$same_migrations"
cp "$systemd_fixture/jarvis-config-broker.service" "$fixture_dir/unit-before-broker-failure"
rm -f -- "$fixture_dir/systemctl-failed-once"
if JARVIS_UPDATER_SYSTEMCTL_FAIL_ONCE=jarvis-config-broker.service run_updater; then
    echo "update with failed config broker unexpectedly succeeded" >&2
    exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v4.0.2 ]]
cmp "$fixture_dir/unit-before-broker-failure" "$systemd_fixture/jarvis-config-broker.service"

# A tooling activation failure after candidate readiness must restore Core and
# both canonical tools, never leave a mixed-version installation.
seed_active_release v4.1.0 "$same_migrations"
prepare_candidate v4.1.1 "$same_migrations"
cp /usr/local/libexec/jarvis/update-core-release "$fixture_dir/updater-before-tooling-failure"
rm -f -- /usr/local/sbin/jarvis
mkdir /usr/local/sbin/jarvis
if run_updater; then
    echo "update with failed tooling activation unexpectedly succeeded" >&2
    exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v4.1.0 ]]
cmp "$fixture_dir/updater-before-tooling-failure" /usr/local/libexec/jarvis/update-core-release
rm -rf -- /usr/local/sbin/jarvis
printf 'restored synthetic admin\n' > /usr/local/sbin/jarvis
chmod 0755 /usr/local/sbin/jarvis

# The timer must never replace a newer active binary with an older release.
seed_active_release v5.0.1 "$same_migrations"
prepare_candidate v5.0.0 "$same_migrations"
run_updater
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v5.0.1 ]]
[[ ! -e /opt/jarvis/releases/v5.0.0 ]]
if run_updater --version v5.0.0; then
    echo "explicit downgrade unexpectedly succeeded" >&2
    exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v5.0.1 ]]

# A check is strictly non-mutating and uses a useful exit status for scripts.
# This candidate changes only the graphical administrator component version;
# it must still be visible as an update for the newer immutable bundle tag.
seed_active_release v6.0.0 "$same_migrations"
prepare_candidate v6.0.1 "$same_migrations" 6.0.0 6.0.0 6.0.1
check_status=0
check_output=$(run_updater --check) || check_status=$?
[[ $check_status == 2 ]]
grep -Fq 'Core current: 6.0.0' <<< "$check_output"
grep -Fq 'Core latest: 6.0.0' <<< "$check_output"
grep -Fq 'CLI latest: 6.0.0' <<< "$check_output"
grep -Fq 'Core app latest: 6.0.1' <<< "$check_output"
grep -Fq 'Update:   available' <<< "$check_output"
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v6.0.0 ]]
run_updater
grep -qx '6.0.1' /usr/share/jarvis-core-admin/version
cmp /opt/jarvis/releases/v6.0.1/jarvis-core-admin /usr/bin/jarvis-core-admin

# Explicit versions still use the same published-release metadata and verified
# artifact path; they are not raw tags or arbitrary URLs.
seed_active_release v7.0.0 "$same_migrations"
prepare_candidate v7.0.1 "$same_migrations"
run_updater --version v7.0.1
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v7.0.1 ]]

# Rollback may only select an already verified release below the managed root.
seed_active_release v8.0.1 "$same_migrations"
write_release /opt/jarvis/releases v8.0.0 "$same_migrations"
mv /opt/jarvis/releases/jarvis-core-v8.0.0 /opt/jarvis/releases/v8.0.0
rollback_candidates=$(run_updater --rollback-candidates)
jq -e '.[] | select(.version == "v8.0.0" and .verified == true and .rollback_capable == true)' \
    <<< "$rollback_candidates" >/dev/null || {
    echo "expected v8.0.0 rollback candidate is unavailable: $rollback_candidates" >&2
    exit 1
}
run_updater --rollback
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v8.0.0 ]]
cmp /opt/jarvis/releases/v8.0.0/jarvis /usr/local/sbin/jarvis
cmp /opt/jarvis/releases/v8.0.0/update-core-release /usr/local/libexec/jarvis/update-core-release

# A release installed by the automatic path must itself remain an eligible,
# version-consistent rollback target after a later successful update.
seed_active_release v8.1.0 "$same_migrations"
prepare_candidate v8.1.1 "$same_migrations"
run_updater
prepare_candidate v8.1.2 "$same_migrations"
run_updater
run_updater --rollback
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v8.1.1 ]]
cmp /opt/jarvis/releases/v8.1.1/jarvis /usr/local/sbin/jarvis
cmp /opt/jarvis/releases/v8.1.1/update-core-release /usr/local/libexec/jarvis/update-core-release

# The first updater carrying verification markers must migrate releases that
# were checksum-verified by the legacy updater but lack its persisted marker.
# Both the current release and the immediate rollback target are revalidated;
# arbitrary older directories are never promoted by this compatibility path.
seed_active_release v8.2.1 "$same_migrations"
write_release /opt/jarvis/releases v8.2.0 "$same_migrations"
mv /opt/jarvis/releases/jarvis-core-v8.2.0 /opt/jarvis/releases/v8.2.0
rm -f -- /opt/jarvis/releases/v8.2.1/release.verification \
    /opt/jarvis/releases/v8.2.0/release.verification
run_updater --rollback
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v8.2.0 ]]
grep -Eq '^legacy-active-release-manifest [0-9a-f]{64}$' \
    /opt/jarvis/releases/v8.2.1/release.verification
grep -Eq '^legacy-active-release-manifest [0-9a-f]{64}$' \
    /opt/jarvis/releases/v8.2.0/release.verification
cmp /opt/jarvis/releases/v8.2.0/jarvis /usr/local/sbin/jarvis
cmp /opt/jarvis/releases/v8.2.0/update-core-release /usr/local/libexec/jarvis/update-core-release

# Candidate enumeration is read-only and never promotes malformed legacy
# directories. Invalid history also cannot mask a valid rollback target or
# block a later unrelated update.
seed_active_release v8.3.2 "$same_migrations"
write_release /opt/jarvis/releases v8.3.1 "$same_migrations"
printf '# rollback policy v8.3.1\n' >> \
    /opt/jarvis/releases/jarvis-core-v8.3.1/systemd-jarvis-config-broker.service
(
    cd /opt/jarvis/releases/jarvis-core-v8.3.1
    awk '$2 != "systemd-jarvis-config-broker.service"' artifact-binaries.sha256 \
        > artifact-binaries.updated
    sha256sum systemd-jarvis-config-broker.service >> artifact-binaries.updated
    mv artifact-binaries.updated artifact-binaries.sha256
    chmod 0644 artifact-binaries.sha256
)
mv /opt/jarvis/releases/jarvis-core-v8.3.1 /opt/jarvis/releases/v8.3.1
write_release /opt/jarvis/releases v99.0.0 "$same_migrations"
mv /opt/jarvis/releases/jarvis-core-v99.0.0 /opt/jarvis/releases/v99.0.0
printf 'forged marker\n' > /opt/jarvis/releases/v99.0.0/release.verification
candidates=$(run_updater --rollback-candidates)
jq -e '.[] | select(.version == "v8.3.2" and .current == true and .rollback_capable == false)' \
    <<< "$candidates" >/dev/null
jq -e '.[] | select(.version == "v8.3.1" and .verified == true and .rollback_capable == true)' \
    <<< "$candidates" >/dev/null
jq -e '.[] | select(.version == "v99.0.0" and .verified == false and .rollback_capable == false and (.reason | length > 0))' \
    <<< "$candidates" >/dev/null
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v8.3.2 ]]
if run_updater --rollback-version v99.0.0; then
    echo "invalid explicit rollback candidate unexpectedly succeeded" >&2
    exit 1
fi
run_updater --rollback-version v8.3.1
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v8.3.1 ]]
grep -Fq '# rollback policy v8.3.1' "$systemd_fixture/jarvis-config-broker.service"
prepare_candidate v8.3.3 "$same_migrations"
run_updater
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v8.3.3 ]]

# Rollback inspection keeps a legitimate legacy release verified, but does not
# claim it can reconstruct exact historical units after managed policy is
# active. Declared-capability history with unsafe helpers also stays blocked.
seed_active_release v8.4.4 "$same_migrations"
write_release /opt/jarvis/releases v8.4.0 "$same_migrations" 8.4.0 8.4.0 8.4.0 false
mv /opt/jarvis/releases/jarvis-core-v8.4.0 /opt/jarvis/releases/v8.4.0
write_release /opt/jarvis/releases v8.4.1 "$same_migrations"
mv /opt/jarvis/releases/jarvis-core-v8.4.1 /opt/jarvis/releases/v8.4.1
rm -f -- /opt/jarvis/releases/v8.4.1/jarvis-credentials
write_release /opt/jarvis/releases v8.4.2 "$same_migrations"
mv /opt/jarvis/releases/jarvis-core-v8.4.2 /opt/jarvis/releases/v8.4.2
chmod 0775 /opt/jarvis/releases/v8.4.2/jarvis-models
write_release /opt/jarvis/releases v8.4.3 "$same_migrations"
mv /opt/jarvis/releases/jarvis-core-v8.4.3 /opt/jarvis/releases/v8.4.3
rm -f -- /opt/jarvis/releases/v8.4.3/jarvis-models
ln -s /usr/local/sbin/jarvis-models /opt/jarvis/releases/v8.4.3/jarvis-models
candidates=$(run_updater --rollback-candidates)
jq -e '.[] | select(.version == "v8.4.0" and .verified == true and .rollback_capable == false and (.reason | contains("systemd units")))' \
    <<< "$candidates" >/dev/null
for invalid in v8.4.1 v8.4.2 v8.4.3; do
    jq -e --arg invalid "$invalid" \
        '.[] | select(.version == $invalid and .rollback_capable == false and (.reason | length > 0))' \
        <<< "$candidates" >/dev/null
done

# Drafts and prereleases are never update targets even when their tag/assets
# appear structurally valid.
seed_active_release v9.0.0 "$same_migrations"
prepare_candidate v9.0.1 "$same_migrations"
jq '.draft = true' "$fixture_dir/metadata.json" > "$fixture_dir/metadata.tmp"
mv "$fixture_dir/metadata.tmp" "$fixture_dir/metadata.json"
if run_updater; then
    echo "draft release was accepted" >&2
    exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v9.0.0 ]]

# Controlled schema transition uses the actual cold-copy helper, with only
# systemd/Docker calls replaced. No production database path is touched.
seed_active_release v10.0.0 "$same_migrations"
write_release /opt/jarvis/releases v10.0.1 "$changed_migrations"
mv /opt/jarvis/releases/jarvis-core-v10.0.1 /opt/jarvis/releases/v10.0.1
candidate=/opt/jarvis/releases/v10.0.1
install -m 0755 "$repo_dir/deploy/systemd/schema-backup.sh" "$candidate/schema-backup"
install -m 0644 "$repo_dir/jarvis-core-admin/packaging/com.hawkeynl.jarvis.devices.policy" "$candidate/com.hawkeynl.jarvis.devices.policy"
jq --arg previous "$same_migrations" '.tooling.local_devices = 1 | .schema_migration = {version:1,target:9,from_sha256:[$previous]}' "$candidate/release.json" > "$fixture_dir/migration-manifest"
install -m 0644 "$fixture_dir/migration-manifest" "$candidate/release.json"
(cd "$candidate" && sha256sum schema-backup com.hawkeynl.jarvis.devices.policy >> artifact-binaries.sha256)
if JARVIS_UPDATER_UNDER_TEST="$candidate/install-home-node-core" run_updater "$candidate" > "$fixture_dir/installer-migration.log" 2>&1; then
    echo 'fresh installer bypassed controlled schema migration' >&2; exit 1
fi
grep -Fq 'schema change requires the candidate updater --migrate-staged' "$fixture_dir/installer-migration.log"
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v10.0.0 ]]
printf '#!/usr/bin/env bash\nexit 0\n' > "$fake_bin/docker"
chmod 0755 "$fake_bin/docker"
export JARVIS_SCHEMA_FIXTURE_ROOT="$fixture_dir/database-fixture" JARVIS_SCHEMA_TEST_MODE=true JARVIS_MIGRATION_FIXTURE=true
mkdir -p "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb"
chmod 0700 "$JARVIS_SCHEMA_FIXTURE_ROOT" "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb"
printf 'old database\n' > "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
rm -f -- "$fixture_dir/readyz-failed-once"
if JARVIS_UPDATER_READYZ_FAIL=true run_updater --migrate-staged v10.0.1; then
    echo 'migration with failed readiness unexpectedly succeeded' >&2; exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v10.0.0 ]]
cmp <(printf 'old database\n') "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
[[ ! -e $fixture_dir/polkit/com.hawkeynl.jarvis.devices.policy ]]
rm -f -- "$fixture_dir/migrated-once"
run_updater --migrate-staged v10.0.1
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v10.0.1 ]]
cmp <(printf 'candidate database\n') "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
cmp "$candidate/com.hawkeynl.jarvis.devices.policy" "$fixture_dir/polkit/com.hawkeynl.jarvis.devices.policy"
find "$JARVIS_SCHEMA_FIXTURE_ROOT/migration-backups" -name committed | grep -q .
if run_updater --rollback-version v10.0.0; then
    echo 'post-migration binary-only rollback unexpectedly succeeded' >&2; exit 1
fi

# Owner migration path: --check reports the schema transition, the timer and
# --version still refuse with the explicit command, and --stage downloads and
# verifies the candidate without stopping or activating anything.
seed_active_release v10.1.0 "$same_migrations"
prepare_migration_candidate v10.1.1 "$same_migrations"
check_status=0
check_output=$(run_updater --check) || check_status=$?
[[ $check_status == 2 ]]
grep -Fxq 'Schema:   migration required' <<< "$check_output"
grep -Fxq 'Schema:   migration required' <<< "$(run_updater --status)"
write_components "$fixture_dir/asset/jarvis-core-v10.1.1/release.json" v10.1.1 '{tag, revision, components}'
check_status=0
check_output=$(run_updater --check) || check_status=$?
[[ $check_status == 2 ]]
grep -Fxq 'Schema:   unknown' <<< "$check_output"
prepare_migration_candidate v10.1.1 "$same_migrations"
for refused in --latest --version; do
    refused_args=("$refused")
    [[ $refused == --latest ]] || refused_args+=(v10.1.1)
    if run_updater "${refused_args[@]}" 2>"$fixture_dir/refused-migration.err"; then
        echo "routine update $refused applied a schema change" >&2; exit 1
    fi
    grep -Fq 'run: sudo jarvis update --migrate v10.1.1' "$fixture_dir/refused-migration.err"
    [[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v10.1.0 ]]
    [[ ! -e /opt/jarvis/releases/v10.1.1 ]]
done

# A manifest that does not list the active fingerprint is refused before
# anything is moved into the release root.
prepare_migration_candidate v10.1.1 "$unrelated_migrations"
if run_updater --stage v10.1.1 2>"$fixture_dir/stage-mismatch.err"; then
    echo 'stage accepted an unauthorized schema transition' >&2; exit 1
fi
grep -Fq 'does not authorize a migration from the active schema' "$fixture_dir/stage-mismatch.err"
if run_updater --version v10.1.1 2>"$fixture_dir/version-mismatch.err"; then
    echo 'routine update applied an unauthorized schema change' >&2; exit 1
fi
grep -Fq 'without authorizing a migration' "$fixture_dir/version-mismatch.err"
[[ ! -e /opt/jarvis/releases/v10.1.1 ]]
[[ -z $(find /opt/jarvis/releases -maxdepth 1 -name '.staging.*' -print -quit) ]]

# A migration this updater cannot perform is refused before staging. An
# unsupported target is already rejected by the unit manager's artifact
# validation; a release without the local-device capability passes that and
# must be refused by the predicate --stage shares with --migrate-staged.
prepare_migration_candidate v10.1.1 "$same_migrations"
jq 'del(.tooling.local_devices)' "$fixture_dir/asset/jarvis-core-v10.1.1/release.json" > "$fixture_dir/migration-manifest"
install -m 0644 "$fixture_dir/migration-manifest" "$fixture_dir/asset/jarvis-core-v10.1.1/release.json"
tar -C "$fixture_dir/asset" -czf "$fixture_dir/jarvis-core-v10.1.1-linux-x86_64.tar.gz" jarvis-core-v10.1.1
(cd "$fixture_dir" && sha256sum jarvis-core-v10.1.1-linux-x86_64.tar.gz > jarvis-core-v10.1.1-linux-x86_64.tar.gz.sha256)
write_components "$fixture_dir/asset/jarvis-core-v10.1.1/release.json" v10.1.1
if run_updater --stage v10.1.1 2>"$fixture_dir/stage-target.err"; then
    echo 'stage accepted an unsupported migration target' >&2; exit 1
fi
grep -Fq 'declares a migration this updater does not support' "$fixture_dir/stage-target.err"
[[ ! -e /opt/jarvis/releases/v10.1.1 ]]

# Same-schema releases are routine updates, not migrations.
prepare_candidate v10.1.2 "$same_migrations"
if run_updater --stage v10.1.2 2>"$fixture_dir/stage-same.err"; then
    echo 'stage accepted a release without a schema change' >&2; exit 1
fi
grep -Fq 'use --version v10.1.2' "$fixture_dir/stage-same.err"
[[ ! -e /opt/jarvis/releases/v10.1.2 ]]

# Every newly supported target stages; the default (newest) target also runs
# the full stage-then-migrate flow below.
for target in 22 23 24 25 28 29 30; do
    prepare_migration_candidate v10.1.1 "$same_migrations" "$target"
    run_updater --stage v10.1.1
    rm -rf -- /opt/jarvis/releases/v10.1.1
done

# Schema-only migrations after the engine switch (contract version 1, targets
# 28-30). The updater and the unit manager each refuse every other
# combination: the updater's own predicate is loaded here, because the unit
# manager's artifact check would otherwise refuse the release before it.
prepare_migration_candidate v10.1.1 "$same_migrations" 28
run_updater --stage v10.1.1
schema_only_release=/opt/jarvis/releases/v10.1.1
eval "$(sed -n -e "/^readonly migration_jq='/,/;'\$/p" -e '/^candidate_migration_supported() {$/,/^}$/p' "$updater")"
current_schema_sha256=$same_migrations
candidate_migration_supported "$schema_only_release/release.json"
cp "$schema_only_release/release.json" "$fixture_dir/schema-only-release.json"
engine_change='{from_image: ("surrealdb/surrealdb@sha256:" + "d" * 64), to_image: ("surrealdb/surrealdb@sha256:" + "e" * 64)}'
for filter in '.schema_migration.target = 27' '.schema_migration.target = 31' '.schema_migration.target = "28"' \
    '.schema_migration.target = 28.5' '.schema_migration.target = null' '.schema_migration.version = "1"' \
    '.schema_migration.version = 2' '.schema_migration.version = 3' '.schema_migration.engine = null' \
    '.schema_migration.engine = {}' ".schema_migration.engine = $engine_change" \
    ".schema_migration.version = 2 | .schema_migration.engine = $engine_change | .schema_migration.engine.to_image = .schema_migration.engine.from_image"; do
    jq "$filter" "$fixture_dir/schema-only-release.json" > "$schema_only_release/release.json"
    if candidate_migration_supported "$schema_only_release/release.json"; then
        echo "updater accepted a malformed schema-only migration: $filter" >&2; exit 1
    fi
    if "$schema_only_release/manage-systemd-units" validate-artifacts "$schema_only_release" 2>"$fixture_dir/schema-only.err"; then
        echo "unit manager accepted a malformed schema-only migration: $filter" >&2; exit 1
    fi
    grep -Fq 'unsupported schema migration declaration' "$fixture_dir/schema-only.err"
done
# The full migration runs without any engine step.
install -m 0644 "$fixture_dir/schema-only-release.json" "$schema_only_release/release.json"
printf 'old database\n' > "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
rm -f -- "$fixture_dir/migrated-once"
: > "$fixture_dir/systemctl.log"
run_updater --migrate-staged v10.1.1
[[ $(readlink -f /opt/jarvis/current) == "$schema_only_release" ]]
cmp <(printf 'candidate database\n') "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
if grep -q '^engine ' "$fixture_dir/systemctl.log"; then
    echo 'a schema-only migration ran the engine helper' >&2; exit 1
fi
seed_active_release v10.1.0 "$same_migrations"

# Contract version 2: schema 27 plus a database engine switch between two
# immutable digests of the official SurrealDB image.
old_engine_image=surrealdb/surrealdb@sha256:$(printf 'd%.0s' {1..64})
new_engine_image=surrealdb/surrealdb@sha256:$(printf 'e%.0s' {1..64})
cat > "$fixture_dir/engine-helper-stub" <<'EOF'
#!/usr/bin/env bash
# Stub of surrealdb-engine-migrate: logs its calls and simulates the switch on
# the schema fixture; JARVIS_ENGINE_STUB_FAIL names the step that fails.
set -euo pipefail
printf 'engine %s\n' "$*" >> "$JARVIS_UPDATER_FIXTURE/systemctl.log"
[[ ${JARVIS_ENGINE_STUB_FAIL:-} != "$1" ]] || { echo "stub: $1 failed" >&2; exit 1; }
case $1 in
    switch)
        printf 'switched\n' > "$JARVIS_UPDATER_FIXTURE/engine-switched"
        printf 'converted database\n' > "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT" ;;
    restore) rm -f -- "$JARVIS_UPDATER_FIXTURE/engine-switched" ;;
esac
EOF
prepare_engine_candidate() {
    local tag=$1 filter=${2:-.} asset="$fixture_dir/asset/jarvis-core-$1"
    prepare_migration_candidate "$tag" "$same_migrations"
    install -m 0755 "$fixture_dir/engine-helper-stub" "$asset/surrealdb-engine-migrate"
    install -m 0644 "$repo_dir/deploy/surrealdb/docker-compose.yml" "$asset/surrealdb-compose.yml"
    (cd "$asset" && sha256sum surrealdb-engine-migrate surrealdb-compose.yml >> artifact-binaries.sha256)
    jq --arg from "$old_engine_image" --arg to "$new_engine_image" \
        ".schema_migration |= (.version = 2 | .target = 27 | .engine = {from_image: \$from, to_image: \$to}) | $filter" \
        "$asset/release.json" > "$fixture_dir/migration-manifest"
    install -m 0644 "$fixture_dir/migration-manifest" "$asset/release.json"
    tar -C "$fixture_dir/asset" -czf "$fixture_dir/jarvis-core-$tag-linux-x86_64.tar.gz" "jarvis-core-$tag"
    (cd "$fixture_dir" && sha256sum "jarvis-core-$tag-linux-x86_64.tar.gz" > "jarvis-core-$tag-linux-x86_64.tar.gz.sha256")
    write_components "$asset/release.json" "$tag"
}

# The updater from before contract version 2 never stages or installs an
# engine migration: it reads it as an unsupported transition.
pre_engine_updater="$fixture_dir/update-core-release-pre-engine"
git -C "$repo_dir" show 877bf44bfa6d729c2aa04ab36618b8d8ab69085e:deploy/systemd/update-core-release.sh > "$pre_engine_updater"
prepare_engine_candidate v10.1.1
check_status=0
check_output=$(JARVIS_UPDATER_UNDER_TEST="$pre_engine_updater" run_updater --check) || check_status=$?
[[ $check_status == 2 ]]
grep -Fxq 'Schema:   unsupported transition' <<< "$check_output"
if JARVIS_UPDATER_UNDER_TEST="$pre_engine_updater" run_updater --stage v10.1.1 2>"$fixture_dir/engine-old.err"; then
    echo 'pre-engine updater staged an engine migration' >&2; exit 1
fi
grep -Fq 'does not authorize a migration from the active schema' "$fixture_dir/engine-old.err"
if JARVIS_UPDATER_UNDER_TEST="$pre_engine_updater" run_updater --version v10.1.1 2>"$fixture_dir/engine-old.err"; then
    echo 'pre-engine updater installed an engine migration' >&2; exit 1
fi
grep -Fq 'without authorizing a migration' "$fixture_dir/engine-old.err"
[[ ! -e /opt/jarvis/releases/v10.1.1 ]]

# This updater offers it to the owner and refuses it as a routine update.
check_status=0
check_output=$(run_updater --check) || check_status=$?
[[ $check_status == 2 ]]
grep -Fxq 'Schema:   migration required' <<< "$check_output"
for refused in --latest --version; do
    refused_args=("$refused")
    [[ $refused == --latest ]] || refused_args+=(v10.1.1)
    if run_updater "${refused_args[@]}" 2>"$fixture_dir/engine-routine.err"; then
        echo "routine update $refused applied an engine migration" >&2; exit 1
    fi
    grep -Fq 'run: sudo jarvis update --migrate v10.1.1' "$fixture_dir/engine-routine.err"
    [[ ! -e /opt/jarvis/releases/v10.1.1 ]]
done

# Malformed or unknown declarations are refused before staging.
for filter in '.schema_migration.target = 26' '.schema_migration.version = 3' \
    'del(.schema_migration.engine)' '.schema_migration.engine.to_image = "surrealdb/surrealdb:v4.1.0"' \
    '.schema_migration.engine.to_image = .schema_migration.engine.from_image' \
    '.schema_migration.engine.to_image |= sub("^surrealdb/"; "other/")' \
    '.schema_migration.engine.from_image = null' 'del(.tooling.local_devices)' \
    '.schema_migration.version = "2"' '.schema_migration.version = 2.0' '.schema_migration.target = 31' \
    '.schema_migration.engine.to_image |= ascii_upcase' '.schema_migration.engine.to_image += "\n"' \
    '.schema_migration.engine = "engine"' '.schema_migration.engine = []' \
    'del(.schema_migration.engine.to_image)' '.schema_migration.engine.extra = "x"'; do
    prepare_engine_candidate v10.1.1 "$filter"
    if run_updater --stage v10.1.1 2>"$fixture_dir/engine-malformed.err"; then
        echo "stage accepted a malformed engine migration: $filter" >&2; exit 1
    fi
    # The unit manager (artifact validation) refuses most of them before the
    # schema check; the rest fail that check.
    grep -Eq 'unsupported schema migration declaration|does not authorize a migration|declares a migration this updater does not support' \
        "$fixture_dir/engine-malformed.err" || { cat "$fixture_dir/engine-malformed.err" >&2; exit 1; }
    [[ ! -e /opt/jarvis/releases/v10.1.1 ]]
    [[ -z $(find /opt/jarvis/releases -maxdepth 1 -name '.staging.*' -print -quit) ]]
done

# The target range for version 2 is closed: 27 through 30.
prepare_engine_candidate v10.1.1 '.schema_migration.target = 30'
run_updater --stage v10.1.1
rm -rf -- /opt/jarvis/releases/v10.1.1

# A well-formed one stages without touching services.
prepare_engine_candidate v10.1.1
: > "$fixture_dir/systemctl.log"
run_updater --stage v10.1.1
grep -Eqx '[0-9a-f]{64}  jarvis-core-v10.1.1-linux-x86_64.tar.gz' /opt/jarvis/releases/v10.1.1/release.verification
if grep -Evq '^(is-active|is-enabled)( |$)' "$fixture_dir/systemctl.log"; then
    echo 'staging an engine switch changed service state' >&2; exit 1
fi

# --migrate-staged performs it with the candidate's helper. Every failure
# before commit restores the snapshot, configuration and release by itself.
engine_migrate() { # expected outcome, then optional environment assignments
    local expected=$1 status=0
    shift
    printf 'old database\n' > "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
    rm -f -- "$fixture_dir/migrated-once" "$fixture_dir/readyz-failed-once" "$fixture_dir/engine-switched"
    # Before activation no candidate Core starts: the old Core that comes
    # back must not simulate the candidate's schema migration.
    if [[ $expected == fail-early ]]; then touch "$fixture_dir/migrated-once"; expected=fail; fi
    : > "$fixture_dir/systemctl.log"
    # --migrate-staged relays its stderr through stdout.
    ( (( $# == 0 )) || export "$@"; run_updater --migrate-staged v10.1.1 ) \
        >"$fixture_dir/engine-migrate.log" 2>&1 || status=$?
    if [[ $expected == fail ]]; then
        [[ $status != 0 ]] || { echo "engine switch unexpectedly succeeded: $*" >&2; exit 1; }
        [[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v10.1.0 ]]
        cmp <(printf 'old database\n') "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
        [[ ! -e $fixture_dir/engine-switched ]]
    else
        [[ $status == 0 ]] || { cat "$fixture_dir/engine-migrate.log" >&2; exit 1; }
    fi
}
# Preflight runs before anything stops.
engine_migrate fail-early JARVIS_ENGINE_STUB_FAIL=preflight
grep -Fq 'engine switch preflight failed; nothing was stopped' "$fixture_dir/engine-migrate.log"
if grep -Evq '^(is-active|is-enabled|engine preflight)( |$)' "$fixture_dir/systemctl.log"; then
    echo 'a failed engine preflight changed service state' >&2; exit 1
fi
# Conversion or switch failures after the snapshot: restored before activation.
for step in convert switch; do
    engine_migrate fail-early JARVIS_ENGINE_STUB_FAIL="$step"
    grep -Fq 'engine switch failed; previous database, SurrealDB image and release restored' "$fixture_dir/engine-migrate.log"
    grep -Fxq 'stop jarvis-config-broker.service jarvis-codex-broker.service' "$fixture_dir/systemctl.log"
    grep -Eq "^engine restore txn\.[A-Za-z0-9]{8}$" "$fixture_dir/systemctl.log"
    grep -Fxq 'start jarvis-core.service' "$fixture_dir/systemctl.log"
done
# A candidate that fails readiness after the switch: the release transaction
# restores the engine configuration, the snapshot and the previous release.
engine_migrate fail JARVIS_UPDATER_READYZ_FAIL=true
grep -Fq 'migration activation failed' "$fixture_dir/engine-migrate.log"
grep -Eq "^engine switch txn\.[A-Za-z0-9]{8} " "$fixture_dir/systemctl.log"
grep -Eq "^engine restore txn\.[A-Za-z0-9]{8}$" "$fixture_dir/systemctl.log"
# A unit install that fails after the switch on a host whose units cannot be
# verified (here: the PolicyKit directory is not a directory, so the install
# refuses before it writes anything and the previous units fail their check):
# the engine and data go back, but nothing is started.
mv "$fixture_dir/polkit" "$fixture_dir/polkit.saved"
printf 'not a directory\n' > "$fixture_dir/polkit"
engine_migrate fail
grep -Fq 'unsafe PolicyKit directory' "$fixture_dir/engine-migrate.log"
grep -Fq 'managed unit installation failed' "$fixture_dir/engine-migrate.log"
grep -Fq 'previous units could not be verified; services remain stopped' "$fixture_dir/engine-migrate.log"
grep -Eq "^engine switch txn\.[A-Za-z0-9]{8} " "$fixture_dir/systemctl.log"
grep -Eq "^engine restore txn\.[A-Za-z0-9]{8}$" "$fixture_dir/systemctl.log"
if grep -Exq 'start jarvis-(core|surrealdb|config-broker)\.service' "$fixture_dir/systemctl.log"; then
    echo 'services started on unverified units' >&2; exit 1
fi
rm -f -- "$fixture_dir/polkit"
mv "$fixture_dir/polkit.saved" "$fixture_dir/polkit"
# Success: preflight, snapshot, clients stopped, convert, switch, activate,
# commit. Nothing is restored afterwards and there is no engine rollback.
engine_migrate ok
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v10.1.1 ]]
cmp <(printf 'candidate database\n') "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
[[ -e $fixture_dir/engine-switched ]]
[[ $(grep -E '^engine ' "$fixture_dir/systemctl.log" | cut -d' ' -f2) == $'preflight\nconvert\nswitch' ]]
grep -Eq "^engine convert txn\.[A-Za-z0-9]{8} $old_engine_image $new_engine_image$" "$fixture_dir/systemctl.log"
grep -Eq "^engine switch txn\.[A-Za-z0-9]{8} $old_engine_image $new_engine_image /opt/jarvis/releases/v10.1.1/surrealdb-compose.yml$" "$fixture_dir/systemctl.log"
find "$JARVIS_SCHEMA_FIXTURE_ROOT/migration-backups" -name committed | grep -q .
seed_active_release v10.1.0 "$same_migrations"
prepare_engine_candidate v10.1.1
run_updater --stage v10.1.1
# The unit manager checks the declaration on its own, too.
engine_release=/opt/jarvis/releases/v10.1.1
"$engine_release/manage-systemd-units" validate-artifacts "$engine_release"
cp "$engine_release/release.json" "$fixture_dir/engine-release.json"
for filter in '.schema_migration.engine.to_image += "\n"' '.schema_migration.from_sha256[0] += "\n"' \
    '.schema_migration.version = "2"' '.schema_migration.version = 2.0' '.schema_migration.target = 31' \
    '.schema_migration.engine.extra = "x"' '.schema_migration.engine.from_image |= ascii_upcase'; do
    jq "$filter" "$fixture_dir/engine-release.json" > "$engine_release/release.json"
    if "$engine_release/manage-systemd-units" validate-artifacts "$engine_release" 2>"$fixture_dir/engine-units.err"; then
        echo "unit manager accepted a malformed engine migration: $filter" >&2; exit 1
    fi
    grep -Fq 'unsupported schema migration declaration' "$fixture_dir/engine-units.err"
done
rm -rf -- /opt/jarvis/releases/v10.1.1

prepare_migration_candidate v10.1.1 "$same_migrations"
: > "$fixture_dir/systemctl.log"
run_updater --stage v10.1.1
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v10.1.0 ]]
grep -Eqx '[0-9a-f]{64}  jarvis-core-v10.1.1-linux-x86_64.tar.gz' /opt/jarvis/releases/v10.1.1/release.verification
[[ $(stat -c '%U:%G:%a' /opt/jarvis/releases/v10.1.1/release.verification) == root:root:644 ]]
if grep -Evq '^(is-active|is-enabled)( |$)' "$fixture_dir/systemctl.log"; then
    echo 'stage changed service state' >&2; exit 1
fi
grep -Fq 'already staged' <<< "$(run_updater --stage v10.1.1)"
if run_updater 2>"$fixture_dir/staged-latest.err"; then
    echo 'routine update activated a staged migration' >&2; exit 1
fi
grep -Fq 'staged for a schema migration, run: sudo jarvis update --migrate v10.1.1' "$fixture_dir/staged-latest.err"

# A directory with the stale full-path marker is named for manual removal and
# never deleted automatically.
cp /opt/jarvis/releases/v10.1.1/release.verification "$fixture_dir/staged-marker"
printf '%064d  /opt/jarvis/releases/.staging.fixture/jarvis-core-v10.1.1-linux-x86_64.tar.gz\n' 0 \
    > /opt/jarvis/releases/v10.1.1/release.verification
if run_updater --stage v10.1.1 2>"$fixture_dir/stage-marker.err"; then
    echo 'stage accepted a full-path verification marker' >&2; exit 1
fi
grep -Fq '/opt/jarvis/releases/v10.1.1 exists but is not a verified release' "$fixture_dir/stage-marker.err"
[[ -d /opt/jarvis/releases/v10.1.1 ]]
install -m 0644 "$fixture_dir/staged-marker" /opt/jarvis/releases/v10.1.1/release.verification

printf 'old database\n' > "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
rm -f -- "$fixture_dir/migrated-once"
run_updater --migrate-staged v10.1.1
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v10.1.1 ]]
cmp <(printf 'candidate database\n') "$JARVIS_SCHEMA_FIXTURE_ROOT/surrealdb/CURRENT"
# Staging only ever targets a newer release than the active one.
for stale in v10.1.0 v10.1.1; do
    if run_updater --stage "$stale" 2>"$fixture_dir/stage-stale.err"; then
        echo "stage accepted a non-newer release $stale" >&2; exit 1
    fi
    grep -Fq 'staging requires a release newer than the active v10.1.1' "$fixture_dir/stage-stale.err"
done
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v10.1.1 ]]

# Optional Laya lifecycle: fake systemd deliberately drops the service when
# its required socket restarts. The updater must explicitly restore warmness.
unset JARVIS_SCHEMA_FIXTURE_ROOT JARVIS_SCHEMA_TEST_MODE JARVIS_MIGRATION_FIXTURE
export JARVIS_LAYA_STATE_FIXTURE=true
set_laya_state() {
    rm -f -- "$fixture_dir"/jarvis-laya.{socket,service}.{active,enabled}
    for state in "$@"; do
        touch "$fixture_dir/jarvis-laya.$state"
    done
}
assert_laya_state() {
    local expected=$1 actual=
    for state in socket.active service.active socket.enabled service.enabled; do
        [[ ! -e $fixture_dir/jarvis-laya.$state ]] || actual+="$state "
    done
    [[ $actual == "$expected" ]] || {
        echo "Laya lifecycle mismatch: expected '$expected', got '$actual'" >&2
        exit 1
    }
}
prepare_laya_candidate() {
    local tag=$1
    prepare_candidate "$tag" "$same_migrations" "${tag#v}" "${tag#v}" "${tag#v}" true '' true
}
for mode in disabled inactive socket_only warm; do
    seed_active_release v11.0.0 "$same_migrations" true true
    case $mode in
        disabled)
            set_laya_state ; expected='' ;;
        inactive)
            # Enabled is independent from active; a stopped enabled service
            # must not be started just because its unit definition changed.
            set_laya_state service.enabled ; expected='service.enabled ' ;;
        socket_only)
            set_laya_state socket.active socket.enabled ; expected='socket.active socket.enabled ' ;;
        warm)
            set_laya_state socket.active service.active service.enabled ; expected='socket.active service.active service.enabled ' ;;
    esac
    prepare_laya_candidate v11.0.1
    run_updater
    [[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v11.0.1 ]]
    assert_laya_state "$expected"
    if grep -Eq '^(enable|disable) jarvis-laya\.' "$fixture_dir/systemctl.log"; then
        echo "updater changed the owner's Laya enablement" >&2; exit 1
    fi

    # Failed next activation must restore the prior release AND the owner's
    # original active/enabled state, not merely restore the unit files.
    prepare_laya_candidate v11.0.2
    rm -f -- "$fixture_dir/readyz-failed-once"
    if JARVIS_UPDATER_READYZ_FAIL=true run_updater; then
        echo "failed Laya $mode activation unexpectedly succeeded" >&2; exit 1
    fi
    [[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v11.0.1 ]]
    assert_laya_state "$expected"
done
# Subscription worker update/rollback must preserve opt-in and current active
# state; socket-only use must not silently launch a persistent worker.
unset JARVIS_LAYA_STATE_FIXTURE
export JARVIS_CLAUDE_STATE_FIXTURE=true
set_claude_state() {
    rm -f -- "$fixture_dir"/jarvis-claude.{socket,service}.{active,enabled}
    for state in "$@"; do
        touch "$fixture_dir/jarvis-claude.$state"
    done
}
assert_claude_state() {
    local expected=$1 actual=
    for state in socket.active service.active socket.enabled service.enabled; do
        [[ ! -e $fixture_dir/jarvis-claude.$state ]] || actual+="$state "
    done
    [[ $actual == "$expected" ]] || {
        echo "Claude lifecycle mismatch: expected '$expected', got '$actual'" >&2
        exit 1
    }
}
for mode in disabled inactive socket_only active; do
    seed_active_release v12.0.0 "$same_migrations" true false true
    case $mode in
        disabled) set_claude_state ; expected='' ;;
        inactive) set_claude_state service.enabled ; expected='service.enabled ' ;;
        socket_only) set_claude_state socket.active socket.enabled ; expected='socket.active socket.enabled ' ;;
        active) set_claude_state socket.active service.active socket.enabled ; expected='socket.active service.active socket.enabled ' ;;
    esac
    prepare_candidate v12.0.1 "$same_migrations" 12.0.1 12.0.1 12.0.1 true '' false true
    run_updater
    [[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v12.0.1 ]]
    assert_claude_state "$expected"
    if grep -Eq '^(enable|disable) jarvis-claude\.' "$fixture_dir/systemctl.log"; then
        echo "updater changed the owner's Claude worker enablement" >&2; exit 1
    fi

    prepare_candidate v12.0.2 "$same_migrations" 12.0.2 12.0.2 12.0.2 true '' false true
    rm -f -- "$fixture_dir/readyz-failed-once"
    if JARVIS_UPDATER_READYZ_FAIL=true run_updater; then
        echo "failed Claude $mode activation unexpectedly succeeded" >&2; exit 1
    fi
    [[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v12.0.1 ]]
    assert_claude_state "$expected"
done
# A stop of the running worker that fails twice is retried quietly; one that
# fails three times is reported once and the activation is restored.
active_claude='socket.active service.active socket.enabled '
set_claude_state socket.active service.active socket.enabled
prepare_candidate v12.0.5 "$same_migrations" 12.0.5 12.0.5 12.0.5 true '' false true
rm -f -- "$fixture_dir/stop-failures"
JARVIS_UPDATER_STOP_FAILS=2 run_updater 2>"$fixture_dir/stop-retry.err"
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v12.0.5 ]]
assert_claude_state "$active_claude"
if grep -q 'could not stop' "$fixture_dir/stop-retry.err"; then
    echo "a stop that recovered was reported" >&2; exit 1
fi
prepare_candidate v12.0.6 "$same_migrations" 12.0.6 12.0.6 12.0.6 true '' false true
rm -f -- "$fixture_dir/stop-failures"
if JARVIS_UPDATER_STOP_FAILS=3 run_updater 2>"$fixture_dir/stop-fail.err"; then
    echo "activation with a failing worker stop unexpectedly succeeded" >&2; exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v12.0.5 ]]
assert_claude_state "$active_claude"
[[ $(grep -c 'could not stop jarvis-claude.service' "$fixture_dir/stop-fail.err") == 1 ]]
# Regression (v0.0.38 -> v0.0.40 on the Home Node): the first release that
# installs jarvis-claude.service (no [Install] section) turns it from
# not-found into "static". That is not an owner opt-in and must not fail
# activation, nor its failure restore.
seed_active_release v12.0.0 "$same_migrations" true false false
set_claude_state
[[ ! -e $systemd_fixture/jarvis-claude.service ]]
prepare_candidate v12.0.3 "$same_migrations" 12.0.3 12.0.3 12.0.3 true '' false true
rm -f -- "$fixture_dir/readyz-failed-once"
if JARVIS_UPDATER_READYZ_FAIL=true run_updater; then
    echo "failed first-worker activation unexpectedly succeeded" >&2; exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v12.0.0 ]]
[[ ! -e $systemd_fixture/jarvis-claude.service ]]
prepare_candidate v12.0.4 "$same_migrations" 12.0.4 12.0.4 12.0.4 true '' false true
run_updater
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v12.0.4 ]]
grep -q 'ExecStart' "$systemd_fixture/jarvis-claude.service"
assert_claude_state ''

# Rollback guard: back to the pre-worker release is refused once the owner
# enabled the worker, and allowed while it is merely installed (static
# service, disabled socket).
set_claude_state socket.enabled
if run_updater --rollback-version v12.0.0; then
    echo "rollback ignored an owner-enabled Claude worker" >&2; exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v12.0.4 ]]
set_claude_state
run_updater --rollback-version v12.0.0
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v12.0.0 ]]

# Optional daily backup timer: updates install it disabled and never change
# the owner's choice; rolling back to a release without it is refused while
# the owner uses it. The static service is never asked whether it is enabled.
unset JARVIS_CLAUDE_STATE_FIXTURE
export JARVIS_BACKUP_STATE_FIXTURE=true
set_backup_state() {
    rm -f -- "$fixture_dir"/jarvis-backup.{timer,service}.{active,enabled}
    for state in "$@"; do
        touch "$fixture_dir/jarvis-backup.$state"
    done
}
backup_owner_choice_untouched() {
    if grep -Eq '^(enable|disable|reenable|mask|unmask|start|stop|restart)( --[a-z-]+)* jarvis-backup\.' "$fixture_dir/systemctl.log"; then
        echo "updater changed the owner's backup timer choice" >&2; exit 1
    fi
}
seed_active_release v13.0.0 "$same_migrations"
set_backup_state
: > "$fixture_dir/systemctl.log"
JARVIS_FIXTURE_BACKUP_TIMER=true prepare_candidate v13.0.1 "$same_migrations"
run_updater
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.0.1 ]]
for unit in jarvis-backup.service jarvis-backup.timer; do
    cmp "/opt/jarvis/current/systemd-$unit" "$systemd_fixture/$unit"
done
grep -Fxq 'try-restart jarvis-backup.timer' "$fixture_dir/systemctl.log"
[[ ! -e $fixture_dir/jarvis-backup.timer.enabled ]]
backup_owner_choice_untouched
set_backup_state timer.enabled timer.active
JARVIS_FIXTURE_BACKUP_TIMER=true prepare_candidate v13.0.2 "$same_migrations"
run_updater
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.0.2 ]]
[[ -e $fixture_dir/jarvis-backup.timer.enabled && -e $fixture_dir/jarvis-backup.timer.active ]]
backup_owner_choice_untouched
for state in timer.enabled timer.active service.active; do
    set_backup_state "$state"
    if run_updater --rollback-version v13.0.0 2>"$fixture_dir/backup-rollback.err"; then
        echo "rollback ignored backup timer state: $state" >&2; exit 1
    fi
    grep -Fq 'systemctl disable --now jarvis-backup.timer` and wait for jarvis-backup.service to finish' \
        "$fixture_dir/backup-rollback.err"
    [[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.0.2 ]]
    [[ -f $systemd_fixture/jarvis-backup.timer && -f $systemd_fixture/jarvis-backup.service ]]
done
set_backup_state
run_updater --rollback-version v13.0.0
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.0.0 ]]
[[ ! -e $systemd_fixture/jarvis-backup.timer && ! -e $systemd_fixture/jarvis-backup.service ]]
if grep -Eq '^is-enabled( --[a-z-]+)* jarvis-backup[.]service' "$fixture_dir/systemctl.log"; then
    echo "updater asked whether the static backup service is enabled" >&2; exit 1
fi
unset JARVIS_BACKUP_STATE_FIXTURE

# Optional signal copier: an update installs it off, restarts only what runs
# while Core is stopped, and says so when it does not come back. Rolling back to
# a release without it is refused while either service is enabled or active.
copier_broker=jarvis-copier-broker.service
copier_ingest=jarvis-signal-ingest.service
copier_owner_choice_untouched() {
    if grep -Eq '^(enable|disable|reenable|mask|unmask|start|stop|restart)( --[a-z-]+)* jarvis-(copier-broker|signal-ingest)\.' \
        "$fixture_dir/systemctl.log"; then
        echo "updater enabled, started or stopped the signal copier" >&2; exit 1
    fi
}
copier_restarts_while_core_is_stopped() {
    local unit stop start restart
    stop=$(grep -nFx 'stop jarvis-core.service' "$fixture_dir/systemctl.log" | tail -n 1 | cut -d: -f1)
    start=$(grep -nFx 'start jarvis-core.service' "$fixture_dir/systemctl.log" | tail -n 1 | cut -d: -f1)
    for unit in "$copier_broker" "$copier_ingest"; do
        restart=$(grep -nFx "try-restart $unit" "$fixture_dir/systemctl.log" | tail -n 1 | cut -d: -f1)
        [[ -n $restart && $stop -lt $restart && $restart -lt $start ]]
    done
}
export JARVIS_COPIER_STATE=
JARVIS_FIXTURE_NO_COPIER_UNITS=true seed_active_release v13.1.0 "$same_migrations"
if grep -Eq '^    jarvis-(copier-broker|signal-ingest)\.service$' /opt/jarvis/releases/v13.1.0/manage-systemd-units; then
    echo "the fixture manager still knows the copier units" >&2; exit 1
fi
: > "$fixture_dir/systemctl.log"
JARVIS_FIXTURE_SIGNAL_COPIER=true prepare_candidate v13.1.1 "$same_migrations"
run_updater 2> "$fixture_dir/copier.err"
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.1.1 ]]
for unit in "$copier_broker" "$copier_ingest"; do
    cmp "/opt/jarvis/current/systemd-$unit" "$systemd_fixture/$unit"
done
copier_owner_choice_untouched
if grep -Fq 'ran before' "$fixture_dir/copier.err"; then
    echo "updater warned about a copier that never ran" >&2; exit 1
fi

# Running services: restarted with Core, no warning when they come back.
JARVIS_COPIER_STATE="$copier_broker:active $copier_broker:enabled $copier_ingest:active $copier_ingest:enabled"
: > "$fixture_dir/systemctl.log"
JARVIS_FIXTURE_SIGNAL_COPIER=true prepare_candidate v13.1.2 "$same_migrations"
run_updater 2> "$fixture_dir/copier.err"
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.1.2 ]]
copier_restarts_while_core_is_stopped
copier_owner_choice_untouched
if grep -Fq 'ran before' "$fixture_dir/copier.err"; then
    echo "updater warned about a copier that runs" >&2; exit 1
fi

# A copier that does not come back is reported and does not fail the update.
: > "$fixture_dir/systemctl.log"
JARVIS_FIXTURE_SIGNAL_COPIER=true prepare_candidate v13.1.3 "$same_migrations"
JARVIS_COPIER_DIES=true run_updater 2> "$fixture_dir/copier.err"
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.1.3 ]]
grep -Fq "WARNING $copier_broker ran before and does not run now: open copied trades are not watched" "$fixture_dir/copier.err"
grep -Fq "WARNING $copier_ingest ran before and does not run now: no new signals are read" "$fixture_dir/copier.err"
copier_owner_choice_untouched

# The same after a failed update: the restore restarts and reports it too.
: > "$fixture_dir/systemctl.log"
echo 0 > "$fixture_dir/readyz-failed-once"
JARVIS_FIXTURE_SIGNAL_COPIER=true prepare_candidate v13.1.4 "$same_migrations"
if JARVIS_COPIER_DIES=true JARVIS_UPDATER_READYZ_FAIL=true run_updater 2> "$fixture_dir/copier.err"; then
    echo "failed activation with a signal copier unexpectedly succeeded" >&2; exit 1
fi
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.1.3 ]]
[[ $(grep -cFx "try-restart $copier_broker" "$fixture_dir/systemctl.log") == 2 ]]
copier_restarts_while_core_is_stopped
[[ $(grep -cF "WARNING $copier_broker ran before" "$fixture_dir/copier.err") == 1 ]]
copier_owner_choice_untouched

for state in "$copier_broker:enabled" "$copier_broker:active" "$copier_ingest:enabled" "$copier_ingest:active" \
    "$copier_broker:activating" "$copier_ingest:activating"; do
    JARVIS_COPIER_STATE=$state
    if run_updater --rollback-version v13.1.0 2> "$fixture_dir/copier.err"; then
        echo "rollback ignored the signal copier state: $state" >&2; exit 1
    fi
    grep -Fq 'sudo jarvis copier halt --flatten' "$fixture_dir/copier.err"
    grep -Fq "systemctl disable --now $copier_broker $copier_ingest" "$fixture_dir/copier.err"
    [[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.1.3 ]]
    [[ -f $systemd_fixture/$copier_broker && -f $systemd_fixture/$copier_ingest ]]
done
# Between two releases that both have it, an enabled copier does not matter.
run_updater --rollback-version v13.1.2
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.1.2 ]]
JARVIS_COPIER_STATE=
run_updater --rollback-version v13.1.0
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v13.1.0 ]]
# The target's manager does not know these units, so the current one removed them.
[[ ! -e $systemd_fixture/$copier_broker && ! -e $systemd_fixture/$copier_ingest ]]

# A repair and a restore that both fail still report the copier: the repair
# hides the output of its restart, and the restore stops before its own report.
JARVIS_FIXTURE_SIGNAL_COPIER=true seed_active_release v13.1.5 "$same_migrations"
JARVIS_COPIER_STATE="$copier_broker:active"
: > "$fixture_dir/systemctl.log"
echo 0 > "$fixture_dir/readyz-failed-once"
printf '# drift\n' >> "$systemd_fixture/jarvis-config-broker.service"
JARVIS_FIXTURE_SIGNAL_COPIER=true prepare_candidate v13.1.5 "$same_migrations"
if JARVIS_COPIER_DIES=true JARVIS_UPDATER_READYZ_FAIL=true run_updater --version v13.1.5 2> "$fixture_dir/copier.err"; then
    echo "failed repair with a signal copier unexpectedly succeeded" >&2; exit 1
fi
grep -Fq 'same-version unit repair failed' "$fixture_dir/copier.err"
[[ $(grep -cF "WARNING $copier_broker ran before" "$fixture_dir/copier.err") == 1 ]]

JARVIS_FIXTURE_SIGNAL_COPIER=true seed_active_release v13.1.6 "$same_migrations"
: > "$fixture_dir/systemctl.log"
# 24 failed polls: the new release and the restored one both stay unready.
echo -12 > "$fixture_dir/readyz-failed-once"
JARVIS_FIXTURE_SIGNAL_COPIER=true prepare_candidate v13.1.7 "$same_migrations"
if JARVIS_COPIER_DIES=true JARVIS_UPDATER_READYZ_FAIL=true run_updater 2> "$fixture_dir/copier.err"; then
    echo "failed restore with a signal copier unexpectedly succeeded" >&2; exit 1
fi
grep -Fq 'CRITICAL: automatic release/unit restoration failed' "$fixture_dir/copier.err"
[[ $(grep -cF "WARNING $copier_broker ran before" "$fixture_dir/copier.err") == 1 ]]
unset JARVIS_COPIER_STATE

# A candidate that declares core_env_template merges core.env with its own
# binary and template after the unit install and before Core stops. A refused
# merge only warns; an undeclared candidate never merges.
seed_active_release v14.0.0 "$same_migrations"
: > "$fixture_dir/systemctl.log"
JARVIS_FIXTURE_CORE_ENV=true prepare_candidate v14.0.1 "$same_migrations"
run_updater > "$fixture_dir/core-env.out"
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v14.0.1 ]]
merge_line=$(grep -nFx 'jarvis env merge --template /opt/jarvis/releases/v14.0.1/core.env.template' \
    "$fixture_dir/systemctl.log" | cut -d: -f1)
stop_line=$(grep -nFx 'stop jarvis-core.service' "$fixture_dir/systemctl.log" | head -n 1 | cut -d: -f1)
[[ -n $merge_line && -n $stop_line && $merge_line -lt $stop_line ]]
grep -Fxq 'jarvis updater: core.env: added 1 settings (commented, off): JARVIS_MEMORY_ENABLED' \
    "$fixture_dir/core-env.out"
: > "$fixture_dir/systemctl.log"
touch "$fixture_dir/core-env-refused"
JARVIS_FIXTURE_CORE_ENV=true prepare_candidate v14.0.2 "$same_migrations"
run_updater 2> "$fixture_dir/core-env.err"
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v14.0.2 ]]
grep -Fxq 'jarvis updater: WARNING core.env not merged: core.env line 2 has a carriage return (CRLF); convert the file to LF by hand; run sudo jarvis env merge after fixing' \
    "$fixture_dir/core-env.err"
grep -Fxq 'stop jarvis-core.service' "$fixture_dir/systemctl.log"
rm -f -- "$fixture_dir/core-env-refused"
: > "$fixture_dir/systemctl.log"
prepare_candidate v14.0.3 "$same_migrations"
run_updater
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v14.0.3 ]]
if grep -Fq 'jarvis env' "$fixture_dir/systemctl.log"; then
    echo "an undeclared candidate ran jarvis env merge" >&2; exit 1
fi

# Rollback guard: a target whose Core unit does not load surreal.env is
# refused while core.env has no password (it lives only in surreal.env), and
# allowed while core.env still holds it. The value is never printed.
JARVIS_FIXTURE_NO_SURREAL_ENV=true seed_active_release v15.0.0 "$same_migrations"
if grep -Fq 'surreal.env' /opt/jarvis/releases/v15.0.0/systemd-jarvis-core.service; then
    echo "fixture release still loads surreal.env" >&2; exit 1
fi
rm -f -- /etc/jarvis/core.env
prepare_candidate v15.0.1 "$same_migrations"
run_updater
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v15.0.1 ]]
for contents in '' 'JARVIS_A=1\n' 'JARVIS_SURREAL_PASSWORD=\n' 'JARVIS_SURREAL_PASSWORD=""\n' \
    '# JARVIS_SURREAL_PASSWORD=fixture-s3cr3t\n'; do
    printf '%b' "$contents" >/etc/jarvis/core.env
    if run_updater --rollback-version v15.0.0 2> "$fixture_dir/surreal.err"; then
        echo "rollback ignored a password kept only in surreal.env: $contents" >&2; exit 1
    fi
    grep -Fq 'does not load /etc/jarvis/secrets/surreal.env' "$fixture_dir/surreal.err"
    grep -Fq 'docs/JARVIS_ADMIN_CLI.md' "$fixture_dir/surreal.err"
    [[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v15.0.1 ]]
done
printf 'JARVIS_A=1\nJARVIS_SURREAL_PASSWORD=fixture-s3cr3t\n' > /etc/jarvis/core.env
run_updater --rollback-version v15.0.0 > "$fixture_dir/surreal.out" 2> "$fixture_dir/surreal.err"
[[ $(readlink -f /opt/jarvis/current) == /opt/jarvis/releases/v15.0.0 ]]
if grep -Fq 'fixture-s3cr3t' "$fixture_dir/surreal.out" "$fixture_dir/surreal.err"; then
    echo "updater printed the database password" >&2; exit 1
fi
rm -f -- /etc/jarvis/core.env
echo "Home Node updater fixture tests passed"
