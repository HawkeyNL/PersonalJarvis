#!/usr/bin/env bash
# OpenRouter's model list is public, so its credential probe must use the
# authenticated key endpoint and keep the secret out of argv.
set -euo pipefail

repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
# shellcheck source=../jarvis-credentials.sh
source "$repo_dir/deploy/systemd/jarvis-credentials.sh"

fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
printf '%s\n' '{"data":{"label":"fixture","usage":0,"limit":null}}' > "$fixture/valid.json"
printf '%s\n' '{"data":[{"id":"vendor/model"}]}' > "$fixture/models.json"

readonly probe_secret='opaque-openrouter-test-secret=value'
printf 'JARVIS_LLM_OPENROUTER_API_KEY=%s\n' "$probe_secret" > "$fixture/probe.env"
captured_argv="$fixture/curl.argv"
captured_config="$fixture/curl.config"
response="$fixture/valid.json"

mktemp() {
    case ${1:-} in
        /run/jarvis-credential-test.*) command mktemp "$fixture/credential-test.XXXXXX" ;;
        /run/jarvis-credential-response.*) command mktemp "$fixture/credential-response.XXXXXX" ;;
        *) command mktemp "$@" ;;
    esac
}

openai_compatible_base_url() {
    [[ $1 == openrouter ]]
    printf '%s\n' https://openrouter.ai/api/v1
}

curl() {
    local config='' output=/dev/null
    printf '%s\n' "$@" > "$captured_argv"
    while (($#)); do
        case $1 in
            --config) config=$2; shift 2 ;;
            --output) output=$2; shift 2 ;;
            *) shift ;;
        esac
    done
    cp -- "$config" "$captured_config"
    cp -- "$response" "$output"
    printf '200'
}

[[ $(provider_var openrouter) == JARVIS_LLM_OPENROUTER_API_KEY ]]
[[ -z $(probe_provider openrouter "$fixture/probe.env") ]]
grep -Fq 'url = "https://openrouter.ai/api/v1/key"' "$captured_config"
grep -Fq "Authorization: Bearer $probe_secret" "$captured_config"
if grep -Fq "$probe_secret" "$captured_argv"; then
    echo "OpenRouter credential leaked into curl argv" >&2
    exit 1
fi
# A public model list proves nothing about the key.
response="$fixture/models.json"
if probe_provider openrouter "$fixture/probe.env"; then
    echo "OpenRouter probe accepted a response without key data" >&2
    exit 1
fi
if compgen -G "$fixture/credential-test.*" >/dev/null \
    || compgen -G "$fixture/credential-response.*" >/dev/null; then
    echo "OpenRouter credential probe left a temporary file behind" >&2
    exit 1
fi
echo "OpenRouter credential probe tests passed"
