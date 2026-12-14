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
   container are the 2.6.5 digest, the compose file is byte for byte the
   RocksDB one every earlier release installed, both images are present (they
   are pulled from Docker Hub if missing), there is no leftover switch, and
   there is free space. An export can be several times the store size, so
   preflight assumes three times and asks for about ten times the database
   size plus 1 GiB when the backups share the database's filesystem. While
   the conversion writes, it stops as soon as free space on that filesystem
   falls below 1 GiB, because other services share it.
2. **Cold snapshot** with `schema-backup create`, which stops Core and
   SurrealDB. The config and Codex brokers stop as well.
3. **Convert** a copy of the snapshot, never the live tree. The old image
   opens the copy without network or credentials, redefines the nine
   length-bounded array fields (see below) and exports. One known 2.6.5
   export defect is corrected: the `checkpoint` field of `coding_sessions`
   loses its `FLEXIBLE` keyword. Exactly that one line may change, otherwise
   the conversion stops. The new image imports into an empty SurrealKV store.
   The per-table row counts, the indexes, the schema version and the Core
   database user must match, and the new engine must stop cleanly (exit code
   0, not killed for memory). Any failure discards the new store.
4. **Switch**: the data moves first. The old RocksDB tree moves to
   `/var/lib/jarvis/.surrealdb-rocksdb-<txn>` and the new store takes its
   place. Only then are the `SURREALDB_IMAGE` line in
   `/etc/jarvis/surrealdb.env` and the compose file replaced. A stop at any
   point therefore leaves the old image on the new store or on no store, and
   never lets 4.1 open the original RocksDB tree.
5. **Activate** the release. Core applies schema 0027 on first start.
6. **Commit** the snapshot.

If anything fails before the commit, the updater restores the previous
configuration, the snapshot, the previous release and its units, and restarts
the services. The saved image line and compose file are checked before
anything moves and go back first, so here too the new image never meets the
original RocksDB tree. Then the RocksDB tree that was moved aside goes back:
it was cold and never opened again, so it is renamed back without a copy. The
saved copies are deleted only at the end, so running the restore again after
a stop still finds them. The converted store is kept at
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
process, for example after a power loss, can leave the switch half done. Use
the transaction id of the newest directory in `/var/backups/jarvis-migrations`
that has no `committed` file, and the release that was being installed
(`vNEW`) and the one before it (`vOLD`).

**First check which release is active.** Nothing below may run before this.

```bash
readlink -f /opt/jarvis/current
```

**It points at `vNEW`.** The updater was killed after activation started,
or while it was restoring. Recover forward only if all of these hold: the
switch is still in place (the moved RocksDB tree and both saved copies
exist), the running database is the 4.1.0 image, and Core is ready.

```bash
sudo test -d /var/lib/jarvis/.surrealdb-rocksdb-txn.XXXXXXXX
sudo test -f /etc/jarvis/surrealdb.env.v2-txn.XXXXXXXX
sudo test -f /opt/jarvis/surrealdb/docker-compose.yml.v2-txn.XXXXXXXX
sudo docker ps --filter label=com.docker.compose.project=jarvis-surrealdb --format '{{.Image}}'
curl -fsS http://127.0.0.1:8080/readyz
```

The image must be the `to_image` digest in `/opt/jarvis/releases/vNEW/release.json`.
A killed restore can leave `vNEW` active on the old engine and data, and
Core may still report ready; committing then would lock in the wrong engine.
If every check passes, commit the snapshot and keep the retained trees until
Core has run well for a while:

```bash
sudo /opt/jarvis/releases/vNEW/schema-backup commit txn.XXXXXXXX
```

If any check fails, going back is not automated: stop `jarvis-core`, keep
every tree and do not delete anything.

**It points at `vOLD`.** Put the old engine back:

```bash
sudo /opt/jarvis/releases/vNEW/surrealdb-engine-migrate restore txn.XXXXXXXX
sudo /opt/jarvis/releases/vNEW/schema-backup restore txn.XXXXXXXX
sudo /opt/jarvis/releases/vOLD/manage-systemd-units check-installed /opt/jarvis/releases/vOLD
```

The first command stops Core and SurrealDB, puts the previous env and compose
file back and then renames the untouched RocksDB tree back, also after a
switch that stopped between its two renames. It refuses a committed switch.
You can usually run it again if it stops. It refuses when a stop left both
the database directory and `.surrealdb-converted-<txn>` (the boot recreates
an empty database directory): the original tree is then still safe at
`.surrealdb-rocksdb-<txn>`; keep every tree and inspect them. The second
command puts the snapshot back as the live database as well; it is a second
copy of the same data. If the updater was killed while it took the snapshot
(the transaction has no `complete` file), the live tree was never touched:
skip this command. It refuses a second run once it has started (it leaves
`/var/lib/jarvis/.surrealdb-failed-<txn>`), and a stop between its own two
renames needs the same inspection: keep both trees. If it fails for lack of
space and the first command succeeded, the renamed RocksDB tree is the
original data and you may go on.

The third command checks the systemd units. If the updater was killed after
it installed the new release's units but before it switched `current`, they
belong to `vNEW`, and their backup in `/run/jarvis-systemd-rollback.*` is gone
after a power loss. Then install the units of `vOLD` again and check them:

```bash
backup=$(sudo mktemp -d /run/jarvis-systemd-rollback.XXXXXXXX)
sudo /opt/jarvis/releases/vOLD/manage-systemd-units install /opt/jarvis/releases/vOLD "$backup"
sudo /opt/jarvis/releases/vOLD/manage-systemd-units check-installed /opt/jarvis/releases/vOLD
```

Finally start `jarvis-surrealdb`, `jarvis-config-broker` and `jarvis-core`.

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
  to 2.6.5. Every length-bounded array field holds fewer elements than its
  bound. It also injects four failures: a broken export, an import killed
  midway, a lost row and a kill of the switch between its two data renames.
- `deploy/systemd/tests/test-update-core-release.sh` drives the updater's
  version 2 path with a stub helper. It covers preflight, conversion, switch,
  unit install and activation failures, each of which must restore
  everything. Not yet covered: a failing engine restore and a refusal before
  the unit install.
