#!/usr/bin/env bash
# Database engine switch for `update-core-release --migrate-staged` (schema
# migration contract version 2): SurrealDB 2.x on RocksDB to SurrealDB 4.x on
# SurrealKV. Root-only, fixed paths, no credentials: the conversion containers
# run networkless and unauthenticated on private copies, never on the live
# tree.
#   preflight FROM TO           checks only; nothing is stopped or changed
#   convert TXN FROM TO         build and check a new store from the verified
#                               cold snapshot TXN (schema-backup create)
#   switch TXN FROM TO COMPOSE  point the image line, the compose file and the
#                               data directory at the new store
#   restore TXN                 undo `switch`: the image line and compose file
#                               first, then the untouched RocksDB tree; drops an
#                               unused new store
set -euo pipefail
shopt -s inherit_errexit
umask 077
fail() { echo "jarvis engine migration: $*" >&2; exit 1; }
log() { echo "jarvis engine migration: $*" >&2; }
[[ $EUID == 0 ]] || fail 'root required'

readonly digest_re='surrealdb/surrealdb@sha256:[0-9a-f]{64}'
readonly txn_re='txn\.[A-Za-z0-9]{8}'
readonly name_re='[A-Za-z][A-Za-z0-9_]{0,63}'
# The shipped compose command line after the switch.
readonly to_command='    command: start surrealkv:/data/jarvis.db'
# The RocksDB compose file as every release before the switch installed it
# (unchanged since v0.0.7). A hand-edited file is never replaced.
readonly from_compose_sha256=1bef60621e7f18599a8ccc2e91357080df14999e599099c466a067fd247c4ba3
# Free space the conversion keeps on every filesystem it writes to.
readonly space_floor_kib=1048576
# 2.6.5's `export --v3` drops FLEXIBLE from the one flexible field (schema
# 0010), so 4.x would refuse the nested checkpoint keys on import.
readonly export_line='DEFINE FIELD checkpoint ON coding_sessions TYPE option<object> PERMISSIONS FULL;'
readonly import_line='DEFINE FIELD checkpoint ON coding_sessions TYPE option<object> FLEXIBLE PERMISSIONS FULL;'
readonly schema_version=26
# SurrealDB 4 reads `array<T, N>` as exactly N elements, 2.x as at most N, so
# 4.x would refuse shorter stored arrays on import. Schema 0027 redefines
# these fields with an explicit length assertion; the conversion applies the
# same statements to its private 2.x copy before the export.
bounded_arrays() {
    cat <<'SQL'
DEFINE FIELD OVERWRITE skipped_positions ON ibkr_portfolio TYPE array<object> ASSERT array::len($value) <= 50;
DEFINE FIELD OVERWRITE phases ON roadmaps TYPE array<string> ASSERT array::len($value) <= 20 AND array::len(array::distinct($value)) = array::len($value);
DEFINE FIELD OVERWRITE depends_on ON roadmap_items TYPE array<string> ASSERT array::len($value) <= 20 AND array::len(array::distinct($value)) = array::len($value);
DEFINE FIELD OVERWRITE links ON roadmap_items TYPE array<object> ASSERT array::len($value) <= 10;
DEFINE FIELD OVERWRITE fields ON roadmap_changes TYPE array<string> ASSERT array::len($value) <= 10 AND $value ALLINSIDE ['title', 'description', 'phases', 'status', 'phase', 'position', 'notes', 'depends_on', 'links'];
DEFINE FIELD OVERWRITE ops ON roadmap_proposals TYPE array<string> ASSERT array::len($value) <= 20 AND array::len($value) >= 1;
DEFINE FIELD OVERWRITE priorities ON scheduled_job_runs TYPE array<object> ASSERT array::len($value) <= 20;
DEFINE FIELD OVERWRITE attachments ON chat_messages TYPE option<array<string>> ASSERT $value = NONE OR (array::len($value) <= 4 AND array::len(array::distinct($value)) = array::len($value));
DEFINE FIELD OVERWRITE chains ON crypto_wallets TYPE array<string> ASSERT array::len($value) <= 5 AND array::len(array::distinct($value)) = array::len($value) AND ((kind = 'bitcoin' AND $value = ['bitcoin']) OR (kind = 'solana' AND $value = ['solana']) OR (kind = 'evm' AND array::len($value) >= 1 AND $value ALLINSIDE ['ethereum', 'base', 'arbitrum', 'optimism', 'polygon']));
SQL
}

root=/var/lib/jarvis
backups=/var/backups/jarvis-migrations
env_file=/etc/jarvis/surrealdb.env
marker=/etc/jarvis/surrealdb-core-provisioned
compose_file=/opt/jarvis/surrealdb/docker-compose.yml
fault=
if [[ -n ${JARVIS_SCHEMA_FIXTURE_ROOT:-} ]]; then
    [[ ${GITHUB_ACTIONS:-} == true && ${JARVIS_SCHEMA_TEST_MODE:-} == true && $JARVIS_SCHEMA_FIXTURE_ROOT == /tmp/* ]] || fail 'test-only override refused'
    root=$JARVIS_SCHEMA_FIXTURE_ROOT
    [[ $(realpath -e -- "$root") == "$root" ]] || fail 'test root must be canonical'
    backups="$root/migration-backups"
    env_file="$root/etc/surrealdb.env"
    marker="$root/etc/surrealdb-core-provisioned"
    compose_file="$root/opt/docker-compose.yml"
    # Fault injection for the CI upgrade fixture only.
    fault=${JARVIS_ENGINE_TEST_FAULT:-}
fi
database="$root/surrealdb"

private_root_file() {
    [[ -f $1 && ! -L $1 && $(stat -c '%u:%g:%a' "$1") == 0:0:600 ]] || fail "$2 must be a root:root 0600 regular file"
}

root_file() {
    local metadata
    [[ -f $1 && ! -L $1 ]] || fail "$2 is missing or a link"
    metadata=$(stat -c '%u:%g:%a' "$1")
    if [[ $metadata != 0:0:* ]] || (( (8#${metadata##*:} & 0022) != 0 )); then
        fail "$2 has unsafe ownership or permissions"
    fi
}

# Print the value of exactly one KEY=VALUE line matching the anchored regex.
single_value() {
    local file=$1 key=$2 pattern=$3 values
    values=$(grep -E "^$key=" "$file" | cut -d= -f2-) || return 1
    [[ $values != *$'\n'* && $values =~ ^$pattern$ ]] || return 1
    printf '%s\n' "$values"
}

check_images() {
    [[ $1 =~ ^$digest_re$ && $2 =~ ^$digest_re$ && $1 != "$2" ]] || fail 'expected two different digest-pinned official images'
}

check_txn() {
    [[ $1 =~ ^$txn_re$ ]] || fail 'invalid snapshot ID'
}

# The configured image, read from its single line; the file is never sourced.
configured_image() {
    private_root_file "$env_file" 'surrealdb.env'
    # A second line, such as `export SURREALDB_IMAGE=`, could be the one in effect.
    [[ $(grep -c SURREALDB_IMAGE "$env_file") == 1 ]] || fail 'surrealdb.env must name SURREALDB_IMAGE exactly once'
    single_value "$env_file" SURREALDB_IMAGE "$digest_re" || fail 'surrealdb.env needs exactly one digest-pinned SURREALDB_IMAGE'
}

read_identity() {
    private_root_file "$marker" 'the Core provisioning marker'
    namespace=$(single_value "$marker" namespace "$name_re") || fail 'provisioning marker needs exactly one valid namespace'
    db_name=$(single_value "$marker" database "$name_re") || fail 'provisioning marker needs exactly one valid database'
    core_user=$(single_value "$marker" username "$name_re") || fail 'provisioning marker needs exactly one valid username'
}

compose() {
    timeout --kill-after=10 60 docker compose --env-file "$env_file" -f "$compose_file" "$@"
}

# Present locally (pulled now if needed) under exactly this digest.
require_image() {
    timeout --kill-after=10 60 docker image inspect "$1" >/dev/null 2>&1 || \
        timeout --kill-after=10 900 docker pull --quiet "$1" >/dev/null || fail "cannot pull $1"
    local digests
    digests=$(timeout --kill-after=10 60 docker image inspect --format '{{join .RepoDigests "\n"}}' "$1") || fail "cannot inspect $1"
    grep -qxF -- "$1" <<< "$digests" || fail "$1 is not present under its digest"
}

# Free KiB on the filesystem holding $1.
kib_free() {
    df -Pk -- "$1" | awk 'NR == 2 {print $4}'
}

need_space() { # directory KiB
    local available
    available=$(kib_free "$1")
    if [[ ! $available =~ ^[0-9]+$ ]] || (( available < $2 )); then
        fail "not enough free space for the engine switch: need $(($2 / 1024)) MiB on $1"
    fi
}

# The image line rewrite, as switch does it; prints the number of changed
# diff lines (2 when only that line changes). Nothing else is printed.
image_line_changes() { # from to
    diff "$env_file" <(awk -v from="SURREALDB_IMAGE=$1" -v to="SURREALDB_IMAGE=$2" '$0 == from { print to; next } { print }' "$env_file") \
        | grep -c '^[<>]' || true
}

kib_used() {
    # du exits non-zero when a file goes away during the walk; callers check
    # the number.
    { du -skx -- "$1" 2>/dev/null || true; } | awk 'NR == 1 { print $1 }'
}

preflight() {
    local from=$1 to=$2 id running size backup_fs
    check_images "$from" "$to"
    [[ $(configured_image) == "$from" ]] || fail "the configured database image is not $from; this release does not convert from it"
    [[ $(image_line_changes "$from" "$to") == 2 ]] || fail 'surrealdb.env cannot be rewritten by changing only its image line'
    read_identity
    root_file "$compose_file" 'the SurrealDB compose file'
    [[ $(sha256sum < "$compose_file") == "$from_compose_sha256  -" ]] || \
        fail 'the SurrealDB compose file is not the shipped RocksDB one; refusing to replace a hand-edited file'
    [[ -d $database && ! -L $database && -f $database/jarvis.db/CURRENT ]] || fail 'the database directory does not hold a RocksDB store'
    id=$(compose ps -q surrealdb) || fail 'cannot query the database container'
    [[ $id =~ ^[0-9a-f]{12,64}$ ]] || fail 'the database container is not running'
    running=$(timeout --kill-after=10 60 docker inspect --format '{{.Config.Image}}' "$id") || fail 'cannot inspect the database container'
    [[ $running == "$from" ]] || fail "the running database image is not $from"
    if compgen -G "$root/.surrealdb-engine-txn.*" >/dev/null || compgen -G "$root/.surrealdb-rocksdb-txn.*" >/dev/null; then
        fail "an earlier engine switch left $root/.surrealdb-engine-txn.* or .surrealdb-rocksdb-txn.*; inspect it before retrying"
    fi
    require_image "$from"
    require_image "$to"
    # A first estimate; convert watches free space while it writes and checks
    # again once the export size is known. An export can be several times the
    # store size, so it is estimated at three. Backup filesystem: the cold
    # snapshot, a private source copy, the export and its normalised copy.
    # Database filesystem: the new store (about the export, plus a ~32 MiB
    # SurrealKV log) and, on failure, a restore copy.
    local estimate
    size=$(kib_used "$database")
    [[ $size =~ ^[0-9]+$ ]] || fail 'could not measure the database size'
    estimate=$(( 3 * size ))
    # schema-backup creates the backup directory on first use.
    backup_fs=$backups
    while [[ ! -d $backup_fs ]]; do backup_fs=${backup_fs%/*}; [[ -n $backup_fs ]] || backup_fs=/; done
    if [[ $(stat -c %d -- "$database") == "$(stat -c %d -- "$backup_fs")" ]]; then
        need_space "$root" $(( (3 * size + 2 * estimate + 32768) * 11 / 10 + space_floor_kib ))
    else
        need_space "$backup_fs" $(( (2 * size + 2 * estimate) * 11 / 10 + space_floor_kib ))
        need_space "$root" $(( (size + estimate + 32768) * 11 / 10 + space_floor_kib ))
    fi
    log "preflight passed: $from to $to"
}

containers=()
convert_work=
convert_target=
convert_ok=false
env_new=
cleanup_convert() {
    local name
    for name in "${containers[@]}"; do timeout --kill-after=10 60 docker rm -f "$name" >/dev/null 2>&1 || true; done
    [[ -z $convert_work ]] || rm -rf -- "$convert_work"
    if [[ $convert_ok != true && -n $convert_target ]]; then rm -rf -- "$convert_target"; fi
}

run_container() { # name image data-mount extra-mount store
    containers+=("$1")
    timeout --kill-after=10 120 docker run -d --pull never --name "$1" --network none --user 0:0 \
        --cap-drop ALL --security-opt no-new-privileges:true --memory 2g --cpus 2 --pids-limit 256 \
        --log-driver none -v "$3" -v "$4" "$2" start --unauthenticated --log error "$5" >/dev/null || fail "cannot start $1"
    local attempt
    for attempt in $(seq 1 60); do
        timeout 10 docker exec "$1" /surreal isready --endpoint http://127.0.0.1:8000 >/dev/null 2>&1 && return 0
        (( attempt < 60 )) || fail "$1 did not become ready"
        sleep 1
    done
}

# Run a long client call while watching free space on the filesystem of DIR
# (the root filesystem is shared with other services): below the floor the
# container is killed and the conversion fails, and its cleanup frees the
# space again. Standard output is discarded; standard error goes to ERR, or
# stays where it is when ERR is empty.
watched() { # dir container err command...
    local dir=$1 container=$2 err=$3 pid free
    shift 3
    if [[ -n $err ]]; then "$@" >/dev/null 2>"$err" & else "$@" >/dev/null & fi
    pid=$!
    while kill -0 "$pid" 2>/dev/null; do
        free=$(kib_free "$dir") || free=
        if [[ ! $free =~ ^[0-9]+$ ]] || (( free < space_floor_kib )); then
            timeout --kill-after=10 60 docker kill "$container" >/dev/null 2>&1 || true
            kill "$pid" 2>/dev/null || true
            wait "$pid" || true
            fail "free space on $dir fell below $(( space_floor_kib / 1024 )) MiB; stopped $container"
        fi
        sleep 2
    done
    wait "$pid"
}

# Stop a conversion container; it must exit cleanly, so a store that was not
# flushed or a killed engine never counts as converted.
stop_clean() { # container label
    local state
    timeout --kill-after=10 120 docker stop --time 30 "$1" >/dev/null || fail "$2 did not stop"
    state=$(timeout --kill-after=10 60 docker inspect --format '{{.State.ExitCode}} {{.State.OOMKilled}}' "$1") || \
        fail "cannot inspect $2 after it stopped"
    [[ $state == '0 false' ]] || fail "$2 did not exit cleanly ($state)"
}

# Every client call is bounded: the updater ignores INT and HUP, so a hung
# call would keep the database down. The EXIT trap removes the containers.
sql() { # container statement
    printf '%s\n' "$2" | timeout --kill-after=10 300 docker exec -i "$1" /surreal sql --hide-welcome --json \
        --endpoint ws://127.0.0.1:8000 --namespace "$namespace" --database "$db_name"
}

list_tables() { # container
    local tables table
    tables=$(sql "$1" 'INFO FOR DB;' | jq -r '.[0].tables | if type == "object" and length > 0 then keys[] else error("no tables") end') || \
        fail 'cannot list tables'
    while IFS= read -r table; do
        [[ -n $table ]] || continue
        [[ $table =~ ^[A-Za-z_][A-Za-z0-9_]{0,127}$ ]] || fail 'unexpected table name'
        printf '%s\n' "$table"
    done <<< "$tables"
}

# {"table": {"rows": count, "indexes": [names]}, ...}: what must survive the
# import. Field lists differ by design (4.x adds the element definitions an
# array type implies). Table names are checked before they enter a query.
table_counts() {
    local container=$1 tables table count indexes counts='{}'
    tables=$(list_tables "$container")
    while IFS= read -r table; do
        [[ -n $table ]] || continue
        count=$(sql "$container" "SELECT count() AS n FROM \`$table\` GROUP ALL;" | jq -r '.[0] | if type != "array" then error("bad result") elif length == 0 then 0 else .[0].n end') || \
            fail 'cannot count rows'
        [[ $count =~ ^[0-9]+$ ]] || fail 'unexpected count result'
        indexes=$(sql "$container" "INFO FOR TABLE \`$table\`;" | jq -c '.[0].indexes | if type == "object" then keys else error("no indexes") end') || \
            fail "cannot read the indexes of table $table"
        counts=$(jq -c --arg t "$table" --argjson n "$count" --argjson i "$indexes" '. + {($t): {rows: $n, indexes: $i}}' <<< "$counts")
    done <<< "$tables"
    jq -S -c . <<< "$counts"
}

check_store() { # container label
    sql "$1" 'SELECT VALUE version FROM schema_version:baseline;' | jq -e --argjson v "$schema_version" '.[0] == [$v]' >/dev/null || \
        fail "$2 is not at schema version $schema_version"
    sql "$1" 'INFO FOR DB;' | jq -e --arg u "$core_user" '.[0].users // {} | has($u)' >/dev/null || \
        fail "$2 lacks the Core database user"
}

convert() {
    local txn=$1 from=$2 to=$3 transaction source_counts target_counts suffix limit export_size
    check_txn "$txn"
    check_images "$from" "$to"
    read_identity
    transaction="$backups/$txn"
    [[ -d $transaction && ! -L $transaction && $(stat -c '%u:%g:%a' "$transaction") == 0:0:700 ]] || fail 'snapshot directory is unsafe'
    [[ -f $transaction/complete && ! -e $transaction/committed ]] || fail 'snapshot is incomplete or already committed'
    [[ -d $transaction/database && ! -L $transaction/database ]] || fail 'snapshot has no database copy'
    suffix=${txn#txn.}
    trap cleanup_convert EXIT
    # Set only once created, so cleanup never removes an earlier run's tree.
    mkdir -m 0700 -- "$transaction/engine" || fail 'a conversion already ran for this snapshot'
    convert_work="$transaction/engine"
    mkdir -m 0700 -- "$root/.surrealdb-engine-$txn" || fail "$root/.surrealdb-engine-$txn already exists"
    convert_target="$root/.surrealdb-engine-$txn"
    # The old engine writes to the store it opens: give it a copy.
    cp -a --reflink=auto -- "$transaction/database" "$convert_work/source" || fail 'cannot copy the snapshot'
    mkdir -m 0700 -- "$convert_work/out"
    # Export and import time limit: 30 minutes plus 1 second per 100 KiB.
    limit=$(kib_used "$convert_work/source")
    [[ $limit =~ ^[0-9]+$ ]] || fail 'could not measure the snapshot copy'
    limit=$((1800 + limit / 100))

    run_container "jarvis-engine-from-$suffix" "$from" "$convert_work/source:/data" "$convert_work/out:/out" rocksdb:/data/jarvis.db
    check_store "jarvis-engine-from-$suffix" 'the snapshot'
    source_counts=$(table_counts "jarvis-engine-from-$suffix")
    sql "jarvis-engine-from-$suffix" "$(bounded_arrays)" >/dev/null || fail 'cannot redefine the bounded array fields'
    local tables table fields
    tables=$(list_tables "jarvis-engine-from-$suffix")
    while IFS= read -r table; do
        [[ -n $table ]] || continue
        fields=$(sql "jarvis-engine-from-$suffix" "INFO FOR TABLE \`$table\`;" | jq -r '.[0].fields | if type == "object" then .[] else error("no fields") end') || \
            fail "cannot read the fields of table $table"
        # A flat `array<T, N>` or a bounded array of a nested type
        # (`array<array<T>, N>`).
        if grep -Eq 'array<[^>]*, *[0-9]+>|>, *[0-9]+>' <<< "$fields"; then
            fail "table $table still has a length-bounded array field"
        fi
    done <<< "$tables"
    watched "$convert_work" "jarvis-engine-from-$suffix" '' \
        timeout --kill-after=30 "$limit" docker exec "jarvis-engine-from-$suffix" /surreal export --v3 --log error \
        --endpoint http://127.0.0.1:8000 --namespace "$namespace" --database "$db_name" /out/export.surql || \
        fail 'export from the old engine failed'
    timeout --kill-after=10 120 docker stop --time 30 "jarvis-engine-from-$suffix" >/dev/null || fail 'the old engine did not stop'
    [[ -s $convert_work/out/export.surql ]] || fail 'the export is empty'
    if grep -q $'\x1b' "$convert_work/out/export.surql"; then fail 'the export contains log output'; fi

    # Now that the export size is known: its normalised copy next to it, and
    # a new store of about the export's size.
    export_size=$(kib_used "$convert_work/out/export.surql")
    [[ $export_size =~ ^[0-9]+$ ]] || fail 'could not measure the export'
    if [[ $(stat -c %d -- "$convert_work") == "$(stat -c %d -- "$root")" ]]; then
        need_space "$root" $(( 2 * (export_size * 11 / 10 + 65536) + space_floor_kib ))
    else
        need_space "$convert_work" $(( export_size * 11 / 10 + 65536 + space_floor_kib ))
        need_space "$root" $(( export_size * 11 / 10 + 65536 + space_floor_kib ))
    fi
    # Exactly one line changes, and only by the FLEXIBLE keyword; otherwise
    # the export is not the one this release was tested with.
    [[ $(grep -cxF -- "$export_line" "$convert_work/out/export.surql") == 1 ]] || \
        fail 'the export does not hold the expected checkpoint field definition exactly once'
    awk -v from="$export_line" -v to="$import_line" '$0 == from { print to; next } { print }' \
        "$convert_work/out/export.surql" > "$convert_work/out/import.surql"
    # Negated, not inverted: an arithmetic error (empty stat) must still fail.
    if ! (( $(stat -c %s "$convert_work/out/import.surql") == $(stat -c %s "$convert_work/out/export.surql") + 9 )) ||
        ! [[ $(diff "$convert_work/out/export.surql" "$convert_work/out/import.surql" | grep -c '^[<>]') == 2 ]]; then
        fail 'normalising the export changed more than the checkpoint field definition'
    fi
    rm -f -- "$convert_work/out/export.surql"
    [[ $fault != bad-export ]] || printf 'DEFINE TABLE ;\n' >> "$convert_work/out/import.surql"

    run_container "jarvis-engine-to-$suffix" "$to" "$convert_target:/data" "$convert_work/out:/in:ro" surrealkv:/data/jarvis.db
    # SurrealDB 4 does not create them on first use; names are validated.
    printf 'DEFINE NAMESPACE IF NOT EXISTS %s; USE NS %s; DEFINE DATABASE IF NOT EXISTS %s;\n' "$namespace" "$namespace" "$db_name" \
        | timeout --kill-after=10 60 docker exec -i "jarvis-engine-to-$suffix" /surreal sql --hide-welcome --endpoint ws://127.0.0.1:8000 >/dev/null || \
        fail 'cannot define the namespace and database in the new store'
    [[ $fault != kill-import ]] || timeout --kill-after=10 60 docker kill "jarvis-engine-to-$suffix" >/dev/null
    # SurrealDB 4 imports are not atomic: on failure the whole new store goes.
    if ! watched "$root" "jarvis-engine-to-$suffix" "$transaction/engine-import.err" \
        timeout --kill-after=30 "$limit" docker exec "jarvis-engine-to-$suffix" /surreal import --log error \
        --endpoint http://127.0.0.1:8000 --namespace "$namespace" --database "$db_name" /in/import.surql || \
        [[ -s $transaction/engine-import.err ]]; then
        # Any error output counts: a statement the import skips may be a
        # definition that no row count would miss.
        fail "import into the new engine failed; the new store was discarded (root-only details: $transaction/engine-import.err)"
    fi
    [[ $fault != drop-row ]] || sql "jarvis-engine-to-$suffix" 'DELETE schema_version:baseline;' >/dev/null
    target_counts=$(table_counts "jarvis-engine-to-$suffix")
    [[ $target_counts == "$source_counts" ]] || fail 'per-table row counts differ after the import; the new store was discarded'
    check_store "jarvis-engine-to-$suffix" 'the new store'
    stop_clean "jarvis-engine-to-$suffix" 'the new engine'
    [[ -d $convert_target/jarvis.db ]] || fail 'the new store is missing'
    sync -f "$convert_target"
    convert_ok=true
    log "converted $(jq 'length' <<< "$source_counts") tables with equal row counts and indexes into a new store"
}

switch() {
    local txn=$1 from=$2 to=$3 source=$4 target compose_new
    check_txn "$txn"
    check_images "$from" "$to"
    target="$root/.surrealdb-engine-$txn"
    [[ -d $target && ! -L $target && -d $target/jarvis.db ]] || fail 'no converted store for this snapshot'
    [[ -d $database && ! -L $database ]] || fail 'the database directory is missing or a link'
    root_file "$source" 'the release compose file'
    [[ $(grep -cxF -- "$to_command" "$source") == 1 && $(grep -c 'command:' "$source") == 1 ]] || fail 'the release compose file does not start SurrealKV'
    root_file "$compose_file" 'the SurrealDB compose file'
    [[ $(configured_image) == "$from" ]] || fail "the configured database image is not $from"
    [[ -z $(compgen -G "$env_file.v2-$txn*") && -z $(compgen -G "$compose_file.v2-$txn*") ]] || \
        fail 'configuration copies for this snapshot already exist'
    # A copy cut short (a full disk) must never become the `.v2` file restore
    # puts back: it appears only once complete.
    cp -p -- "$env_file" "$env_file.v2-$txn.tmp"
    cp -p -- "$compose_file" "$compose_file.v2-$txn.tmp"
    sync -f "$env_file.v2-$txn.tmp" "$compose_file.v2-$txn.tmp"
    mv -f -- "$env_file.v2-$txn.tmp" "$env_file.v2-$txn"
    mv -f -- "$compose_file.v2-$txn.tmp" "$compose_file.v2-$txn"

    # Only the image line changes; the root credential lines are copied as is.
    # The temporary copy holds the root password: never leave it behind.
    env_new=$(mktemp "${env_file%/*}/.surrealdb.env.XXXXXXXX")
    trap '[[ -z $env_new ]] || rm -f -- "$env_new"' EXIT
    awk -v from="SURREALDB_IMAGE=$from" -v to="SURREALDB_IMAGE=$to" '$0 == from { print to; next } { print }' \
        "$env_file" > "$env_new"
    [[ $(diff "$env_file" "$env_new" | grep -c '^[<>]') == 2 ]] || fail 'rewriting the image line changed more than that line'
    chown root:root "$env_new"
    chmod 0600 "$env_new"
    compose_new="$compose_file.new-$txn"
    install -m 0644 -o root -g root -- "$source" "$compose_new"
    sync -f "$env_new" "$compose_new" "${env_file%/*}" "${compose_file%/*}"

    # Data first: a stop at any point leaves the old configuration on the new
    # store or on no store, never the new image on the original RocksDB tree.
    mv -T -- "$database" "$root/.surrealdb-rocksdb-$txn"
    [[ $fault != stop-between-renames ]] || kill -KILL $$
    mv -T -- "$target" "$database"
    sync -f "$root"
    mv -f -- "$env_new" "$env_file"
    mv -f -- "$compose_new" "$compose_file"
    sync -f "${env_file%/*}" "${compose_file%/*}"
    log "switched to $to; the RocksDB tree stays at $root/.surrealdb-rocksdb-$txn and the old configuration at *.v2-$txn"
}

# The saved configuration goes back first and the data after it, so a stop in
# between leaves the old image on the converted store, never the new image on
# the original RocksDB tree. The copies stay until the end, so running restore
# again after a stop finds them. The RocksDB tree `switch` moved aside was cold
# and nothing opened it since: renaming it back needs no copy and no space.
restore() {
    local txn=$1 old_tree failed running
    check_txn "$txn"
    old_tree="$root/.surrealdb-rocksdb-$txn"
    failed="$root/.surrealdb-converted-$txn"
    # The saved copies stay after a successful switch: putting them back
    # then would point the old engine at the only, converted store.
    [[ ! -e $backups/$txn/committed ]] || fail 'this switch was committed; restoring the old engine is refused'
    systemctl stop jarvis-core.service jarvis-surrealdb.service || fail 'could not stop Core and SurrealDB'
    running=$(compose ps --status running -q) || fail 'cannot query the database container'
    [[ -z $running ]] || fail 'the database container is still running'
    if [[ -e $env_file.v2-$txn ]]; then
        private_root_file "$env_file.v2-$txn" 'the saved surrealdb.env'
        if [[ $(grep -c SURREALDB_IMAGE "$env_file.v2-$txn") != 1 ]] || \
            ! single_value "$env_file.v2-$txn" SURREALDB_IMAGE "$digest_re" >/dev/null; then
            fail 'the saved surrealdb.env needs exactly one digest-pinned SURREALDB_IMAGE'
        fi
    fi
    if [[ -e $compose_file.v2-$txn ]]; then root_file "$compose_file.v2-$txn" 'the saved compose file'; fi
    if [[ -e $old_tree ]]; then
        # switch saves both copies before it moves any data.
        [[ -e $env_file.v2-$txn && -e $compose_file.v2-$txn ]] || \
            fail 'the saved configuration for this snapshot is missing; not moving the RocksDB store back'
        [[ -d $old_tree && ! -L $old_tree && -f $old_tree/jarvis.db/CURRENT ]] || fail "$old_tree is not a RocksDB store"
    fi
    restore_config "$env_file" "$txn"
    restore_config "$compose_file" "$txn"
    sync -f "${env_file%/*}" "${compose_file%/*}"
    if [[ -e $old_tree ]]; then
        if [[ -e $database || -L $database ]]; then
            [[ ! -e $failed ]] || fail "$failed already exists; preserve both trees for inspection"
            mv -T -- "$database" "$failed"
        fi
        mv -T -- "$old_tree" "$database"
        sync -f "$root"
        log "previous RocksDB store restored; the converted store stays at $failed"
    fi
    rm -f -- "$compose_file.new-$txn" "${env_file%/*}"/.surrealdb.env.???????? \
        "$env_file.v2-$txn.tmp" "$compose_file.v2-$txn.tmp" "$env_file.restore-$txn" "$compose_file.restore-$txn" \
        "$env_file.v2-$txn" "$compose_file.v2-$txn"
    rm -rf -- "$root/.surrealdb-engine-$txn"
    sync -f "$root" "${env_file%/*}" "${compose_file%/*}"
    log 'previous SurrealDB image line and compose file restored'
}

# Put the saved copy of FILE back in place, keeping the copy: a complete
# replacement by rename, with the copy's owner and mode.
restore_config() { # file txn
    [[ -e $1.v2-$2 ]] || return 0
    cp -p -- "$1.v2-$2" "$1.restore-$2"
    sync -f "$1.restore-$2"
    mv -f -- "$1.restore-$2" "$1"
}

case ${1:-} in
    preflight) [[ $# == 3 ]] || fail 'usage: preflight FROM TO'; preflight "$2" "$3" ;;
    convert) [[ $# == 4 ]] || fail 'usage: convert TXN FROM TO'; convert "$2" "$3" "$4" ;;
    switch) [[ $# == 5 ]] || fail 'usage: switch TXN FROM TO COMPOSE'; switch "$2" "$3" "$4" "$5" ;;
    restore) [[ $# == 2 ]] || fail 'usage: restore TXN'; restore "$2" ;;
    *) fail 'usage: surrealdb-engine-migrate preflight FROM TO | convert TXN FROM TO | switch TXN FROM TO COMPOSE | restore TXN' ;;
esac
