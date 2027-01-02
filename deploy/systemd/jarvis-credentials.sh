#!/usr/bin/env bash
# Deprecated compatibility helper behind the typed Rust `sudo jarvis credentials`
# interface. Values are accepted only from the
# controlling TTY and are never rendered, logged, or supplied in argv.
set -euo pipefail

readonly secret_dir=/etc/jarvis/secrets
readonly core_env=/etc/jarvis/core.env
readonly ollama_cloud_default_base_url=https://ollama.com/v1
readonly ollama_cloud_tags_url=https://ollama.com/api/tags
readonly huggingface_default_base_url=https://router.huggingface.co/v1

fail() { echo "jarvis-credentials: $*" >&2; exit 1; }

usage() {
    cat >&2 <<'EOF'
Usage: sudo jarvis-credentials <set|list|test|remove> [provider]
       sudo jarvis-credentials <set|status> <ibkr-oauth|market-data|weex-sim|discord-token>

Providers: anthropic, openai, deepseek, xai, zai, ollama-cloud, openrouter,
huggingface, jev.
Local Ollama has no credential; configure its loopback URL/model in core.env.
ibkr-oauth: the read-only IBKR broker; never readable by Core.
weex-sim: the WEEX simulation key of the signal copier; never readable by Core.
discord-token: the Discord account token of the signal ingest; never readable
by Core.
market-data: two Solana RPC URLs and an optional Jupiter key for the memecoin
PAPER trader; each RPC is probed read-only before anything is saved.
EOF
    exit 64
}

# IBKR OAuth for the read-only broker. The values sit beside the owner-made
# keys in a root-only directory; systemd hands them to the broker with
# LoadCredential=. Core never reads them. Tests may point these elsewhere.
ibkr_oauth_dir=$secret_dir/ibkr-oauth
ibkr_root_uid=0
readonly -a ibkr_oauth_items=(consumer_key access_token access_token_secret private_signature.pem dhparam.pem)

# Regular, not a link, non-empty, root-owned, no group/other permissions.
ibkr_private_ok() {
    local metadata
    [[ -e $1 && ! -L $1 ]] || return 1
    metadata=$(stat -c '%u:%a' "$1") || return 1
    [[ ${metadata%%:*} == "$ibkr_root_uid" ]] && (( (8#${metadata#*:} & 077) == 0 ))
}

ibkr_read_hidden() {
    local value
    printf 'Enter IBKR %s (input hidden): ' "$1" >/dev/tty
    IFS= read -r -s value </dev/tty || return 1
    printf '\n' >/dev/tty
    printf '%s' "$value"
}

# Base64 ciphertext on stdin, lowercase hex of the secret on stdout. Implicit
# rejection is off: OpenSSL 3.2+ otherwise answers a wrong key or damaged
# ciphertext with random bytes instead of an error.
ibkr_decrypt_secret() {
    base64 -d 2>/dev/null |
        openssl pkeyutl -decrypt -inkey "$1" -pkeyopt rsa_padding_mode:pkcs1 \
            -pkeyopt rsa_pkcs1_implicit_rejection:0 2>/dev/null |
        od -An -v -tx1 | tr -d ' \n'
}

# The option above exists from OpenSSL 3.2. Never decrypt without it.
ibkr_openssl_ok() {
    local version
    version=$(openssl version 2>/dev/null) || return 1
    [[ $version =~ ^OpenSSL\ ([0-9]+)\.([0-9]+)\. ]] || return 1
    (( BASH_REMATCH[1] > 3 || (BASH_REMATCH[1] == 3 && BASH_REMATCH[2] >= 2) ))
}

# An update does not create the accounts of optional services on an existing Home Node.
ensure_service_identity() {
    getent passwd "$1" >/dev/null ||
        useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin "$1"
}

# DIRECTORY NAME VALUE ...: stage every file root-only 0400, then rename all in
# place. Exit 2 means some files were already replaced.
install_root_only_values() (
    local -a names=() staged=()
    local dir=$1 tmp index
    shift
    trap 'rm -f -- "${staged[@]}"' EXIT
    while (($# >= 2)); do
        tmp=$(mktemp "$dir/.$1.XXXXXX") || return 1
        staged+=("$tmp")
        names+=("$1")
        printf '%s\n' "$2" > "$tmp" && chown root:root "$tmp" && chmod 0400 "$tmp" || return 1
        shift 2
    done
    for index in "${!names[@]}"; do
        mv -Tf -- "${staged[$index]}" "$dir/${names[$index]}" || return $((index > 0 ? 2 : 1))
    done
)

set_ibkr_oauth() (
    local consumer_key access_token encrypted prepend key
    require_tty
    command -v openssl >/dev/null 2>&1 && command -v base64 >/dev/null 2>&1 ||
        fail "openssl and base64 are required"
    ibkr_openssl_ok || fail "OpenSSL 3.2 or newer is required: older versions turn a wrong key into random bytes instead of an error"
    [[ -d $ibkr_oauth_dir ]] && ibkr_private_ok "$ibkr_oauth_dir" ||
        fail "$ibkr_oauth_dir must be a root-only directory holding the generated keys"
    for key in private_encryption.pem private_signature.pem dhparam.pem; do
        [[ -f $ibkr_oauth_dir/$key && -s $ibkr_oauth_dir/$key ]] && ibkr_private_ok "$ibkr_oauth_dir/$key" ||
            fail "$key is missing or not root-only in $ibkr_oauth_dir"
    done
    trap 'unset consumer_key access_token encrypted prepend' EXIT
    umask 077
    consumer_key=$(ibkr_read_hidden "consumer key") || fail "could not read the consumer key"
    [[ $consumer_key =~ ^[A-Z0-9]{1,32}$ ]] || fail "the consumer key must be 1-32 uppercase letters or digits"
    access_token=$(ibkr_read_hidden "access token") || fail "could not read the access token"
    [[ $access_token =~ ^[A-Za-z0-9]{1,128}$ ]] || fail "the access token must be 1-128 letters or digits"
    encrypted=$(ibkr_read_hidden "access token secret (encrypted, base64)") ||
        fail "could not read the access token secret"
    [[ $encrypted =~ ^[A-Za-z0-9+/]+={0,2}$ && ${#encrypted} -le 4096 ]] ||
        fail "the access token secret must be the base64 text shown by IBKR"
    prepend=$(printf '%s' "$encrypted" | ibkr_decrypt_secret "$ibkr_oauth_dir/private_encryption.pem") &&
        [[ $prepend =~ ^[0-9a-f]+$ ]] ||
        fail "the access token secret does not decrypt with private_encryption.pem (wrong key or damaged text); nothing was changed"
    ensure_service_identity jarvis-ibkr || fail "could not create the jarvis-ibkr service identity"
    local saved=0
    install_root_only_values "$ibkr_oauth_dir" consumer_key "$consumer_key" access_token "$access_token" \
        access_token_secret "$prepend" || saved=$?
    ((saved != 2)) || fail "IBKR credentials only partially saved; rerun set"
    ((saved == 0)) || fail "could not save the IBKR credentials; nothing was changed"
    # A running broker loads the new values; a stopped one stays stopped.
    systemctl try-restart jarvis-ibkr-broker.service >/dev/null 2>&1 || true
    echo "jarvis-credentials: IBKR OAuth credentials saved. Enable the broker with: sudo systemctl enable --now jarvis-ibkr-broker.service"
)

# DIRECTORY NAME ...: only set or empty; an unsafe or linked file is empty.
root_only_status() {
    local dir=$1 item state
    shift
    for item in "$@"; do
        state=empty
        [[ -f $dir/$item && -s $dir/$item ]] && ibkr_private_ok "$dir/$item" && state=set
        printf '%-24s %s\n' "$item" "$state"
    done
}

ibkr_oauth_status() { root_only_status "$ibkr_oauth_dir" "${ibkr_oauth_items[@]}"; }

# Signal copier. systemd hands both secrets to their own service with
# LoadCredential=; Core never reads them. Simulation only: there is no command
# for a live key. Tests may point these elsewhere.
weex_sim_dir=$secret_dir/weex-sim
discord_token_dir=$secret_dir

# The same, but an account of that name that can log in, or that is root or an
# ordinary user, is refused: the service would share its secret with it.
ensure_copier_identity() {
    local entry uid shell
    if entry=$(getent passwd "$1"); then
        IFS=: read -r _ _ uid _ _ _ shell <<< "$entry"
        [[ $uid =~ ^[1-9][0-9]{0,2}$ && $shell =~ ^(/usr)?(/sbin/nologin|/bin/false)$ ]] ||
            fail "the account $1 exists but is not a system account without login; nothing was changed"
        return 0
    fi
    ensure_service_identity "$1" || fail "could not create the $1 service identity"
}

# Anything but a clear "not running" counts as running.
copier_broker_stopped() {
    case $(systemctl is-active jarvis-copier-broker.service 2>/dev/null) in
        inactive|failed) return 0 ;;
        *) return 1 ;;
    esac
}

# The broker reads the key when it starts, and systemd may restart it at any
# moment. A key of another account would then manage the open trades of this one,
# so the owner stops the broker first. Waiting for a flatten never ends when the
# old key no longer works, so a new key of the same account does not need that.
require_stopped_copier_broker() {
    copier_broker_stopped || fail 'the copier broker runs; nothing was changed.
  A new key of the SAME WEEX account: run `sudo jarvis copier halt`, then
  `sudo systemctl stop jarvis-copier-broker.service`, and try again. The broker follows
  its open trades again after it starts with the new key.
  A key of ANOTHER account: run `sudo jarvis copier halt --flatten` and wait until no
  copied trade is open, before you stop the broker and try again.
  The halt stays in both cases: sign the resume in the app afterwards.'
}

set_weex_sim() (
    # An exported variable of the caller would export these to other programs.
    unset key secret passphrase
    local +x key='' secret='' passphrase=''
    local name saved=0
    require_tty
    require_stopped_copier_broker
    echo 'jarvis-credentials: WARNING a stopped broker can still have open trades. Enter a key of ANOTHER account only when no copied trade is open on WEEX.' >&2
    trap 'unset key secret passphrase' EXIT
    # Ctrl-\ could write the values to a crash dump.
    trap '' QUIT
    umask 077
    key=$(market_read_hidden 'WEEX SIMULATION API key') || fail "could not read the API key"
    secret=$(market_read_hidden 'WEEX SIMULATION API secret') || fail "could not read the API secret"
    passphrase=$(market_read_hidden 'WEEX SIMULATION API passphrase') || fail "could not read the API passphrase"
    # The rule of the broker: 1-256 visible ASCII characters.
    LC_ALL=C
    for name in key secret passphrase; do
        [[ ${!name} =~ ^[!-~]{1,256}$ ]] || fail "the API $name must be 1-256 visible characters without spaces; nothing was changed"
    done
    if [[ ! -e $weex_sim_dir && ! -L $weex_sim_dir ]]; then
        mkdir -m 0700 -- "$weex_sim_dir" || fail "could not create $weex_sim_dir"
    fi
    [[ -d $weex_sim_dir ]] && ibkr_private_ok "$weex_sim_dir" ||
        fail "$weex_sim_dir must be a root-only directory; nothing was changed"
    ensure_copier_identity jarvis-copier
    # It may have started while the owner typed.
    require_stopped_copier_broker
    # From here a signal must not leave parts of two keys.
    trap '' HUP INT TERM
    install_root_only_values "$weex_sim_dir" key "$key" secret "$secret" passphrase "$passphrase" || saved=$?
    ((saved != 2)) || fail "the WEEX key is only partially saved; rerun set before starting the broker"
    ((saved == 0)) || fail "could not save the WEEX key; nothing was changed"
    echo "jarvis-credentials: WEEX simulation key saved, not checked with WEEX. Start the broker with: sudo systemctl enable --now jarvis-copier-broker.service. A halt stays: sign the resume in the app"
)

weex_sim_status() { root_only_status "$weex_sim_dir" key secret passphrase; }

set_discord_token() (
    unset token
    local +x token=''
    local metadata
    require_tty
    trap 'unset token' EXIT
    trap '' QUIT
    umask 077
    LC_ALL=C
    token=$(market_read_hidden 'Discord account token') || fail "could not read the token"
    # The rule of the ingest.
    [[ $token =~ ^[!-~]{20,256}$ && $token != *[\"\\]* ]] ||
        fail "the token must be 20-256 visible characters without spaces, quotes or backslashes; nothing was changed"
    [[ -d $discord_token_dir && ! -L $discord_token_dir ]] && metadata=$(stat -c '%u:%a' "$discord_token_dir") &&
        [[ ${metadata%%:*} == "$ibkr_root_uid" ]] && (( (8#${metadata#*:} & 022) == 0 )) ||
        fail "$discord_token_dir must be a root-owned directory that only root can write; nothing was changed"
    ensure_copier_identity jarvis-ingest
    trap '' HUP INT TERM
    install_root_only_values "$discord_token_dir" discord-token "$token" ||
        fail "could not save the Discord token; nothing was changed"
    echo "jarvis-credentials: Discord token saved, not checked with Discord."
    # A running ingest loads the new token; a stopped one stays stopped.
    systemctl try-restart jarvis-signal-ingest.service >/dev/null 2>&1 ||
        fail "the token is saved, but the running ingest did not restart; run: sudo systemctl restart jarvis-signal-ingest.service"
    echo "jarvis-credentials: if the ingest does not run yet, start it with: sudo systemctl enable --now jarvis-signal-ingest.service"
)

discord_token_status() { root_only_status "$discord_token_dir" discord-token; }

# Market data for the memecoin PAPER trader. Core loads the file as an
# optional EnvironmentFile. Tests may point these elsewhere.
market_data_file=$secret_dir/market-data.env
market_data_owner=root:jarvis
readonly -a market_data_keys=(JARVIS_MARKET_SOLANA_RPC_A_URL JARVIS_MARKET_SOLANA_RPC_B_URL JARVIS_MARKET_JUPITER_API_KEY)
# The Solana RPC hosts of jarvis-market-data's ALLOWED_HOSTS.
readonly -a market_rpc_hosts=(api.mainnet-beta.solana.com mainnet.helius-rpc.com solana-mainnet.g.alchemy.com)

# A second argument "keep" says that Enter keeps the saved value.
market_read_hidden() {
    local value hint='input hidden'
    [[ ${2:-} != keep ]] || hint='input hidden, Enter keeps the saved value'
    printf 'Enter %s (%s): ' "$1" "$hint" >/dev/tty
    IFS= read -r -s value </dev/tty || return 1
    printf '\n' >/dev/tty
    printf '%s' "$value"
}

# The allowlisted host of an RPC URL Core accepts: https, no user, port or
# fragment, and no character that needs quoting in an EnvironmentFile or a
# curl config.
market_rpc_host() {
    local re='^https://([a-z0-9.-]+)([/?][A-Za-z0-9._~:/?&=%+,;-]*)?$' host allowed
    [[ ${#1} -le 2048 && $1 =~ $re ]] || return 1
    host=${BASH_REMATCH[1]}
    for allowed in "${market_rpc_hosts[@]}"; do
        [[ $host == "$allowed" ]] && { printf '%s' "$host"; return 0; }
    done
    return 1
}

# Read-only JSON-RPC getSlot. The URL usually holds a provider key, so it
# goes only into a mode-0600 curl config, never argv or output; the answer
# is checked, never shown.
probe_market_rpc() (
    local config='' response_file='' http_code
    command -v curl >/dev/null 2>&1 && command -v jq >/dev/null 2>&1 || return 1
    trap 'rm -f -- "$config" "$response_file"' EXIT
    umask 077
    config=$(mktemp /run/jarvis-credential-test.XXXXXX) || return 1
    response_file=$(mktemp /run/jarvis-credential-response.XXXXXX) || return 1
    printf 'url = "%s"\nheader = "Content-Type: application/json"\ndata = "{\\"jsonrpc\\":\\"2.0\\",\\"id\\":1,\\"method\\":\\"getSlot\\"}"\n' "$1" > "$config"
    # -q first: no ~/.curlrc; no proxy from the environment, like Core.
    http_code=$(curl -q --config "$config" --noproxy '*' --proto '=https' --max-redirs 0 --output "$response_file" \
        --silent --max-time 10 --max-filesize 65536 --write-out '%{http_code}' 2>/dev/null) || return 1
    [[ $http_code == 200 ]] &&
        jq -e '(.result | type == "number") and .result > 0' "$response_file" >/dev/null 2>&1
)

# Regular, not a link, and exactly the owner and mode set writes.
market_data_safe() {
    [[ -f $market_data_file && ! -L $market_data_file &&
        $(stat -c '%U:%G:%a' "$market_data_file" 2>/dev/null) == "$market_data_owner:640" ]]
}

# Fills the caller's saved_a, saved_b and saved_jupiter from a safe file;
# an unsafe or linked file counts as nothing saved. The file is opened once
# and read only when the open file is still the safe one at the path. Plain
# line reads only: never sourced, and no value reaches argv or output.
market_data_load_saved() {
    local line fd want
    market_data_safe || return 0
    exec {fd}<"$market_data_file" || return 0
    want="$(stat -c '%d:%i' "$market_data_file" 2>/dev/null || true):$market_data_owner:640"
    if [[ -f /dev/fd/$fd && ! -L $market_data_file &&
        $(stat -L -c '%d:%i:%U:%G:%a' "/dev/fd/$fd" 2>/dev/null) == "$want" ]]; then
        while IFS= read -r -u "$fd" line || [[ -n $line ]]; do
            case $line in
                JARVIS_MARKET_SOLANA_RPC_A_URL=?*) saved_a=${line#*=} ;;
                JARVIS_MARKET_SOLANA_RPC_B_URL=?*) saved_b=${line#*=} ;;
                JARVIS_MARKET_JUPITER_API_KEY=?*) saved_jupiter=${line#*=} ;;
            esac
        done
    fi
    exec {fd}<&-
}

# Enter on an empty prompt keeps the saved value; a kept value is checked
# and probed like a typed one. "-" removes a saved Jupiter key.
set_market_data() (
    local rpc_a rpc_b jupiter host_a host_b tmp='' dir=${market_data_file%/*} failed=0
    local saved_a='' saved_b='' saved_jupiter='' jupiter_label='Jupiter API key (optional, empty or - for none)'
    require_tty
    trap 'rm -f -- "$tmp"; unset rpc_a rpc_b jupiter saved_a saved_b saved_jupiter' EXIT
    umask 077
    market_data_load_saved
    rpc_a=$(market_read_hidden "Solana RPC A URL" "${saved_a:+keep}") || fail "could not read the RPC A URL"
    [[ -n $rpc_a ]] || rpc_a=$saved_a
    host_a=$(market_rpc_host "$rpc_a") ||
        fail "RPC A must be an https URL on ${market_rpc_hosts[*]}, without user, port or fragment"
    rpc_b=$(market_read_hidden "Solana RPC B URL" "${saved_b:+keep}") || fail "could not read the RPC B URL"
    [[ -n $rpc_b ]] || rpc_b=$saved_b
    host_b=$(market_rpc_host "$rpc_b") ||
        fail "RPC B must be an https URL on ${market_rpc_hosts[*]}, without user, port or fragment"
    [[ $host_a != "$host_b" ]] || fail "RPC A and RPC B must be on different hosts"
    [[ -z $saved_jupiter ]] || jupiter_label='Jupiter API key (optional, - removes the saved key)'
    jupiter=$(market_read_hidden "$jupiter_label" "${saved_jupiter:+keep}") ||
        fail "could not read the Jupiter API key"
    [[ -n $jupiter ]] || jupiter=$saved_jupiter
    [[ $jupiter != - ]] || jupiter=''
    [[ -z $jupiter || $jupiter =~ ^[A-Za-z0-9._~+/=-]{1,512}$ ]] ||
        fail "the Jupiter API key must be 1-512 letters, digits or ._~+/=-"
    if probe_market_rpc "$rpc_a"; then echo "RPC A: ok"; else echo "RPC A: failed"; failed=1; fi
    if probe_market_rpc "$rpc_b"; then echo "RPC B: ok"; else echo "RPC B: failed"; failed=1; fi
    ((failed == 0)) || fail "an RPC endpoint did not answer a read-only getSlot; nothing was changed"
    install -d -o root -g jarvis -m 0750 "$dir"
    [[ ! -e $market_data_file && ! -L $market_data_file ]] || [[ -f $market_data_file && ! -L $market_data_file ]] ||
        fail "$market_data_file is not a regular file; nothing was changed"
    tmp=$(mktemp "$dir/.market-data.XXXXXX")
    {
        printf 'JARVIS_MARKET_SOLANA_RPC_A_URL=%s\n' "$rpc_a"
        printf 'JARVIS_MARKET_SOLANA_RPC_B_URL=%s\n' "$rpc_b"
        [[ -z $jupiter ]] || printf 'JARVIS_MARKET_JUPITER_API_KEY=%s\n' "$jupiter"
    } > "$tmp"
    chown "$market_data_owner" "$tmp" && chmod 0640 "$tmp" && mv -Tf -- "$tmp" "$market_data_file" ||
        fail "could not save the market data; nothing was changed"
    echo "jarvis-credentials: market data saved. Core reads it at its next start: sudo systemctl restart jarvis-core.service"
)

# set or empty per key; an unsafe or linked file counts as empty.
market_data_status() {
    local key state safe=no
    market_data_safe && safe=yes
    for key in "${market_data_keys[@]}"; do
        state=empty
        [[ $safe == yes ]] && grep -Eq "^$key=.+" "$market_data_file" && state=set
        printf '%-32s %s\n' "$key" "$state"
    done
}

provider_var() {
    case $1 in
        anthropic) printf '%s\n' JARVIS_LLM_API_KEY ;;
        openai) printf '%s\n' JARVIS_LLM_OPENAI_API_KEY ;;
        deepseek) printf '%s\n' JARVIS_LLM_DEEPSEEK_API_KEY ;;
        xai) printf '%s\n' JARVIS_LLM_XAI_API_KEY ;;
        zai) printf '%s\n' JARVIS_LLM_ZAI_API_KEY ;;
        ollama-cloud) printf '%s\n' JARVIS_LLM_OLLAMA_CLOUD_API_KEY ;;
        openrouter) printf '%s\n' JARVIS_LLM_OPENROUTER_API_KEY ;;
        huggingface) printf '%s\n' JARVIS_LLM_HUGGINGFACE_API_KEY ;;
        jev) printf '%s\n' JARVIS_LLM_JEV_API_KEY ;;
        *) return 1 ;;
    esac
}

credential_file() {
    provider_var "$1" >/dev/null || return 1
    printf '%s/%s.env\n' "$secret_dir" "$1"
}

read_credential_value() {
    local file=$1 variable=$2 line
    [[ $(wc -l < "$file") -eq 1 ]] || return 1
    IFS= read -r line < "$file" || [[ -n $line ]] || return 1
    [[ $line == "$variable="* ]] || return 1
    printf '%s' "${line#*=}"
}

require_tty() {
    [[ -t 0 && -t 1 && -r /dev/tty && -w /dev/tty ]] ||
        fail "requires a controlling TTY; secrets are never accepted through argv/stdin"
}

ensure_core_env_setting() {
    local key=$1 value=$2 count existing tmp
    [[ $key =~ ^JARVIS_[A-Z0-9_]+$ && -n $value && $value != *$'\n'* ]] ||
        fail "refusing malformed protected Core configuration default"
    [[ -f $core_env && ! -L $core_env ]] || fail "missing protected Core configuration"
    [[ $(stat -c '%U:%G:%a' "$core_env") == root:jarvis:640 ]] ||
        fail "protected Core configuration permissions are unsafe"
    count=$(grep -c "^${key}=" "$core_env" || true)
    ((count <= 1)) || fail "protected Core configuration contains duplicate $key"
    if ((count == 1)); then
        existing=$(sed -n "s/^${key}=//p" "$core_env")
        [[ -n $existing ]] && return 0
    fi
    tmp=$(mktemp /etc/jarvis/.core.env.provider.XXXXXX)
    trap 'rm -f -- "$tmp"' RETURN
    umask 077
    awk -v key="$key" -v value="$value" '
        BEGIN { replaced = 0 }
        index($0, key "=") == 1 {
            if (!replaced) {
                print key "=" value
                replaced = 1
            }
            next
        }
        { print }
        END {
            if (!replaced) print key "=" value
        }
    ' "$core_env" > "$tmp"
    chown root:jarvis "$tmp"
    chmod 0640 "$tmp"
    mv -f -- "$tmp" "$core_env"
    trap - RETURN
}

ensure_provider_defaults() {
    case $1 in
        ollama-cloud)
            ensure_core_env_setting JARVIS_LLM_OLLAMA_CLOUD_BASE_URL "$ollama_cloud_default_base_url"
            ;;
        huggingface)
            ensure_core_env_setting JARVIS_LLM_HUGGINGFACE_BASE_URL "$huggingface_default_base_url"
            ;;
    esac
}

wait_healthy() {
    local _attempt
    for _attempt in {1..20}; do
        if systemctl is-active --quiet jarvis-core.service \
            && curl --fail --silent --output /dev/null --max-time 2 http://127.0.0.1:8080/livez 2>/dev/null \
            && curl --fail --silent --output /dev/null --max-time 2 http://127.0.0.1:8080/readyz 2>/dev/null; then
            return 0
        fi
        sleep 1
    done
    return 1
}

restart_or_rollback() {
    local file=$1 backup=${2:-} had_backup=$3
    if systemctl restart jarvis-core.service && wait_healthy; then
        return 0
    fi
    echo "jarvis-credentials: Core did not become healthy; restoring prior credential state." >&2
    if [[ $had_backup == yes ]]; then
        mv -f -- "$backup" "$file"
    else
        rm -f -- "$file"
    fi
    systemctl restart jarvis-core.service >/dev/null 2>&1 || true
    echo "jarvis-credentials: inspect 'sudo jarvis health' for recovery status." >&2
    return 1
}

set_credential() (
    local provider=$1 var file tmp backup='' had_backup=no secret
    [[ $provider != ollama ]] || fail "local Ollama has no credential; use ollama-cloud only for a remote API"
    var=$(provider_var "$provider") || fail "unknown provider"
    require_tty
    install -d -o root -g jarvis -m 0750 "$secret_dir"
    file=$(credential_file "$provider")
    printf 'Enter %s credential (input hidden): ' "$provider" >/dev/tty
    IFS= read -r -s secret </dev/tty || fail "could not read credential"
    printf '\n' >/dev/tty
    [[ -n $secret && $secret != *$'\n'* && ${#secret} -le 8192 ]] || fail "credential is empty or malformed"
    tmp=$(mktemp "$secret_dir/.${provider}.XXXXXX")
    trap 'rm -f -- "$tmp"; unset secret' EXIT
    umask 077
    printf '%s=%s\n' "$var" "$secret" > "$tmp"
    unset secret
    install_credential_candidate "$provider" "$tmp"
)

# Called only with a hidden-input temporary, never with a caller-selected path.
# Keep the old credential untouched until the metadata-only probe succeeds.
install_credential_candidate() (
    local provider=$1 tmp=$2 file backup='' had_backup=no
    file=$(credential_file "$provider")
    trap 'rm -f -- "$tmp"; [[ -z $backup ]] || rm -f -- "$backup"' EXIT
    echo "jarvis-credentials: checking $provider credential; no generation request is made."
    if ! probe_provider "$provider" "$tmp"; then
        fail "$provider credential could not be verified (rejected, unavailable, or invalid metadata); previous credential unchanged"
    fi
    ensure_provider_defaults "$provider"
    backup=$(mktemp "$secret_dir/.${provider}.backup.XXXXXX")
    if [[ -e $file || -L $file ]]; then
        [[ -f $file && ! -L $file && $(stat -c '%U:%G:%a' "$file") == root:jarvis:640 ]] || fail "existing credential permissions are unsafe"
        cp --preserve=mode,ownership "$file" "$backup"
        had_backup=yes
    fi
    chown root:jarvis "$tmp"
    chmod 0640 "$tmp"
    mv -f -- "$tmp" "$file"
    restart_or_rollback "$file" "$backup" "$had_backup" || fail "credential change rolled back"
    rm -f -- "$backup"
    echo "jarvis-credentials: $provider credential probe and Core health check succeeded; credential saved."
)

list_credentials() {
    local provider file configured
    printf '%-16s %-12s %s\n' PROVIDER CONFIGURED STATUS
    for provider in anthropic openai deepseek xai zai ollama-cloud openrouter huggingface jev; do
        file=$(credential_file "$provider")
        configured=no
        [[ -f $file && ! -L $file && $(stat -c '%U:%G:%a' "$file" 2>/dev/null || true) == root:jarvis:640 ]] && configured=yes
        printf '%-16s %-12s %s\n' "$provider" "$configured" \
            "$( [[ $configured == yes ]] && echo configured || echo not-configured )"
    done
    printf '%-16s %-12s %s\n' ollama-local n/a "no credential required"
}

test_credential() {
    local provider=$1 file
    [[ $provider != ollama ]] || fail "local Ollama has no credential; check its loopback service instead"
    provider_var "$provider" >/dev/null || fail "unknown provider"
    ensure_provider_defaults "$provider"
    file=$(credential_file "$provider")
    [[ -f $file && ! -L $file && $(stat -c '%U:%G:%a' "$file") == root:jarvis:640 ]] || fail "not configured or unsafe permissions"
    if ! probe_provider "$provider" "$file"; then
        fail "$provider credential probe failed; provider rejected or did not answer the bounded metadata request"
    fi
    if ! systemctl is-active --quiet jarvis-core.service || ! wait_healthy; then
        fail "Core is not healthy"
    fi
    echo "jarvis-credentials: $provider credential probe and Core health check succeeded; no generation request was made."
}

# Authenticated, read-only provider probe. The key is written only into an
# ephemeral mode-0600 curl config in /run, never onto curl's argv or stdout.
# Every endpoint below is metadata-only and must not create a paid generation.
probe_provider() (
    local provider=$1 file=$2 variable key escaped_key base config http_code url response_file=''
    command -v curl >/dev/null 2>&1 || fail "curl is required for credential testing"
    variable=$(provider_var "$provider") || return 1
    key=$(read_credential_value "$file" "$variable") || return 1
    [[ -n $key ]] || return 1
    escaped_key=$(curl_config_escape "$key")
    config=$(mktemp /run/jarvis-credential-test.XXXXXX)
    trap 'rm -f -- "$config"; [[ -z ${response_file:-} ]] || rm -f -- "$response_file"; unset key escaped_key' EXIT
    umask 077
    case $provider in
        anthropic)
            base=https://api.anthropic.com
            [[ -f $core_env && ! -L $core_env ]] && {
                # shellcheck disable=SC1090,SC1091 # root-managed Core config
                source "$core_env"
                base=${JARVIS_LLM_ANTHROPIC_BASE_URL:-$base}
            }
            [[ $base =~ ^https://[A-Za-z0-9._:/-]+$ ]] || return 1
            printf 'url = "%s/v1/models?limit=1"\nheader = "x-api-key: %s"\nheader = "anthropic-version: 2023-06-01"\n' "${base%/}" "$escaped_key" > "$config"
            ;;
        ollama-cloud)
            # Ollama Cloud chat is OpenAI-compatible at /v1, but authenticated
            # account/model metadata is served through the native /api/tags route.
            url=$ollama_cloud_tags_url
            printf 'url = "%s"\nheader = "Authorization: Bearer %s"\n' "$url" "$escaped_key" > "$config"
            ;;
        openrouter)
            # OpenRouter's model list is public; only the key endpoint proves
            # the key. https://openrouter.ai/docs/api/reference/limits
            base=$(openai_compatible_base_url "$provider") || return 1
            [[ $base =~ ^https://[A-Za-z0-9._:/-]+$ ]] || return 1
            printf 'url = "%s/key"\nheader = "Authorization: Bearer %s"\n' "${base%/}" "$escaped_key" > "$config"
            ;;
        jev)
            printf 'url = "https://api.typesafe.ai/v1/models"\nheader = "Authorization: Bearer %s"\n' "$escaped_key" > "$config"
            ;;
        openai|deepseek|xai|zai|huggingface)
            base=$(openai_compatible_base_url "$provider") || return 1
            [[ $base =~ ^https://[A-Za-z0-9._:/-]+$ ]] || return 1
            printf 'url = "%s/models"\nheader = "Authorization: Bearer %s"\n' "${base%/}" "$escaped_key" > "$config"
            ;;
        *) return 1 ;;
    esac
    unset key escaped_key
    response_file=$(mktemp /run/jarvis-credential-response.XXXXXX)
    chmod 0600 "$response_file"
    # Do not echo provider bodies or curl diagnostics: either can contain
    # attacker-controlled data, including a reflected Authorization value.
    http_code=$(curl --config "$config" --output "$response_file" --silent --max-time 10 --max-filesize 8388608 --write-out '%{http_code}' 2>/dev/null) || return 1
    [[ $http_code =~ ^2[0-9]{2}$ ]] || return 1
    if [[ $provider == ollama-cloud ]]; then
        jq -e '(.models | type == "array") and any(.models[]?; (.name | type == "string") and (.name | length > 0))' "$response_file" >/dev/null 2>&1
    elif [[ $provider == jev ]]; then
        valid_jev_model_response "$response_file" 2>/dev/null
    elif [[ $provider == openrouter ]]; then
        jq -e '.data | type == "object"' "$response_file" >/dev/null 2>&1
    else
        valid_huggingface_model_response "$response_file" 2>/dev/null
    fi
)

valid_huggingface_model_response() {
    jq -e '(.data | type == "array") and any(.data[]?; (.id | type == "string") and (.id | length > 0) and (.id | length <= 256) and (.id | test("[[:cntrl:]]") | not))' "$1" >/dev/null
}

valid_jev_model_response() {
    jq -e '(.models | type == "array") and any(.models[]?; (.name | type == "string") and (.name | test("^[A-Za-z0-9._:/-]{1,128}$")))' "$1" >/dev/null
}

# curl config uses quoted values. Escape the only two metacharacters that may
# occur in an opaque provider credential without ever echoing it to a terminal.
curl_config_escape() {
    local value=$1
    value=${value//\\/\\\\}
    value=${value//\"/\\\"}
    printf '%s' "$value"
}

openai_compatible_base_url() {
    local provider=$1
    [[ -f $core_env && ! -L $core_env ]] || return 1
    # shellcheck disable=SC1090,SC1091 # root-managed Core config
    source "$core_env"
    case $provider in
        openai) printf '%s\n' "${JARVIS_LLM_OPENAI_BASE_URL:-https://api.openai.com/v1}" ;;
        deepseek) printf '%s\n' "${JARVIS_LLM_DEEPSEEK_BASE_URL:-https://api.deepseek.com/v1}" ;;
        xai) printf '%s\n' "${JARVIS_LLM_XAI_BASE_URL:-https://api.x.ai/v1}" ;;
        zai) printf '%s\n' "${JARVIS_LLM_ZAI_BASE_URL:-https://api.z.ai/api/paas/v4}" ;;
        ollama-cloud) printf '%s\n' "${JARVIS_LLM_OLLAMA_CLOUD_BASE_URL:-$ollama_cloud_default_base_url}" ;;
        openrouter) printf '%s\n' "${JARVIS_LLM_OPENROUTER_BASE_URL:-https://openrouter.ai/api/v1}" ;;
        huggingface) printf '%s\n' "${JARVIS_LLM_HUGGINGFACE_BASE_URL:-$huggingface_default_base_url}" ;;
        *) return 1 ;;
    esac
}

remove_credential() {
    local provider=$1 file backup
    [[ $provider != ollama ]] || fail "local Ollama has no credential to remove"
    provider_var "$provider" >/dev/null || fail "unknown provider"
    require_tty
    file=$(credential_file "$provider")
    [[ -e $file ]] || fail "not configured"
    [[ -f $file && ! -L $file && $(stat -c '%U:%G:%a' "$file") == root:jarvis:640 ]] || fail "credential permissions are unsafe"
    printf 'Remove %s credential and restart Core? [y/N] ' "$provider" >/dev/tty
    local answer
    IFS= read -r answer </dev/tty || fail "could not read confirmation"
    [[ $answer == y || $answer == Y || $answer == yes ]] || { echo "jarvis-credentials: unchanged."; return; }
    backup=$(mktemp "$secret_dir/.${provider}.backup.XXXXXX")
    cp --preserve=mode,ownership "$file" "$backup"
    rm -f -- "$file"
    restart_or_rollback "$file" "$backup" yes || fail "credential removal rolled back"
    rm -f -- "$backup"
    echo "jarvis-credentials: $provider was removed."
}

main() {
    [[ ${EUID} -eq 0 ]] || fail "must run as root"
    case ${1:-} in
        set)
            (($# == 2)) || usage
            case $2 in
                ibkr-oauth) set_ibkr_oauth ;;
                market-data) set_market_data ;;
                weex-sim) set_weex_sim ;;
                discord-token) set_discord_token ;;
                *) set_credential "$2" ;;
            esac
            ;;
        status)
            (($# == 2)) || usage
            case $2 in
                ibkr-oauth) ibkr_oauth_status ;;
                market-data) market_data_status ;;
                weex-sim) weex_sim_status ;;
                discord-token) discord_token_status ;;
                *) usage ;;
            esac
            ;;
        list) (($# == 1)) || usage; list_credentials ;;
        test) (($# == 2)) || usage; test_credential "$2" ;;
        remove) (($# == 2)) || usage; remove_credential "$2" ;;
        *) usage ;;
    esac
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    main "$@"
fi
