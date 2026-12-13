#!/usr/bin/env bash
# Throwaway probe: replay the migration test's from_eighteen path on 4.1
# SurrealKV over HTTP, which reports every statement's own status.
set -euo pipefail
image=surrealdb/surrealdb@sha256:815b6c5014bba3d4056cceae3f2cd5bfe0264fb55033ee2298978a190b91d56e
docker run -d --name arr -p 127.0.0.1:18000:8000 --tmpfs /data:mode=1777 -e SURREAL_USER=root -e SURREAL_PASS=root "$image" start --bind 0.0.0.0:8000 surrealkv:/data/jarvis.db >/dev/null
for _ in $(seq 1 30); do curl -fsS http://127.0.0.1:18000/health >/dev/null 2>&1 && break; sleep 1; done
qn() { curl -sS -u root:root -H 'Accept: application/json' -H 'surreal-ns: p' --data-binary @- http://127.0.0.1:18000/sql; echo; }
q() { curl -sS -u root:root -H 'Accept: application/json' -H 'surreal-ns: p' -H "surreal-db: $1" --data-binary @- http://127.0.0.1:18000/sql; echo; }
echo 'DEFINE NAMESPACE p;' | curl -sS -u root:root -H 'Accept: application/json' --data-binary @- http://127.0.0.1:18000/sql >/dev/null
apply() { # db file
    local out
    out=$(q "$1" < "$2")
    if jq -e 'all(.[]; .status == "OK")' <<< "$out" >/dev/null; then echo "OK ${2##*/}"; else
        echo "FAILED ${2##*/}"; jq -c 'to_entries[] | select(.value.status != "OK") | {i: .key, result: (.value.result | tostring | .[0:500])}' <<< "$out" | head -8
    fi
}
twenty="['P1','P2','P3','P4','P5','P6','P7','P8','P9','P10','P11','P12','P13','P14','P15','P16','P17','P18','P19','P20']"
{
  echo '## Migration replay on 4.1 SurrealKV'
  echo '```'
  printf 'DEFINE DATABASE e;' | qn >/dev/null
  for f in schema/surreal/00{0,1}[0-8]_*.surql schema/surreal/0009_*.surql; do [[ $f == *0019* ]] || apply e "$f"; done 2>&1 | grep -v '^OK' || true
  echo "schema at: $(echo 'SELECT VALUE version FROM schema_version:baseline;' | q e | jq -c '.[0].result')"
  echo "CREATE roadmaps SET id = '0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b', title = 'Plan', description = NONE, phases = $twenty, revision = 1, created_at = time::now(), updated_at = time::now();" | q e | jq -c '[.[] | .status]'
  for f in schema/surreal/0019_*.surql schema/surreal/002*.surql; do apply e "$f"; done
  echo '--- 0027 statements one by one, no transaction, on a fresh 26 copy'
  printf 'DEFINE DATABASE f;' | qn >/dev/null
  for f in schema/surreal/00{0,1}*.surql schema/surreal/002[0-6]_*.surql; do apply f "$f" >/dev/null; done
  echo "CREATE roadmaps SET id = '0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b', title = 'Plan', description = NONE, phases = $twenty, revision = 1, created_at = time::now(), updated_at = time::now();" | q f | jq -c '[.[] | .status]'
  grep -v '^BEGIN\|^COMMIT\|^--\|^$' schema/surreal/0027_usage_routing.surql | q f | jq -c 'to_entries[] | {i: .key, s: .value.status, r: (.value.result | tostring | .[0:200])}'
  echo '```'
} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
docker rm -f arr >/dev/null
