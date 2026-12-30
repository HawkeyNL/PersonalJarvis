#!/usr/bin/env bash
# Real SurrealDB 2.6.5 (RocksDB) to 4.1.0 (SurrealKV) engine switch with the
# release's helpers: cold snapshot, conversion with injected failures and a
# killed engine, switch, the new store as production starts it, and the
# restore path back to the old engine. Disposable containers only.
set -euo pipefail
[[ $EUID == 0 && ${GITHUB_ACTIONS:-} == true ]] || { echo 'CI root fixture only' >&2; exit 1; }
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
from=surrealdb/surrealdb@sha256:d653f6c8a89e81f865ee31cd2f587c50f50ace922175e04150b1e385d2f86011
to=surrealdb/surrealdb@sha256:815b6c5014bba3d4056cceae3f2cd5bfe0264fb55033ee2298978a190b91d56e
root_pass=disposable-engine-fixture-password
fixture=$(mktemp -d)
state="$fixture/state"
suffix=${fixture##*.}
old_name="jarvis-engine-old-$suffix"
new_name="jarvis-engine-new-$suffix"
port=18265
real_docker=$(command -v docker)
cleanup() {
    "$real_docker" rm -f "$old_name" "$new_name" >/dev/null 2>&1 || true
    "$real_docker" ps -aq --filter "name=^jarvis-engine-(from|to)-" | xargs -r "$real_docker" rm -f >/dev/null 2>&1 || true
    rm -rf -- "$fixture"
}
trap cleanup EXIT
mkdir -p "$fixture/bin" "$state/surrealdb" "$state/etc" "$state/opt"
chmod 0700 "$state" "$state/surrealdb"
"$real_docker" pull -q "$from" >/dev/null
"$real_docker" pull -q "$to" >/dev/null

# Production-shaped configuration: the root-only env file, the provisioning
# marker and the RocksDB compose file of the releases before the switch.
install -m 0600 /dev/null "$state/etc/surrealdb.env"
printf 'SURREALDB_IMAGE=%s\nSURREAL_ROOT_USER=root\nSURREAL_ROOT_PASSWORD=%s\n' "$from" "$root_pass" > "$state/etc/surrealdb.env"
install -m 0600 /dev/null "$state/etc/surrealdb-core-provisioned"
printf 'namespace=jarvis\ndatabase=core\nusername=core\n' > "$state/etc/surrealdb-core-provisioned"
sed -e 's|start surrealkv:/data/jarvis.db|start rocksdb:/data/jarvis.db|' -e 's|# SurrealKV needs a writable|# RocksDB needs a writable|' \
    "$repo/deploy/surrealdb/docker-compose.yml" > "$state/opt/docker-compose.yml"
[[ $(sha256sum < "$state/opt/docker-compose.yml") == '1bef60621e7f18599a8ccc2e91357080df14999e599099c466a067fd247c4ba3  -' ]]
install -m 0644 "$repo/deploy/surrealdb/docker-compose.yml" "$fixture/surrealdb-compose.yml"

start_db() { # name image store
    "$real_docker" run -d --name "$1" --user 0:0 -p "127.0.0.1:$port:8000" \
        -e SURREAL_USER=root -e SURREAL_PASS="$root_pass" \
        -v "$state/surrealdb:/data" "$2" start --bind 0.0.0.0:8000 "$3:/data/jarvis.db" >/dev/null
    for _ in $(seq 1 40); do
        curl -fsS "http://127.0.0.1:$port/health" >/dev/null 2>&1 && return 0
        sleep 1
    done
    "$real_docker" logs "$1" >&2; return 1
}
# POST SurrealQL; prints the JSON results. Args: user pass [ns db].
sql() {
    local auth=(-u "$1:$2")
    [[ $1 == root ]] || auth+=(-H 'surreal-auth-ns: jarvis' -H 'surreal-auth-db: core')
    curl -fsS "${auth[@]}" -H 'Accept: application/json' -H 'surreal-ns: jarvis' -H 'surreal-db: core' \
        --data-binary @- "http://127.0.0.1:$port/sql"
}
ok() {
    local out
    out=$(cat)
    jq -e 'all(.[]; .status == "OK")' <<< "$out" >/dev/null || {
        echo "statement failed: $1" >&2
        jq -c '.[] | select(.status != "OK")' <<< "$out" >&2
        exit 1
    }
}
counts() { # user pass
    local tables t n acc='{}'
    tables=$(echo 'INFO FOR DB;' | sql "$@" | jq -r '.[0].result.tables | keys[]')
    for t in $tables; do
        n=$(echo "SELECT count() AS n FROM \`$t\` GROUP ALL;" | sql "$@" | jq -r '.[0].result[0].n // 0')
        acc=$(jq -c --arg t "$t" --argjson n "$n" '. + {($t): $n}' <<< "$acc")
    done
    jq -S -c . <<< "$acc"
}

# The conversion relaxes the same bounded arrays as schema 0027.
cmp <(grep '^DEFINE FIELD OVERWRITE .* TYPE \(option<\)\?array<' "$repo/schema/surreal/0027_usage_routing.surql") \
    <(sed -n "/^    cat <<'SQL'$/,/^SQL$/p" "$repo/deploy/systemd/surrealdb-engine-migrate.sh" | sed '1d;$d')

# A 2.6.5 store at schema 26 as released: 0010 still has FLEXIBLE first.
start_db "$old_name" "$from" rocksdb
echo 'DEFINE NAMESPACE IF NOT EXISTS jarvis; USE NS jarvis; DEFINE DATABASE IF NOT EXISTS core;' | sql root "$root_pass" | ok define
for file in "$repo"/schema/surreal/00{0,1}*.surql "$repo"/schema/surreal/002[0-6]_*.surql; do
    body=$(cat "$file")
    [[ $file != */0010_* ]] || body=${body//TYPE option<object> FLEXIBLE/FLEXIBLE TYPE option<object>}
    printf '%s' "$body" | sql root "$root_pass" | ok "${file##*/}"
done
sql root "$root_pass" <<'SQL' | ok seed
DEFINE USER core ON DATABASE PASSWORD 'core-fixture-pw' ROLES EDITOR;
CREATE users SET id = 'u-1', display_name = 'Gebruiker é ✓', status = 'active', created_at = d'2026-10-05T12:34:56.123456789Z', updated_at = time::now();
CREATE devices SET id = 'd-1', user_id = 'u-1', name = 'Mac "quoted"', platform = 'macos', status = 'active', created_at = time::now(), updated_at = time::now(), last_seen_at = NONE;
CREATE device_keys SET id = 'k-1', device_id = 'd-1', algorithm = 'ed25519', public_key = encoding::base64::decode('AAF/gP7/AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBk'), created_at = time::now(), revoked_at = NONE;
CREATE coding_sessions SET id = 'c-1', user_id = 'u-1', repository = 'r', base_revision = 'abc', objective = 'o', state = 'active', checkpoint = { step: 3, files: ['a.rs'], nested: { k: 'v', deep: { x: 1.5 } } }, owner_constraints = ['x'], created_at = time::now(), updated_at = time::now();
UPSERT ibkr_portfolio:current SET id = 'current', as_of = time::now(), base_currency = 'EUR', net_liquidation = '2500.5', cash = '-1000', skipped_count = 2, skipped_positions = [{ symbol: 'AAPL', currency: 'USD' }, { symbol: 'NOCUR' }];
CREATE crypto_wallets SET id = '0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b', kind = 'evm', address = '0xabababababababababababababababababababab', chains = ['ethereum', 'base'], created_at = time::now();
CREATE roadmaps SET id = '0190a1b2-0000-7000-8000-000000000001', title = 'Plan', description = NONE, phases = ['Now', 'Next'], revision = 1, created_at = time::now(), updated_at = time::now();
CREATE roadmap_items SET id = '0190a1b2-0000-7000-8000-000000000002', roadmap_id = '0190a1b2-0000-7000-8000-000000000001', title = 'Item', status = 'planned', phase = 'Now', position = 0, depends_on = ['0190a1b2-0000-7000-8000-000000000009'], links = [{ kind: 'url', url: 'https://example.com/x' }], created_at = time::now(), updated_at = time::now();
CREATE roadmap_changes SET id = '0190a1b2-0000-7000-8000-000000000003', roadmap_id = '0190a1b2-0000-7000-8000-000000000001', revision = 2, at = time::now(), author = 'owner', device_id = '0190a1b2-0000-7000-8000-000000000004', action = 'item_updated', item_id = '0190a1b2-0000-7000-8000-000000000002', title = 'Item', fields = ['status'], from_status = 'planned', to_status = 'ready';
CREATE roadmap_proposals SET id = '0190a1b2-0000-7000-8000-000000000005', roadmap_id = '0190a1b2-0000-7000-8000-000000000001', base_revision = 1, ops = ['{"op":"update_item"}'], rationale = 'Merged.', status = 'pending', created_at = time::now(), expires_at = time::now() + 14d;
CREATE scheduled_job_runs SET id = '0190a1b2-0000-7000-8000-000000000006', job_id = '0190a1b2-0000-7000-8000-000000000007', kind = 'dependency_review', slot_at = d'2026-11-09T06:00:00Z', trigger = 'schedule', status = 'ok', priorities = [{ ref: 'a1', rank: 1, reason: 'r' }], started_at = time::now(), finished_at = time::now();
CREATE chat_messages SET id = 'm-1', conversation_id = 'conv-1', user_id = 'u-1', role = 'user', content = 'Photo', attachments = ['0190a1b2-0000-7000-8000-000000000008'], created_at = time::now();
CREATE holdings SET id = 'h-1', user_id = 'u-1', symbol = 'VWRL', quantity = '12345678901234.123456789012', avg_cost = '0.000000000000000001', currency = 'EUR', created_at = time::now(), updated_at = time::now();
SQL
before=$(counts root "$root_pass")
jq -e '.users == 1 and .coding_sessions == 1 and .schema_version == 1' <<< "$before" >/dev/null

# Fake systemd and Docker compose for the helpers; everything else is real.
cat > "$fixture/bin/systemctl" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
case $1 in
    stop) [[ " $* " != *' jarvis-surrealdb.service '* ]] || "$FIXTURE_DOCKER" stop "$FIXTURE_CONTAINER" >/dev/null 2>&1 || true ;;
    is-active) exit 3 ;;
    *) exit 1 ;;
esac
SH
cat > "$fixture/bin/docker" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [[ $1 == compose ]]; then
    if [[ $("$FIXTURE_DOCKER" inspect --format '{{.State.Running}}' "$FIXTURE_CONTAINER" 2>/dev/null) == true ]]; then
        "$FIXTURE_DOCKER" inspect --format '{{.Id}}' "$FIXTURE_CONTAINER"
    fi
    exit 0
fi
exec "$FIXTURE_DOCKER" "$@"
SH
chmod 0755 "$fixture/bin/"*
export FIXTURE_DOCKER="$real_docker" FIXTURE_CONTAINER="$old_name"
export PATH="$fixture/bin:$PATH" JARVIS_SCHEMA_TEST_MODE=true JARVIS_SCHEMA_FIXTURE_ROOT="$state"
engine="$repo/deploy/systemd/surrealdb-engine-migrate.sh"
backup="$repo/deploy/systemd/schema-backup.sh"

# Preflight runs against the live, running database and changes nothing.
bash "$engine" preflight "$from" "$to"
if bash "$engine" preflight "$to" "$from" 2>"$fixture/err"; then echo 'preflight accepted the wrong source image' >&2; exit 1; fi
grep -Fq "the configured database image is not $to" "$fixture/err"
id=$(bash "$backup" create v1.0.0 v1.1.0)
tree() { (cd "$state/surrealdb" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum); }
live=$(tree)

# Every injected failure discards the new store and leaves the live tree.
for fault in bad-export kill-import drop-row; do
    if JARVIS_ENGINE_TEST_FAULT=$fault bash "$engine" convert "$id" "$from" "$to" 2>"$fixture/err"; then
        echo "conversion passed with fault $fault" >&2; exit 1
    fi
    case $fault in
        drop-row) grep -Fq 'per-table row counts differ' "$fixture/err" ;;
        *) grep -Fq 'import into the new engine failed; the new store was discarded' "$fixture/err" ;;
    esac
    [[ ! -e $state/.surrealdb-engine-$id && ! -e $state/migration-backups/$id/engine ]]
    [[ $(tree) == "$live" ]]
    [[ -z $("$real_docker" ps -aq --filter 'name=^jarvis-engine-(from|to)-') ]]
done

bash "$engine" convert "$id" "$from" "$to"
if JARVIS_ENGINE_TEST_FAULT=stop-between-renames bash "$engine" switch "$id" "$from" "$to" "$fixture/surrealdb-compose.yml" 2>/dev/null; then
    echo 'switch survived its own kill' >&2; exit 1
fi
[[ ! -e $state/surrealdb && -d $state/.surrealdb-rocksdb-$id && -d $state/.surrealdb-engine-$id ]]
grep -qxF "SURREALDB_IMAGE=$from" "$state/etc/surrealdb.env"
[[ $(sha256sum < "$state/opt/docker-compose.yml") == '1bef60621e7f18599a8ccc2e91357080df14999e599099c466a067fd247c4ba3  -' ]]
# schema-backup create already stopped the database container; restore runs
# twice, as an owner would after a stop.
FIXTURE_CONTAINER="jarvis-engine-absent-$suffix" bash "$engine" restore "$id"
FIXTURE_CONTAINER="jarvis-engine-absent-$suffix" bash "$engine" restore "$id"
[[ $(tree) == "$live" && ! -e $state/.surrealdb-rocksdb-$id && ! -e $state/.surrealdb-engine-$id && ! -e $state/.surrealdb-converted-$id ]]
grep -qxF "SURREALDB_IMAGE=$from" "$state/etc/surrealdb.env"
[[ $(sha256sum < "$state/opt/docker-compose.yml") == '1bef60621e7f18599a8ccc2e91357080df14999e599099c466a067fd247c4ba3  -' ]]
[[ -z $(compgen -G "$state/etc/.surrealdb.env.*") && -z $(compgen -G "$state/etc/surrealdb.env.v2-$id*") ]]
[[ -z $(compgen -G "$state/opt/docker-compose.yml.*") ]]

bash "$engine" convert "$id" "$from" "$to"
[[ $(tree) == "$live" ]]
bash "$engine" switch "$id" "$from" "$to" "$fixture/surrealdb-compose.yml"
grep -qxF "SURREALDB_IMAGE=$to" "$state/etc/surrealdb.env"
grep -qxF "SURREAL_ROOT_PASSWORD=$root_pass" "$state/etc/surrealdb.env"
[[ $(stat -c '%u:%g:%a' "$state/etc/surrealdb.env") == 0:0:600 ]]
cmp "$fixture/surrealdb-compose.yml" "$state/opt/docker-compose.yml"
cmp "$state/etc/surrealdb.env.v2-$id" <(printf 'SURREALDB_IMAGE=%s\nSURREAL_ROOT_USER=root\nSURREAL_ROOT_PASSWORD=%s\n' "$from" "$root_pass")
[[ -d $state/surrealdb/jarvis.db/wal && -f $state/.surrealdb-rocksdb-$id/jarvis.db/CURRENT ]]

# The new store as production starts it: root from the environment, the Core
# user signs in, every row is there and schema 0027 applies as that user.
start_db "$new_name" "$to" surrealkv
[[ $(counts root "$root_pass") == "$before" ]]
echo 'SELECT VALUE checkpoint.nested.deep.x FROM coding_sessions;' | sql core core-fixture-pw | jq -e '.[0].result == [1.5]' >/dev/null
echo 'SELECT VALUE array::len(skipped_positions) FROM ibkr_portfolio;' | sql core core-fixture-pw | jq -e '.[0].result == [2]' >/dev/null
sql core core-fixture-pw <<'SQL' | jq -e '[.[].result] == [[2], [1], [1], [1], [1], [1], [1], [2]]' >/dev/null
SELECT VALUE array::len(phases) FROM roadmaps;
SELECT VALUE array::len(depends_on) FROM roadmap_items;
SELECT VALUE array::len(links) FROM roadmap_items;
SELECT VALUE array::len(fields) FROM roadmap_changes;
SELECT VALUE array::len(ops) FROM roadmap_proposals;
SELECT VALUE array::len(priorities) FROM scheduled_job_runs;
SELECT VALUE array::len(attachments) FROM chat_messages;
SELECT VALUE array::len(chains) FROM crypto_wallets;
SQL
echo 'SELECT VALUE type::is_bytes(public_key) FROM device_keys;' | sql core core-fixture-pw | jq -e '.[0].result == [true]' >/dev/null
sql core core-fixture-pw < "$repo/schema/surreal/0027_usage_routing.surql" | ok 0027
echo 'SELECT VALUE version FROM schema_version:baseline;' | sql core core-fixture-pw | jq -e '.[0].result == [27]' >/dev/null

# Restore (a failure before commit): configuration and data go back and the
# old engine opens its RocksDB store with the original rows.
export FIXTURE_CONTAINER="$new_name"
bash "$engine" restore "$id"
# The untouched RocksDB tree is back without a copy; the converted store is kept.
[[ $(tree) == "$live" && -d $state/.surrealdb-converted-$id/jarvis.db && ! -e $state/.surrealdb-rocksdb-$id ]]
[[ -z $(compgen -G "$state/etc/.surrealdb.env.*") && -z $(compgen -G "$state/etc/surrealdb.env.v2-$id*") ]]
bash "$backup" restore "$id"
grep -qxF "SURREALDB_IMAGE=$from" "$state/etc/surrealdb.env"
grep -qxF '    command: start rocksdb:/data/jarvis.db' "$state/opt/docker-compose.yml"
"$real_docker" rm -f "$old_name" "$new_name" >/dev/null
start_db "$old_name" "$from" rocksdb
[[ $(counts root "$root_pass") == "$before" ]]
echo 'Real SurrealDB 2.6.5 to 4.1.0 engine switch converts, refuses injected failures and restores'
