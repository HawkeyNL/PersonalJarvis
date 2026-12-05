#!/usr/bin/env bash
# Generate the initial Core environment file. It is deliberately interactive
# for the one-time bootstrap secret and consumes the scoped DB password from a
# root-only file in /run so neither persistent secret enters shell history.
set -euo pipefail

readonly env_file=/etc/jarvis/core.env
readonly secret_dir=/etc/jarvis/secrets
# The database password is a secret: it never enters core.env.
readonly surreal_env=$secret_dir/surreal.env
bootstrap_cidr=
password_file=
namespace=jarvis
database=core
username=core

usage() {
    cat >&2 <<'EOF'
Usage: sudo generate-core-env.sh --bootstrap-cidr 192.168.1.0/24 --surreal-password-file /run/jarvis-core-db-password [--namespace jarvis] [--database core] [--username core]
EOF
    exit 64
}
fail() { echo "Core configuration: $*" >&2; exit 1; }

while (($#)); do
    case "$1" in
        --bootstrap-cidr) bootstrap_cidr=${2:-}; shift 2 ;;
        --surreal-password-file) password_file=${2:-}; shift 2 ;;
        --namespace) namespace=${2:-}; shift 2 ;;
        --database) database=${2:-}; shift 2 ;;
        --username) username=${2:-}; shift 2 ;;
        *) usage ;;
    esac
done

[[ ${EUID} -eq 0 ]] || fail "must run as root"
[[ -t 0 && -t 1 ]] || fail "requires an interactive terminal so the bootstrap secret is not logged"
[[ -n $bootstrap_cidr && -n $password_file ]] || usage
[[ $password_file == /run/* && -f $password_file && ! -L $password_file ]] || fail "password file must be a regular file below /run"
[[ $(stat -c '%U:%G:%a' "$password_file") == root:root:600 ]] || fail "password file must be root:root mode 0600"
[[ ! -e $env_file ]] || fail "$env_file already exists; refusing to rotate credentials or bootstrap state"
[[ ! -e $surreal_env && ! -L $surreal_env ]] ||
    fail "$surreal_env already exists without $env_file; refusing to rotate credentials (after an interrupted run, remove it and retry with the same password file)"
[[ -d $secret_dir && ! -L $secret_dir && $(stat -c '%U:%G:%a' "$secret_dir") == root:jarvis:750 ]] ||
    fail "$secret_dir must be a root:jarvis mode 0750 directory (run prepare-home-node.sh first)"
command -v openssl >/dev/null 2>&1 || fail "openssl is required"
command -v python3 >/dev/null 2>&1 || fail "python3 is required for CIDR validation"

python3 - "$bootstrap_cidr" <<'PY'
import ipaddress
import sys
network = ipaddress.ip_network(sys.argv[1], strict=False)
if not network.is_private or network.is_loopback or network.is_link_local:
    raise SystemExit("bootstrap CIDR must be an explicit private LAN range")
PY

db_password=$(<"$password_file")
[[ ${#db_password} -ge 32 && $db_password != *$'\n'* ]] || fail "scoped database password is malformed"
bootstrap_secret=$(openssl rand -hex 32)
bootstrap_hash=$(printf %s "$bootstrap_secret" | sha256sum | awk '{print $1}')
umask 077
tmp= secret_tmp=
trap 'rm -f -- ${tmp:+"$tmp"} ${secret_tmp:+"$secret_tmp"}' EXIT
secret_tmp=$(mktemp "$secret_dir/.surreal.env.XXXXXX")
tmp=$(mktemp /etc/jarvis/.core.env.XXXXXX)
printf 'JARVIS_SURREAL_PASSWORD=%s\n' "$db_password" > "$secret_tmp"
cat > "$tmp" <<EOF
JARVIS_ENVIRONMENT=production
JARVIS_LOG_JSON=true
JARVIS_BIND_ADDR=127.0.0.1:8080
JARVIS_SURREAL_ENDPOINT=127.0.0.1:8000
JARVIS_SURREAL_NAMESPACE=$namespace
JARVIS_SURREAL_DATABASE=$database
JARVIS_SURREAL_USERNAME=$username
JARVIS_AGENT_ENABLED=false
JARVIS_AGENT_CLAUDE_CODE_ENABLED=false
JARVIS_AGENT_WORKSPACE_ROOT=
JARVIS_API_UNIX_SOCKET=/run/jarvis-core/api.sock
JARVIS_BOOTSTRAP_SECRET_SHA256=$bootstrap_hash
JARVIS_BOOTSTRAP_ALLOWED_CIDRS=$bootstrap_cidr
JARVIS_AUTHENTICATED_RATE_PER_MIN=300
JARVIS_LLM_RATE_PER_MIN=20
JARVIS_LLM_PERSONA_PATH=/etc/jarvis/Jarvis.md
JARVIS_PRIVILEGED_BROKER_SOCKET=/run/jarvis-config-broker/broker.sock
JARVIS_AGENT_BUNDLE_PATH=/var/lib/jarvis/agents/current
JARVIS_LLM_PROVIDER=router
JARVIS_LLM_OLLAMA_CLOUD_BASE_URL=https://ollama.com/v1
JARVIS_LLM_HUGGINGFACE_BASE_URL=https://router.huggingface.co/v1
JARVIS_LLM_HUGGINGFACE_ROUTE=fastest
JARVIS_LLM_HUGGINGFACE_ROUTE_CHEAP=cheapest
JARVIS_LLM_HUGGINGFACE_ROUTE_HARD=preferred
JARVIS_LLM_HUGGINGFACE_CATALOG_PATH=/etc/jarvis/huggingface-catalog.json
JARVIS_LLM_MODEL=claude-sonnet-5
JARVIS_LLM_MODEL_HARD=claude-opus-5
JARVIS_LLM_MODEL_CHEAP=claude-haiku-4-5
JARVIS_LLM_OPENAI_MODEL=gpt-4o
JARVIS_LLM_OPENAI_MODEL_HARD=gpt-4o
JARVIS_LLM_OPENAI_MODEL_CHEAP=gpt-4o-mini
JARVIS_LLM_DEEPSEEK_MODEL=deepseek-chat
JARVIS_LLM_DEEPSEEK_MODEL_HARD=deepseek-reasoner
JARVIS_LLM_DEEPSEEK_MODEL_CHEAP=deepseek-chat
JARVIS_LLM_MONTHLY_SOFT_BUDGET_EUR=40
JARVIS_LLM_MONTHLY_BUDGET_EUR=50
JARVIS_LLM_REQUEST_HARD_CAP_EUR=5
EOF
chown root:jarvis "$tmp" "$secret_tmp"
chmod 0640 "$tmp" "$secret_tmp"
# The secret first: core.env is the marker that setup has completed.
mv -f -- "$secret_tmp" "$surreal_env"
mv -f -- "$tmp" "$env_file"
rm -f -- "$password_file"
trap - EXIT

# The raw secret is deliberately written once to the operator's terminal only.
printf '\nFIRST-OWNER BOOTSTRAP SECRET (show/store once; never paste into logs):\n%s\n\n' "$bootstrap_secret" >/dev/tty
echo "Core configuration: created $env_file with a verifier only and the database password in $surreal_env; Caddy reaches the API only through /run/jarvis-core/api.sock."
