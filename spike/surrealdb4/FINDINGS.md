# SurrealDB 2.6.5 to 4.1 spike: findings

Throwaway, CI only, never merged. Evidence: the job summaries of the
`SurrealDB 4 spike` workflow on this branch (`scripts/ci/surrealdb4-spike.sh`
and the SDK probe in `spike/surrealdb4`), final run 49161305873.

Images: 2.6.5 `sha256:d653f6c8…6011` (reports 2.6.5), 4.1.0
`sha256:815b6c5014bba3d4056cceae3f2cd5bfe0264fb55033ee2298978a190b91d56e`
(reports 4.1.0; re-check with `docker buildx imagetools inspect` when pinning),
3.3.5 `sha256:3db515b8…f1ad4b9`.

## Results

| Item | Result | Consequence |
|---|---|---|
| Single-hop import of a 2.6.5 `export --v3` into 4.1 SurrealKV | **Works after one fix.** As written, the import fails: 2.6.5's `--v3` export writes `coding_sessions.checkpoint` (the one flexible field, from 0010) **without `FLEXIBLE`**, so 4.1 refuses the nested checkpoint keys ("Found field 'checkpoint.files', but no such field exists"). With exactly that line changed to `TYPE option<object> FLEXIBLE`, the import succeeds, per-table counts are equal and every fixture table is row-for-row identical (HTTP JSON). | The converter normalises exactly that one line (exactly one match, diff limited to it), like `normalize_export` in jarvis-backup. |
| Two hops via 3.3.5 | Not needed, and **unsafe**: 3.3.5 import fails on the same field and its export then silently lacks every `coding_sessions` row; the 4.1 import of that export reports success. | No two-hop fallback. Equal counts stay mandatory. |
| Import atomicity | 4.1 `import` is **not atomic**: a failed import leaves the rows written before the error. | Import only into a fresh store; discard it on any failure. |
| EDITOR user and passhash | `DEFINE USER … PASSHASH '$argon2id…' ROLES EDITOR` survives. HTTP sign-in and SDK 4.1 `Database` sign-in work, a wrong password is refused, and the EDITOR reads `schema_version` (26) and writes. | None. |
| Typed data across the import | bytes (incl. 0x00/0xFF), nanosecond datetimes, duration, decimal (exact text), float, uuid, NULL, nested NULL, record links (followable), record keys with spaces and array keys, unicode, and a 2^53+1 integer in the flexible object are identical. UNIQUE indexes are rebuilt and enforced; the bytes index is used (EXPLAIN: IndexScan). | None. |
| 4.1 CLI | Subcommands: `start import export version sql is-ready` (alias `isready`) `validate fix mcp`. **`v2` and `upgrade` are gone.** `export`/`import`/`sql` take `-e/--endpoint`, `-u/--username`, `-p/--password`, `--auth-level`, `--namespace`, `--database`; `sql` keeps `--json`, `--hide-welcome`; `start` keeps `--unauthenticated`, `--bind`, and still accepts 2.x-style `--user/--pass`. `sql --json --auth-level root` with root from `SURREAL_USER`/`SURREAL_PASS` in the container env prints `[[{"n":1}]]`, the shape jarvis-backup parses. | Existing invocations keep working; jarvis-backup's 2.x import error classes still need updating. |
| `INFO FOR DB` shape | Object with `tables` (map), `users`, `accesses`, `analyzers`, `apis`, `buckets`, `configs`, `extensions`, `functions`, `models`, `params`, `sequences`, `types` and `compatibility: 4`. `.[0].tables \| keys` works. | `table_counts` and Core's `schema_version()` work unchanged. |
| `start memory` under 4.1 | `start memory` and `start --unauthenticated memory` start and accept writes; the log says "in-memory only (no persist path)". No persist setting is needed. | CI memory servers and the jarvis-backup restore container keep their flags. |
| Namespace creation | `USE NS` on a missing namespace errors. New instances create a default `main`/`main`. | As planned: DEFINE NS/DB in Rust test fixtures and before `import`. |
| Schema chain on fresh 4.1 | Unmodified 0010 fails ("FLEXIBLE must be specified after TYPE"); with `TYPE option<object> FLEXIBLE` all 26 files apply as a database EDITOR; `schema_version` = 26. | As planned (PR-2). |
| Guard-row conflict (schema 0022) | Two overlapping transactions on SurrealKV: without the guard both commit; with it exactly one aborts ("Transaction write conflict. This transaction can be retried"). The 4.1 **memory** engine detects it too. | The jobs guard-row test can run on SurrealKV (or memory). |
| SDK 4.1 dependency tree | Workspace with `surrealdb = "=4.1.0"`, `default-features = false, features = ["protocol-ws"]`: `surrealdb-core`, `reblessive`, `affinitypool`, `webpki-roots 0.26`, `surrealdb-syn` and `aws-lc-rs` are absent; only `webpki-roots 1.0.12` remains. **`cargo audit` with no ignore list exits 0** (informational unmaintained/unsound warnings only). | All three exceptions can be removed in PR-2. |
| Serde bridge, bind side | `.bind(SerdeWrapper(bindings))` (public in `surrealdb::types`) works for Core's binding shapes, including `#[serde(flatten)] serde_json::Value` + `serde_bytes` + `RecordId`: bytes stay bytes, `None` becomes NONE, the record id stays a record. JSON `null` becomes NULL, which `option<T>` refuses; mapping top-level NULL to NONE in the helper fixes it. A datetime string is not coerced into a `datetime` field without `<datetime>` (Core already casts). `SerdeWrapper` needs `Serialize + DeserializeOwned`; binding-only structs need `Deserialize` too, or go through `serde_json::Value` (bytes then need `<bytes>`, which accepts a number array). Binding `Value::None` is refused ("Invalid variables type"): skip `.bind` without variables. | Feasible in the store helpers. |
| Serde bridge, take side | `T::deserialize(Value)` fails for `time::serde::rfc3339` ("invalid type: datetime"). `serde_json::from_value(value.into_json_value())` round-trips exactly: nanosecond RFC 3339 datetimes, bytes as number arrays (`serde_bytes` accepts them), decimals as exact strings (`rust_decimal` serde-str), record ids as `table:key` text, NONE as null/absent. | Take via `into_json_value` + `serde_json`. |
| Unknown table | `SELECT` on a missing table errors on 4.1 (2.6.5 returns `[]`). | Known (B4); keep the `INFO FOR DB` check. |
| WebSocket keepalive | One SDK 4.1 connection idle for 200 s then queries fine (the SDK pings every 5 s). | No change. |
| Reconnect | After `docker restart` of the server the same SDK client recovers in about 0.65 s, replays auth and ns/db, and reads data. | No reconnect code needed. |
| Re-applying 0026 on a migrated store | Fails ("The field 'id' already exists"); Core skips it at `schema_version` 26. | None. |
| On-disk layout and size | SurrealKV directory: `LOCK`, `wal/`, `sstables/`, `vlog/`, `manifest/` with numbered files. The WAL preallocates about 32 MiB, so a tiny database is 33 MiB on disk (RocksDB: 236 KiB). | `schema-backup.sh validate_tree` must accept these names; add 32 MiB per store copy to the disk budget (PR-3). |

## Plan changes these findings force

1. Converter: restore `FLEXIBLE` on the `checkpoint` definition in the `--v3`
   export (exactly one line) before importing; no two-hop fallback.
2. Converter: import only into a fresh store and discard it on failure;
   equal per-table counts stay mandatory.
3. Store helpers: bind via `SerdeWrapper` plus NULL→NONE, take via
   `into_json_value` plus `serde_json`; skip `.bind` without variables.
4. 4.1.0 stays the target: no 4.1 blocker, so no fallback to 4.0.2.
