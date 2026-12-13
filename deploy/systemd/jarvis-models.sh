#!/usr/bin/env bash
# Deprecated compatibility helper behind the typed Rust `sudo jarvis models`
# interface.  This command intentionally never reads
# or displays provider credentials; Core receives only the resulting protected
# JSON policy through its normal root:jarvis read-only configuration boundary.
set -euo pipefail

readonly policy_file=/etc/jarvis/model-policy/policy.json
readonly policy_dir=/etc/jarvis/model-policy
readonly core_env=/etc/jarvis/core.env
readonly ollama_cloud_default_base_url=https://ollama.com/v1
readonly ollama_cloud_tags_url=https://ollama.com/api/tags
readonly huggingface_default_base_url=https://router.huggingface.co/v1
readonly huggingface_catalog_file=/etc/jarvis/huggingface-catalog.json
readonly max_huggingface_catalog_bytes=8388608
# Owner routing lives next to the policy and shares its directory lock.
readonly routing_file=$policy_dir/routing.json
readonly max_routing_bytes=65536

fail() { echo "jarvis-models: $*" >&2; exit 1; }

usage() {
    cat >&2 <<'EOF'
Usage:
  sudo jarvis-models refresh [provider]
  sudo jarvis-models register <claude-cli|codex-cli> <model>
  sudo jarvis-models list [provider]
  sudo jarvis-models enable <provider> <model>
  sudo jarvis-models disable <provider> <model>
  sudo jarvis-models show <provider> <model>
  sudo jarvis-models providers huggingface <model>
  sudo jarvis-models set-route huggingface <model> <route>
  sudo jarvis-models route list
  sudo jarvis-models route show <cheap|default|hard>
  sudo jarvis-models route set <tier> <provider> <model> [<provider> <model>...] [--metered-after-subscription]
  sudo jarvis-models route reset <tier>
  sudo jarvis-models route paid-api <allowed|off>
  sudo jarvis-models route research-web-search <off|on|auto>

`refresh` records configured models as discovered but leaves every remote or
subscription-backed model disabled. Local Ollama remains enabled by default;
all model choices remain exact provider/model matches. Subscription providers
have no model catalog: `refresh` records the configured Claude models for
claude-cli, and `register` records one exact subscription pair, disabled.

`route` orders already-discovered models per tier and switches paid (metered)
APIs off or on. It never enables a model: the allowlist still decides.
`research-web-search on` lets explicit Research requests use the provider-hosted
web search of an enabled subscription (claude-cli, codex-cli); off by default.
`auto` also lets Core search by itself after an answer the classifier marks as
research, within a privacy check and a rate cap.
EOF
    exit 64
}

valid_provider() {
    [[ $1 =~ ^(anthropic-api|openai-api|deepseek-api|xai-api|zai-api|ollama|ollama-cloud|openrouter-api|claude-cli|codex-cli|huggingface)$ ]]
}

# Older pre-release installs could leave /etc/jarvis or model-policy.json with
# the more restrictive root:root ownership.  That is not an escalation, but it
# prevents Core/Admin from traversing/reading the policy. Normalize only this
# exact known-safe legacy state. Symlinks, non-root ownership, writable modes,
# malformed policy data or any other surprising state still fail closed.
normalize_model_policy_boundary() {
    local dir_state policy_state
    [[ -d $policy_dir && ! -L $policy_dir ]] || fail "policy directory is unavailable or unsafe"
    dir_state=$(stat -c '%U:%G:%a' "$policy_dir")
    case $dir_state in
        root:jarvis:750) ;;
        root:root:750)
            chown root:jarvis "$policy_dir"
            ;;
        *) fail "policy directory permissions are unsafe" ;;
    esac

    [[ -e $policy_file || -L $policy_file ]] || return 0
    [[ -f $policy_file && ! -L $policy_file ]] || fail "policy file is not a safe regular file"
    policy_state=$(stat -c '%U:%G:%a' "$policy_file")
    case $policy_state in
        root:jarvis:640) ;;
        root:root:600|root:root:640|root:jarvis:600)
            jq -e '.version == 1 and (.models | type == "array")' "$policy_file" >/dev/null ||
                fail "legacy policy is malformed; refusing permission migration"
            chown root:jarvis "$policy_file"
            chmod 0640 "$policy_file"
            ;;
        *) fail "policy permissions are unsafe" ;;
    esac
}

atomic_write() (
    local content=$1 tmp
    normalize_model_policy_boundary
    tmp=$(mktemp "$policy_dir/.model-policy.XXXXXX") || fail "cannot stage model policy"
    trap 'rm -f -- "$tmp"' EXIT
    umask 077
    printf '%s\n' "$content" > "$tmp" &&
        chown root:jarvis "$tmp" && chmod 0640 "$tmp" &&
        jq -e '.version == 1 and (.models | type == "array")' "$tmp" >/dev/null && sync -- "$tmp" &&
        mv -f -- "$tmp" "$policy_file" || fail "model policy replacement failed"
)

atomic_write_huggingface_catalog() (
    local content=$1 tmp
    tmp=$(mktemp "/etc/jarvis/.huggingface-catalog.XXXXXX") || fail "cannot stage huggingface catalog"
    trap 'rm -f -- "$tmp"' EXIT
    umask 077
    printf '%s\n' "$content" > "$tmp" || fail "cannot write huggingface catalog"
    [[ $(stat -c %s "$tmp") -le $max_huggingface_catalog_bytes ]] || fail "huggingface catalog exceeds the size limit"
    jq -e '.version == 1 and (.models | type == "array" and length <= 2000)' "$tmp" >/dev/null ||
        fail "huggingface catalog normalization failed"
    chown root:jarvis "$tmp" && chmod 0640 "$tmp" &&
        mv -f -- "$tmp" "$huggingface_catalog_file" || fail "huggingface catalog replacement failed"
)

empty_policy() { printf '%s\n' '{"version":1,"models":[]}'; }

require_policy() {
    normalize_model_policy_boundary
    [[ -f $policy_file && ! -L $policy_file ]] || fail "no policy; run 'sudo jarvis-models refresh' first"
    [[ $(stat -c '%U:%G:%a' "$policy_file") == root:jarvis:640 ]] || fail "policy permissions are unsafe"
    jq -e '.version == 1 and (.models | type == "array")' "$policy_file" >/dev/null || fail "policy is malformed"
}

configured_models() {
    # `core.env` may contain database credentials.  It is sourced only by root
    # in this process and none of its values are printed or passed as argv.
    [[ -f $core_env && ! -L $core_env ]] || fail "missing protected Core configuration"
    # shellcheck source=/etc/jarvis/core.env
    # shellcheck disable=SC1091
    source "$core_env"
    jq -n \
        --arg anthropic_default "${JARVIS_LLM_MODEL:-}" \
        --arg anthropic_hard "${JARVIS_LLM_MODEL_HARD:-}" \
        --arg anthropic_cheap "${JARVIS_LLM_MODEL_CHEAP:-}" \
        --arg openai_default "${JARVIS_LLM_OPENAI_MODEL:-}" \
        --arg openai_hard "${JARVIS_LLM_OPENAI_MODEL_HARD:-}" \
        --arg openai_cheap "${JARVIS_LLM_OPENAI_MODEL_CHEAP:-}" \
        --arg deepseek_default "${JARVIS_LLM_DEEPSEEK_MODEL:-}" \
        --arg deepseek_hard "${JARVIS_LLM_DEEPSEEK_MODEL_HARD:-}" \
        --arg deepseek_cheap "${JARVIS_LLM_DEEPSEEK_MODEL_CHEAP:-}" \
        --arg xai_default "${JARVIS_LLM_XAI_MODEL:-}" \
        --arg xai_hard "${JARVIS_LLM_XAI_MODEL_HARD:-}" \
        --arg xai_cheap "${JARVIS_LLM_XAI_MODEL_CHEAP:-}" \
        --arg zai_default "${JARVIS_LLM_ZAI_MODEL:-}" \
        --arg zai_hard "${JARVIS_LLM_ZAI_MODEL_HARD:-}" \
        --arg zai_cheap "${JARVIS_LLM_ZAI_MODEL_CHEAP:-}" \
        --arg ollama_cloud_default "${JARVIS_LLM_OLLAMA_CLOUD_MODEL:-}" \
        --arg ollama_cloud_hard "${JARVIS_LLM_OLLAMA_CLOUD_MODEL_HARD:-}" \
        --arg ollama_cloud_cheap "${JARVIS_LLM_OLLAMA_CLOUD_MODEL_CHEAP:-}" \
        --arg openrouter_default "${JARVIS_LLM_OPENROUTER_MODEL:-}" \
        --arg openrouter_hard "${JARVIS_LLM_OPENROUTER_MODEL_HARD:-}" \
        --arg openrouter_cheap "${JARVIS_LLM_OPENROUTER_MODEL_CHEAP:-}" \
        --arg huggingface_default "${JARVIS_LLM_HUGGINGFACE_MODEL:-}" \
        --arg huggingface_hard "${JARVIS_LLM_HUGGINGFACE_MODEL_HARD:-}" \
        --arg huggingface_cheap "${JARVIS_LLM_HUGGINGFACE_MODEL_CHEAP:-}" \
        --arg ollama "${JARVIS_LLM_OLLAMA_MODEL:-}" \
        '[
          ["anthropic-api", $anthropic_default], ["anthropic-api", $anthropic_hard], ["anthropic-api", $anthropic_cheap],
          ["openai-api", $openai_default], ["openai-api", $openai_hard], ["openai-api", $openai_cheap],
          ["deepseek-api", $deepseek_default], ["deepseek-api", $deepseek_hard], ["deepseek-api", $deepseek_cheap],
          ["xai-api", $xai_default], ["xai-api", $xai_hard], ["xai-api", $xai_cheap],
          ["zai-api", $zai_default], ["zai-api", $zai_hard], ["zai-api", $zai_cheap],
          ["ollama-cloud", $ollama_cloud_default], ["ollama-cloud", $ollama_cloud_hard], ["ollama-cloud", $ollama_cloud_cheap],
          ["openrouter-api", $openrouter_default], ["openrouter-api", $openrouter_hard], ["openrouter-api", $openrouter_cheap],
          ["claude-cli", $anthropic_default], ["claude-cli", $anthropic_hard], ["claude-cli", $anthropic_cheap],
          ["huggingface", $huggingface_default], ["huggingface", $huggingface_hard], ["huggingface", $huggingface_cheap],
          ["ollama", $ollama]
        ] | map(select(.[1] != "")) | unique'
}

provider_secret_var() {
    case $1 in
        anthropic-api) printf '%s\n' JARVIS_LLM_API_KEY ;;
        openai-api) printf '%s\n' JARVIS_LLM_OPENAI_API_KEY ;;
        deepseek-api) printf '%s\n' JARVIS_LLM_DEEPSEEK_API_KEY ;;
        xai-api) printf '%s\n' JARVIS_LLM_XAI_API_KEY ;;
        zai-api) printf '%s\n' JARVIS_LLM_ZAI_API_KEY ;;
        ollama-cloud) printf '%s\n' JARVIS_LLM_OLLAMA_CLOUD_API_KEY ;;
        openrouter-api) printf '%s\n' JARVIS_LLM_OPENROUTER_API_KEY ;;
        huggingface) printf '%s\n' JARVIS_LLM_HUGGINGFACE_API_KEY ;;
        *) return 1 ;;
    esac
}

read_credential_value() {
    local file=$1 variable=$2 line
    [[ $(wc -l < "$file") -eq 1 ]] || return 1
    IFS= read -r line < "$file" || [[ -n $line ]] || return 1
    [[ $line == "$variable="* ]] || return 1
    printf '%s' "${line#*=}"
}

curl_config_escape() {
    local value=$1
    value=${value//\\/\\\\}
    value=${value//\"/\\\"}
    printf '%s' "$value"
}

provider_base_url() {
    [[ -f $core_env && ! -L $core_env ]] || return 1
    # Root-owned configuration, never a caller-supplied URL or environment.
    # shellcheck disable=SC1090,SC1091
    source "$core_env"
    case $1 in
        anthropic-api) printf '%s\n' "${JARVIS_LLM_ANTHROPIC_BASE_URL:-https://api.anthropic.com}" ;;
        openai-api) printf '%s\n' "${JARVIS_LLM_OPENAI_BASE_URL:-https://api.openai.com/v1}" ;;
        deepseek-api) printf '%s\n' "${JARVIS_LLM_DEEPSEEK_BASE_URL:-https://api.deepseek.com/v1}" ;;
        xai-api) printf '%s\n' "${JARVIS_LLM_XAI_BASE_URL:-https://api.x.ai/v1}" ;;
        zai-api) printf '%s\n' "${JARVIS_LLM_ZAI_BASE_URL:-https://api.z.ai/api/paas/v4}" ;;
        ollama-cloud) printf '%s\n' "${JARVIS_LLM_OLLAMA_CLOUD_BASE_URL:-$ollama_cloud_default_base_url}" ;;
        openrouter-api) printf '%s\n' "${JARVIS_LLM_OPENROUTER_BASE_URL:-https://openrouter.ai/api/v1}" ;;
        huggingface) printf '%s\n' "${JARVIS_LLM_HUGGINGFACE_BASE_URL:-$huggingface_default_base_url}" ;;
        *) return 1 ;;
    esac
}

# Convert the provider response to newline-delimited JSON arrays. Keep this
# transformation separate from network access so the exact parser/aggregation
# pipeline can be exercised without credentials or a live provider.
parse_remote_model_response() {
    local provider=$1 response=$2 jq_filter
    case $provider in
        ollama-cloud) jq_filter='.models[]?.name?' ;;
        anthropic-api|openai-api|deepseek-api|xai-api|zai-api|openrouter-api|huggingface) jq_filter='.data[]?.id?' ;;
        *) return 1 ;;
    esac
    # Validate the whole bounded document before jq can emit any partial rows.
    if [[ $provider == ollama-cloud ]]; then
        jq -se 'length == 1 and (.[0].models | type == "array" and length <= 2000)' <<<"$response" >/dev/null 2>&1 || return 1
    else
        jq -se 'length == 1 and (.[0].data | type == "array" and length <= 2000)' <<<"$response" >/dev/null 2>&1 || return 1
    fi
    jq -c --arg provider "$provider" \
        "$jq_filter | select(type == \"string\" and length > 0 and length <= 256 and (test(\"[[:cntrl:]]\") | not)) | [\$provider, .]" \
        <<<"$response"
}

normalize_huggingface_catalog() {
    local response=$1 discovered_at
    discovered_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    jq -c --arg discovered_at "$discovered_at" '
      def safe_text($max): type == "string" and length > 0 and length <= $max and (test("[[:cntrl:]]") | not);
      def metric($max): if type == "number" and . >= 0 and . <= $max then . else null end;
      def price: if type == "number" and . > 0 and . <= 1000000 then . else null end;
      {
        version: 1,
        discovered_at: $discovered_at,
        models: [
          .data[0:2000][]?
          | select((.id | safe_text(256)))
          | {
              id: .id,
              providers: ([
                .providers[0:64][]?
                | select((.provider | safe_text(64)) and (.provider | test("^[a-z0-9_-]+$")))
                | {
                    provider: .provider,
                    status: (if (.status | safe_text(32)) then .status else "unknown" end),
                    context_length: (if (.context_length | type) == "number" and .context_length >= 0 and .context_length <= 100000000 then .context_length else null end),
                    input_per_million_usd: (.pricing.input | price),
                    output_per_million_usd: (.pricing.output | price),
                    supports_tools: (if (.supports_tools | type) == "boolean" then .supports_tools else null end),
                    supports_structured_output: (if (.supports_structured_output | type) == "boolean" then .supports_structured_output else null end),
                    first_token_latency_ms: (.first_token_latency_ms | metric(1000000000)),
                    throughput: (.throughput | metric(1000000000))
                  }
              ] | unique_by(.provider))
            }
        ] | unique_by(.id)
      }' <<<"$response"
}

aggregate_discovered_models() {
    jq -s '
      map(select(
        type == "array"
        and length == 2
        and all(.[]; type == "string" and length > 0)
      ))
      | map(. + ["provider_api"])'
}

merge_model_policy() {
    local old=$1 known=$2
    jq -n --argjson old "$old" --argjson known "$known" '
      reduce $known[] as $item ($old;
        if any(.models[]; .provider == $item[0] and .model == $item[1]) then .
        else .models += [{provider:$item[0], model:$item[1], enabled:($item[0] == "ollama"), source:($item[2] // "configured")}]
        end)
      | .version = 1
      | .models |= sort_by(.provider, .model)'
}

# Discover models through provider metadata only. Credentials live only in an
# ephemeral mode-0600 curl config, never in argv/output/policy. OpenAI-compatible
# providers expose `data[].id`; Ollama Cloud exposes its native authenticated
# `/api/tags` metadata as `models[].name` even though chat uses `/v1`.
discover_remote_models() (
    local provider=$1 variable credential_file key escaped_key config response url
    variable=$(provider_secret_var "$provider") || return 0
    credential_file="/etc/jarvis/secrets/${provider%-api}.env"
    [[ $provider != ollama-cloud ]] || credential_file=/etc/jarvis/secrets/ollama-cloud.env
    [[ -f $credential_file && ! -L $credential_file ]] || return 0
    [[ $(stat -c '%U:%G:%a' "$credential_file" 2>/dev/null || true) == root:jarvis:640 ]] || return 0
    key=$(read_credential_value "$credential_file" "$variable") || return 0
    [[ -n $key ]] || return 0
    local runtime=/run
    if [[ -d /run/jarvis-model-catalog && ! -L /run/jarvis-model-catalog &&
        $(stat -c '%u:%g:%a' /run/jarvis-model-catalog) == 0:0:700 ]]; then
        runtime=/run/jarvis-model-catalog
    fi
    config=$(mktemp "$runtime/jarvis-model-discovery.XXXXXX")
    trap 'rm -f -- "$config"; unset key escaped_key' EXIT
    umask 077
    if [[ $provider == ollama-cloud ]]; then
        url=$ollama_cloud_tags_url
    else
        local base
        base=$(provider_base_url "$provider")
        [[ -n $base && $base =~ ^https://[A-Za-z0-9._:/-]+$ ]] || return 0
        url="${base%/}/models"
        [[ $provider != anthropic-api ]] || url="${base%/}/v1/models?limit=1000"
    fi
    escaped_key=$(curl_config_escape "$key")
    printf 'url = "%s"\nheader = "Authorization: Bearer %s"\n' "$url" "$escaped_key" > "$config"
    if [[ $provider == anthropic-api ]]; then
        printf 'url = "%s"\nheader = "x-api-key: %s"\nheader = "anthropic-version: 2023-06-01"\n' "$url" "$escaped_key" > "$config"
    fi
    unset key escaped_key
    response=$(curl --config "$config" --fail --silent --show-error --max-time 10 --max-filesize "$max_huggingface_catalog_bytes" 2>/dev/null) || {
        rm -f -- "$config"
        return 0
    }
    rm -f -- "$config"
    [[ ${#response} -le $max_huggingface_catalog_bytes ]] || return 0
    # Never silently promote an incomplete paginated catalog.
    if [[ $provider == anthropic-api ]] && jq -e '.has_more == true' <<<"$response" >/dev/null; then
        echo "jarvis-models: anthropic-api catalog exceeds one bounded page; previous catalog retained" >&2
        return 0
    fi
    local rows
    rows=$(parse_remote_model_response "$provider" "$response") || return 1
    [[ -n $rows ]] || return 0
    if [[ $provider == huggingface ]]; then
        local normalized
        normalized=$(normalize_huggingface_catalog "$response") || return 0
        [[ $(jq '.models | length' <<<"$normalized") -gt 0 ]] || return 0
        atomic_write_huggingface_catalog "$normalized" || return 1
    fi
    printf '%s\n' "$rows"
)

credential_configured() {
    local file="/etc/jarvis/secrets/${1%-api}.env" variable
    variable=$(provider_secret_var "$1") || return 1
    [[ -f $file && ! -L $file &&
        $(stat -c '%U:%G:%a' "$file" 2>/dev/null) == root:jarvis:640 ]] || return 1
    [[ -n $(read_credential_value "$file" "$variable") ]]
}

refresh_configured() {
    local provider failed=0 count=0
    for provider in anthropic-api openai-api deepseek-api xai-api zai-api ollama-cloud openrouter-api huggingface; do
        credential_configured "$provider" || continue
        count=$((count + 1))
        if (refresh "$provider"); then
            echo "jarvis-models: $provider metadata refreshed"
        else
            echo "jarvis-models: $provider refresh failed; prior model choices retained" >&2
            failed=1
        fi
    done
    # The Claude worker runs the configured Claude tier models; record them
    # (disabled) so the owner can enable or route them.
    if ! (refresh claude-cli); then
        echo "jarvis-models: claude-cli refresh failed; prior model choices retained" >&2
        failed=1
    fi
    echo "jarvis-models: checked $count configured providers; no models enabled"
    return "$failed"
}

refresh() {
    local provider=${1:-} old known discovered merged
    [[ -z $provider ]] || valid_provider "$provider" || fail "unknown provider"
    normalize_model_policy_boundary
    old=$(if [[ -f $policy_file ]]; then cat "$policy_file"; else empty_policy; fi)
    jq -e '.version == 1 and (.models | type == "array")' <<<"$old" >/dev/null || fail "existing policy is malformed"
    known=$(configured_models)
    if [[ -n $provider ]]; then
        known=$(jq --arg provider "$provider" '[.[] | select(.[0] == $provider)]' <<<"$known")
    fi
    discovered='[]'
    for candidate in anthropic-api openai-api deepseek-api xai-api zai-api ollama-cloud openrouter-api huggingface; do
        [[ -z $provider || $provider == "$candidate" ]] || continue
        if ! discovered=$(discover_remote_models "$candidate" | aggregate_discovered_models 2>/dev/null); then
            discovered='[]'
        fi
        if [[ -n $provider && $provider == "$candidate" && $discovered == '[]' ]]; then
            fail "$candidate model discovery returned no models; credential or provider metadata endpoint is unavailable"
        fi
        [[ $discovered != '[]' ]] && known=$(jq -n --argjson known "$known" --argjson discovered "$discovered" '$known + $discovered | unique')
    done
    # Retain all existing records (including disabled discovered models) across
    # best-effort all-provider refresh failures. New remote entries are disabled.
    # Explicit remote-provider refreshes above fail instead of reporting false success.
    merged=$(merge_model_policy "$old" "$known")
    jq -e '.models | length <= 2000' <<<"$merged" >/dev/null || fail "model policy size limit exceeded; previous policy retained"
    atomic_write "$merged" || fail "model policy replacement failed; previous policy retained"
    echo "jarvis-models: refreshed policy; new remote models remain disabled."
}

# Subscription providers have no model catalog to discover. The owner records
# one exact pair as discovered; it stays disabled until `enable`.
register_subscription_model() {
    local provider=$1 model=$2 old updated
    [[ $provider == claude-cli || $provider == codex-cli ]] ||
        fail "register is only for subscription providers (claude-cli, codex-cli)"
    # Same rule as the subscription worker request (valid_worker_model).
    [[ -n $model && ${#model} -le 80 && $model != -* && $model != *[!A-Za-z0-9._-]* ]] ||
        fail "invalid model: use 1 to 80 of A-Z a-z 0-9 . _ - and do not start with -"
    normalize_model_policy_boundary
    old=$(if [[ -f $policy_file ]]; then cat "$policy_file"; else empty_policy; fi)
    jq -e '.version == 1 and (.models | type == "array")' <<<"$old" >/dev/null || fail "existing policy is malformed"
    if jq -e --arg provider "$provider" --arg model "$model" \
        'any(.models[]; .provider == $provider and .model == $model)' <<<"$old" >/dev/null; then
        echo "jarvis-models: $provider/$model is already discovered; access unchanged."
        return 0
    fi
    updated=$(merge_model_policy "$old" "$(jq -cn --arg provider "$provider" --arg model "$model" \
        '[[$provider, $model, "owner_registered"]]')")
    jq -e '.models | length <= 2000' <<<"$updated" >/dev/null || fail "model policy size limit exceeded; previous policy retained"
    atomic_write "$updated" || fail "model policy replacement failed; previous policy retained"
    echo "jarvis-models: $provider/$model recorded as discovered and disabled; enable it with 'sudo jarvis models enable $provider $model'."
}

require_huggingface_catalog() {
    [[ -f $huggingface_catalog_file && ! -L $huggingface_catalog_file ]] || fail "huggingface catalog is unavailable; run refresh first"
    [[ $(stat -c '%U:%G:%a' "$huggingface_catalog_file") == root:jarvis:640 ]] || fail "huggingface catalog permissions are unsafe"
    [[ $(stat -c %s "$huggingface_catalog_file") -le $max_huggingface_catalog_bytes ]] || fail "huggingface catalog exceeds the size limit"
    jq -e '.version == 1 and (.models | type == "array" and length <= 2000)' "$huggingface_catalog_file" >/dev/null ||
        fail "huggingface catalog is malformed"
}

list_huggingface_providers() {
    local provider=$1 model=$2
    [[ $provider == huggingface ]] || fail "inference provider discovery is supported only for huggingface"
    require_huggingface_catalog
    jq -e --arg model "$model" '
      .models[] | select(.id == $model) |
      {model:.id, routes:(["auto","fastest","cheapest","preferred"] + [.providers[] | select(.status == "live") | .provider] | unique), providers:.providers}' \
      "$huggingface_catalog_file" || fail "huggingface model is not discovered"
}

valid_huggingface_route_syntax() {
    [[ $1 =~ ^(auto|fastest|cheapest|preferred|[a-z0-9][a-z0-9_-]{0,63})$ ]]
}

set_huggingface_route() {
    local provider=$1 model=$2 route=$3 updated
    [[ $provider == huggingface ]] || fail "routes are supported only for huggingface"
    valid_huggingface_route_syntax "$route" || fail "invalid huggingface inference provider route"
    require_policy
    require_huggingface_catalog
    jq -e --arg model "$model" 'any(.models[]; .id == $model)' "$huggingface_catalog_file" >/dev/null ||
        fail "huggingface model is not discovered"
    if [[ ! $route =~ ^(auto|fastest|cheapest|preferred)$ ]]; then
        jq -e --arg model "$model" --arg route "$route" \
            'any(.models[] | select(.id == $model) | .providers[]; .provider == $route and .status == "live")' \
            "$huggingface_catalog_file" >/dev/null ||
            fail "huggingface/$model route $route is unavailable"
    fi
    jq -e --arg model "$model" 'any(.models[]; .provider == "huggingface" and .model == $model)' "$policy_file" >/dev/null ||
        fail "model is not discovered; run refresh before selecting a route"
    updated=$(jq --arg model "$model" --arg route "$route" \
        '(.models[] | select(.provider == "huggingface" and .model == $model) | .route) = $route' "$policy_file")
    atomic_write "$updated"
    echo "jarvis-models: huggingface/$model route is now $route; model enablement is unchanged."
    systemctl try-restart jarvis-core.service >/dev/null 2>&1 || true
}

list_models() {
    require_policy
    local provider=${1:-}
    if [[ -n $provider ]]; then valid_provider "$provider" || fail "unknown provider"; fi
    printf '%-16s %-36s %-8s %s\n' PROVIDER MODEL ENABLED SOURCE
    jq -r --arg provider "$provider" '
      .models[] | select($provider == "" or .provider == $provider) |
      [.provider, .model, (if .enabled then "yes" else "no" end), .source] | @tsv' "$policy_file" |
      while IFS=$'\t' read -r provider_id model enabled source; do
        printf '%-16s %-36s %-8s %s\n' "$provider_id" "$model" "$enabled" "$source"
      done
}

activate_model_policy() {
    if ! systemctl try-restart jarvis-core.service >/dev/null 2>&1; then
        systemctl stop jarvis-core.service || fail "Core could not be stopped after policy activation failed; owner recovery required"
        fail "policy saved but Core activation failed; Core stopped safely; inspect sudo jarvis logs core"
    fi
}

set_state() {
    local provider=$1 model=$2 enabled=$3 updated
    valid_provider "$provider" || fail "unknown provider"
    [[ -n $model && ${#model} -le 256 && $model != *$'\n'* ]] || fail "invalid model"
    require_policy
    jq -e --arg provider "$provider" --arg model "$model" \
        'any(.models[]; .provider == $provider and .model == $model)' "$policy_file" >/dev/null ||
        fail "model is not discovered; run refresh before changing access"
    updated=$(jq --arg provider "$provider" --arg model "$model" --argjson enabled "$enabled" \
        '(.models[] | select(.provider == $provider and .model == $model) | .enabled) = $enabled' "$policy_file")
    atomic_write "$updated"
    # A failed restart must not leave an old runtime authorization active after
    # the owner revoked it on disk. Keep the new policy and stop the service;
    # never silently report successful activation or restore an old grant.
    activate_model_policy
    echo "jarvis-models: $provider/$model is now $( [[ $enabled == true ]] && echo enabled || echo disabled )."
}

show_model() {
    local provider=$1 model=$2
    valid_provider "$provider" || fail "unknown provider"
    require_policy
    jq -e --arg provider "$provider" --arg model "$model" \
        '.models[] | select(.provider == $provider and .model == $model)' "$policy_file"
}

# Owner model routing (`routing.json`). The jq program mirrors
# `jarvis_llm::ModelRouting::parse`: known fields only, version 1, known tiers,
# 1-9 entries, routable providers, 1-256 non-control model characters, no
# duplicate pairs, no metered entry after a subscription entry unless the
# tier sets `metered_after_subscription`, and `research_web_search` off, on or
# auto.
# Size is checked separately.
# `version` must be the integer 1: Core reads it as u32, so 1.0 is refused (jq
# canonicalizes 1e0 to 1; Core refuses it and fails closed). jq keeps the last
# of duplicate object keys and cannot detect them; Core rejects duplicate keys
# and then fails closed (built-in order without metered backends).
readonly routing_validator='
  def fields($allowed): type == "object" and all(keys[]; IN($allowed[]));
  def metered: IN("ollama", "claude-cli", "codex-cli") | not;
  def entry_ok:
    fields(["provider", "model"]) and has("provider") and has("model")
    and (.provider | type == "string" and IN($providers[]))
    and (.model | type == "string" and length >= 1 and length <= 256
         and all(explode[]; . >= 32 and (. < 127 or . > 159)));
  def chain_ok($approved):
    type == "array" and length >= 1 and length <= 9 and all(.[]; entry_ok)
    and (map([.provider, .model]) | length == (unique | length))
    and ($approved or (reduce .[] as $entry ({subscription: false, ok: true};
          .ok = (.ok and ((.subscription and ($entry.provider | metered)) | not))
          | .subscription = (.subscription or ($entry.provider | IN("claude-cli", "codex-cli")))) | .ok));
  def tier_ok:
    . == null or (fields(["chain", "metered_after_subscription"]) and has("chain")
      and ((has("metered_after_subscription") | not) or (.metered_after_subscription | type == "boolean"))
      and (.metered_after_subscription as $approved | .chain | chain_ok($approved == true)));
  length == 1 and (.[0] |
    fields(["version", "paid_api", "tiers", "research_web_search"]) and has("version")
    and (.version | type == "number" and tostring == "1")
    and ((has("paid_api") | not) or (.paid_api | IN("allowed", "off")))
    and ((has("research_web_search") | not) or (.research_web_search | IN("off", "on", "auto")))
    and ((has("tiers") | not)
         or (.tiers | fields(["cheap", "default", "hard"]) and all(.[]; tier_ok))))'
readonly routing_providers='["anthropic-api","openai-api","deepseek-api","xai-api","zai-api","ollama","ollama-cloud","openrouter-api","huggingface","claude-cli","codex-cli"]'

valid_routing() {
    local document=$1
    [[ $(printf '%s\n' "$document" | wc -c) -le $max_routing_bytes ]] || return 1
    jq -se --argjson providers "$routing_providers" "$routing_validator" <<<"$document" >/dev/null 2>&1
}

valid_tier() { [[ $1 =~ ^(cheap|default|hard)$ ]]; }

# Separate so the rootless fixture can map its own uid to the root owner.
protected_file_state() { stat -c '%U:%G:%a' "$1"; }

# Print the current routing document; absent means built-in order everywhere.
read_routing() {
    if [[ ! -e $routing_file && ! -L $routing_file ]]; then
        printf '%s\n' '{"version":1,"paid_api":"allowed","tiers":{}}'
        return
    fi
    [[ -f $routing_file && ! -L $routing_file ]] || fail "routing file is not a safe regular file"
    [[ $(protected_file_state "$routing_file") == root:jarvis:640 ]] || fail "routing permissions are unsafe"
    [[ $(stat -c %s "$routing_file") -le $max_routing_bytes ]] || fail "routing exceeds the size limit"
    local document
    document=$(<"$routing_file")
    valid_routing "$document" ||
        fail "routing is invalid; remove it as root or replace it with a signed routing change"
    # Normalize: every writer emits the same explicit, duplicate-free shape.
    # Research web search is written only when on or auto, exactly as Core does.
    jq '{version: 1, paid_api: (.paid_api // "allowed"), tiers: ((.tiers // {}) | with_entries(select(.value != null)))}
        + (if .research_web_search | IN("on", "auto") then {research_web_search} else {} end)' <<<"$document"
}

# Every routed pair must already be discovered in the model policy. Routing
# never grants access; this only keeps typos and stale ids out.
require_routed_models_discovered() {
    local document=$1
    [[ -f $policy_file && ! -L $policy_file ]] || fail "no policy; run 'sudo jarvis-models refresh' first"
    [[ $(protected_file_state "$policy_file") == root:jarvis:640 ]] || fail "policy permissions are unsafe"
    jq -e --argjson routing "$document" '
      .version == 1 and (.models | type == "array")
      and (.models as $known
           | all($routing.tiers[]?.chain[]?; . as $entry
                 | any($known[]; .provider == $entry.provider and .model == $entry.model)))' \
      "$policy_file" >/dev/null || fail "routing names a model that is not discovered; run refresh first"
}

atomic_write_routing() (
    local content=$1 tmp
    tmp=$(mktemp "$policy_dir/.routing.XXXXXX") || fail "cannot stage routing"
    trap 'rm -f -- "$tmp"' EXIT
    umask 077
    printf '%s\n' "$content" > "$tmp" &&
        chown root:jarvis "$tmp" && chmod 0640 "$tmp" &&
        valid_routing "$(<"$tmp")" && sync -- "$tmp" &&
        mv -f -- "$tmp" "$routing_file" || fail "routing replacement failed; previous routing retained"
)

write_routing() {
    local document=$1
    valid_routing "$document" || fail "invalid routing; previous routing retained"
    require_routed_models_discovered "$document"
    atomic_write_routing "$document" || exit 1
    # Core loads routing only at startup or through the signed broker path.
    activate_model_policy
}

list_routing() {
    local document tier
    document=$(read_routing) || exit 1
    printf 'paid API: %s\n' "$(jq -r '.paid_api' <<<"$document")"
    printf 'research web search: %s\n' "$(jq -r '.research_web_search // "off"' <<<"$document")"
    printf '%-8s %-4s %-16s %s\n' TIER RANK PROVIDER MODEL
    for tier in cheap default hard; do
        if jq -e --arg tier "$tier" '.tiers | has($tier)' <<<"$document" >/dev/null; then
            jq -r --arg tier "$tier" '.tiers[$tier].chain | to_entries[] | [(.key + 1 | tostring), .value.provider, .value.model] | @tsv' <<<"$document" |
                while IFS=$'\t' read -r rank provider model; do
                    printf '%-8s %-4s %-16s %s\n' "$tier" "$rank" "$provider" "$model"
                done
        else
            printf '%-8s %-4s %s\n' "$tier" - "built-in order"
        fi
    done
}

show_routing_tier() {
    local tier=$1
    valid_tier "$tier" || fail "unknown tier; use cheap, default or hard"
    read_routing | jq --arg tier "$tier" '.tiers[$tier] // "built-in order"' || exit 1
}

set_routing_tier() {
    local tier=$1 approved=false chain='[]' updated
    shift
    valid_tier "$tier" || fail "unknown tier; use cheap, default or hard"
    local -a values=()
    while (($#)); do
        case $1 in
            --metered-after-subscription) approved=true ;;
            *) values+=("$1") ;;
        esac
        shift
    done
    ((${#values[@]} >= 2 && ${#values[@]} % 2 == 0)) || fail "give one or more <provider> <model> pairs"
    ((${#values[@]} <= 18)) || fail "a tier chain has at most 9 entries"
    local index
    for ((index = 0; index < ${#values[@]}; index += 2)); do
        valid_provider "${values[index]}" || fail "unknown provider"
        chain=$(jq -c --arg provider "${values[index]}" --arg model "${values[index + 1]}" \
            '. + [{provider: $provider, model: $model}]' <<<"$chain")
    done
    updated=$(read_routing | jq --arg tier "$tier" --argjson chain "$chain" --argjson approved "$approved" \
        '.tiers[$tier] = {chain: $chain, metered_after_subscription: $approved}') || exit 1
    valid_routing "$updated" ||
        fail "invalid route: check models, duplicates, or a metered entry after a subscription (needs --metered-after-subscription)"
    write_routing "$updated"
    echo "jarvis-models: $tier routing updated; models still need to be enabled."
}

reset_routing_tier() {
    local tier=$1
    valid_tier "$tier" || fail "unknown tier; use cheap, default or hard"
    local updated
    updated=$(read_routing | jq --arg tier "$tier" 'del(.tiers[$tier])') || exit 1
    write_routing "$updated"
    echo "jarvis-models: $tier uses the built-in order again."
}

set_paid_api() {
    local state=$1
    [[ $state =~ ^(allowed|off)$ ]] || fail "paid-api takes allowed or off"
    local updated
    updated=$(read_routing | jq --arg state "$state" '.paid_api = $state') || exit 1
    write_routing "$updated"
    echo "jarvis-models: paid APIs are now $state."
}

set_research_web_search() {
    local state=$1
    [[ $state =~ ^(on|off|auto)$ ]] || fail "research-web-search takes off, on or auto"
    local updated
    updated=$(read_routing | jq --arg state "$state" \
        'if $state == "off" then del(.research_web_search) else .research_web_search = $state end') || exit 1
    write_routing "$updated"
    echo "jarvis-models: research web search is now $state."
}

route_command() {
    local command=${1:-}
    shift || true
    case $command in
        list) (($# == 0)) || usage; list_routing ;;
        show) (($# == 1)) || usage; show_routing_tier "$1" ;;
        set) (($# >= 3)) || usage; set_routing_tier "$@" ;;
        reset) (($# == 1)) || usage; reset_routing_tier "$1" ;;
        paid-api) (($# == 1)) || usage; set_paid_api "$1" ;;
        research-web-search) (($# == 1)) || usage; set_research_web_search "$1" ;;
        *) usage ;;
    esac
}

main() {
    [[ ${EUID} -eq 0 ]] || fail "must run as root"
    command -v jq >/dev/null 2>&1 || fail "jq is required"
    command -v curl >/dev/null 2>&1 || fail "curl is required"

    # The root broker locks this same stable directory inode. Locking the JSON
    # file itself is insufficient because every writer replaces it atomically.
    case ${1:-} in
        refresh|refresh-configured|register|enable|disable|set-route|route)
            local migration_lock
            exec {migration_lock}</etc/jarvis
            flock --exclusive --wait 10 "$migration_lock" || fail "policy migration is in progress"
            normalize_model_policy_boundary
            local policy_lock
            exec {policy_lock}<"$policy_dir"
            flock --exclusive --wait 10 "$policy_lock" || fail "another model policy change is in progress"
            ;;
    esac

    case ${1:-} in
        refresh-configured) (($# == 1)) || usage; refresh_configured ;;
        refresh) (($# == 1 || $# == 2)) || usage; refresh "${2:-}" ;;
        register) (($# == 3)) || usage; register_subscription_model "$2" "$3" ;;
        list) (($# == 1 || $# == 2)) || usage; list_models "${2:-}" ;;
        enable) (($# == 3)) || usage; set_state "$2" "$3" true ;;
        disable) (($# == 3)) || usage; set_state "$2" "$3" false ;;
        show) (($# == 3)) || usage; show_model "$2" "$3" ;;
        providers) (($# == 3)) || usage; list_huggingface_providers "$2" "$3" ;;
        set-route) (($# == 4)) || usage; set_huggingface_route "$2" "$3" "$4" ;;
        route) shift; route_command "$@" ;;
        *) usage ;;
    esac
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    main "$@"
fi
