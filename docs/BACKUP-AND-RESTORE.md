# Backing up and restoring a store

A logpress store is a directory of SQLite databases in WAL mode. That makes it
easy to back up correctly and easy to back up wrongly, and the difference is not
visible until you try to read the backup.

Two things in this document will cost you data if you skip them:

- **`cp -r` on a running store does not produce a usable backup.** In WAL mode,
  committed data lives in the `-wal` sidecar until something folds it back in,
  and nothing in a running agent ever does for a day file. Copying the `.db`
  alone can produce a file that does not contain the table, never mind the rows.
- **Starting an agent on a restored store deletes it**, under the default
  30-day retention, because a restored store's events carry the dates they were
  logged with rather than today's. This is not hypothetical; it is reproduced
  below, and it takes milliseconds.

## What is in a data directory

`logpress stats --data <dir>` will tell you what a directory holds. This is what
the files are:

| File | What it is | Back it up? |
|---|---|---|
| `meta.db` | Templates, the global dictionary, attribute keys, zstd dictionaries, minute rollups, sender credentials, and the version stamps. Global and irreplaceable. | **Yes — mandatory** |
| `logs-YYYYMMDD.db` | One day's sealed blocks. The bulk of the bytes. | **Yes** |
| `meta.db-wal`, `logs-*.db-wal` | SQLite write-ahead logs. May hold committed data that is not yet in the `.db`. | Only as part of a consistent copy — see below |
| `meta.db-shm` | Shared-memory index for the WAL. Regenerated on open. | No |
| `wal.log` | The *ingest* write-ahead log — a different thing from SQLite's. Holds acknowledged batches not yet sealed into a block, roughly one block's worth. | Only for a live-host copy; never for an archive |
| `lock` | `flock` target that stops two writers sharing a directory. Zero bytes. | No |
| `query-cache/` | Cached query answers under a size cap. Thrown away by retention anyway. | No |

The split is deliberate: templates and attribute key ids are global and must
survive restarts so ids never renumber, while blocks are the bulk and want to
age out a whole file at a time. Retention is `rm logs-20260818.db`, not a
`DELETE` that leaves the file the same size.

**`meta.db` is not optional.** A directory holding only day files is not a
store. Restoring one and pointing the agent at it reports `no store here yet —
nothing has been ingested`, and the blocks in those day files are unreachable:
the ids inside them are positions in tables that live in `meta.db`.

## Why `cp` on a live store is not safe

Not a matter of taste. In WAL mode a committed transaction is durable in the
`-wal` file and may not be in the `.db` for a long time — for a day file, never,
because the only truncating checkpoint the agent performs runs on a *staging*
file during day-file creation, before the file has its real name and before any
block exists (`build_day_file` in `crates/store/src/lib.rs`). Blocks go
into the day file's WAL afterwards and nothing folds those in. That is
deliberate: it is what keeps a killed agent's events recoverable from the
sidecar.

Demonstrated with a WAL database holding 1,000 committed rows, its connection
still open, autocheckpoint off — which is the shape a running agent's day file
is in:

```
wal size on disk: 28872
db  size on disk: 4096

onlydb.db      rows = ERROR no such table: t     <- copied the .db alone
withwal.db     rows = 1000                       <- copied .db + -wal + -shm
proper.db      rows = 1000                       <- SQLite's online backup API
```

The `.db` copied on its own did not merely lose rows. It did not contain the
schema. All 1,000 rows and the `CREATE TABLE` were in the 28 KB sidecar.

Copying the sidecars too got the right answer here, and it is still not a
procedure to rely on: `cp` walks the files one at a time, and a writer that
commits between the `.db` and the `-wal` leaves you a torn pair. It happened to
be consistent because nothing was writing during the copy.

## Backing up

Three ways, in increasing order of how much they ask of you.

### 1. Stop the agent, then copy the directory

The simplest correct answer, and the right one if a maintenance window is
available. On a clean shutdown SQLite checkpoints the write-ahead logs back into
the `.db` files, so the directory is self-consistent on disk. The `-wal` files
may still be present at zero length and the `-shm` files may survive entirely;
neither matters, and neither needs copying.

```sh
systemctl stop logpress
cp -a /var/lib/logpress /backup/logpress-$(date -u +%Y%m%dT%H%M%SZ)
systemctl start logpress
```

Verified against `bench/data/declared-store`, a cleanly closed 1.9 MB store:
`cp -a` of the whole directory, then `logpress verify` on the copy, reported
`agree yes` over 251,998 rows.

### 2. Online, with SQLite's own backup — no downtime

`VACUUM INTO` takes a read transaction and writes a consistent single-file copy,
sidecars folded in. It is safe against a live writer and needs no lock of yours.
One file at a time, and day files other than today's are immutable anyway.

```sh
SRC=/var/lib/logpress
DST=/backup/logpress-$(date -u +%Y%m%dT%H%M%SZ)
mkdir -p "$DST"
for f in "$SRC"/meta.db "$SRC"/logs-*.db; do
  sqlite3 "file:$f?mode=ro" "VACUUM INTO '$DST/$(basename "$f")'"
done
```

This is the procedure that was tested end to end below, though against an idle
store rather than one under live ingest — the safety against a concurrent writer
is SQLite's, not something measured here. The output needs no sidecars: each
file is complete on its own. It also compacts — `meta.db` went from 1,691,648 to
1,503,232 bytes with no loss.

The same online-backup machinery is what `sqlite3`'s `.backup` command uses; use
whichever you prefer, but do not substitute `cp`.

One caveat worth stating: the files are copied one at a time, so a day file
sealed *during* the loop may be missed and `meta.db` may be a few minutes newer
than the day files. For a log store that is almost always acceptable — the worst
case is a backup missing the most recent blocks, not an inconsistent one. If it
is not acceptable, use method 1 or 3.

### 3. A filesystem or volume snapshot

An atomic snapshot of the whole directory (LVM, ZFS, btrfs, a cloud disk
snapshot) captures `.db` and `-wal` at one instant, so the pair cannot be torn.
Restoring from one is a crash-consistent open: SQLite replays the WAL, which is
exactly what it does after a power cut. This is the only method that gets `meta.db`
and every day file at a single point in time.

**Not tested here** — there is no snapshot-capable volume in this repository's
test environment. The reasoning is SQLite's documented crash-recovery behaviour,
not a measurement.

## Restoring

The procedure, run against a real store:

```sh
systemctl stop logpress                     # nothing may hold the writer lock
rm -rf /var/lib/logpress                    # or move it aside
mkdir -p /var/lib/logpress
cp -a /backup/logpress-20260827T000000Z/. /var/lib/logpress/
chown -R logpress:logpress /var/lib/logpress
```

You need `meta.db` and the `logs-*.db` files you want. Do not restore `lock`,
`wal.log`, `query-cache/`, or any `-shm`: the first two belong to the process
that made them, and the rest is rebuilt.

Then check it **before** starting the agent, using commands that open the store
read-only and take no lock:

```sh
logpress --data /var/lib/logpress stats
logpress --data /var/lib/logpress verify --since 400d
```

`verify` decodes every block in the range and checks the minute counters against
a full scan, so it is also how a block that cannot be read back is found. On the
restored store it printed:

```
blocks read    1
rows scanned   251998
rows counted   251998
agree          yes
```

`reindex` is **not** needed after restoring a consistent backup. It takes the
writer lock and exists for a different problem — a store written before the
per-block summaries existed, or a crash between a block and its registry update.

### Watch the file names

Day files are found by scanning the directory for names matching exactly
`logs-<digits>.db` (`Store::day_stamps`). A stray file called
`logs-20251229.db` left in the data directory **will be adopted as a day file**.
Keep backups outside the data directory, and if you must stage one inside it,
give it a suffix — `logs-20251229.db.bak` is ignored, because the name must end
in `.db`.

### Restoring part of a store

Day files are independent of each other, so restoring a subset is legitimate and
needs no special handling. Tested by restoring `meta.db` alone, with every day
file dropped: the store opened, reported `day files 0`, and kept its 4 templates
and 5 attribute keys. `logpress count` still answered `total 251998` from the
minute rollups and said so plainly:

```
The blocks for part of this range have been deleted by retention.
The counts are exact -- the counters outlive the raw on purpose -- but
`logpress query` cannot show you the lines behind them.
```

That is the same state retention leaves behind, which is why nothing special is
needed to reach it. The minute counters live in `meta.db` and default to 365-day
retention precisely so they outlive the raw they summarise.

### The trap: retention deletes a restored store immediately

**Read this before starting the agent.**

Timestamps come from the data, not from the clock. A store restored from a
backup taken more than `retention.max_age_days` ago — 30 by default — holds day
files that are all older than the limit, so the first retention pass deletes
every one of them. The first pass runs on the agent's first tick, and
`retention_checked` is deliberately initialised one interval in the past so that
an agent which restarts frequently still reaches its first check. In practice
that means immediately.

Reproduced: a restored store whose only day files were dated 2023-11-14 and
2025-12-29, opened by `logpress run` on 2026-08-27 with default retention. Two
milliseconds after `listening`:

```
WARN logpress::store: retention is about to delete 2 of the 2 day file(s) in
  ...: 252048 event(s) dated 2023-11-14 to 2025-12-29, and nothing survives.
  retention.max_age_days chose them, on the first retention pass since this
  store was opened. If this directory was imported or restored, its events
  carry the dates they were logged with rather than today's, so retention reads
  all of them as expired. Set retention.max_age_days = 0 to keep data of any age.
INFO logpress::ingest::writer: retention removed 2 day file(s): [20231114, 20251229]
```

Both files were gone. The warning is loud and it is accurate, but it fires as
the deletion happens, not before it — by the time you read it in the journal the
`unlink` has run.

So, when restoring an archive rather than failing over to a recent backup:

```sh
LOGPRESS_RETENTION_MAX_AGE_DAYS=0 logpress --data /var/lib/logpress run ...
```

or set `retention.max_age_days = 0` in the config file before starting. Zero
disables the age limit; `retention.max_disk_bytes` is unset by default, so
disabling age leaves nothing expiring anything.

Note this only bites the **writer**. `stats`, `query`, `verify`, `count` and
`rate` open the store read-only and never run retention, which is why the
verification step above is safe to do first — and is the reason to do it first.

Retention is also not triggered by `ingest-file` or `reindex`: it runs from the
server's tick, so only `run` and `collector` expire anything. Confirmed by
ingesting into a restored store with `ingest-file` and observing both stale day
files still present afterwards.

## The upgrade flag day

This is the part with no procedure, because there is no migration in the tree.

A store records two version stamps in `meta.db`, and `Store::stamp_versions`
refuses to open one for writing if either differs from the running build — **in
either direction**. Not "older is upgraded"; not "newer is rejected". Different
is refused.

| Stamp | Today | Defined at |
|---|---|---|
| `block_format_version` | `5` | `FORMAT_VERSION`, `crates/codec/src/lib.rs` |
| `attr_table_version` | `0x67542cf0` | `ATTR_TABLE_VERSION`, generated by `crates/codec/build.rs` (915 keys, vendored from OpenTelemetry semconv 1.38.0) |

Read your own store's stamps without starting anything:

```sh
sqlite3 "file:/var/lib/logpress/meta.db?mode=ro" \
  "SELECT key, value FROM meta WHERE key LIKE '%version%';"
```

### What it means for you

**If a release moves either number, upgrading to it means losing the store.**
There is no in-place upgrade, no `logpress migrate`, and no export path that
round-trips. The agent will refuse to start against the old directory and tell
you to use a different one:

```
Error: /var/lib/logpress holds block format 4, but this build writes 5.
There is no compatibility in either direction.
```

That message is from a real run, with the stamp edited to 4 on a copy of a real
store.

The attribute-table check is the one that matters most, and it is not
theoretical. Static attribute key ids are *positions in a table compiled into
the binary*. A store holding blocks written against one table with new blocks
appended against another decodes half its attribute **names** wrongly and
reports no error at all — every id stays in range, it just means something else.
Refusing is harsh and it is the safe direction, because mixing two tables in one
store cannot be undone, while being told to use a different directory is merely
inconvenient.

Because forwarding ships whole blocks, a collector grants no mode across a
mismatch either. A format bump is therefore a **fleet-wide flag day**, not a
per-host migration — which is why version 5 bundled five changes at once: a
second bump costs everything the first one cost.

### What survives, and what to do about it

The store is not entirely dead across a bump, and the distinction is worth
knowing:

- **Writers refuse.** `run`, `collector`, `reindex` and `ingest-file` all fail
  at open.
- **Readers still open.** `open_readonly` takes no lock and does not call
  `stamp_versions`. Verified: with the stamp set to 4 against a v5 build,
  `logpress count` still returned `total 251998` and `stats` still reported its
  templates and keys. The minute rollups are ordinary SQLite rows and do not
  depend on the block format at all.

  What will not work is reading the raw lines, once the blocks genuinely are an
  old format: `decode_block` compares the version byte for exact equality and
  returns `UnsupportedVersion`. The counters survive a flag day; the log lines
  do not.

The practical answer for v0.1, and it is a real answer rather than an excuse:

1. Start the new build against a **new, empty data directory**. Keep the old one.
2. Keep the old binary available. It can still read the old store, and
   `logpress query-server` against the old directory gives you the old data for
   as long as you need it.
3. With the default 30-day retention, the gap closes on its own in a month. This
   is why the default is defensible — a store left alone self-heals, and the
   loss is bounded by the retention window rather than being permanent.

**That last point is the whole basis on which this is acceptable, and it stops
being true the moment anyone configures long retention or stores data they
cannot re-collect.** `retention.max_age_days = 0` means "keep forever", and a
store configured that way has no self-healing property at all: a format bump
would destroy data with no bound on how much. Do not set long or disabled
retention on a v0.1 store you care about without accepting that.

The eventual fix is recording the version per block, which would let two formats
coexist in one store. It is not in the tree, and until it is, this section is
the migration plan.

## What is not covered

Stated so nothing here is mistaken for a guarantee it does not make.

- **No backup is automated.** Nothing in the agent, the unit file, or CI takes
  one. Everything above is something an operator runs.
- **No integrity check of a backup at rest.** `logpress verify` checks a store
  you can open; nothing checksums an archive. Blocks carry an `fnv1a64` trailer
  since format 5, which `verify` exercises by decoding, but that is a check of
  the store rather than of the tarball.
- **No point-in-time recovery.** You restore a whole day file or you do not. The
  granularity of both retention and restore is one day.
- **No cross-version export.** See the flag day above.
