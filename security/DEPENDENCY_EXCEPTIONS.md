# Dependency exceptions

`cargo audit` ignores the advisories below through `.cargo/audit.toml`. Each
exception has an expiry date and guards in
`scripts/ci/check-dependency-exceptions.sh`, which CI, the release workflow and
a weekly scheduled audit run. The weekly run fails 14 days before the expiry.
When a guard fails or the date passes, re-review the advisory instead of
extending it.

| Advisory | Crate | Expires | Guard |
|---|---|---|---|
| RUSTSEC-2026-0381 | webpki-roots 0.26.11 | 2027-01-31 | date, allowed versions |
| RUSTSEC-2026-0453 | surrealdb 2.x (affinitypool) | 2027-01-31 | date, `affinitypool` absent, surrealdb lines unchanged |
| RUSTSEC-2026-0454 | surrealdb-core (reblessive 0.4.3) | 2027-01-31 | date, surrealdb lines unchanged |

## RUSTSEC-2026-0381 (webpki-roots 0.26.11)

`surrealdb` pulls 0.26.11 through `tokio-tungstenite`. That version is a shim
that re-exports webpki-roots 1.x. The guard allows only that shim and patched
1.x releases, and fails when webpki-roots leaves the lockfile.

## RUSTSEC-2026-0453 (surrealdb, affinitypool)

The use-after-free sits in the embedded key-value engines that use
`affinitypool`. Core builds `surrealdb` with `default-features = false` and
only `protocol-ws` and `rustls`, so `affinitypool` is not in `Cargo.lock` and
the affected code is not compiled. Patched in surrealdb 3.3.0. The guard
fails if `affinitypool` enters the lockfile, the root `surrealdb` line changes
or a workspace member declares `surrealdb` other than `workspace = true`.

## RUSTSEC-2026-0454 (surrealdb-core, reblessive 0.4.3)

`reblessive` is compiled in and drives the query parser inside
`surrealdb-core`. Core never uses reblessive types itself, and connects only
through the remote WebSocket engine, never a local `Datastore`. Triggering the
unsound `Send`/`Sync` needs code that copies driver futures or moves non-`Send`
state across threads: local API misuse, not crafted input. No patched 2.x or
3.x release exists; the fix is surrealdb-core 4.0.0. The guards are the same
as for RUSTSEC-2026-0453.

Re-reviewed 2026-12-13: `affinitypool` is still absent, the surrealdb lines
are unchanged and Core still has no local `Datastore`. No patched 2.x release
exists, and the upgrade to 3.3/4.0 waits for an off-host backup, so both
exceptions now expire with RUSTSEC-2026-0381 on 2026-12-31.

Extended once on 2026-12-13, by owner decision, to 2027-01-31: the owner
decided to upgrade to SurrealDB 4.1 now with a verified local backup, and that
upgrade (client and server together, with a data conversion) removes the two
surrealdb exceptions and is expected to remove RUSTSEC-2026-0381 too; the
upgrade PR must confirm that with `cargo tree`. The guards are unchanged. No further extension without a new
owner decision.

These exceptions cover the Core client only. The SurrealDB 2.6.5 server is
affected by both advisories until it runs 4.0.0 or later.
