#!/usr/bin/env bash
# Guards for the cargo-audit exceptions in .cargo/audit.toml; see
# security/DEPENDENCY_EXCEPTIONS.md. CI, the release workflow and the weekly
# scheduled audit all run this script.
#
# Usage: check-dependency-exceptions.sh [warn-days]
# With warn-days, the expiry check fails that many days early, so the weekly
# run flags an expiry before it breaks every PR.
set -euo pipefail

expires=2026-12-31
warn_days=${1:-0}
[[ $warn_days =~ ^[0-9]+$ ]] || { echo "warn-days must be a number" >&2; exit 2; }
deadline=$(date -u -d "+${warn_days} days" +%F)

# RUSTSEC-2026-0381 (webpki-roots 0.26.11 shim) and RUSTSEC-2026-0453/0454
# (surrealdb 2.x local engine, reblessive) share this date.
if ! test "$deadline" \< "$expires"; then
  echo "dependency exceptions expire on $expires: re-review security/DEPENDENCY_EXCEPTIONS.md" >&2
  exit 1
fi
if grep -q '^name = "affinitypool"$' Cargo.lock; then
  echo "affinitypool is locked: the RUSTSEC-2026-0453 exception no longer holds" >&2
  exit 1
fi
if ! grep -qxF 'surrealdb = { version = "2.6.5", default-features = false, features = ["protocol-ws", "rustls"] }' Cargo.toml; then
  echo "surrealdb changed: re-review RUSTSEC-2026-0453/0454" >&2
  exit 1
fi
if git grep -nE '^\s*surrealdb\b|\.surrealdb\]' -- '*Cargo.toml' ':!Cargo.toml' | grep -v 'surrealdb.workspace = true$'; then
  echo "a workspace member overrides surrealdb: re-review RUSTSEC-2026-0453/0454" >&2
  exit 1
fi
# A renamed dependency, a quoted key or a direct surrealdb-core dependency
# would bypass the check above and could bring the local engine back.
if git grep -nE "package\s*=\s*[\"']surrealdb(-core)?[\"']|^\s*[\"']surrealdb[\"']\s*[.=]|^\s*[\"']?surrealdb-core[\"']?\s*[.=]|\.\s*[\"']surrealdb[\"']\s*\]|\.\s*[\"']?surrealdb-core[\"']?\s*\]" -- '*Cargo.toml'; then
  echo "surrealdb is renamed or surrealdb-core is a direct dependency: re-review RUSTSEC-2026-0453/0454" >&2
  exit 1
fi
versions=$(grep -A1 '^name = "webpki-roots"$' Cargo.lock | grep '^version')
if grep -Evq '^version = "(0\.26\.11|1\.0\.[1-9][0-9]+|1\.[1-9][0-9]*\.[0-9]+)"$' <<< "$versions"; then
  echo "webpki-roots outside the RUSTSEC-2026-0381 exception" >&2
  exit 1
fi
