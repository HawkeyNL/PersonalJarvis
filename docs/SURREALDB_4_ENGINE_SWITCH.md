# SurrealDB 4 engine switch (schema 27)

Core releases from schema 27 on talk to SurrealDB 4.1.0 and keep their data
in SurrealKV. Home Nodes installed earlier run SurrealDB 2.6.5 on RocksDB. The
4.x server cannot open a 2.x RocksDB store and the 4.x SDK refuses a 2.x
server, so the database, its image and Core change together in one
`jarvis update --migrate`.

## Install order

1. Install the release that adds migration contract version 2 to the updater
   (it can stage an engine switch but performs none).
2. Then install the schema 27 release with `sudo jarvis update --migrate vX.Y.Z`.

Updaters from before step 1 read the schema 27 release as an unsupported
transition and refuse it. The schema 27 release converts only from schema 26
as released and only from the official 2.6.5 image digest to the 4.1.0 digest
named in its `release.json`.

## What `--migrate` does

The candidate's own `update-core-release` runs the switch with the
`surrealdb-engine-migrate` helper and the `surrealdb-compose.yml` shipped in
the release. Both are checksum-bound and root-owned.

1. **Preflight**, before anything stops: the configured image and the running
   container are the 2.6.5 digest, the compose file starts RocksDB, both
   images are present (they are pulled from Docker Hub if missing), there is
   no leftover switch, and there is free space for about four times the
   database size (five when the backups live on the same filesystem).
2. **Cold snapshot** with `schema-backup create`, which stops Core and
   SurrealDB. The config and Codex brokers stop as well.
3. **Convert** a copy of the snapshot, never the live tree. The old image
   opens the copy without network or credentials, redefines the nine
   length-bounded array fields (see below) and exports. One known 2.6.5
   export defect is corrected: the `checkpoint` field of `coding_sessions`
   loses its `FLEXIBLE` keyword. Exactly that one line may change, otherwise
   the conversion stops. The new image imports into an empty SurrealKV store.
   The per-table row counts, the schema version and the Core database user
   must match. Any failure discards the new store.
4. **Switch**: the `SURREALDB_IMAGE` line in `/etc/jarvis/surrealdb.env` and
   the compose file are replaced. The old RocksDB tree moves to
   `/var/lib/jarvis/.surrealdb-rocksdb-<txn>`, and the new store takes its
   place.
5. **Activate** the release. Core applies schema 0027 on first start.
6. **Commit** the snapshot.

If anything fails before the commit, the updater restores the previous
configuration, the snapshot, the previous release and its units, and restarts
the services. The data goes back first: the RocksDB tree that was moved aside
was cold and never opened again, so it is renamed back without a copy. The
saved image line and compose file are checked before anything moves and put
back after the data. The converted store is kept at
`/var/lib/jarvis/.surrealdb-converted-<txn>` for inspection.

If any restore step fails, including the snapshot restore, the updater stops
there and leaves every service stopped. This is on purpose: it never starts a
database it could not verify. Follow "If the updater itself was killed" below.

There is no engine rollback after a successful commit. To go back after that,
you need a new release or a restore from a backup made with the old image.

### Bounded arrays

SurrealDB 2.x reads `array<T, N>` as "at most N elements", but 4.x reads it as
"exactly N". Schema 0027 redefines those fields as unbounded arrays with an
explicit `array::len($value) <= N` assertion. The conversion applies the same
statements to its 2.x copy before the export, so stored arrays that are
shorter import unchanged.

## What stays on disk

The updater keeps these after a successful switch. Remove them yourself once
Core has run well for a while:

- `/var/lib/jarvis/.surrealdb-rocksdb-<txn>`: the old RocksDB store;
- `/etc/jarvis/surrealdb.env.v2-<txn>` and
  `/opt/jarvis/surrealdb/docker-compose.yml.v2-<txn>`: the previous
  configuration (the env copy holds the root password, root-only 0600);
- `/var/backups/jarvis-migrations/<txn>`: the cold snapshot and the
  conversion's root-only import log.

## If the updater itself was killed

A failure inside the updater is restored automatically. A killed updater
process, for example after a power loss, leaves the switch half done. Use the
transaction id of the newest directory in `/var/backups/jarvis-migrations`
that has no `committed` file:

```bash
sudo /opt/jarvis/releases/vX.Y.Z/surrealdb-engine-migrate restore txn.XXXXXXXX
sudo /opt/jarvis/releases/vX.Y.Z/schema-backup restore txn.XXXXXXXX
readlink -f /opt/jarvis/current
```

The first command stops Core and SurrealDB, renames the untouched RocksDB
tree back (also after a switch that stopped between its two renames), and then
puts the previous env and compose file back. The second command puts the
snapshot back as the live database as well; it is a second copy of the same
data. If it fails for lack of space and the first command succeeded, the
renamed RocksDB tree is the original data and you may go on. If
`/opt/jarvis/current` still points at the previous release,
start `jarvis-surrealdb`, `jarvis-config-broker` and `jarvis-core`. If it
already points at the new release, the previous release and units still need
restoring. That case is not automated: keep every tree and do not delete
anything.

## Backups

`jarvis-backup` archives hold an export made with the image that ran at the
time. An archive from before the switch restores only into SurrealDB 2.6.5.
Run `sudo systemctl start jarvis-backup.service` right after the switch, so
that the newest archive matches the new image.

## Tests

- `deploy/systemd/tests/test-surrealdb-engine-migrate.sh` runs the real
  conversion in CI. It seeds a 2.6.5 RocksDB store at schema 26, switches it
  to 4.1.0 SurrealKV, and checks the rows, the bytes, the nested checkpoint
  keys, sign-in for root and the Core user, and schema 0027. It then restores
  to 2.6.5. It also injects three failures: a broken export, an import killed
  midway and a lost row.
- `deploy/systemd/tests/test-update-core-release.sh` drives the updater's
  version 2 path with a stub helper. It covers preflight, conversion, switch
  and activation failures, each of which must restore everything.
