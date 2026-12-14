#!/usr/bin/env bash
# Rootless checks for jarvis-backup: config parsing, encryption to pinned
# public keys, archive verification, rotation and secret hygiene. Uses real
# gpg with throwaway keys; no database, Docker or root is involved.
set -euo pipefail
shopt -s inherit_errexit
# shellcheck disable=SC2034  # globals below are consumed by the sourced script
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
fixture=$(mktemp -d)
# Not named cleanup: the sourced script defines its own.
# shellcheck disable=SC2317  # invoked through the EXIT trap
cleanup_fixture() {
    for home in "$fixture"/keys-* "$fixture"/pin-* "$fixture/run/gnupg" "$fixture/local/pub"; do
        gpgconf --homedir "$home" --kill all >/dev/null 2>&1 || true
        gpgconf --homedir "$home" --remove-socketdir >/dev/null 2>&1 || true
    done
    rm -rf -- "$fixture"
}
trap cleanup_fixture EXIT
# shellcheck source=deploy/systemd/jarvis-backup.sh
source "$repo/deploy/systemd/jarvis-backup.sh"
expect_fail() {
    if ( "$@" ) >/dev/null 2>&1; then echo "expected failure: $*" >&2; exit 1; fi
}

# --- Config parser ----------------------------------------------------------
fpr_a=$(printf 'A%.0s' {1..40})
fpr_b=$(printf 'B%.0s' {1..40})
config() { printf '%s\n' "$@" > "$fixture/backup.conf"; }
config '# comment' '' "destination=/var/backups/jarvis-dr" "recipients=$fpr_a,$fpr_b"
read_config "$fixture/backup.conf"
[[ $destination == /var/backups/jarvis-dr && ${recipients[*]} == "$fpr_a $fpr_b" ]]
# shellcheck disable=SC2016  # literal command-substitution text is the input
for bad in 'destination=/x;rm -rf /' 'destination=relative' 'destination=/var/../etc' \
    'recipients=abc' "recipients=$fpr_a;$fpr_b" 'rivetlink_hook=/x' 'destination =/x' '$(id)=/x'; do
    config "$bad" "destination=/var/backups/x" "recipients=$fpr_a"
    expect_fail read_config "$fixture/backup.conf"
done
config "destination=/var/backups/x"
expect_fail read_config "$fixture/backup.conf"
for inside in /etc/jarvis/backups /run/backups /var/lib/jarvis/backups; do
    config "destination=$inside" "recipients=$fpr_a"
    expect_fail read_config "$fixture/backup.conf"
done
config "destination=/var/backups/x" "destination=/var/backups/y" "recipients=$fpr_a"
expect_fail read_config "$fixture/backup.conf"
config "destination=/var/backups/x" "recipients=$fpr_a" "recipients=$fpr_b"
expect_fail read_config "$fixture/backup.conf"

# --- Single-key reads from root-owned files -------------------------------------
printf 'namespace=jarvis\ndatabase=core\n' > "$fixture/marker"
[[ $(single_value "$fixture/marker" namespace '[A-Za-z][A-Za-z0-9_]{0,63}') == jarvis ]]
printf 'namespace=jarvis\nnamespace=other\n' > "$fixture/marker"
expect_fail single_value "$fixture/marker" namespace '[A-Za-z][A-Za-z0-9_]{0,63}'
printf 'namespace=bad;name\n' > "$fixture/marker"
expect_fail single_value "$fixture/marker" namespace '[A-Za-z][A-Za-z0-9_]{0,63}'
printf 'other=1\n' > "$fixture/marker"
expect_fail single_value "$fixture/marker" namespace '[A-Za-z][A-Za-z0-9_]{0,63}'

# --- Throwaway owner keys -----------------------------------------------------
# Extra arguments go to gpg, for example a preference list.
new_key() {
    local home="$fixture/keys-$1"
    install -d -m 0700 "$home"
    gpg --batch --quiet --homedir "$home" --passphrase '' "${@:2}" \
        --quick-gen-key "Backup $1 <$1@example.invalid>" default default never 2>/dev/null
    gpg --batch --homedir "$home" --armor --export > "$fixture/$1.asc"
    gpg --batch --homedir "$home" --with-colons --list-keys 2>/dev/null | awk -F: '$1 == "fpr" { print $10; exit }'
}
owner=$(new_key owner)
other=$(new_key other)
recipients=("$owner")

# Fingerprint pinning: wrong, extra or private keys are refused.
mkdir -p "$fixture/run"
recipients=("$other")
expect_fail prepare_keyring "$fixture/pin-wrong" "$fixture/owner.asc"
cat "$fixture/owner.asc" "$fixture/other.asc" > "$fixture/both.asc"
recipients=("$owner")
expect_fail prepare_keyring "$fixture/pin-extra" "$fixture/both.asc"
gpg --batch --homedir "$fixture/keys-owner" --armor --export-secret-keys --pinentry-mode loopback \
    --passphrase '' > "$fixture/secret.asc" 2>/dev/null
expect_fail prepare_keyring "$fixture/pin-secret" "$fixture/secret.asc"
gnupg_home="$fixture/run/gnupg"
prepare_keyring "$gnupg_home" "$fixture/owner.asc"

# --- Build, publish and verify an archive ------------------------------------
canary='CANARY-not-for-output-7d1c'
mkdir -p "$fixture/root/etc/jarvis/secrets" "$fixture/dest"
chmod 0700 "$fixture/dest"
printf 'PROVIDER_KEY=%s\n' "$canary" > "$fixture/root/etc/jarvis/secrets/provider.env"
printf 'DEFINE TABLE marker; CREATE marker:one; -- %s\n' "$canary" > "$fixture/run/export.surql"
printf '{"marker":1}\n' > "$fixture/run/live-before.json"
printf '{"marker":1}\n' > "$fixture/run/live-after.json"
printf '{"marker":1}\n' > "$fixture/run/restored.json"
namespace=jarvis database=core image="surrealdb/surrealdb@sha256:$(printf '0%.0s' {1..64})"
mkdir "$fixture/stage"
output=$( { build_members "$fixture/stage" "$fixture/run" "$fixture/root"
            publish "$fixture/stage" "$fixture/dest" 2026-10-03; } 2>&1 )
archive="$fixture/dest/jarvis-backup-2026-10-03.tar"
[[ $output == "$archive" ]]
[[ $(stat -c '%a' "$archive") == 600 && $(stat -c '%a' "$archive.sha256") == 600 ]]
verify "$archive" 2>/dev/null
if grep -aqF "$canary" "$archive"; then echo 'plaintext secret inside the archive' >&2; exit 1; fi

# Only the owner key decrypts, and the payload round-trips.
mkdir "$fixture/open"
tar -C "$fixture/open" -xf "$archive"
gpg --batch --quiet --homedir "$fixture/keys-owner" -d "$fixture/open/surrealdb.surql.zst.gpg" 2>/dev/null \
    | zstd -dq | cmp - "$fixture/run/export.surql"
restored_secret=$(gpg --batch --quiet --homedir "$fixture/keys-owner" -d "$fixture/open/etc-jarvis.tar.zst.gpg" 2>/dev/null \
    | zstd -dq | tar -xOf - etc/jarvis/secrets/provider.env)
[[ $restored_secret == "PROVIDER_KEY=$canary" ]]
manifest=$(gpg --batch --quiet --homedir "$fixture/keys-owner" -d "$fixture/open/manifest.json.gpg" 2>/dev/null)
jq -e --arg sha "$(sha256sum < "$fixture/run/export.surql" | cut -d' ' -f1)" \
    '.format_version == 1 and .export_sha256 == $sha and .tables == [{table: "marker", live_before: 1, live_after: 1, restored: 1}]' \
    <<< "$manifest" >/dev/null
expect_fail gpg --batch --homedir "$fixture/keys-other" -d "$fixture/open/manifest.json.gpg"

# --- Pinned cipher ------------------------------------------------------------------
# Decrypting file $2 with keyring $1 reports AES-256 (algorithm 9) with
# integrity protection (MDC, or an AEAD mode), and the packets hold no
# compressed layer.
pinned_packets() {
    local listing
    listing=$(gpg --batch --homedir "$1" --status-fd 1 --list-packets -- "$2" 2>/dev/null)
    grep -Eq '^\[GNUPG:\] DECRYPTION_INFO (2 9( |$)|0 9 [1-9])' <<< "$listing" && [[ $listing != *':compressed packet:'* ]]
}
[[ $(declare -f encrypt_to) == *'--cipher-algo AES256 --compress-algo none'* ]]
for name in "${members[@]}"; do pinned_packets "$fixture/keys-owner" "$fixture/open/$name"; done
# A key that prefers AES-128 with ZLIB gets those without the pin (the
# control) and AES-256 without compression through encrypt_to.
weak=$(new_key weak --default-preference-list 'AES128 SHA256 ZLIB')
printf 'payload\n' | gpg --batch --quiet --homedir "$fixture/keys-weak" --trust-model always \
    --encrypt --recipient "$weak" --output "$fixture/weak-default.gpg"
gpg --batch --homedir "$fixture/keys-weak" --status-fd 1 --list-packets -- "$fixture/weak-default.gpg" 2>/dev/null \
    | awk '/^\[GNUPG:\] DECRYPTION_INFO [0-9]+ 7( |$)/ { aes128 = 1 } /^:compressed packet:/ { zip = 1 } END { exit !(aes128 && zip) }'
recipients=("$weak") gnupg_home="$fixture/pin-weak"
prepare_keyring "$gnupg_home" "$fixture/weak.asc"
printf 'payload\n' | encrypt_to 2>/dev/null > "$fixture/weak-pinned.gpg"
recipients=("$owner") gnupg_home="$fixture/run/gnupg"
pinned_packets "$fixture/keys-weak" "$fixture/weak-pinned.gpg"
[[ $(gpg --batch --quiet --homedir "$fixture/keys-weak" -d "$fixture/weak-pinned.gpg" 2>/dev/null) == payload ]]

# Truncated, byte-flipped and reshaped archives are rejected.
cp -a "$archive" "$fixture/good.tar"
cp -a "$archive.sha256" "$fixture/good.tar.sha256"
truncate -s -100 "$archive"
expect_fail verify "$archive"
cp -a "$fixture/good.tar" "$archive"
# Always change the byte: it can already hold any value, so a fixed one flakes.
byte=$(od -An -tu1 -j700 -N1 "$archive")
printf '%b' "\\0$(printf '%03o' $(( (byte + 1) % 256 )))" | dd of="$archive" bs=1 seek=700 conv=notrunc status=none
expect_fail verify "$archive"
reshape() {
    cp -a "$fixture/good.tar" "$archive"
    "$@"
    (cd "$fixture/dest" && sha256sum -- "${archive##*/}") > "$archive.sha256"
    expect_fail verify "$archive"
}
printf 'x' > "$fixture/open/extra"
reshape tar -C "$fixture/open" -rf "$archive" extra
reshape tar -C "$fixture/open" --transform 's|^extra|../escape|' -rf "$archive" extra
reshape tar -C "$fixture/open" --delete -f "$archive" manifest.json.gpg
cp -a "$fixture/good.tar" "$archive"
{ cat "$fixture/good.tar.sha256"; printf '%s  %s\n' "$(printf '0%.0s' {1..64})" other.tar; } > "$archive.sha256"
expect_fail verify "$archive"
cp -a "$fixture/good.tar.sha256" "$archive.sha256"
verify "$archive" 2>/dev/null
ln -s "$archive" "$fixture/dest/link.tar"
expect_fail verify "$fixture/dest/link.tar"
rm "$fixture/dest/link.tar"

# --- Restore-count comparison ---------------------------------------------------
count_matches 5 5 5
count_matches 5 7 6
count_matches 7 5 5
expect_fail count_matches 5 5 4
expect_fail count_matches 5 7 8

# --- Rotation -------------------------------------------------------------------
for offset in $(seq 1 63); do
    day=$(date -u -d "2026-10-03 -$offset days" +%F)
    printf 'archive' > "$fixture/dest/jarvis-backup-$day.tar"
    printf 'sum' > "$fixture/dest/jarvis-backup-$day.tar.sha256"
done
printf 'keep' > "$fixture/dest/notes.txt"
printf 'invalid date' > "$fixture/dest/jarvis-backup-2026-13-45.tar"
printf 'target' > "$fixture/outside"
ln -s "$fixture/outside" "$fixture/dest/jarvis-backup-2026-01-01.tar"
mkdir "$fixture/dest/.jarvis-backup.stale"
expect_fail prune "$fixture/dest" ''
expect_fail prune "$fixture/dest" notes.txt
prune "$fixture/dest" jarvis-backup-2026-10-03.tar
kept() { find "$fixture/dest" -maxdepth 1 -name 'jarvis-backup-*.tar' -type f -printf '%f\n' | sed 's/^jarvis-backup-//; s/\.tar$//' | sort | tr '\n' ' '; }
# The newest 7 archives in total, the current one included. An unparsable
# date is never touched.
[[ $(kept) == '2026-09-27 2026-09-28 2026-09-29 2026-09-30 2026-10-01 2026-10-02 2026-10-03 2026-13-45 ' ]]
[[ ! -e $fixture/dest/jarvis-backup-2026-09-26.tar.sha256 && -e $fixture/dest/jarvis-backup-2026-09-27.tar.sha256 ]]
[[ -e $fixture/dest/jarvis-backup-2026-10-03.tar.sha256 ]]
verify "$archive" 2>/dev/null
[[ -e $fixture/dest/notes.txt ]]
[[ -L $fixture/dest/jarvis-backup-2026-01-01.tar && $(cat "$fixture/outside") == target ]]
[[ ! -e $fixture/dest/.jarvis-backup.stale ]]
# Ten archives leave seven, the current one included.
mkdir -m 0700 "$fixture/ten"
for offset in $(seq 0 9); do
    printf 'a' > "$fixture/ten/jarvis-backup-$(date -u -d "2026-10-07 -$offset days" +%F).tar"
done
prune "$fixture/ten" jarvis-backup-2026-10-07.tar
[[ $(find "$fixture/ten" -type f -printf '%f\n' | sed 's/^jarvis-backup-//; s/\.tar$//' | sort | tr '\n' ' ') \
    == '2026-10-01 2026-10-02 2026-10-03 2026-10-04 2026-10-05 2026-10-06 2026-10-07 ' ]]
# A future-dated archive (clock skew, manual copy) stops pruning altogether,
# so a wrong clock can neither evict the current archive nor the history.
printf 'old' > "$fixture/dest/jarvis-backup-2026-09-01.tar"
printf 'future' > "$fixture/dest/jarvis-backup-2099-01-01.tar"
prune "$fixture/dest" jarvis-backup-2026-10-03.tar 2>/dev/null
[[ $(kept) == '2026-09-01 2026-09-27 2026-09-28 2026-09-29 2026-09-30 2026-10-01 2026-10-02 2026-10-03 2026-13-45 2099-01-01 ' ]]
rm "$fixture/dest/jarvis-backup-2099-01-01.tar" "$fixture/dest/jarvis-backup-2026-13-45.tar" \
    "$fixture/dest/jarvis-backup-2026-09-01.tar"

# --- Space guard ------------------------------------------------------------------
gib=$((1024 * 1024 * 1024))
# shellcheck disable=SC2317  # invoked through check_space
df() { printf 'Avail\n%s\n' "$fake_avail"; }
fake_avail=$((2 * gib)); check_space "$fixture/dest" "$fixture/run"
fake_avail=$((gib - 1)); expect_fail check_space "$fixture/dest" "$fixture/run"
mkdir "$fixture/big"
truncate -s "$gib" "$fixture/big/jarvis-backup-2026-10-01.tar"
fake_avail=$((3 * gib - 1)); expect_fail check_space "$fixture/big" "$fixture/run"
fake_avail=$((3 * gib)); check_space "$fixture/big" "$fixture/run"
unset -f df

# --- Leftovers of a SIGKILLed run ---------------------------------------------------
# Only exact run directories go; the lock file, symlinks (and their targets)
# and other names stay. Restore containers are removed by the anchored filter.
lock_dir="$fixture/stale"
mkdir -p "$lock_dir/jarvis-backup.AbCd1234" "$lock_dir/jarvis-backup-other" "$fixture/linked-run"
printf 'plaintext' > "$lock_dir/jarvis-backup.AbCd1234/export.surql"
printf 'keep' > "$fixture/linked-run/export.surql"
ln -s "$fixture/linked-run" "$lock_dir/jarvis-backup.Zz99Zz99"
: > "$lock_dir/jarvis-backup.lock"
docker() {
    printf '%s\n' "$*" >> "$fixture/docker.log"
    [[ $1 != ps ]] || printf 'abc123\ndef456\n'
}
remove_stale_runs
[[ ! -e $lock_dir/jarvis-backup.AbCd1234 && -d $lock_dir/jarvis-backup-other && -f $lock_dir/jarvis-backup.lock ]]
[[ -L $lock_dir/jarvis-backup.Zz99Zz99 && $(cat "$fixture/linked-run/export.surql") == keep ]]
[[ $(cat "$fixture/docker.log") == $'ps -aq --filter name=^jarvis-backup-verify-\nrm -f abc123 def456' ]]
# shellcheck disable=SC2317,SC2329  # invoked through remove_stale_runs
docker() { [[ $1 != ps ]] || return 1; }
expect_fail remove_stale_runs
unset -f docker

# --- Import failure reasons ----------------------------------------------------------
# SurrealDB 2.x CLI error shapes get a class and a redacted excerpt; exported
# data (values, record ids, the failing statement) never reaches the message.
verify_container=jarvis-backup-verify-test
container_state='false running 0'
# shellcheck disable=SC2317  # invoked through import_failure_reason
docker() { [[ $1 == inspect && -n $container_state ]] && printf '%s\n' "$container_state"; }
import_reason() { printf '%s' "$1" > "$fixture/import.err"; import_failure_reason "$fixture/import.err"; }
reason=$(import_reason $'\e[2m2026-11-14T03:00:01.123456Z\e[0m \e[31mERROR\e[0m surreal::cli: There was a problem with the database: Database index `account_passwords_owner` already contains [\'secret-owner\'], with record `account_passwords:⟨secret-id⟩`\n')
[[ $reason == 'unique index conflict: There was a problem with the database: Database index … already contains … with record …' ]]
reason=$(import_reason $'2026-11-14T03:00:01Z ERROR surreal::cli: There was a problem with the database: There was an error processing a remote HTTP request: \n{\n  "code": 400,\n  "information": "There was a problem with the database: Parse error: Unexpected token `,`, expected an identifier\\n --> [3:41]\\n  |\\n3 | CREATE device:secret SET name = \'secret\',,;\\n  |  ^\\n"\n}\n')
[[ $reason == 'parse error: There was a problem with the database: Parse error: Unexpected token …, expected an identifier --> [3:41]' ]]
reason=$(import_reason $'ERROR surreal::cli: There was a problem with the database: Found 4242 for field `amount`, with record `trade:secret`, but expected a string\n')
[[ $reason == 'schema check: There was a problem with the database: Found … with record …, but expected a string' ]]
reason=$(import_reason $'ERROR surreal::cli: There was a problem with the database: There was an error processing a remote HTTP request: error sending request for url (http://127.0.0.1:8000/import)\n')
[[ $reason == 'lost connection: '*'error sending request'* ]]
# Unterminated quotes and brackets (a cut JSON body) hide the rest.
reason=$(import_reason $'Parse error: odd {"information": "secret [1, {\'x]\': 2}] secret\n')
[[ $reason == 'parse error: Parse error: odd …' ]]
# Adversarial shapes: doubled quotes, apostrophes, unquoted record ids and
# numbers, a backtick inside a ⟨⟩ id, THROW text, unknown messages.
# shellcheck disable=SC2016  # literal backticks are the input
probes=(
    $'There was a problem with the database: Database index `i` already contains \'\'SECRETSTR\'\' and more, with record `x`\n'
    $'There was a problem with the database: The field can\'t be analyzed: \'SECRET2\' does not exist\n'
    $'There was a problem with the database: Database record users:secretid already exists; Found 98765 for the Record ID\n'
    $'There was a problem with the database: An error occurred: hunter2\n'
    $'There was a problem with the database: Database record `users:⟨SECRET3`x⟩` already exists\n'
    $'Something new: hunter2 SECRET3\n'
)
reasons=''
for probe in "${probes[@]}"; do reasons+=$(import_reason "$probe")$'\n'; done
for leaked in SECRETSTR SECRET2 secretid 98765 hunter2 SECRET3; do
    if [[ $reasons == *"$leaked"* ]]; then printf 'import reason leaked %s:\n%s' "$leaked" "$reasons" >&2; exit 1; fi
done
[[ $reasons == 'unique index conflict: '*$'\nmissing definition: '*$'\nduplicate record or definition: '*$'\nthrown error\nduplicate record or definition: '*$'\nunclassified error\n' ]]
reason=$(import_reason "Parse error: $(printf 'word %.0s' {1..200})")
(( ${#reason} <= 320 ))
container_state='true exited 137'
[[ $(import_reason x) == 'restore container ran out of memory (1 GiB limit)' ]]
container_state='false exited 139'
[[ $(import_reason x) == 'restore container stopped: exited, exit code 139' ]]
container_state=''
[[ $(import_reason x) == 'restore container is gone' ]]
unset -f docker

# --- Export normalization ------------------------------------------------------------
# Only the wildcard field definitions the live schema reports, in a table's
# structure section, gain OVERWRITE; the same text inside data is untouched.
norm="$fixture/norm"
mkdir "$norm"
printf '{"roadmaps": 1, "notes": 1}\n' > "$norm/live-before.json"
# shellcheck disable=SC2016  # literal SurrealQL, $value must not expand
sub_def='DEFINE FIELD phases[*] ON roadmaps TYPE string ASSERT string::len($value) >= 1'
# shellcheck disable=SC2317,SC2016  # invoked through normalize_export; literal backticks
live_sql() {
    case $1 in
        *'`roadmaps`'*) jq -n --arg d "$sub_def" '[{fields: {phases: "DEFINE FIELD phases ON roadmaps TYPE array<string, 20>", "phases[*]": $d}}]' ;;
        *) printf '[{"fields": {}}]\n' ;;
    esac
}
write_export() {
    printf '%s\n' 'OPTION IMPORT;' '' '-- TABLE: roadmaps' '' 'DEFINE TABLE roadmaps TYPE NORMAL SCHEMAFULL;' '' \
        'DEFINE FIELD phases ON roadmaps TYPE array<string, 20>;' "$@" '' '-- TABLE DATA: roadmaps' '' \
        'BEGIN;' "INSERT [ { id: roadmaps:a, phases: ['x'] } ];" "$sub_def;" 'COMMIT;' > "$norm/export.surql"
}
write_export "$sub_def;"
normalize_export "$norm" 2>/dev/null
[[ $normalized_fields == 1 ]]
[[ $(grep -c "^DEFINE FIELD OVERWRITE phases\[\*\] ON roadmaps " "$norm/export.surql") == 1 ]]
[[ $(grep -cxF "$sub_def;" "$norm/export.surql") == 1 ]]
[[ $(sed -n '/^-- TABLE DATA: /,$p' "$norm/export.surql" | grep -c OVERWRITE || true) == 0 ]]
# Missing or duplicated definitions fail closed and leave the export alone.
for copies in 0 2; do
    lines=()
    for (( n = 0; n < copies; n++ )); do lines+=("$sub_def;"); done
    write_export "${lines[@]}"
    before_norm=$(sha256sum < "$norm/export.surql")
    expect_fail normalize_export "$norm"
    [[ $(sha256sum < "$norm/export.surql") == "$before_norm" ]]
done
# SurrealDB 4 exports the definition with OVERWRITE already: kept as it is.
write_export "${sub_def/#DEFINE FIELD /DEFINE FIELD OVERWRITE };"
before_norm=$(sha256sum < "$norm/export.surql")
normalize_export "$norm" 2>/dev/null
[[ $normalized_fields == 0 && $(sha256sum < "$norm/export.surql") == "$before_norm" ]]
# Both forms at once is a duplicate.
write_export "$sub_def;" "${sub_def/#DEFINE FIELD /DEFINE FIELD OVERWRITE };"
before_norm=$(sha256sum < "$norm/export.surql")
expect_fail normalize_export "$norm"
[[ $(sha256sum < "$norm/export.surql") == "$before_norm" ]]
# An export without a final newline would change size: fail closed.
write_export "$sub_def;"
printf '%s' "$(cat "$norm/export.surql")" > "$norm/export.trimmed"
mv "$norm/export.trimmed" "$norm/export.surql"
before_norm=$(sha256sum < "$norm/export.surql")
expect_fail normalize_export "$norm"
[[ $(sha256sum < "$norm/export.surql") == "$before_norm" ]]
unset -f live_sql

# --- Local-only setup, decrypting verify and restore round trip -------------------
# Rootless: production directories are root-owned, fixture ones are not.
# shellcheck disable=SC2317  # invoked through init_local and restore_to
safe_dir() { [[ -d $1 && ! -L $1 ]] || fail 'required directory is missing or symlinked'; }
# Independent of the free space of the test host's /tmp.
df() { printf 'Avail\n%s\n' "$fake_avail"; }
fake_avail=$((3 * gib))
local_root="$fixture/local"
config_dir="$local_root/etc-jarvis-backup" lock_dir="$local_root/run"
mkdir -p "$lock_dir"
# Stale run directories of a killed decrypt (plaintext, private key) go first.
mkdir "$lock_dir/jarvis-backup.Kil1ed00"
( init_local "$local_root/dest" ) > "$local_root/key.asc" 2> "$local_root/init.log"
grep -q 'BEGIN PGP PRIVATE KEY BLOCK' "$local_root/key.asc"
[[ $(stat -c '%a' "$config_dir/backup.conf") == 600 && $(stat -c '%a' "$config_dir/recipients.asc") == 600 ]]
[[ $(stat -c '%a' "$local_root/dest") == 700 ]]
expect_fail init_local "$local_root/dest"
read_config "$config_dir/backup.conf"
[[ $destination == "$local_root/dest" && ${#recipients[@]} == 1 ]]
# The host keeps only the public key: prepare_keyring refuses private keys.
gnupg_home="$local_root/pub"
prepare_keyring "$gnupg_home" "$config_dir/recipients.asc"
[[ -z $(find "$lock_dir" -mindepth 1 -maxdepth 1 -name 'jarvis-backup.*' -type d) ]]

mkdir "$local_root/stage"
local_archive=$( { build_members "$local_root/stage" "$fixture/run" "$fixture/root"
                   publish "$local_root/stage" "$local_root/dest" 2026-10-04; } 2>/dev/null )
( verify_decrypt "$local_archive" ) < "$local_root/key.asc" 2>/dev/null
( restore_to "$local_archive" "$local_root/restored" ) < "$local_root/key.asc" 2>/dev/null
[[ $(stat -c '%a' "$local_root/restored") == 700 ]]
cmp "$local_root/restored/export.surql" "$fixture/run/export.surql"
[[ $(tar -xOf "$local_root/restored/etc-jarvis.tar" etc/jarvis/secrets/provider.env) == "PROVIDER_KEY=$canary" ]]
jq -e '.format_version == 1' "$local_root/restored/manifest.json" >/dev/null
[[ -z $(find "$lock_dir" -mindepth 1 -maxdepth 1 -name 'jarvis-backup.*' -type d) ]]
# The archive is swapped right after verification: extraction reads the
# verified private copy, so decryption still succeeds.
cp -a "$local_archive" "$local_root/good.tar"
(
    eval "real_$(declare -f verify)"
    # shellcheck disable=SC2317  # invoked through verify_decrypt
    verify() { real_verify "$@"; printf 'swapped' > "$local_archive"; }
    verify_decrypt "$local_archive"
) < "$local_root/key.asc" 2>/dev/null
cp -a "$local_root/good.tar" "$local_archive"
# Refused: an existing or relative target, a wrong key, no key.
expect_fail restore_to "$local_archive" "$local_root/restored" < "$local_root/key.asc"
expect_fail restore_to "$local_archive" restored-here < "$local_root/key.asc"
if [[ $(stat -c %d /dev) != "$(stat -c %d "$lock_dir")" ]]; then
    expect_fail restore_to "$local_archive" /dev/jarvis-restore-test < "$local_root/key.asc"
fi
fake_avail=$((2 * gib)); expect_fail verify_decrypt "$local_archive" < "$local_root/key.asc"
fake_avail=$((3 * gib))
gpg --batch --homedir "$fixture/keys-other" --armor --export-secret-keys --pinentry-mode loopback \
    --passphrase '' > "$local_root/other-secret.asc" 2>/dev/null
expect_fail verify_decrypt "$local_archive" < "$local_root/other-secret.asc"
message=$( (verify_decrypt "$local_archive") < "$config_dir/recipients.asc" 2>&1 ) && exit 1
[[ $message == *'no private key'* ]]
# Swapped members with valid ciphertext pass the key-free check but not the
# manifest: a different configuration tar, then a different export under a
# manifest whose member hashes were updated to match.
mkdir -p "$local_root/open" "$local_root/swap/etc/jarvis"
tar -C "$local_root/open" -xf "$local_archive"
# Rebuild the archive from open/ and expect decrypting verification to fail with $1.
repack() {
    tar -C "$local_root/open" --owner=0 --group=0 --numeric-owner -cf "$local_archive" "${members[@]}"
    (cd "$local_root/dest" && sha256sum -- "${local_archive##*/}") > "$local_archive.sha256"
    verify "$local_archive" 2>/dev/null
    message=$( (verify_decrypt "$local_archive") < "$local_root/key.asc" 2>&1 ) && exit 1
    [[ $message == *"$1"* ]]
}
cp -a "$local_root/open" "$local_root/open.good"
tar -C "$local_root/swap" -cf - etc/jarvis | zstd -q -c | encrypt_to > "$local_root/open/etc-jarvis.tar.zst.gpg"
repack 'member etc-jarvis.tar.zst.gpg does not match the manifest'
rm -r "$local_root/open"
cp -a "$local_root/open.good" "$local_root/open"
printf 'DEFINE TABLE other;\n' | zstd -q -c | encrypt_to > "$local_root/open/surrealdb.surql.zst.gpg"
jq -c --arg h "$(sha256sum < "$local_root/open/surrealdb.surql.zst.gpg" | cut -d' ' -f1)" \
    '.members["surrealdb.surql.zst.gpg"].sha256 = $h' "$local_root/restored/manifest.json" \
    | encrypt_to > "$local_root/open/manifest.json.gpg"
repack 'export does not match the manifest'
# Encryption as releases before the cipher pin did it: gpg compression and the
# cipher from the key preferences.
legacy_encrypt() {
    gpg --batch --quiet --homedir "$gnupg_home" --trust-model always --encrypt --recipient "${recipients[0]}" --output -
}
# A small manifest that decompresses past the cap (a decompression bomb) is
# refused before it lands.
rm -r "$local_root/open"
cp -a "$local_root/open.good" "$local_root/open"
head -c $((2 * 1024 * 1024)) /dev/zero | legacy_encrypt > "$local_root/open/manifest.json.gpg"
(( $(stat -c %s "$local_root/open/manifest.json.gpg") < 64 * 1024 ))
repack 'cannot decrypt the manifest'
# Archives from those releases still verify and restore.
rm -r "$local_root/open"
cp -a "$local_root/open.good" "$local_root/open"
zstd -q -c < "$local_root/restored/export.surql" | legacy_encrypt > "$local_root/open/surrealdb.surql.zst.gpg"
zstd -q -c < "$local_root/restored/etc-jarvis.tar" | legacy_encrypt > "$local_root/open/etc-jarvis.tar.zst.gpg"
jq -c --arg s "$(sha256sum < "$local_root/open/surrealdb.surql.zst.gpg" | cut -d' ' -f1)" \
    --arg e "$(sha256sum < "$local_root/open/etc-jarvis.tar.zst.gpg" | cut -d' ' -f1)" \
    '.members["surrealdb.surql.zst.gpg"].sha256 = $s | .members["etc-jarvis.tar.zst.gpg"].sha256 = $e' \
    "$local_root/restored/manifest.json" | legacy_encrypt > "$local_root/open/manifest.json.gpg"
tar -C "$local_root/open" --owner=0 --group=0 --numeric-owner -cf "$local_archive" "${members[@]}"
(cd "$local_root/dest" && sha256sum -- "${local_archive##*/}") > "$local_archive.sha256"
( restore_to "$local_archive" "$local_root/restored-legacy" ) < "$local_root/key.asc" 2>/dev/null
cmp "$local_root/restored-legacy/export.surql" "$fixture/run/export.surql"
cmp "$local_root/restored-legacy/etc-jarvis.tar" "$local_root/restored/etc-jarvis.tar"
# An owner name crafted to shift the listing fields into bash arithmetic
# (which would run the command substitution) is refused and runs nothing.
mkdir "$local_root/inj"
# shellcheck disable=SC2016  # literal command-substitution text is the input
tar -C "$local_root/open.good" --owner='a a[$(touch${IFS}PWNED)]:0' --group=0 -cf "$local_archive" "${members[@]}"
(cd "$local_root/dest" && sha256sum -- "${local_archive##*/}") > "$local_archive.sha256"
message=$( (cd "$local_root/inj" && verify "$local_archive") 2>&1 ) && exit 1
[[ $message == *'unexpected member owner'* && ! -e $local_root/inj/PWNED ]]
message=$( (cd "$local_root/inj" && verify_decrypt "$local_archive") < "$local_root/key.asc" 2>&1 ) && exit 1
[[ $message == *'unexpected member owner'* && ! -e $local_root/inj/PWNED ]]
# An owner name "0" over uid 1000 looks like 0/0 in the named listing only.
tar -C "$local_root/open.good" --owner=0:1000 --group=0:1000 -cf "$local_archive" "${members[@]}"
(cd "$local_root/dest" && sha256sum -- "${local_archive##*/}") > "$local_archive.sha256"
message=$(verify "$local_archive" 2>&1) && exit 1
[[ $message == *'unexpected member owner'* ]]
# A configuration tar with a symlink is refused, like in disaster recovery.
mkdir -p "$local_root/linked/etc/jarvis" "$local_root/stage2"
ln -s /etc/shadow "$local_root/linked/etc/jarvis/link"
{ build_members "$local_root/stage2" "$fixture/run" "$local_root/linked"
  publish "$local_root/stage2" "$local_root/dest" 2026-10-05; } >/dev/null 2>&1
expect_fail verify_decrypt "$local_root/dest/jarvis-backup-2026-10-05.tar" < "$local_root/key.asc"
[[ -z $(find "$lock_dir" -mindepth 1 -maxdepth 1 -name 'jarvis-backup.*' -type d) ]]

# --- Entry point refusals ---------------------------------------------------------
if [[ $EUID != 0 ]]; then
    for args in create init-local 'verify --decrypt' "verify --decrypt $archive" "restore $archive /tmp/x"; do
        # shellcheck disable=SC2086  # word splitting builds the argument list
        expect_fail bash "$repo/deploy/systemd/jarvis-backup.sh" $args
    done
fi
expect_fail env JARVIS_BACKUP_FIXTURE_ROOT=/tmp/x bash "$repo/deploy/systemd/jarvis-backup.sh" verify "$archive"
usage=$(bash "$repo/deploy/systemd/jarvis-backup.sh" bogus 2>&1) && exit 1
[[ $usage == *usage* && $usage != *"$canary"* ]]

if grep -qF "$canary" <<< "$output"; then echo 'secret printed during backup' >&2; exit 1; fi
echo 'jarvis-backup: config, pinned encryption, verification, rotation and secret hygiene hold'
