#!/usr/bin/env bash
# Owner-run disaster-recovery backup for the Home Node. One run writes one
# dated tar of gpg-encrypted members plus a sha256 file:
#   surrealdb.surql.zst.gpg  logical export of the Core namespace/database
#   etc-jarvis.tar.zst.gpg   protected configuration including secrets
#   manifest.json.gpg        versions, table counts and member hashes
# Members are encrypted to owner public keys only: this host cannot decrypt
# its own backups (`init-local` generates that key here once and prints the
# private half for the owner to store elsewhere). Before encryption the export
# is imported into a disposable, networkless SurrealDB container and its table
# counts are compared with the live database. Nothing is uploaded. The newest
# 7 archives are kept.
#
# The only plaintext file of `create` is the export, on tmpfs below /run,
# removed on exit. `verify --decrypt` and `restore` read the owner private key
# from stdin into a throwaway keyring there and decrypt there as well; only
# `restore` moves the plaintext to the directory the owner names.
# No secret is read into this process or placed on a command line: SurrealDB
# root credentials stay in the production container environment.
set -euo pipefail
shopt -s inherit_errexit
umask 077

readonly archive_pattern='jarvis-backup-[0-9]{4}-[0-9]{2}-[0-9]{2}\.tar'
readonly members=(etc-jarvis.tar.zst.gpg manifest.json.gpg surrealdb.surql.zst.gpg)
readonly keep_archives=7
# The disposable restore container has 1 GiB; a larger export cannot be tested.
readonly max_export_kib=$((1024 * 1024))
readonly max_manifest_kib=1024

fail() { echo "jarvis backup: $*" >&2; exit 1; }
log() { echo "jarvis backup: $*" >&2; }

safe_dir() {
    [[ -d $1 && ! -L $1 ]] || fail 'required directory is missing or symlinked'
    local metadata
    metadata=$(stat -c '%u:%g:%a' "$1")
    if [[ $metadata != 0:0:* ]] || (( (8#${metadata##*:} & 0022) != 0 )); then
        fail 'unsafe directory ownership or permissions'
    fi
}

private_root_file() {
    [[ -f $1 && ! -L $1 && $(stat -c '%u:%g:%a' "$1") == 0:0:600 ]] || fail "$2 must be a root:root 0600 regular file"
}

# Print the value of exactly one KEY=VALUE line matching the anchored regex.
single_value() {
    local file=$1 key=$2 pattern=$3 values
    values=$(grep -E "^$key=" "$file" | cut -d= -f2-) || return 1
    [[ $values != *$'\n'* && $values =~ ^$pattern$ ]] || return 1
    printf '%s\n' "$values"
}

# Parse the owner config without sourcing it. Sets $destination and the
# $recipients array (40-hex primary key fingerprints).
read_config() {
    local line key value
    destination='' recipients=()
    while IFS= read -r line || [[ -n $line ]]; do
        [[ -z $line || $line == '#'* ]] && continue
        [[ $line =~ ^([a-z_]+)=(.*)$ ]] || fail 'malformed config line'
        key=${BASH_REMATCH[1]} value=${BASH_REMATCH[2]}
        case $key in
            destination)
                [[ -z $destination ]] || fail 'duplicate destination'
                [[ $value =~ ^/[A-Za-z0-9._/-]+$ && $value != *'/..'* && $value != *'/./'* ]] || fail 'invalid destination'
                destination=${value%/}
                # Never inside the backed-up tree, volatile memory or service state.
                case $destination/ in
                    /etc/jarvis/*|/run/*|/var/lib/jarvis/*) fail 'destination is inside protected or volatile state' ;;
                esac
                ;;
            recipients)
                (( ${#recipients[@]} == 0 )) || fail 'duplicate recipients'
                [[ $value =~ ^[0-9A-F]{40}(,[0-9A-F]{40})*$ ]] || fail 'recipients must be 40-hex fingerprints'
                IFS=, read -r -a recipients <<< "$value"
                ;;
            *) fail "unknown config key: $key" ;;
        esac
    done < "$1"
    [[ -n $destination && ${#recipients[@]} -gt 0 ]] || fail 'config requires destination and recipients'
}

# Import the owner public keys into a throwaway keyring and require that its
# primary-key fingerprints are exactly the configured recipients.
prepare_keyring() {
    local home=$1 keys=$2 imported expected
    install -d -m 0700 "$home"
    gpg --batch --quiet --homedir "$home" --import "$keys" 2>/dev/null || fail 'cannot import recipient public keys'
    imported=$(gpg --batch --homedir "$home" --with-colons --list-keys 2>/dev/null \
        | awk -F: '$1 == "pub" { want = 1; next } want && $1 == "fpr" { print $10; want = 0 }' | LC_ALL=C sort)
    expected=$(printf '%s\n' "${recipients[@]}" | LC_ALL=C sort)
    [[ $imported == "$expected" ]] || fail 'recipient keys do not match the configured fingerprints'
    # awk reads all input: an early-exiting grep -q would SIGPIPE gpg and,
    # under pipefail, hide a private key.
    if gpg --batch --homedir "$home" --list-secret-keys --with-colons 2>/dev/null \
        | awk -F: '$1 == "sec" { found = 1 } END { exit !found }'; then
        fail 'recipient file must not contain private keys'
    fi
}

# The cipher is pinned to AES-256 instead of negotiated from the recipient key
# preferences, which may rank a weaker cipher first; when a key does not list
# AES-256 at all, gpg warns that its preferences are overridden and still uses
# AES-256. A recipient set that
# advertises AEAD gets AES-256 in OCB mode. No compression: the data members
# are zstd streams already and the manifest is small.
encrypt_to() {
    local args=() fpr
    for fpr in "${recipients[@]}"; do args+=(--recipient "$fpr"); done
    gpg --batch --quiet --homedir "$gnupg_home" --trust-model always --no-auto-key-retrieve \
        --cipher-algo AES256 --compress-algo none --encrypt "${args[@]}" --output -
}

# Pass when the restored count lies within the live counts taken immediately
# before and after the single-transaction export.
count_matches() {
    local before=$1 after=$2 restored=$3
    (( restored >= (before < after ? before : after) && restored <= (before > after ? before : after) ))
}

# Write the three encrypted members and the manifest into $1 from the run
# directory: export.surql, live-before.json, live-after.json, restored.json.
build_members() {
    local staging=$1 run=$2 etc_parent=$3 export_sha table before after restored
    export_sha=$(sha256sum < "$run/export.surql" | cut -d' ' -f1)
    zstd -q -c < "$run/export.surql" | encrypt_to > "$staging/surrealdb.surql.zst.gpg"
    # Owner and group names are stored so a fresh host maps them by name.
    tar -C "$etc_parent" --one-file-system -cpf - etc/jarvis \
        | zstd -q -c | encrypt_to > "$staging/etc-jarvis.tar.zst.gpg"
    local tables='[]'
    while IFS= read -r table; do
        before=$(jq -r --arg t "$table" '.[$t] // 0' "$run/live-before.json")
        after=$(jq -r --arg t "$table" '.[$t] // 0' "$run/live-after.json")
        restored=$(jq -r --arg t "$table" '.[$t] // -1' "$run/restored.json")
        tables=$(jq -c --arg t "$table" --argjson b "$before" --argjson a "$after" --argjson r "$restored" \
            '. + [{table: $t, live_before: $b, live_after: $a, restored: $r}]' <<< "$tables")
    done < <(jq -r 'keys[]' "$run/live-before.json")
    local member_info='{}' name hash
    for name in etc-jarvis.tar.zst.gpg surrealdb.surql.zst.gpg; do
        hash=$(sha256sum < "$staging/$name" | cut -d' ' -f1)
        member_info=$(jq -c --arg n "$name" --arg h "$hash" --argjson s "$(stat -c %s "$staging/$name")" \
            '. + {($n): {sha256: $h, bytes: $s}}' <<< "$member_info")
    done
    jq -n --arg created "$(date -u +%FT%TZ)" --arg ns "$namespace" --arg db "$database" \
        --arg image "${image:-}" --arg export_sha "$export_sha" --argjson tables "$tables" \
        --argjson members "$member_info" --argjson normalized "${normalized_fields:-0}" --arg gpg "$(gpg --version | head -1)" \
        --arg zstd "$(zstd --version)" --arg tar "$(tar --version | head -1)" \
        --argjson recipients "$(printf '%s\n' "${recipients[@]}" | jq -R . | jq -s .)" \
        '{format_version: 1, created_at: $created, namespace: $ns, database: $db,
          surrealdb_image: $image, export_sha256: $export_sha, tables: $tables,
          normalized_field_definitions: $normalized,
          members: $members, recipients: $recipients,
          tools: {gpg: $gpg, zstd: $zstd, tar: $tar}}' \
        | encrypt_to > "$staging/manifest.json.gpg"
}

# The tar must hold exactly the expected members, each a non-empty regular file
# owned by 0/0 without owner names, as publish writes them. The listing is
# untrusted: owner names could shift fields, so the split listing is numeric,
# and the size is matched, never evaluated arithmetically.
check_members() {
    local archive=$1 listing mode owner size name
    listing=$(tar --numeric-owner -tvf "$archive" 2>/dev/null) || fail 'archive is not a readable tar'
    [[ $(tar -tf "$archive" | LC_ALL=C sort) == "$(printf '%s\n' "${members[@]}")" ]] || fail 'unexpected archive members'
    # Owner names (even "0" or ones holding a newline) make the named listing
    # differ from the numeric one.
    [[ $(tar -tvf "$archive" 2>/dev/null) == "$listing" ]] || fail 'unexpected member owner'
    while read -r mode owner size _ _ name; do
        [[ $owner == 0/0 ]] || fail 'unexpected member owner'
        [[ $mode == -* && $size =~ ^[1-9][0-9]*$ ]] || fail "member $name is not a non-empty regular file"
    done <<< "$listing"
}

# Publish $staging as <dest>/jarvis-backup-<day>.tar(.sha256). The tar is
# checked before it replaces anything; each file is renamed atomically.
publish() {
    local staging=$1 dest=$2 day=$3 name tmp hash
    name="jarvis-backup-$day.tar"
    tmp="$staging/$name.partial"
    tar -C "$staging" --owner=0 --group=0 --numeric-owner -cf "$tmp" "${members[@]}"
    chmod 0600 "$tmp"
    check_members "$tmp"
    hash=$(sha256sum < "$tmp" | cut -d' ' -f1)
    printf '%s  %s\n' "$hash" "$name" > "$staging/$name.sha256.partial"
    chmod 0600 "$staging/$name.sha256.partial"
    sync -- "$tmp" "$staging/$name.sha256.partial"
    mv -f -- "$tmp" "$dest/$name"
    mv -f -- "$staging/$name.sha256.partial" "$dest/$name.sha256"
    sync -f -- "$dest"
    printf '%s\n' "$dest/$name"
}

# Keep the newest $keep_archives archives in total, including the
# just-published archive $2 (names carry one date, so one archive per day).
# The current archive is never a deletion candidate, and nothing is pruned
# while a future-dated name (clock skew, manual copy) exists, so a wrong clock
# cannot evict history. Only regular files with the exact archive name and a
# valid date are considered; symlinks and other files are never touched.
prune() {
    local dest=$1 current=$2 name kept=0
    [[ $current =~ ^$archive_pattern$ ]] || fail 'prune needs the current archive name'
    find "$dest" -mindepth 1 -maxdepth 1 -type d -name '.jarvis-backup.*' -exec rm -rf -- {} +
    while IFS= read -r name; do
        date -u -d "${name:14:10}" >/dev/null 2>&1 || continue
        # Names sort newest first, so this returns before anything is deleted.
        if [[ $name > $current ]]; then
            log 'an archive is dated after the current one; not pruning (check the clock)'
            return 0
        fi
        kept=$((kept + 1))
        [[ $name == "$current" ]] || (( kept <= keep_archives )) || rm -f -- "$dest/$name" "$dest/$name.sha256"
    done < <(find "$dest" -mindepth 1 -maxdepth 1 -type f -regextype posix-extended \
        -regex ".*/$archive_pattern" -printf '%f\n' | LC_ALL=C sort -r)
}

# Refuse to start unless the destination keeps room for two archives of the
# newest size plus 1 GiB, and $2 (tmpfs) has 2 GiB for the plaintext export.
check_space() {
    local dest=$1 run=$2 newest need
    newest=$(find "$dest" -mindepth 1 -maxdepth 1 -type f -regextype posix-extended \
        -regex ".*/$archive_pattern" -printf '%s\n' | sort -n | tail -1)
    need=$(( ${newest:-0} * 2 + 1024 * 1024 * 1024 ))
    (( $(df --output=avail -B1 "$dest" | tail -1) >= need )) || fail 'not enough free space at the destination'
    (( $(df --output=avail -B1 "$run" | tail -1) >= 2 * 1024 * 1024 * 1024 )) \
        || fail 'not enough free space below /run for the export'
}

# Integrity and shape check; needs no key.
verify() {
    local archive=$1 expected actual
    [[ ${archive##*/} =~ ^$archive_pattern$ && -f $archive && ! -L $archive ]] || fail 'not a jarvis backup archive'
    [[ -f $archive.sha256 && ! -L $archive.sha256 ]] || fail 'checksum file missing'
    # Exactly one line naming this archive; the hash is recomputed here.
    expected=$(cat -- "$archive.sha256")
    [[ $expected =~ ^([0-9a-f]{64})\ \ ${archive##*/}$ ]] || fail 'malformed checksum file'
    expected=${BASH_REMATCH[1]}
    actual=$(sha256sum < "$archive" | cut -d' ' -f1)
    [[ $actual == "$expected" ]] || fail 'checksum mismatch'
    check_members "$archive"
    log "verified ${archive##*/}"
}

decrypt_member() {
    gpg --batch --quiet --homedir "$gnupg_home" --no-auto-key-retrieve --decrypt -- "$run_dir/members/$1" 2>/dev/null
}

# Decrypt a verified archive with the owner private key read from stdin into
# the throwaway keyring, check every member against the manifest, and leave
# manifest.json, export.surql and etc-jarvis.tar in $run_dir/out (tmpfs below
# /run, removed on exit). Each plaintext output is capped like the export.
decrypt_archive() {
    local archive=$1 out="$run_dir/out" copy name want size
    [[ ${archive##*/} =~ ^$archive_pattern$ && -f $archive && ! -L $archive ]] || fail 'not a jarvis backup archive'
    [[ -f $archive.sha256 && ! -L $archive.sha256 ]] || fail 'checksum file missing'
    size=$(stat -c %s -- "$archive")
    # A private copy, the ciphertext members and up to 1 GiB per plaintext
    # output share /run.
    (( $(df --output=avail -B1 "$lock_dir" | tail -1) >= 2 * size + 2 * 1024 * 1024 * 1024 )) \
        || fail 'not enough free space below /run to decrypt'
    # Verify and extract the same private copy: the archive directory may be
    # writable by others, who could swap the file between the two steps. The
    # copy is capped at the size checked above.
    copy="$run_dir/${archive##*/}"
    ( ulimit -f $(( size / 1024 + 1 )) \
        && cp -P -- "$archive" "$copy" && cp -P -- "$archive.sha256" "$copy.sha256" ) \
        || fail 'cannot copy the archive'
    verify "$copy"
    install -d -m 0700 "$gnupg_home" "$run_dir/members" "$out"
    [[ ! -t 0 ]] || log 'paste the backup private key, then press Ctrl-D'
    gpg --batch --quiet --homedir "$gnupg_home" --import 2>/dev/null || fail 'cannot import the private key from stdin'
    gpg --batch --homedir "$gnupg_home" --list-secret-keys --with-colons 2>/dev/null \
        | awk -F: '$1 == "sec" { found = 1 } END { exit !found }' || fail 'stdin holds no private key'
    tar -C "$run_dir/members" --no-same-owner -xf "$copy" "${members[@]}"
    rm -f -- "$copy" "$copy.sha256"
    ( ulimit -f "$max_manifest_kib" && decrypt_member manifest.json.gpg > "$out/manifest.json" ) \
        || fail 'cannot decrypt the manifest (wrong key or over 1 MiB?)'
    jq -e '.format_version == 1' "$out/manifest.json" >/dev/null 2>&1 || fail 'unsupported manifest'
    for name in etc-jarvis.tar.zst.gpg surrealdb.surql.zst.gpg; do
        want=$(jq -r --arg n "$name" '.members[$n].sha256 // ""' "$out/manifest.json")
        [[ $(sha256sum < "$run_dir/members/$name" | cut -d' ' -f1) == "$want" ]] || fail "member $name does not match the manifest"
    done
    # Chained with &&: errexit does not apply inside a || list.
    ( ulimit -f "$max_export_kib" \
        && decrypt_member surrealdb.surql.zst.gpg | zstd -dq > "$out/export.surql" \
        && decrypt_member etc-jarvis.tar.zst.gpg | zstd -dq > "$out/etc-jarvis.tar" ) \
        || fail 'cannot decrypt the data members'
    [[ $(sha256sum < "$out/export.surql" | cut -d' ' -f1) == "$(jq -r '.export_sha256' "$out/manifest.json")" ]] \
        || fail 'export does not match the manifest'
    # The disaster-recovery rule: only regular files and directories below etc/jarvis/.
    tar -tvf "$out/etc-jarvis.tar" | awk '$1 !~ /^[-d]/ { bad = 1 } END { exit bad }' \
        || fail 'configuration tar has an unexpected entry type'
    tar -tf "$out/etc-jarvis.tar" | awk '$0 !~ /^etc\/jarvis(\/|$)/ || /(^|\/)\.\.(\/|$)/ { bad = 1 } END { exit bad }' \
        || fail 'configuration tar has an entry outside etc/jarvis'
}

take_backup_lock() {
    exec 8> "$lock_dir/jarvis-backup.lock"
    flock -n 8 || { log 'another backup is running'; exit 75; }
}

# A private tmpfs run directory. Leftovers of killed runs (plaintext, a
# private key) go first.
begin_private_run() {
    take_backup_lock
    remove_stale_run_dirs
    trap cleanup EXIT
    run_dir=$(mktemp -d "$lock_dir/jarvis-backup.XXXXXXXX")
    gnupg_home="$run_dir/gnupg"
}

verify_decrypt() {
    begin_private_run
    decrypt_archive "$1"
    log "decrypted ${1##*/}: every member matches the manifest"
}

# Decrypt into the new private directory $2. Live data is never touched.
restore_to() {
    local archive=$1 target=$2
    [[ $target =~ ^/[A-Za-z0-9._/-]+$ && $target != *'/..'* && ! -e $target && ! -L $target ]] \
        || fail 'restore target must be a new absolute path'
    safe_dir "$(dirname -- "$target")"
    # Same filesystem as the run directory: the final move is a rename, so
    # plaintext never lands half-copied on disk.
    [[ $(stat -c %d -- "$(dirname -- "$target")") == "$(stat -c %d -- "$lock_dir")" ]] \
        || fail "restore target must be on the same filesystem as $lock_dir"
    begin_private_run
    decrypt_archive "$archive"
    mv -T -- "$run_dir/out" "$target"
    log "restored ${archive##*/} into $target; it holds plaintext secrets, delete it when done"
}

# One-time local-only setup: generate a key pair in a throwaway tmpfs keyring,
# print the private key once on stdout for the owner to store off this
# machine, and keep only the public key here. Never overwrites a config.
init_local() {
    local dest=$1 fpr name
    for name in backup.conf recipients.asc; do
        [[ ! -e $config_dir/$name && ! -L $config_dir/$name ]] || fail "already configured: $config_dir/$name exists"
    done
    begin_private_run
    install -d -m 0700 "$gnupg_home"
    gpg --batch --quiet --homedir "$gnupg_home" --passphrase '' \
        --quick-gen-key "Jarvis local backup $(date -u +%F)" default default never 2>/dev/null \
        || fail 'cannot generate the backup key'
    fpr=$(gpg --batch --homedir "$gnupg_home" --with-colons --list-keys 2>/dev/null \
        | awk -F: '$1 == "fpr" && !f { print $10; f = 1 }')
    printf 'destination=%s\nrecipients=%s\n' "$dest" "$fpr" > "$run_dir/backup.conf"
    read_config "$run_dir/backup.conf"
    gpg --batch --homedir "$gnupg_home" --armor --export "$fpr" > "$run_dir/recipients.asc"
    prepare_keyring "$run_dir/check" "$run_dir/recipients.asc"
    gpgconf --homedir "$run_dir/check" --kill all >/dev/null 2>&1 || true
    gpgconf --homedir "$run_dir/check" --remove-socketdir >/dev/null 2>&1 || true
    install -d -m 0700 "$config_dir" "$dest"
    safe_dir "$config_dir"
    safe_dir "$dest"
    log 'Store the private key below in your password manager now, then clear the terminal.'
    log 'Without it no archive can be decrypted; this host keeps only the public key.'
    gpg --batch --homedir "$gnupg_home" --armor --pinentry-mode loopback --passphrase '' \
        --export-secret-keys "$fpr" || fail 'cannot print the private key'
    install -m 0600 "$run_dir/recipients.asc" "$config_dir/recipients.asc"
    install -m 0600 "$run_dir/backup.conf" "$config_dir/backup.conf"
    log "configured $dest for key $fpr"
}

# --- Production database access -------------------------------------------

compose_exec() {
    docker compose --env-file "$env_file" -f "$compose_file" exec -T surrealdb "$@"
}

# Print one SurrealQL statement's JSON result from the live database.
# shellcheck disable=SC2317  # called indirectly through table_counts
live_sql() {
    printf '%s\n' "$1" | compose_exec /surreal sql --hide-welcome --json \
        --endpoint ws://127.0.0.1:8000 --auth-level root --namespace "$namespace" --database "$database"
}

# shellcheck disable=SC2317  # called indirectly through table_counts
verify_sql() {
    printf '%s\n' "$1" | docker exec -i "$verify_container" /surreal sql --hide-welcome --json \
        --endpoint ws://127.0.0.1:8000 --namespace restoretest --database restoretest
}

# Write {"table": count, ...} for every table using the given sql function.
table_counts() {
    local query=$1 out=$2 tables table count counts='{}'
    tables=$("$query" 'INFO FOR DB;' | jq -r '.[0].tables // {} | keys[]')
    while IFS= read -r table; do
        [[ -n $table ]] || continue
        [[ $table =~ ^[A-Za-z_][A-Za-z0-9_]{0,127}$ ]] || fail 'unexpected table name'
        count=$("$query" "SELECT count() AS n FROM \`$table\` GROUP ALL;" | jq -r '.[0][0].n // 0')
        [[ $count =~ ^[0-9]+$ ]] || fail 'unexpected count result'
        counts=$(jq -c --arg t "$table" --argjson n "$count" '. + {($t): $n}' <<< "$counts")
    done <<< "$tables"
    printf '%s\n' "$counts" > "$out"
}

# SurrealDB 2.x defines `x[*]` itself when it defines an array field `x`, but
# exports that sub-field as a plain DEFINE FIELD too, so importing its own
# export fails with "The field ... already exists". Rewrite exactly the
# wildcard field definitions the live database reports (INFO FOR TABLE prints
# the same text as the export) to DEFINE FIELD OVERWRITE, only in the table
# structure sections (before each "-- TABLE DATA:"). Each must occur there
# exactly once and nothing else may change; otherwise fail closed. SurrealDB 4
# exports every field definition with OVERWRITE already: such a line counts as
# its occurrence and stays as it is. Sets $normalized_fields.
normalize_export() {
    local run=$1 table size
    : > "$run/wildcard-fields"
    while IFS= read -r table; do
        live_sql "INFO FOR TABLE \`$table\`;" | jq -r '.[0].fields // {} | to_entries[]
            | select((.key | contains("*")) and (.value | startswith("DEFINE FIELD "))
                and (.value | test("^DEFINE FIELD (OVERWRITE|IF NOT EXISTS) ") | not)) | .value' \
            >> "$run/wildcard-fields" || fail 'cannot read the live field definitions'
    done < <(jq -r 'keys[]' "$run/live-before.json")
    normalized_fields=$(wc -l < "$run/wildcard-fields")
    (( normalized_fields > 0 )) || return 0
    size=$(stat -c %s "$run/export.surql")
    LC_ALL=C awk -v defs="$run/wildcard-fields" -v rewritten="$run/wildcard-rewritten" '
        BEGIN {
            while ((getline line < defs) > 0) {
                rest = substr(line, 14)
                plain[line ";"] = rest
                overwrite["DEFINE FIELD OVERWRITE " rest ";"] = rest
                want[rest] = 1
            }
        }
        /^-- TABLE DATA: / { data = 1 }
        /^-- TABLE: / { data = 0 }
        !data && ($0 in overwrite) { seen[overwrite[$0]]++ }
        !data && ($0 in plain) { seen[plain[$0]]++; sub(/^DEFINE FIELD /, "DEFINE FIELD OVERWRITE "); done++ }
        { print }
        END { print done + 0 > rewritten; for (d in want) if (seen[d] != 1) exit 1 }
    ' "$run/export.surql" > "$run/export.normalized" \
        || fail 'export field definitions do not match the live schema; not normalizing'
    normalized_fields=$(< "$run/wildcard-rewritten")
    [[ $normalized_fields =~ ^[0-9]+$ ]] || fail 'export normalization did not count its changes'
    (( $(stat -c %s "$run/export.normalized") == size + 10 * normalized_fields )) \
        || fail 'export normalization changed more than the field definitions'
    mv -f -- "$run/export.normalized" "$run/export.surql"
    log "normalized $normalized_fields wildcard field definitions for import"
}

# SurrealDB import failure messages (surrealdb-core 2.6.5 err/mod.rs, 4.1
# err/wire_snapshot.txt and the HTTP import), most specific first, as
# "class|ERE".
readonly import_error_classes=(
    'parse error|Parse error|not parsed fully|-->[[:space:]]*\[[0-9]+:[0-9]+\]'
    'unique index conflict|already contains'
    'duplicate record or definition|already exists'
    'memory or size limit|memory threshold|too large'
    'timeout|exceeded the timeout'
    'failed transaction|due to a (failed|cancelled) transaction|read or write conflict|can be retried'
    'schema check|but expected a|must conform to|Couldn.t coerce|no such field exists'
    'missing definition|does not exist'
    'permission denied|permission|not allowed'
    'thrown error|An error occurred:'
    'lost connection|error sending request|connection (closed|refused|reset)|broken pipe'
    'HTTP error|remote (HTTP|WS) request'
)

# Replace quoted strings, ⟨escaped⟩ identifiers, objects and arrays (but not
# [line:col] positions) with \001. A quote opens only after, and closes only
# before, a non-alphanumeric character, so apostrophes ("can't") and doubled
# quotes stay inside. Unterminated ones run to the end, so a misparse hides
# more, never less.
# shellcheck disable=SC2016  # awk program, not shell
readonly redact_awk='
function alnum(c) { return c ~ /[A-Za-z0-9]/ }
function quote(c) { return c == "\047" || c == "\"" || c == "`" }
function closer(i,    c) {
    if (substr(s, i, 3) == "⟨") return "⟩"
    c = substr(s, i, 1)
    if (quote(c)) return (i > 1 && alnum(substr(s, i - 1, 1))) ? "" : c
    if (c == "{") return "}"
    if (c == "[") return "]"
    return ""
}
function skip(i, e,    q, inner) {
    q = (e != "}" && e != "]")
    i += (e == "⟩") ? 3 : 1
    while (i <= n) {
        if (substr(s, i, length(e)) == e && !(quote(e) && alnum(substr(s, i + 1, 1)))) return i + length(e)
        if (substr(s, i, 1) == "\\") { i += 2; continue }
        if (!q && (inner = closer(i)) != "") { i = skip(i, inner); continue }
        i++
    }
    return n + 1
}
{ s = s $0 "\n" }
END {
    n = length(s); i = 1
    while (i <= n) {
        e = closer(i)
        if (e == "") { printf "%s", substr(s, i, 1); i++ }
        else if (e == "]" && match(substr(s, i, 32), /^\[[0-9]+:[0-9]+\]/)) { printf "%s", substr(s, i, RLENGTH); i += RLENGTH }
        else { printf "\001"; i = skip(i, e) }
    }
}'

# Why the disposable import failed, without quoting exported data: SurrealDB
# messages embed record ids, values and the failing statement. Prints a class
# and a redacted excerpt from the first line naming it; $1 is the CLI stderr.
import_failure_reason() {
    local state text info entry class='unclassified error' pattern='[Ee]rror' start excerpt
    # A killed server is the cause; the client only reports a lost connection.
    state=$(docker inspect --format '{{.State.OOMKilled}} {{.State.Status}} {{.State.ExitCode}}' \
        "$verify_container" 2>/dev/null) || state=''
    if [[ $state =~ ^true\  ]]; then
        echo 'restore container ran out of memory (1 GiB limit)'; return
    elif [[ $state =~ ^false\ ([a-z]+)\ (-?[0-9]+)$ && ${BASH_REMATCH[1]} != running ]]; then
        echo "restore container stopped: ${BASH_REMATCH[1]}, exit code ${BASH_REMATCH[2]}"; return
    elif [[ ! $state =~ ^false\ running\  ]]; then
        echo 'restore container is gone'; return
    fi
    # Bounded and without terminal colours; an HTTP error's JSON body is
    # replaced by its message.
    text=$(head -c 65536 -- "$1" | LC_ALL=C sed 's/\x1b\[[0-9;]*[A-Za-z]//g')
    info=$(sed -n '/^{$/,/^}$/p' <<< "$text" | jq -r '.information // empty' 2>/dev/null) || info=''
    [[ -z $info ]] || text="$(sed '/^{$/,/^}$/d' <<< "$text")"$'\n'"$info"
    for entry in "${import_error_classes[@]}"; do
        if grep -qE -- "${entry#*|}" <<< "$text"; then class=${entry%%|*} pattern=${entry#*|}; break; fi
    done
    # Thrown messages are free text from the schema or data; without a class
    # the shape is unknown. Neither gets an excerpt.
    case $class in 'thrown error'|'unclassified error') printf '%s\n' "$class"; return ;; esac
    start=$(grep -m 1 -nE -- "$pattern" <<< "$text" | cut -d: -f1) || start=''
    # Parse errors print the failing source lines ("12 | INSERT ..."); values
    # are quoted, bracketed or follow "Found" / "contains" / "but found".
    # Whatever is left with a digit or an inner colon (unquoted numbers,
    # record ids, URLs) goes as well, except [line:col] positions.
    excerpt=$(tail -n +"${start:-1}" <<< "$text" \
        | LC_ALL=C sed -E '/^[[:space:]]*[0-9]*[[:space:]]*\|/d
            s/^([0-9T:.+-]+Z?[[:space:]]+)?ERROR[[:space:]]+[A-Za-z0-9_:]+:[[:space:]]*//
            s/(Found|already contains) .* (for (field|param)|with record)/\1 \x01 \2/
            s/(but found) .*/\1 \x01/' \
        | LC_ALL=C awk "$redact_awk" | LC_ALL=C tr -cd '\1\11\12\40-\176' | tr '\n\t' '  ' | tr -s ' ' \
        | LC_ALL=C awk '{ for (i = 1; i <= NF; i++) if ($i !~ /^\[[0-9]+:[0-9]+\]$/ && ($i ~ /[0-9]/ || $i ~ /:./)) $i = "\001"; print }' \
        | cut -c 1-300 | LC_ALL=C sed 's/\x01/…/g; s/^ //; s/ $//') || excerpt=''
    printf '%s\n' "$class${excerpt:+: $excerpt}"
}

restore_test() {
    local run=$1 name attempt table before after restored
    name="jarvis-backup-verify-${run##*.}"
    # No --rm: a crashed container must stay inspectable. Set before the run,
    # so cleanup also removes one that was created but failed to start.
    verify_container=$name
    docker run -d --name "$name" --network none --user 0:0 \
        --cap-drop ALL --security-opt no-new-privileges:true --memory 1g --cpus 1 --pids-limit 256 \
        -v "$run/export.surql:/restore/export.surql:ro" "$image" start --unauthenticated memory >/dev/null \
        || fail 'cannot start disposable restore container'
    for attempt in $(seq 1 30); do
        docker exec "$verify_container" /surreal isready --endpoint http://127.0.0.1:8000 >/dev/null 2>&1 && break
        (( attempt < 30 )) || fail 'disposable restore container did not become ready'
        sleep 1
    done
    # SurrealDB 3 no longer creates the target on first use.
    printf 'DEFINE NAMESPACE IF NOT EXISTS restoretest; USE NS restoretest; DEFINE DATABASE IF NOT EXISTS restoretest;\n' \
        | docker exec -i "$verify_container" /surreal sql --hide-welcome --endpoint ws://127.0.0.1:8000 >/dev/null \
        || fail 'cannot define the disposable restore database'
    if ! docker exec "$verify_container" /surreal import --log error --endpoint http://127.0.0.1:8000 \
        --namespace restoretest --database restoretest /restore/export.surql >/dev/null 2>"$run/import.err"; then
        fail "export does not import into a disposable database ($(import_failure_reason "$run/import.err"))"
    fi
    table_counts verify_sql "$run/restored.json"
    [[ $(jq -c 'keys' "$run/restored.json") == "$(jq -c 'keys' "$run/live-before.json")" ]] \
        || fail 'restored tables differ from the live database'
    while IFS= read -r table; do
        before=$(jq -r --arg t "$table" '.[$t]' "$run/live-before.json")
        after=$(jq -r --arg t "$table" '.[$t] // 0' "$run/live-after.json")
        restored=$(jq -r --arg t "$table" '.[$t]' "$run/restored.json")
        count_matches "$before" "$after" "$restored" || fail "restored row count differs for table $table"
    done < <(jq -r 'keys[]' "$run/live-before.json")
    docker rm -f "$verify_container" >/dev/null 2>&1 || true
    verify_container=
    log "restore test passed for $(jq 'length' "$run/live-before.json") tables"
}

cleanup() {
    [[ -z ${verify_container:-} ]] || docker rm -f "$verify_container" >/dev/null 2>&1 || true
    if [[ -n ${gnupg_home:-} ]]; then
        gpgconf --homedir "$gnupg_home" --kill all >/dev/null 2>&1 || true
        gpgconf --homedir "$gnupg_home" --remove-socketdir >/dev/null 2>&1 || true
    fi
    [[ -z ${run_dir:-} ]] || rm -rf -- "$run_dir"
    [[ -z ${staging_dir:-} ]] || rm -rf -- "$staging_dir"
}

# A run killed with SIGKILL (OOM, stop timeout) skips the EXIT trap and leaves
# its plaintext run directory and restore container behind. Call only while
# holding the backup lock, so no live run owns them. Symlinks are never
# followed or removed.
remove_stale_runs() {
    local ids
    local -a containers=()
    ids=$(docker ps -aq --filter 'name=^jarvis-backup-verify-') || fail 'cannot list stale restore containers'
    if [[ -n $ids ]]; then
        mapfile -t containers <<< "$ids"
        docker rm -f "${containers[@]}" >/dev/null || fail 'cannot remove stale restore containers'
    fi
    remove_stale_run_dirs
}

remove_stale_run_dirs() {
    find "$lock_dir" -mindepth 1 -maxdepth 1 -type d -name 'jarvis-backup.????????' -exec rm -rf -- {} +
}

# Check and read the owner configuration; sets $destination and $recipients.
load_config() {
    local parent
    [[ -e $config_dir/backup.conf || -L $config_dir/backup.conf ]] \
        || fail "not configured: $config_dir/backup.conf is missing (see docs/BACKUP_AND_RESTORE.md)"
    safe_dir "$config_dir"
    private_root_file "$config_dir/backup.conf" 'backup.conf'
    [[ -f $config_dir/recipients.asc && ! -L $config_dir/recipients.asc && \
       $(stat -c '%u:%g' "$config_dir/recipients.asc") == 0:0 && \
       $(( 8#$(stat -c '%a' "$config_dir/recipients.asc") & 0022 )) == 0 ]] || fail 'unsafe recipients.asc'
    read_config "$config_dir/backup.conf"
    [[ $(realpath -e -- "$destination" 2>/dev/null) == "$destination" ]] || fail 'destination must exist and be canonical'
    safe_dir "$destination"
    [[ $(stat -c '%a' "$destination") == 700 ]] || fail 'destination must be mode 0700'
    if [[ -z $fixture_root ]]; then
        parent=$destination
        while [[ $parent != / ]]; do parent=$(dirname -- "$parent"); safe_dir "$parent"; done
    fi
}

latest_archive() {
    local name
    name=$(find "$destination" -mindepth 1 -maxdepth 1 -type f -regextype posix-extended \
        -regex ".*/$archive_pattern" -printf '%f\n' | LC_ALL=C sort | tail -n 1)
    [[ -n $name ]] || fail "no archive in $destination yet"
    printf '%s\n' "$destination/$name"
}

create() {
    local tool day
    [[ $EUID == 0 ]] || fail 'root required'
    day=$(date -u +%F)
    for tool in docker gpg gpgconf zstd jq tar sha256sum flock find stat df; do
        command -v "$tool" >/dev/null 2>&1 || fail "$tool is required"
    done
    load_config
    private_root_file "$env_file" 'surrealdb.env'
    private_root_file "$marker" 'the Core provisioning marker'
    namespace=$(single_value "$marker" namespace '[A-Za-z][A-Za-z0-9_]{0,63}') \
        || fail 'provisioning marker needs exactly one valid namespace'
    database=$(single_value "$marker" database '[A-Za-z][A-Za-z0-9_]{0,63}') \
        || fail 'provisioning marker needs exactly one valid database'
    # Read exactly one non-secret key; the env file is never sourced.
    image=$(single_value "$env_file" SURREALDB_IMAGE 'surrealdb/surrealdb@sha256:[0-9a-f]{64}') \
        || fail 'SURREALDB_IMAGE must be exactly one digest-pinned official image'

    take_backup_lock
    remove_stale_runs
    exec 9> "$lock_dir/jarvis-updater.lock"
    flock -w 600 9 || { log 'a Core update is running'; exit 75; }
    # Writers of the protected configuration: keep the config tar consistent.
    exec 7> "$lock_dir/jarvis-admin-config.lock"
    flock -w 60 7 || { log 'a configuration change is running'; exit 75; }
    exec 6> "$lock_dir/jarvis-private-agent-update.lock"
    flock -w 60 6 || { log 'a private agent update is running'; exit 75; }

    check_space "$destination" "$lock_dir"

    trap cleanup EXIT
    run_dir=$(mktemp -d "$lock_dir/jarvis-backup.XXXXXXXX")
    staging_dir=$(mktemp -d "$destination/.jarvis-backup.XXXXXXXX")
    gnupg_home="$run_dir/gnupg"
    prepare_keyring "$gnupg_home" "$config_dir/recipients.asc"

    table_counts live_sql "$run_dir/live-before.json"
    # Bounded: /run is a shared tmpfs and the restore test has 1 GiB. The CLI
    # writes info-level logs to stdout, which would corrupt the export stream.
    ( ulimit -f "$max_export_kib"
      compose_exec /surreal export --log error --endpoint http://127.0.0.1:8000 --auth-level root \
          --namespace "$namespace" --database "$database" > "$run_dir/export.surql" ) \
        || fail 'SurrealDB export failed or exceeded 1 GiB'
    [[ -s $run_dir/export.surql ]] || fail 'SurrealDB export is empty'
    # Terminal escapes mean log output leaked into the stream.
    if grep -q $'\x1b' "$run_dir/export.surql"; then fail 'SurrealDB export contains log output'; fi
    table_counts live_sql "$run_dir/live-after.json"
    normalize_export "$run_dir"
    restore_test "$run_dir"
    build_members "$staging_dir" "$run_dir" "$etc_parent"
    local archive
    archive=$(publish "$staging_dir" "$destination" "$day")
    verify "$archive"
    prune "$destination" "${archive##*/}"
}

main() {
    config_dir=/etc/jarvis-backup
    etc_parent=/
    lock_dir=/run
    env_file=/etc/jarvis/surrealdb.env
    marker=/etc/jarvis/surrealdb-core-provisioned
    compose_file=/opt/jarvis/surrealdb/docker-compose.yml
    fixture_root=
    if [[ -n ${JARVIS_BACKUP_FIXTURE_ROOT:-} ]]; then
        [[ ${GITHUB_ACTIONS:-} == true && ${JARVIS_BACKUP_TEST_MODE:-} == true && $JARVIS_BACKUP_FIXTURE_ROOT == /tmp/* ]] || fail 'test-only override refused'
        fixture_root=$JARVIS_BACKUP_FIXTURE_ROOT
        [[ $(realpath -e -- "$fixture_root") == "$fixture_root" ]] || fail 'test root must be canonical'
        config_dir="$fixture_root/etc/jarvis-backup"
        etc_parent=$fixture_root
        lock_dir="$fixture_root/run"
        env_file="$fixture_root/etc/jarvis/surrealdb.env"
        marker="$fixture_root/etc/jarvis/surrealdb-core-provisioned"
        compose_file="$fixture_root/docker-compose.yml"
    fi
    local usage='usage: jarvis-backup create | verify [--decrypt] [ARCHIVE] | restore ARCHIVE DIR | init-local'
    local decrypt=false archive
    case ${1:-} in
        create) [[ $# == 1 ]] || fail "$usage"; create ;;
        verify)
            shift
            if [[ ${1:-} == --decrypt ]]; then decrypt=true; shift; fi
            (( $# <= 1 )) || fail "$usage"
            if (( $# == 0 )) || $decrypt; then [[ $EUID == 0 ]] || fail 'root required'; fi
            if (( $# == 0 )); then load_config; archive=$(latest_archive); else archive=$1; fi
            if $decrypt; then verify_decrypt "$archive"; else verify "$archive"; fi
            ;;
        restore)
            [[ $# == 3 ]] || fail "$usage"
            [[ $EUID == 0 ]] || fail 'root required'
            restore_to "$2" "$3"
            ;;
        init-local)
            [[ $# == 1 ]] || fail "$usage"
            [[ $EUID == 0 ]] || fail 'root required'
            init_local /var/backups/jarvis-dr
            ;;
        *) fail "$usage" ;;
    esac
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    main "$@"
fi
