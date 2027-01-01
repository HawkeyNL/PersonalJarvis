#!/usr/bin/env bash
# All values, accounts and service calls are disposable fixtures: never touches
# host credentials, users or services.
set -euo pipefail
trap 'echo "signal copier credential assertion failed at line $LINENO" >&2' ERR
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
source "$repo/deploy/systemd/jarvis-credentials.sh"
weex_sim_dir=$fixture/secrets/weex-sim
discord_token_dir=$fixture/secrets
ibkr_root_uid=$(id -u)
mkdir -m 0750 "$fixture/secrets"
: > "$fixture/identity"
: > "$fixture/service-calls"
broker_state=inactive broker_starts=false restart_works=true
require_tty() { :; }
chown() { :; }
: > "$fixture/passwd"
getent() { grep -E "^$2:" "$fixture/passwd"; }
useradd() {
    printf '%s\n' "$*" >> "$fixture/identity"
    echo "${*: -1}:x:990:990::/nonexistent:/usr/sbin/nologin" >> "$fixture/passwd"
}
systemctl() {
    printf '%s\n' "$*" >> "$fixture/service-calls"
    case $1 in
        is-active)
            # Running from the second question on, when the test asks for that.
            if [[ $broker_starts == true && $(grep -c '^is-active' "$fixture/service-calls") -ge 2 ]]; then
                echo active; return 0
            fi
            echo "$broker_state"; [[ $broker_state == active ]] ;;
        *) $restart_works ;;
    esac
}
# Answers the hidden prompts in order.
market_read_hidden() {
    sed -n '1p' "$fixture/answers" | tr -d '\n'
    sed -i '1d' "$fixture/answers"
}
answers() { printf '%s\n' "$@" > "$fixture/answers"; }
refused() {
    local expected=$1
    shift
    if "$@" > "$fixture/refusal" 2>&1; then echo "accepted: $expected" >&2; exit 1; fi
    cat "$fixture/refusal" >> "$fixture/output"
    grep -Fq -- "$expected" "$fixture/refusal"
}

readonly fx_key=weex-fixture-key-01 fx_secret='fixture/secret+$(id)=' fx_pass='fixture-pass!"\'
readonly fx_token=fixture.discord-token_0001
long=$(printf 'x%.0s' {1..257})

weex_sim_status > "$fixture/status"
[[ $(grep -c ' empty$' "$fixture/status") == 3 ]]

# Nothing is asked, created or saved while the broker runs or may run.
for broker_state in active activating deactivating reloading ''; do
    answers "$fx_key" "$fx_secret" "$fx_pass"
    refused 'sudo jarvis copier halt --flatten' set_weex_sim
    [[ $(wc -l < "$fixture/answers") == 3 ]]
    grep -Fq 'A new key of the SAME WEEX account: run `sudo jarvis copier halt`, then' "$fixture/refusal"
    grep -Fq 'sign the resume in the app' "$fixture/refusal"
done
broker_state=inactive

# Malformed values change nothing.
for bad in '' 'with space' "$long" 'nönascii'; do
    for values in "$bad|$fx_secret|$fx_pass" "$fx_key|$bad|$fx_pass" "$fx_key|$fx_secret|$bad"; do
        IFS='|' read -r one two three <<< "$values"
        answers "$one" "$two" "$three"
        refused '1-256 visible characters' set_weex_sim
    done
done
for bad in '' too-short "$long" 'Bot fixture-token-00001' 'quoted"fixture-token-0001' 'back\slash-fixture-token'; do
    answers "$bad"
    refused '20-256 visible characters' set_discord_token
done
[[ ! -e $weex_sim_dir && ! -e $discord_token_dir/discord-token && ! -s $fixture/identity ]]

# An account of that name that is not a system account without login is refused.
for entry in 1000:1000::/home/x:/usr/sbin/nologin 990:990::/nonexistent:/bin/bash 0:0::/root:/usr/sbin/nologin; do
    printf 'jarvis-copier:x:%s\njarvis-ingest:x:%s\n' "$entry" "$entry" > "$fixture/passwd"
    answers "$fx_key" "$fx_secret" "$fx_pass"
    refused 'the account jarvis-copier exists but is not a system account' set_weex_sim
    answers "$fx_token"
    refused 'the account jarvis-ingest exists but is not a system account' set_discord_token
done
: > "$fixture/passwd"

# A broker that starts while the owner types stops the save.
: > "$fixture/service-calls"
broker_starts=true
answers "$fx_key" "$fx_secret" "$fx_pass"
refused 'the copier broker runs; nothing was changed' set_weex_sim
[[ ! -s $fixture/answers && ! -e $weex_sim_dir/key && ! -e $discord_token_dir/discord-token ]]
broker_starts=false
: > "$fixture/passwd"
: > "$fixture/identity"
: > "$fixture/service-calls"

# Exported variables of the same names must not reach another program.
export key=outer secret=outer passphrase=outer token=outer
chown() { env >> "$fixture/environment"; }

# A signal during the save does not stop it halfway.
mv() { kill -QUIT "$BASHPID"; kill -TERM "$BASHPID"; kill -INT "$BASHPID"; kill -HUP "$BASHPID"; command mv "$@"; }

# Saved exactly as typed, root-only; each service gets its own account.
answers "$fx_key" "$fx_secret" "$fx_pass"
set_weex_sim >> "$fixture/output" 2>&1
[[ $(stat -c %a "$weex_sim_dir") == 700 ]]
[[ $(<"$weex_sim_dir/key") == "$fx_key" && $(<"$weex_sim_dir/secret") == "$fx_secret" && $(<"$weex_sim_dir/passphrase") == "$fx_pass" ]]
answers "$fx_token"
set_discord_token >> "$fixture/output" 2>&1
[[ $(<"$discord_token_dir/discord-token") == "$fx_token" ]]
for file in "$weex_sim_dir"/{key,secret,passphrase} "$discord_token_dir/discord-token"; do
    [[ $(stat -c %a "$file") == 400 ]]
done
[[ -z $(find "$fixture/secrets" -name '.*' -print -quit) ]]
unset -f mv
unset key secret passphrase token
grep -Fq 'WARNING a stopped broker can still have open trades' "$fixture/output"
[[ $(awk '{ print $NF }' "$fixture/identity" | tr '\n' ' ') == 'jarvis-copier jarvis-ingest ' ]]
[[ $(grep -c -- '--system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin' "$fixture/identity") == 2 ]]

# The broker is never restarted, and nothing is enabled or started.
[[ $(grep -v '^is-active ' "$fixture/service-calls") == 'try-restart jarvis-signal-ingest.service' ]]
# A failed restart does not hide that the token is saved.
restart_works=false
answers "$fx_token"
refused 'the token is saved, but the running ingest did not restart' set_discord_token
restart_works=true

weex_sim_status > "$fixture/status"
discord_token_status >> "$fixture/status"
[[ $(grep -cE '^(key|secret|passphrase|discord-token) +set$' "$fixture/status") == 4 ]]

# An unsafe directory is refused, and an unsafe file counts as empty.
chmod 0750 "$weex_sim_dir"
answers "$fx_key" "$fx_secret" "$fx_pass"
refused 'must be a root-only directory' set_weex_sim
chmod 0700 "$weex_sim_dir"
chmod 0770 "$discord_token_dir"
answers "$fx_token"
refused 'only root can write' set_discord_token
chmod 0750 "$discord_token_dir"
chmod 0440 "$discord_token_dir/discord-token"
discord_token_status | grep -Eq '^discord-token +empty$'

# A key that is saved only in part is reported as such.
mv() { [[ ${*: -1} != */secret ]] && command mv "$@"; }
answers "$fx_key" "$fx_secret" "$fx_pass"
refused 'only partially saved' set_weex_sim
unset -f mv

# A linked directory is refused.
mv "$weex_sim_dir" "$fixture/elsewhere"
ln -s "$fixture/elsewhere" "$weex_sim_dir"
answers "$fx_key" "$fx_secret" "$fx_pass"
refused 'must be a root-only directory' set_weex_sim

# No live key has a command, and no value reaches output or other programs.
if grep -Eq 'weex-(live|prod)' "$repo/deploy/systemd/jarvis-credentials.sh"; then
    echo 'the helper names a live WEEX key' >&2; exit 1
fi
for leaked in "$fx_key" "$fx_secret" "$fx_pass" "$fx_token"; do
    if grep -Fq -- "$leaked" "$fixture/output" "$fixture/status" "$fixture/service-calls" "$fixture/identity" "$fixture/environment"; then
        echo 'credential material leaked into output' >&2; exit 1
    fi
done
echo 'Signal copier credential helper tests passed'
