#!/usr/bin/env bash
# Throwaway spike for the SurrealDB 2.6.5 -> 4.1 upgrade. CI only, never
# merged. It records findings in the job summary and never fails on a single
# probe. Arg 1: path to the built spike/surrealdb4 binary.
set -uo pipefail
[[ ${GITHUB_ACTIONS:-} == true ]] || { echo 'CI only' >&2; exit 1; }

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
probe=$1
V2=surrealdb/surrealdb@sha256:d653f6c8a89e81f865ee31cd2f587c50f50ace922175e04150b1e385d2f86011
V33=surrealdb/surrealdb:v3.3.5
V4=surrealdb/surrealdb:v4.1.0
work=$(mktemp -d -p "${RUNNER_TEMP:-/tmp}")
chmod 0777 "$work"
out=${GITHUB_STEP_SUMMARY:-/dev/stdout}
names=(s2 s33 s4 s4m s4u s4r s4c)
cleanup() { docker rm -f "${names[@]}" >/dev/null 2>&1; sudo rm -rf -- "$work"; }
trap cleanup EXIT

note() { printf '%s\n' "$*" | tee -a "$out"; }
block() { { printf '\n<details><summary>%s</summary>\n\n```\n' "$1"; head -c 8000; printf '\n```\n</details>\n\n'; } | tee -a "$out"; }

# POST SurrealQL to /sql. Args: port ns db [user pass]; user "none" = no auth.
sql() {
    local port=$1 ns=$2 db=$3 user=${4:-root} pass=${5:-root} auth=()
    [[ $user != none ]] && auth=(-u "$user:$pass")
    [[ $user != none && $user != root ]] && auth+=(-H "surreal-auth-ns: $ns" -H "surreal-auth-db: $db")
    curl -sS "${auth[@]}" -H 'Accept: application/json' \
        -H "surreal-ns: $ns" -H "surreal-db: $db" --data-binary @- "http://127.0.0.1:$port/sql"
}
statuses() { local r; r=$(cat); jq -c '[.[]? | .status]' <<<"$r" 2>/dev/null || printf 'not JSON: %s' "${r:0:300}"; }
errors() { local r; r=$(cat); jq -c '[.[]? | select(.status != "OK") | .result]' <<<"$r" 2>/dev/null || printf 'not JSON: %s' "${r:0:300}"; }
define_db() { printf 'DEFINE NAMESPACE IF NOT EXISTS %s; USE NS %s; DEFINE DATABASE IF NOT EXISTS %s;' "$2" "$2" "$3" | sql "$1" "$2" "$3" "${4:-root}" | statuses; }
wait_ready() {
    for _ in $(seq 1 40); do
        docker exec "$1" /surreal isready --endpoint http://127.0.0.1:8000 >/dev/null 2>&1 && return 0
        sleep 1
    done
    docker logs "$1" 2>&1 | block "$1 logs (not ready)"
    return 1
}
# Per-table counts as sorted JSON. Args: port ns db [user].
counts() {
    local port=$1 ns=$2 db=$3 user=${4:-root} tables t n acc='{}'
    tables=$(echo 'INFO FOR DB;' | sql "$port" "$ns" "$db" "$user" | jq -r '.[0].result.tables // {} | keys[]')
    for t in $tables; do
        n=$(echo "SELECT count() AS n FROM \`$t\` GROUP ALL;" | sql "$port" "$ns" "$db" "$user" | jq -r '.[0].result[0].n // 0')
        acc=$(jq -c --arg t "$t" --argjson n "$n" '. + {($t): $n}' <<<"$acc")
    done
    jq -S -c . <<<"$acc"
}
dump() { # port ns db user table
    echo "SELECT * FROM \`$5\` ORDER BY id;" | sql "$1" "$2" "$3" "$4" | jq -S -c '.[0].result'
}

for image in "$V2" "$V33" "$V4"; do docker pull -q "$image" >/dev/null; done
note "# SurrealDB 4.1 spike findings"
note "- 2.6.5: \`$V2\` reports \`$(docker run --rm "$V2" version 2>&1 | head -1)\`"
note "- 3.3.5: \`$(docker image inspect --format '{{index .RepoDigests 0}}' "$V33")\`"
note "- 4.1.0: \`$(docker image inspect --format '{{index .RepoDigests 0}}' "$V4")\` reports \`$(docker run --rm "$V4" version 2>&1 | head -1)\`"
docker buildx imagetools inspect "$V4" 2>&1 | head -12 | block '4.1.0 multi-arch index (imagetools)'

## CLI names and flags on 4.1
for help in 'help' 'start --help' 'export --help' 'import --help' 'sql --help' 'isready --help' 'upgrade --help' 'v2 --help'; do
    # shellcheck disable=SC2086
    docker run --rm "$V4" $help 2>&1 | block "4.1 \`surreal $help\`"
done
for flag in unauthenticated auth-level hide-welcome json endpoint namespace database username password; do
    hits=$(for c in start export import sql isready; do h=$(docker run --rm "$V4" "$c" --help 2>&1); grep -q -- "--$flag" <<<"$h" && printf '%s ' "$c"; done)
    note "- 4.1 \`--$flag\` accepted by: ${hits:-none}"
done

## 2.x-style `start --user/--pass` (CI and the dev compose use it)
docker run -d --name s4c -p 127.0.0.1:8007:8000 "$V4" start --bind 0.0.0.0:8000 --user root --pass root memory >/dev/null
if wait_ready s4c; then note "- 4.1 \`start --user root --pass root memory\`: ready; root login: $(echo 'RETURN 1;' | sql 8007 x x | head -c 120)"; else note "- 4.1 \`start --user/--pass\`: NOT accepted"; fi
docker rm -f s4c >/dev/null 2>&1

## `start memory` and root from the environment on 4.1
docker run -d --name s4m -p 127.0.0.1:8005:8000 -e SURREAL_USER=root -e SURREAL_PASS=root "$V4" start --bind 0.0.0.0:8000 memory >/dev/null
if wait_ready s4m; then note "- 4.1 \`start memory\` (root from SURREAL_USER/PASS): ready"; fi
note "- 4.1 memory: /health HTTP $(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8005/health); root write: $(define_db 8005 m core; echo 'CREATE t:1 SET a = 1; SELECT * FROM t;' | sql 8005 m core | statuses)"
note "- 4.1 memory: USE NS without DEFINE: $(echo 'CREATE t:1 SET a = 1;' | sql 8005 implicit core | errors)"
docker logs s4m 2>&1 | block '4.1 memory start log'
docker run -d --name s4u -p 127.0.0.1:8006:8000 "$V4" start --unauthenticated --bind 0.0.0.0:8000 memory >/dev/null
if wait_ready s4u; then note "- 4.1 \`start --unauthenticated memory\` (jarvis-backup restore container form): ready; write: $(define_db 8006 r core none; echo 'CREATE t:1 SET a = 1;' | sql 8006 r core none | statuses)"; fi
docker logs s4u 2>&1 | block '4.1 --unauthenticated memory start log'

## Fresh schema chain on 4.1 (unmodified, then with the 0010 FLEXIBLE order fixed), as EDITOR
apply_chain() { # port ns db user pass patched
    local f body res bad=''
    for f in "$repo"/schema/surreal/*.surql; do
        body=$(cat "$f")
        [[ $6 == patched ]] && body=${body//FLEXIBLE TYPE option<object>/TYPE option<object> FLEXIBLE}
        res=$(printf '%s' "$body" | sql "$1" "$2" "$3" "$4" "$5" | errors)
        [[ $res == '[]' ]] || bad+="$(basename "$f"): ${res:0:300}; "
    done
    printf '%s' "${bad:-all 26 files OK}"
}
echo "DEFINE NAMESPACE ed; USE NS ed; DEFINE DATABASE raw; DEFINE DATABASE core; USE DB raw; DEFINE USER core ON DATABASE PASSWORD 'core-pw' ROLES EDITOR; USE DB core; DEFINE USER core ON DATABASE PASSWORD 'core-pw' ROLES EDITOR;" | sql 8005 ed core >/dev/null
note "- 4.1 chain unmodified as EDITOR: $(apply_chain 8005 ed raw core core-pw raw)"
note "- 4.1 chain with 0010 fixed as EDITOR: $(apply_chain 8005 ed core core core-pw patched)"
note "- 4.1 schema_version after chain: $(echo 'SELECT VALUE version FROM schema_version;' | sql 8005 ed core core core-pw | jq -c '.[0].result')"
echo 'INFO FOR DB;' | sql 8005 ed core core core-pw | jq '.[0].result | with_entries(.value |= (if type == "object" then (keys | .[0:5]) else . end))' | block '4.1 INFO FOR DB shape (top-level keys, sample names)'
echo 'SELECT count() AS n FROM schema_version GROUP ALL;' | docker exec -i s4m /surreal sql --hide-welcome --json \
    --endpoint ws://127.0.0.1:8000 --auth-level root --namespace ed --database core 2>&1 | block '4.1 `surreal sql --json --auth-level root` (root from env), count query'
echo 'INFO FOR DB;' | docker exec -i s4m /surreal sql --hide-welcome --json \
    --endpoint ws://127.0.0.1:8000 --auth-level root --namespace ed --database core 2>&1 | jq -c '.[0].tables | keys | length' 2>&1 | sed 's/^/tables via `.[0].tables` (jarvis-backup parsing): /' | block '4.1 `sql --json` INFO FOR DB parsing'

## 2.6.5 RocksDB source: real schema chain + fixture
mkdir -p "$work/v2" "$work/v4" "$work/v4c" "$work/run" && chmod 0777 "$work"/*
docker run -d --name s2 -p 127.0.0.1:8002:8000 -v "$work/v2:/data" "$V2" start --unauthenticated --bind 0.0.0.0:8000 rocksdb:/data/jarvis.db >/dev/null
wait_ready s2
note ""; note "## 2.6.5 RocksDB source (unauthenticated, as the converter runs it)"
note "- define: $(define_db 8002 jarvis core none)"
note "- chain on 2.6.5: $(apply_chain 8002 jarvis core none x raw)"
cat <<'SQL' | sql 8002 jarvis core none | errors | sed 's/^/- seed fixture errors: /' | tee -a "$out"
DEFINE USER core ON DATABASE PASSWORD 'core-pw' ROLES EDITOR;
CREATE users SET id = 'u-1', display_name = 'Gebruiker é ✓ 🚀 «»', status = 'active', created_at = d'2026-10-05T12:34:56.123456789Z', updated_at = d'2026-10-05T12:34:56Z';
CREATE devices SET id = 'd-1', user_id = 'u-1', name = 'Mac "quoted" \\ back', platform = 'macos', status = 'active', created_at = time::now(), updated_at = time::now(), last_seen_at = NONE;
CREATE devices SET id = 'd-2', user_id = 'u-1', name = 'iPhone', platform = 'ios', status = 'revoked', created_at = time::now(), updated_at = time::now(), last_seen_at = d'2026-11-01T00:00:00Z';
CREATE device_keys SET id = 'k-1', device_id = 'd-1', algorithm = 'ed25519', public_key = encoding::base64::decode('AAF/gP7/AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBk'), created_at = time::now(), revoked_at = NONE;
CREATE sessions SET id = 's-1', user_id = 'u-1', device_id = 'd-1', token_hash = encoding::base64::decode('/wABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4'), created_at = time::now(), expires_at = time::now() + 30d, last_used_at = time::now(), revoked_at = NONE, password_revision = NONE;
CREATE coding_sessions SET id = 'c-1', user_id = 'u-1', repository = 'r', base_revision = 'abc', objective = 'o', state = 'active', checkpoint = { step: 3, files: ['a.rs', 'ü.rs'], nested: { k: 'v', n: NULL, deep: { x: 1.5, big: 9007199254740993 } } }, owner_constraints = ['x'], created_at = time::now(), updated_at = time::now();
CREATE coding_sessions SET id = 'c-2', user_id = 'u-1', repository = 'r', base_revision = 'abc', objective = 'o', state = 'archived', checkpoint = NONE, created_at = time::now(), updated_at = time::now();
CREATE holdings SET id = 'h-1', user_id = 'u-1', symbol = 'VWRL', quantity = '12345678901234.123456789012', avg_cost = '0.000000000000000001', currency = 'EUR', created_at = time::now(), updated_at = time::now();
CREATE account_actions SET id = 'a-1', user_id = 'u-1', device_id = 'd-1', action = 'password-reset', target = 'u-1', nonce = encoding::base64::decode('AAAA'), verifier = NONE, created_at = time::now(), expires_at = time::now() + 5m, consumed_at = NONE;
DEFINE TABLE spike_samples SCHEMALESS;
CREATE spike_samples:typed SET s = 'tekst é 日本', i = 42;
UPDATE spike_samples:typed SET b = encoding::base64::decode('AP8');
UPDATE spike_samples:typed SET dt = d'2026-10-05T12:34:56.789123456Z';
UPDATE spike_samples:typed SET dur = 1h30m5s;
UPDATE spike_samples:typed SET dec = 12345678901234.123456789012dec;
UPDATE spike_samples:typed SET f = 1.5f;
UPDATE spike_samples:typed SET n = NULL, arr = [1, 'two', NULL], obj = { nested: { list: [1, 'two'] } };
UPDATE spike_samples:typed SET u = u'0190c2a4-6d4f-7c1a-9b8e-123456789abc';
CREATE spike_samples:link SET other = spike_samples:typed;
CREATE spike_samples:⟨key with space⟩ SET v = 1;
CREATE spike_samples:[1, 'compound'] SET v = 2;
SQL
before=$(counts 8002 jarvis core none)
note "- 2.6.5 counts: \`$before\`"
note "- 2.6.5 schema_version: $(echo 'SELECT VALUE version FROM schema_version;' | sql 8002 jarvis core none | jq -c '.[0].result')"

## export --v3 with the 2.6.5 image (sidecar on the source's network namespace)
docker run --rm --network container:s2 -v "$work/run:/out" "$V2" export --v3 \
    --endpoint http://127.0.0.1:8000 --namespace jarvis --database core /out/export-v3.surql >"$work/export.log" 2>&1
note "- 2.6.5 \`export --v3\` (unauthenticated source) exit: $?, size $(stat -c %s "$work/run/export-v3.surql" 2>/dev/null) bytes"
block 'export log' <"$work/export.log"
grep -n 'DEFINE USER\|FLEXIBLE\|DEFINE FIELD id \|DEFINE FIELD checkpoint\|spike_samples\|OPTION IMPORT\|DEFINE INDEX users\|DEFINE ACCESS' "$work/run/export-v3.surql" | head -40 | block 'export-v3 excerpt'
head -c 1500 "$work/run/export-v3.surql" | block 'export-v3 head'
docker exec s2 /surreal export --v3 --endpoint http://127.0.0.1:8000 --namespace jarvis --database core - 2>&1 | head -c 300 | block '2.6.5 export to stdout (`-`) via docker exec, head'

## Single hop: import into a fresh 4.1 SurrealKV store
import4() { # container port file label
    note "- define on $1: $(define_db "$2" jarvis core)"
    docker run --rm --network "container:$1" -v "$work/run:/in:ro" "$V4" import --endpoint http://127.0.0.1:8000 \
        --username root --password root --namespace jarvis --database core "/in/$3" >"$work/import-$1.log" 2>&1
    local rc=$?
    note "- 4.1 \`import\` $4 exit: $rc"
    block "import log ($4)" <"$work/import-$1.log"
    return $rc
}
fresh_s4() {
    docker rm -f s4 >/dev/null 2>&1; sudo rm -rf "$work/v4"; mkdir -m 0777 "$work/v4"
    docker run -d --name s4 -p 127.0.0.1:8004:8000 -v "$work/v4:/data" -e SURREAL_USER=root -e SURREAL_PASS=root \
        "$V4" start --bind 0.0.0.0:8000 surrealkv:/data/jarvis.db >/dev/null
    wait_ready s4
}
note ""; note "## Single hop 2.6.5 export --v3 -> 4.1 SurrealKV"
fresh_s4
import4 s4 8004 export-v3.surql 'single hop, export as written'
note "- rows left behind by the failed import (import is not atomic): \`$(counts 8004 jarvis core | jq -c 'with_entries(select(.value > 0))')\`"
# 2.6.5's --v3 export drops FLEXIBLE from the one flexible field (0010), so
# the nested checkpoint keys are refused. Restore it on exactly that line.
flexible_line='DEFINE FIELD checkpoint ON coding_sessions TYPE option<object> PERMISSIONS FULL;'
note "- export lines matching the FLEXIBLE-less checkpoint definition: $(grep -cxF "$flexible_line" "$work/run/export-v3.surql")"
note "- any FLEXIBLE in the export: $(grep -c FLEXIBLE "$work/run/export-v3.surql")"
sed "s/^DEFINE FIELD checkpoint ON coding_sessions TYPE option<object> PERMISSIONS FULL;\$/DEFINE FIELD checkpoint ON coding_sessions TYPE option<object> FLEXIBLE PERMISSIONS FULL;/" \
    "$work/run/export-v3.surql" > "$work/run/export-v3-flexible.surql"
note "- normalized export differs only on that line: $(diff "$work/run/export-v3.surql" "$work/run/export-v3-flexible.surql" | grep -c '^[<>]') changed lines"
fresh_s4
if import4 s4 8004 export-v3-flexible.surql 'single hop, FLEXIBLE restored'; then hop='single hop (FLEXIBLE restored on the checkpoint field)'; else hop='single hop FAILED even with FLEXIBLE restored'; fi
target=8004; target_name=s4
note "- (run 1 also tried two hops via 3.3.5: 3.3.5 import fails on the same field and its export silently lacks every coding_sessions row)"

## Verify the migrated store
after=$(counts "$target" jarvis core)
note "- path used: $hop"
note "- 4.1 counts: \`$after\`"
if [[ $before == "$after" ]]; then note "- per-table counts equal: yes"; else note "- per-table counts equal: NO"; fi
note "- 4.1 schema_version: $(echo 'SELECT VALUE version FROM schema_version;' | sql "$target" jarvis core | jq -c '.[0].result')"
for t in users devices device_keys sessions coding_sessions holdings account_actions spike_samples; do
    a=$(dump 8002 jarvis core none "$t"); b=$(dump "$target" jarvis core root "$t")
    if [[ $a == "$b" ]]; then note "- rows of \`$t\` identical (HTTP JSON): yes"
    else note "- rows of \`$t\` identical (HTTP JSON): NO"; printf '2.6.5: %s\n4.1:   %s\n' "$a" "$b" | block "diff $t"; fi
done
cat <<'SQL' | sql "$target" jarvis core | jq -c '[.[] | {status, result}]' | block 'typed values on 4.1 (type::of/is checks)'
SELECT type::is_bytes(b) AS bytes, type::is_datetime(dt) AS dt, type::is_duration(dur) AS dur, type::is_decimal(dec) AS dec, <string>dec AS dec_text, type::is_float(f) AS f, type::is_uuid(u) AS uuid, n IS NULL AS null_kept, <string>dt AS dt_text FROM ONLY spike_samples:typed;
SELECT type::is_record(other) AS link, other.s AS followed FROM ONLY spike_samples:link;
SELECT VALUE <string>id FROM spike_samples ORDER BY id;
SELECT checkpoint FROM coding_sessions ORDER BY id;
SELECT encoding::base64::encode(public_key) AS k FROM device_keys;
SQL
note "- UNIQUE index enforced after import: $(echo "CREATE users SET id = 'u-1', display_name = 'dup', status = 'active', created_at = time::now(), updated_at = time::now();" | sql "$target" jarvis core | errors)"
note "- index used after import: $(echo "SELECT * FROM sessions WHERE token_hash = encoding::base64::decode('/wABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4') EXPLAIN;" | sql "$target" jarvis core | jq -c '.[0].result' | head -c 400)"
note "- EDITOR (migrated passhash) HTTP sign-in, INFO FOR DB: $(echo 'INFO FOR DB;' | sql "$target" jarvis core core core-pw | statuses)"
note "- EDITOR wrong password: $(echo 'RETURN 1;' | sql "$target" jarvis core core wrong | head -c 200)"
echo 'INFO FOR DB;' | sql "$target" jarvis core | jq '.[0].result | with_entries(.value |= (if type == "object" then keys else . end))' | block 'migrated INFO FOR DB (keys)'
note "- 4.1 restart on the migrated SurrealKV dir keeps data: $(docker restart "$target_name" >/dev/null; wait_ready "$target_name" && counts "$target" jarvis core | cmp -s - <(printf '%s\n' "$after") && echo yes || echo NO)"
"$probe" editor "127.0.0.1:$target" jarvis core core core-pw 2>&1 | tee -a "$out"
note "- re-applying 0026 on the migrated store (Core skips it at version 26): $(sql "$target" jarvis core core core-pw <"$repo/schema/surreal/0026_memecoin_signals.surql" | errors | head -c 300)"
{ sudo du -sh "$work/v2" "$work/v4"; sudo du -ah "$work/v4" | sort -h | tail -6; } 2>&1 | block 'on-disk sizes (RocksDB 2.6.5 vs SurrealKV 4.1)'
sudo find "$work/v4" -maxdepth 3 | sed "s|$work/||" | head -40 | block 'SurrealKV 4.1 directory layout'
note "- 4.1 export of the migrated DB (for jarvis-backup): $(docker exec "$target_name" /surreal export --endpoint http://127.0.0.1:8000 --username root --password root --namespace jarvis --database core - 2>&1 | head -c 120 | tr '\n' ' ')"

## SurrealKV conflict detection for the guard row (jobs::store, schema 0022)
txn() { # port guard row
    local g=''
    [[ $2 == guard ]] && g='UPSERT scheduled_job_guards:create SET touched_at = time::now() RETURN NONE;'
    printf 'BEGIN TRANSACTION; %s SLEEP 500ms; CREATE scheduled_job_guards:%s SET touched_at = time::now() RETURN NONE; COMMIT TRANSACTION;' "$g" "$3" \
        | sql "$1" jarvis core | jq -c '[.[] | .status] | if all(. == "OK") then "commit" else "abort" end'
}
overlap() { # port guard tag
    local a b
    txn "$1" "$2" "a$3" >"$work/ta" & txn "$1" "$2" "b$3" >"$work/tb" & wait
    a=$(cat "$work/ta"); b=$(cat "$work/tb"); printf '%s' "$(printf '%s\n%s\n' "$a" "$b" | sort | tr '\n' ' ')"
}
note ""; note "## Guard-row conflict (two overlapping transactions)"
note "- 4.1 SurrealKV, no guard (expect commit commit): $(overlap "$target" none 1)"
note "- 4.1 SurrealKV, guard row (expect abort commit): $(overlap "$target" guard 2)"
define_db 8005 jarvis core >/dev/null
echo 'DEFINE TABLE scheduled_job_guards SCHEMAFULL; DEFINE FIELD touched_at ON scheduled_job_guards TYPE datetime;' | sql 8005 jarvis core >/dev/null
note "- 4.1 memory, no guard: $(overlap 8005 none 1)"
note "- 4.1 memory, guard row: $(overlap 8005 guard 2)"
printf 'BEGIN TRANSACTION; UPSERT scheduled_job_guards:create SET touched_at = time::now() RETURN NONE; SLEEP 500ms; COMMIT TRANSACTION;' >"$work/q"
sql "$target" jarvis core <"$work/q" >"$work/c1" & sql "$target" jarvis core <"$work/q" >"$work/c2" & wait
cat "$work/c1" "$work/c2" | jq -c '[.[] | select(.status != "OK") | .result]' | block 'loser error text (SurrealKV)'

## SDK 4.1 probes: serde bridge, idle WebSocket, reconnect
note ""; note "## SDK 4.1 serde bridge (4.1 SurrealKV)"
"$probe" bridge 127.0.0.1:8004 2>&1 | tee -a "$out"
note ""; note "## SDK 4.1 WebSocket keepalive and reconnect"
"$probe" idle 127.0.0.1:8004 200 2>&1 | tee -a "$out"
"$probe" reconnect 127.0.0.1:8004 s4 2>&1 | tee -a "$out"
docker logs --since 3m s4 2>&1 | grep -i 'ping\|close\|1008\|websocket' | head -20 | block 's4 log lines about websocket/ping'
exit 0
