#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: $0 stage|package vMAJOR.MINOR.PATCH REVISION [OUTPUT_ROOT]" >&2
  exit 2
}

verify_admin_helper_candidate() {
  local release=$1 helper matches
  jq -e '.tooling.admin_helpers == 1 and (.tooling.admin_helpers | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare admin-helper tooling capability 1" >&2
    exit 1
  }
  [[ -f "$release/artifact-binaries.sha256" && ! -L "$release/artifact-binaries.sha256" ]] || {
    echo "release candidate artifact checksum manifest is missing or unsafe" >&2
    exit 1
  }
  for helper in jarvis-models jarvis-credentials jarvis-backup jarvis-housekeeping; do
    [[ -f "$release/$helper" && ! -L "$release/$helper" && -x "$release/$helper" ]] || {
      echo "release candidate is missing executable $helper" >&2
      exit 1
    }
    matches=$(awk -v helper="$helper" '$2 == helper { count++ } END { print count + 0 }' \
      "$release/artifact-binaries.sha256")
    [[ $matches == 1 ]] || {
      echo "release candidate does not uniquely checksum-bind $helper" >&2
      exit 1
    }
  done
  [[ -f "$release/pricing-registry.json" && ! -L "$release/pricing-registry.json" ]] || {
    echo "release candidate is missing the reviewed pricing registry" >&2
    exit 1
  }
  jq -e '.version == 1 and (.models | type == "array")' \
    "$release/pricing-registry.json" >/dev/null || {
    echo "release candidate pricing registry is malformed" >&2
    exit 1
  }
  matches=$(awk '$2 == "pricing-registry.json" { count++ } END { print count + 0 }' \
    "$release/artifact-binaries.sha256")
  [[ $matches == 1 ]] || {
    echo "release candidate does not uniquely checksum-bind pricing-registry.json" >&2
    exit 1
  }
}

verify_systemd_unit_candidate() {
  local release=$1
  jq -e '.tooling.model_catalog == 1 and (.tooling.model_catalog | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare model-catalog capability 1" >&2
    exit 1
  }
  jq -e '.tooling.laya_runtime == 1 and (.tooling.laya_runtime | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare Laya runtime capability 1" >&2
    exit 1
  }
  jq -e '.tooling.subscription_workers == 1 and (.tooling.subscription_workers | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare subscription-worker capability 1" >&2
    exit 1
  }
  jq -e '.tooling.codex_chat_worker == 1 and (.tooling.codex_chat_worker | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare Codex chat worker capability 1" >&2
    exit 1
  }
  jq -e '.tooling.ibkr_broker == 1 and (.tooling.ibkr_broker | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare IBKR broker capability 1" >&2
    exit 1
  }
  jq -e '.tooling.page_reader == 1 and (.tooling.page_reader | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare page reader capability 1" >&2
    exit 1
  }
  jq -e '.tooling.model_policy_directory == 1 and (.tooling.model_policy_directory | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare model-policy directory capability 1" >&2
    exit 1
  }
  jq -e '.tooling.backup_timer == 1 and (.tooling.backup_timer | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare backup-timer capability 1" >&2
    exit 1
  }
  jq -e '.tooling.housekeeping_timer == 1 and (.tooling.housekeeping_timer | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare housekeeping-timer capability 1" >&2
    exit 1
  }
  jq -e '.tooling.systemd_units == 1 and (.tooling.systemd_units | type) == "number"' \
    "$release/release.json" >/dev/null || {
    echo "release candidate does not declare managed-systemd capability 1" >&2
    exit 1
  }
  "$release/manage-systemd-units" validate-artifacts "$release"
}

[[ $# -ge 3 && $# -le 4 ]] || usage
mode=$1
release_tag=$2
release_revision=$3
output_root=${4:-dist}
[[ "$mode" == stage || "$mode" == package ]] || usage
[[ "$release_tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
  echo "release tag must use stable vMAJOR.MINOR.PATCH form" >&2
  exit 1
}
[[ "$release_revision" =~ ^[0-9a-f]{40}$ ]] || {
  echo "release revision must be a full lowercase Git commit SHA" >&2
  exit 1
}

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)
cd "$repo_root"
release_name="jarvis-core-$release_tag"
stage_root="$output_root/candidate"
release_dir="$stage_root/$release_name"
artifact="$output_root/$release_name-linux-x86_64.tar.gz"
components_asset="$output_root/$release_name-components.json"

if [[ "$mode" == package ]]; then
  [[ -d "$release_dir" ]] || {
    echo "staged release candidate is missing: $release_dir" >&2
    exit 1
  }
  manifest_tag=$(jq -r '.tag' "$release_dir/release.json")
  manifest_revision=$(jq -r '.revision' "$release_dir/release.json")
  [[ "$manifest_tag" == "$release_tag" && "$manifest_revision" == "$release_revision" ]] || {
    echo "staged release manifest does not match requested tag/revision" >&2
    exit 1
  }
  verify_admin_helper_candidate "$release_dir"
  verify_systemd_unit_candidate "$release_dir"
  (cd "$release_dir" && sha256sum --check --strict artifact-binaries.sha256)
  mkdir -p "$output_root"
  tar --sort=name --mtime="@${SOURCE_DATE_EPOCH:-0}" --owner=0 --group=0 --numeric-owner \
    -C "$stage_root" -czf "$artifact" "$release_name"
  (cd "$output_root" && sha256sum "$(basename "$artifact")" > "$(basename "$artifact").sha256")
  # The schema fields let installed updaters report whether the published
  # release needs an explicit owner migration before downloading the archive.
  jq '{tag, revision, components, schema_sha256, schema_migration}' "$release_dir/release.json" > "$components_asset"
  (cd "$output_root" && sha256sum "$(basename "$components_asset")" > "$(basename "$components_asset").sha256")
  echo "Packaged tested candidate: $artifact"
  exit 0
fi

source /etc/os-release
[[ "${ID:-}" == ubuntu && "${VERSION_ID:-}" == 26.04 ]] || {
  echo "release staging requires the canonical Ubuntu 26.04 builder" >&2
  exit 1
}
[[ "$(rustc --version)" == "rustc 1.97.1 (8bab26f4f 2026-07-14)" ]] || {
  echo "release staging requires rustc 1.97.1 (8bab26f4f 2026-07-14)" >&2
  rustc -Vv >&2
  exit 1
}
[[ "$(cargo --version)" == "cargo 1.97.1 (c980f4866 2026-06-30)" ]] || {
  echo "release staging requires cargo 1.97.1 (c980f4866 2026-06-30)" >&2
  cargo -Vv >&2
  exit 1
}
[[ "$(node --version)" == "v24.20.0" ]] || {
  echo "release staging requires Node.js v24.20.0" >&2
  node --version >&2
  exit 1
}
[[ -z "${RUSTFLAGS:-}" && -z "${CARGO_ENCODED_RUSTFLAGS:-}" ]] || {
  echo "refusing inherited Rust flags for a release build" >&2
  exit 1
}
[[ "$(git rev-parse HEAD)" == "$release_revision" ]] || {
  echo "release revision does not match the checked-out commit" >&2
  exit 1
}
[[ -z "$(git status --porcelain --untracked-files=normal)" ]] || {
  echo "release staging requires a clean working tree" >&2
  exit 1
}
[[ ! -e "$release_dir" ]] || {
  echo "refusing to overwrite existing candidate: $release_dir" >&2
  exit 1
}

effective_cargo_home=${CARGO_HOME:-$HOME/.cargo}
deterministic_rustflags="--remap-path-prefix=$repo_root=/usr/src/PersonalJarvis --remap-path-prefix=$effective_cargo_home=/usr/local/cargo"
release_target_dir=${CARGO_TARGET_DIR:-$repo_root/target/release-candidate}
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-0}
export CARGO_INCREMENTAL=0
export CARGO_TARGET_DIR=$release_target_dir
export RUSTFLAGS=$deterministic_rustflags

bash jarvis-core-admin/scripts/verify-versions.sh
workspace_metadata=$(cargo metadata --locked --no-deps --format-version 1)
app_metadata=$(cargo metadata --locked --no-deps --format-version 1 \
  --manifest-path jarvis-core-admin/src-tauri/Cargo.toml)
core_version=$(jq -er '.packages[] | select(.name == "jarvis-api") | .version' <<<"$workspace_metadata")
cli_version=$(jq -er '.packages[] | select(.name == "jarvis-admin") | .version' <<<"$workspace_metadata")
core_admin_version=$(jq -er '.packages[] | select(.name == "jarvis-core-admin") | .version' <<<"$app_metadata")

# One Cargo invocation produces every release executable. Later steps copy and
# test these exact bytes; nothing recompiles between acceptance and packaging.
cargo build --locked --release \
  -p jarvis-api --bins \
  -p jarvis-codex --bin jarvis-codex-runtime \
  -p jarvis-core --bin jarvis-agent-bundle \
  -p jarvis-ibkr --bin jarvis-ibkr-broker \
  -p jarvis-page-reader --bin jarvis-page-reader \
  -p jarvis-admin --bin jarvis

# The Linux graphical administrator is a separate Tauri workspace. Its Vue
# assets and Rust executable are built once here; the exact executable is then
# staged, acceptance-tested and published with the Core release candidate.
npm ci --prefix jarvis-core-admin
npm run build --prefix jarvis-core-admin
cargo build --locked --release \
  --manifest-path jarvis-core-admin/src-tauri/Cargo.toml \
  --features custom-protocol \
  --bin jarvis-core-admin

mkdir -p "$output_root"
temporary=$(mktemp -d "$output_root/.candidate.XXXXXX")
trap 'rm -rf "$temporary"' EXIT
temporary_release="$temporary/$release_name"
mkdir -p "$temporary_release"
install -m 0755 "$release_target_dir/release/jarvis-api" "$temporary_release/jarvis-api"
install -m 0755 "$release_target_dir/release/jarvis-config-broker" "$temporary_release/jarvis-config-broker"
install -m 0755 "$release_target_dir/release/jarvis-model-policy-storage" "$temporary_release/jarvis-model-policy-storage"
install -m 0755 "$release_target_dir/release/jarvis-codex-broker" "$temporary_release/jarvis-codex-broker"
install -m 0755 "$release_target_dir/release/jarvis-codex-runtime" "$temporary_release/jarvis-codex-runtime"
install -m 0755 "$release_target_dir/release/jarvis-claude-worker" "$temporary_release/jarvis-claude-worker"
install -m 0755 "$release_target_dir/release/jarvis-codex-chat-worker" "$temporary_release/jarvis-codex-chat-worker"
install -m 0755 "$release_target_dir/release/jarvis-agent-bundle" "$temporary_release/jarvis-agent-bundle"
install -m 0755 "$release_target_dir/release/jarvis-ibkr-broker" "$temporary_release/jarvis-ibkr-broker"
install -m 0755 "$release_target_dir/release/jarvis-page-reader" "$temporary_release/jarvis-page-reader"
install -m 0755 "$release_target_dir/release/jarvis" "$temporary_release/jarvis"
install -m 0755 "$release_target_dir/release/jarvis-core-admin" "$temporary_release/jarvis-core-admin"
# A production Core Admin App must serve its embedded Vue assets through
# Tauri's custom protocol. Tauri retains the devUrl in compiled configuration,
# so inspect the compile-time feature selection instead of grepping strings.
if [[ $("$temporary_release/jarvis-core-admin" --frontend-mode) != production ]]; then
  echo "Core Admin App release binary was built in development frontend mode" >&2
  exit 1
fi
install -m 0644 jarvis-core-admin/packaging/jarvis-core-admin.desktop \
  "$temporary_release/jarvis-core-admin.desktop"
install -m 0644 jarvis-core-admin/packaging/com.hawkeynl.jarvis.devices.policy \
  "$temporary_release/com.hawkeynl.jarvis.devices.policy"
install -m 0644 jarvis-core-admin/src-tauri/icons/128x128.png \
  "$temporary_release/jarvis-core-admin.png"
printf '%s\n' "$core_admin_version" > "$temporary_release/jarvis-core-admin.version"
install -m 0755 deploy/systemd/update-core-release.sh "$temporary_release/update-core-release"
install -m 0755 deploy/systemd/jarvis-models.sh "$temporary_release/jarvis-models"
install -m 0755 deploy/systemd/jarvis-credentials.sh "$temporary_release/jarvis-credentials"
install -m 0755 deploy/systemd/jarvis-backup.sh "$temporary_release/jarvis-backup"
install -m 0755 deploy/systemd/jarvis-housekeeping.sh "$temporary_release/jarvis-housekeeping"
install -m 0755 deploy/systemd/manage-systemd-units.sh "$temporary_release/manage-systemd-units"
install -m 0755 deploy/systemd/schema-backup.sh "$temporary_release/schema-backup"
install -m 0755 deploy/systemd/verify-home-node.sh "$temporary_release/verify-home-node"
install -m 0755 deploy/systemd/install-home-node-core.sh "$temporary_release/install-home-node-core"
install -m 0644 deploy/systemd/laya-offline.py "$temporary_release/laya-offline.py"
install -m 0755 deploy/systemd/provision-laya.sh "$temporary_release/provision-laya"
install -m 0644 deploy/lib/ui.sh "$temporary_release/ui.sh"
for unit in \
  jarvis-core.service \
  jarvis-config-broker.service \
  jarvis-codex-broker.service \
  jarvis-codex.service \
  jarvis-opensandbox.service \
  jarvis-surrealdb.service \
  jarvis-updater.service \
  jarvis-updater.timer \
  jarvis-private-agent-updater.service \
  jarvis-private-agent-updater.timer \
  jarvis-model-catalog.service jarvis-model-catalog.timer \
  jarvis-laya.service jarvis-laya.socket \
  jarvis-claude.service jarvis-claude.socket \
  jarvis-codex-chat.service jarvis-codex-chat.socket \
  jarvis-backup.service jarvis-backup.timer \
  jarvis-housekeeping.service jarvis-housekeeping.timer \
  jarvis-ibkr-broker.service jarvis-page-reader.service; do
  install -m 0644 "deploy/systemd/$unit" "$temporary_release/systemd-$unit"
done
install -m 0644 deploy/systemd/pricing-registry.json "$temporary_release/pricing-registry.json"
install -m 0644 deploy/systemd/core.env.template "$temporary_release/core.env.template"
install -m 0755 deploy/private/install-agent-bundle.sh "$temporary_release/install-agent-bundle"
install -m 0755 deploy/private/jarvis-private-agent-poll.sh "$temporary_release/private-agent-poll"
install -m 0755 deploy/private/jarvis-private-update.sh "$temporary_release/jarvis-private-update"

schema_manifest="$temporary/schema.sha256"
while IFS= read -r schema; do
  sha256sum "schema/surreal/$schema"
done < <(find schema/surreal -type f -name '*.surql' -printf '%P\n' | LC_ALL=C sort) > "$schema_manifest"
schema_sha256=$(sha256sum "$schema_manifest" | awk '{print $1}')
# The manifest below targets the newest schema; adding one means raising
# `target` and adding the previous one to `from_sha256`.
schema_target=27
if [ "$(wc -l < "$schema_manifest")" -ne "$schema_target" ]; then
  echo "schema_migration target $schema_target does not match the schema files" >&2
  exit 1
fi
schema_six_sha256=$(head -n 6 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_seven_sha256=$(head -n 7 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_eight_sha256=$(head -n 8 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_nine_sha256=$(head -n 9 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_ten_sha256=$(head -n 10 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_eleven_sha256=$(head -n 11 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_twelve_sha256=$(head -n 12 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_thirteen_sha256=$(head -n 13 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_fourteen_sha256=$(head -n 14 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_fifteen_sha256=$(head -n 15 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_sixteen_sha256=$(head -n 16 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_seventeen_sha256=$(head -n 17 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_eighteen_sha256=$(head -n 18 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_nineteen_sha256=$(head -n 19 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_twenty_sha256=$(head -n 20 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_twentyone_sha256=$(head -n 21 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_twentytwo_sha256=$(head -n 22 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_twentythree_sha256=$(head -n 23 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_twentyfour_sha256=$(head -n 24 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_twentyfive_sha256=$(head -n 25 "$schema_manifest" | sha256sum | awk '{print $1}')
schema_previous_sha256=$(head -n $((schema_target - 1)) "$schema_manifest" | sha256sum | awk '{print $1}')
jq -n \
  --arg tag "$release_tag" \
  --arg revision "$release_revision" \
  --arg schema_sha256 "$schema_sha256" \
  --arg core_version "$core_version" \
  --arg cli_version "$cli_version" \
  --arg core_admin_version "$core_admin_version" \
  --arg schema_six "$schema_six_sha256" --arg schema_seven "$schema_seven_sha256" --arg schema_eight "$schema_eight_sha256" --arg schema_nine "$schema_nine_sha256" --arg schema_ten "$schema_ten_sha256" --arg schema_eleven "$schema_eleven_sha256" --arg schema_twelve "$schema_twelve_sha256" --arg schema_thirteen "$schema_thirteen_sha256" --arg schema_fourteen "$schema_fourteen_sha256" --arg schema_fifteen "$schema_fifteen_sha256" --arg schema_sixteen "$schema_sixteen_sha256" --arg schema_seventeen "$schema_seventeen_sha256" --arg schema_eighteen "$schema_eighteen_sha256" --arg schema_nineteen "$schema_nineteen_sha256" --arg schema_twenty "$schema_twenty_sha256" --arg schema_twentyone "$schema_twentyone_sha256" --arg schema_twentytwo "$schema_twentytwo_sha256" --arg schema_twentythree "$schema_twentythree_sha256" --arg schema_twentyfour "$schema_twentyfour_sha256" --arg schema_twentyfive "$schema_twentyfive_sha256" --arg schema_previous "$schema_previous_sha256" --argjson schema_target "$schema_target" \
  '{tag: $tag, revision: $revision, schema_sha256: $schema_sha256, schema_migration: {version: 1, target: $schema_target, from_sha256: [$schema_six, $schema_seven, $schema_eight, $schema_nine, $schema_ten, $schema_eleven, $schema_twelve, $schema_thirteen, $schema_fourteen, $schema_fifteen, $schema_sixteen, $schema_seventeen, $schema_eighteen, $schema_nineteen, $schema_twenty, $schema_twentyone, $schema_twentytwo, $schema_twentythree, $schema_twentyfour, $schema_twentyfive, $schema_previous]}, components: {core: $core_version, cli: $cli_version, core_admin: $core_admin_version}, tooling: {private_agents: 1, admin_helpers: 1, systemd_units: 1, local_devices: 1, model_policy_directory: 1, model_catalog: 1, laya_runtime: 1, subscription_workers: 1, codex_chat_worker: 1, ibkr_broker: 1, page_reader: 1, codex_runtime: 1, backup_timer: 1, housekeeping_timer: 1, persona_validate: 1, core_env_template: 1}}' \
  > "$temporary_release/release.json"

(
  cd "$temporary_release"
  sha256sum jarvis-api jarvis-config-broker jarvis-codex-broker jarvis-codex-runtime jarvis-claude-worker jarvis-codex-chat-worker jarvis-agent-bundle jarvis-ibkr-broker jarvis-page-reader \
    jarvis jarvis-core-admin jarvis-core-admin.desktop jarvis-core-admin.png \
    jarvis-core-admin.version update-core-release jarvis-models jarvis-credentials jarvis-backup jarvis-housekeeping \
    com.hawkeynl.jarvis.devices.policy \
    manage-systemd-units jarvis-model-policy-storage schema-backup verify-home-node install-home-node-core ui.sh laya-offline.py provision-laya \
    pricing-registry.json core.env.template \
    install-agent-bundle \
    private-agent-poll jarvis-private-update systemd-*.service systemd-*.timer systemd-*.socket \
    > artifact-binaries.sha256
)
verify_admin_helper_candidate "$temporary_release"
verify_systemd_unit_candidate "$temporary_release"
rustc_version=$(rustc --version)
cargo_version=$(cargo --version)
llvm_version=$(rustc -Vv | awk -F': ' '/^LLVM version:/ {print $2}')
host_target=$(rustc -Vv | awk -F': ' '/^host:/ {print $2}')
cc_version=$(cc --version | sed -n '1p')
linker_version=$(readelf -p .comment "$temporary_release/jarvis" | awk '/Linker:/ {sub(/^.*Linker: /, ""); print; exit}')
jq -n \
  --arg revision "$release_revision" \
  --arg os "Ubuntu $VERSION_ID" \
  --arg rustc "$rustc_version" \
  --arg cargo "$cargo_version" \
  --arg llvm "$llvm_version" \
  --arg cc "$cc_version" \
  --arg linker "$linker_version" \
  --arg target "$host_target" \
  --arg source_date_epoch "$SOURCE_DATE_EPOCH" \
  --arg rustflags "$deterministic_rustflags" \
  '{revision: $revision, os: $os, rustc: $rustc, cargo: $cargo, llvm: $llvm, cc: $cc, linker: $linker, target: $target, profile: "release", locked: true, cargo_config: "none", rustflags: $rustflags, source_date_epoch: $source_date_epoch}' \
  > "$temporary_release/build-provenance.json"

mkdir -p "$stage_root"
mv "$temporary_release" "$release_dir"
echo "Staged release candidate: $release_dir"
echo "Test these exact bytes before running the package mode."
