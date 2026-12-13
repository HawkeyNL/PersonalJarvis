#!/usr/bin/env bash
# Throwaway probe: how SurrealDB 4.1 treats redefining a bounded array field
# that has an element definition (schema 0018 roadmaps.phases).
set -euo pipefail
image=surrealdb/surrealdb@sha256:815b6c5014bba3d4056cceae3f2cd5bfe0264fb55033ee2298978a190b91d56e
docker run -d --name arr -p 127.0.0.1:18000:8000 -e SURREAL_USER=root -e SURREAL_PASS=root "$image" start --bind 0.0.0.0:8000 memory >/dev/null
for _ in $(seq 1 30); do curl -fsS http://127.0.0.1:18000/health >/dev/null 2>&1 && break; sleep 1; done
qn() { curl -sS -u root:root -H 'Accept: application/json' -H 'surreal-ns: p' --data-binary @- http://127.0.0.1:18000/sql; echo; }
q() { curl -sS -u root:root -H 'Accept: application/json' -H "surreal-ns: p" -H "surreal-db: $1" --data-binary @- http://127.0.0.1:18000/sql; echo; }
echo 'DEFINE NAMESPACE p;' | curl -sS -u root:root -H 'Accept: application/json' --data-binary @- http://127.0.0.1:18000/sql >/dev/null
base="DEFINE TABLE r SCHEMAFULL; DEFINE FIELD phases ON r TYPE array<string, 20> ASSERT array::len(array::distinct(\$value)) = array::len(\$value); DEFINE FIELD OVERWRITE phases.* ON r TYPE string ASSERT string::len(\$value) >= 1;"
relax="DEFINE FIELD OVERWRITE phases ON r TYPE array<string> ASSERT array::len(\$value) <= 20;"
kid="DEFINE FIELD OVERWRITE phases.* ON r TYPE string ASSERT string::len(\$value) >= 1;"
test="INFO FOR TABLE r; CREATE r:1 SET phases = ['a', 'b'];"
run() { # name sql
    local db=$1; shift
    echo "### $db"
    printf 'DEFINE DATABASE %s;' "$db" | qn >/dev/null
    printf '%s' "$base" | q "$db" | jq -c '[.[] | .status]'
    printf '%s' "$*" | q "$db" | jq -c '[.[] | {status, result: (.result | tostring | .[0:400])}]'
    printf '%s' "$test" | q "$db" | jq -c '.[] | {status, result: (.result | tostring | .[0:600])}'
}
{
  echo '## Bounded array probe'
  echo '```'
  run a "$relax"
  run b "$relax $kid"
  run c "BEGIN TRANSACTION; $relax $kid COMMIT TRANSACTION;"
  run d "REMOVE FIELD phases.* ON r; REMOVE FIELD phases ON r; DEFINE FIELD phases ON r TYPE array<string> ASSERT array::len(\$value) <= 20; $kid"
  run e "DEFINE FIELD OVERWRITE phases ON r TYPE array<string, 20>;"
  run f "ALTER FIELD phases ON r TYPE array<string>;"
  echo "### no element definition"
  printf 'DEFINE DATABASE g;' | qn >/dev/null
  printf '%s' "DEFINE TABLE r SCHEMAFULL; DEFINE FIELD phases ON r TYPE array<string, 20>; $relax $test" | q g | jq -c '.[] | {status, result: (.result | tostring | .[0:400])}'
  twenty="['p1','p2','p3','p4','p5','p6','p7','p8','p9','p10','p11','p12','p13','p14','p15','p16','p17','p18','p19','p20']"
  echo "### h: populated, change kind in a transaction"
  printf 'DEFINE DATABASE h;' | qn >/dev/null
  printf '%s' "$base CREATE r:1 SET phases = $twenty;" | q h | jq -c '[.[] | .status]'
  printf '%s' "BEGIN TRANSACTION; $relax $kid COMMIT TRANSACTION;" | q h | jq -c '.[] | {status, result: (.result | tostring | .[0:600])}'
  printf '%s' "$test" | q h | jq -c '.[] | {status, result: (.result | tostring | .[0:300])}'
  echo "### h2: populated, change kind without a transaction"
  printf 'DEFINE DATABASE h2;' | qn >/dev/null
  printf '%s' "$base CREATE r:1 SET phases = $twenty;" | q h2 | jq -c '[.[] | .status]'
  printf '%s' "$relax" | q h2 | jq -c '.[] | {status, result: (.result | tostring | .[0:600])}'
  echo "### i: populated, identical redefinition"
  printf 'DEFINE DATABASE i;' | qn >/dev/null
  printf '%s' "DEFINE TABLE r SCHEMAFULL; $relax $kid CREATE r:1 SET phases = ['a'];" | q i | jq -c '[.[] | .status]'
  printf '%s' "BEGIN TRANSACTION; $relax $kid COMMIT TRANSACTION;" | q i | jq -c '.[] | {status, result: (.result | tostring | .[0:600])}'
  echo '```'
} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
docker rm -f arr >/dev/null
