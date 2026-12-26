# ck-mc write probe

These scripts inspect copies of databases and SQLite write-ahead logs to
attribute writes to tables. The driver that ran the plugin's retired Rust
transform is gone; its recordings can still be inspected with the readers
in this directory. For runner-hosted module fixtures, see
`crates/mc-module/tests/notice_cost.rs`.

Work files go to `$TMPDIR/magic-context/ckmc-writes` unless `CKMC_PROBE_DIR` says otherwise.

## Reading existing recordings

- `summarize.py <passes.jsonl>` summarizes the old driver's per-pass counters.
- `sqlsum.py <run directory>` summarizes the old `sqltrace.jsonl` statement log.
- `walcommits.py <store.db copy>` reads an archived write-ahead log.
- `pluginrows.py <context.db copy> <session prefix>...` lists per-column sizes in `session_meta` and `lkg_slots`.

## The proposed migration 63

`migcheck/` holds the exact migration text (`migration63.sql`) and a Rust probe that runs it with the SQLite ck-mc links (3.46.0, through `rusqlite =0.32.1` with `bundled`). The crate is outside the repository's Cargo workspace, and its committed `Cargo.lock` pins that dependency resolution. Build it from a copy so no build output lands here:

```sh
W=$TMPDIR/magic-context/ckmc-writes-r2
cp -R scripts/ckmc-write-probe/migcheck $W/migcheck-src
(cd $W/migcheck-src && CARGO_TARGET_DIR=$W/target-exact cargo build --release -j 2 --features exact)
(cd $W/migcheck-src && CARGO_TARGET_DIR=$W/target-fast cargo build --release -j 2)
cp -c $W/golden/mc/store.db $W/mig/store.db
$W/target-exact/release/migcheck migrate $W/mig/store.db
$W/target-exact/release/migcheck verify $W/golden/mc/store.db $W/mig/store.db
$W/target-exact/release/migcheck fixtures
$W/target-fast/release/migcheck loadcost $W/golden/mc/store.db $W/mig/store.db <session> 60
```

`verify` compares every moved value with the serde-parsed original; `--features exact` compares numbers by their text and keeps key order, so it also reports byte identity. `MIGCHECK_SQL=<file>` runs a different migration text, which is how a deliberately broken aggregate shows that `verify` catches corruption. `loadcost` parses into `serde_json::Value`, a proxy for the typed structs, so compare the two layouts rather than the absolute times.

## SQL-level replay of one commit

`sqlexp.py <golden>/mc/store.db <work dir> <session> [scenario ...]` (the golden clone has its WAL folded in) runs the statements `McStore::commit_transform` issues, with a ck-mc connection's pragmas, on per-scenario clones, for today's layout and for the proposed split layout. Its `migrate()` is a Python split used only to build the split layout for the cost model; it is not migration 63, and its timing is not the migration's (use `migcheck` for that).

## Live evidence without opening the live store

- `sampler.sh [count] [interval]` clones `store.db` periodically and `diffsamples.py` lists the fields each commit changed.
- `reconcile.sh <ck-mc pid> [seconds]` compares the live module's write counter with the commits counted between two clones.
