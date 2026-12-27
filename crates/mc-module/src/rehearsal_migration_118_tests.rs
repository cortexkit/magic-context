//! Rehearse schema 118 and its offline rollback on a closed copy of `mc.db`.
//! Run from the repository root with a real copy under `target/scratch/`:
//!
//! ```sh
//! MC_REHEARSE_CONTEXT_COPY="$(pwd -P)/target/scratch/mc.db" \
//!   nice -n 10 out/mc-rehearse-118 --ignored --nocapture migration_118_rehearse_on_store_copy
//! ```
//!
//! Use a copy made after the last writer closed and copy only the main file.
//! The test opens only that database. SQLite and the rollback may create
//! sidecars and a serving lock beside it. With no environment variable the
//! test rehearses on generated 117 stores, one empty and one with an unsent
//! agent memory.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::Connection;

use crate::context_db::live_schema_version;
use crate::context_migrations::agent_replica_118::{
    check_rollback_context_118, rollback_context_118,
    tests::{insert, store_117},
};
use crate::rehearsal_test_support::{guarded_copy, plain_file, sidecar_of, SIDECARS};
use crate::sqlite_checkpoint::immutable;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const BEFORE: i64 = 117;
const AFTER: i64 = 118;
const OUTBOX: &str = "replica_outbox";

struct Snapshot {
    counts: BTreeMap<String, i64>,
    schema: String,
    insert_trigger: String,
    outbox_seq: Option<i64>,
    other_sequences: BTreeMap<String, i64>,
}

fn snapshot(conn: &Connection) -> Result<Snapshot> {
    let rows = conn
        .prepare("SELECT type, tbl_name, name, sql FROM sqlite_schema ORDER BY name")?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut counts = BTreeMap::new();
    for (kind, _, name, _) in &rows {
        if kind == "table" {
            let sql = format!("SELECT count(*) FROM {}", crate::move_batches::quoted(name));
            counts.insert(name.clone(), conn.query_row(&sql, [], |row| row.get(0))?);
        }
    }
    let insert_trigger = rows
        .iter()
        .find(|(kind, table, name, _)| {
            kind == "trigger" && table == "memories" && name == "memories_replica_ai"
        })
        .and_then(|(_, _, _, sql)| sql.clone())
        .ok_or("missing memories_replica_ai capture trigger")?;
    let mut sequences = conn
        .prepare("SELECT name, seq FROM sqlite_sequence ORDER BY name")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let outbox_seq = sequences.remove(OUTBOX);
    Ok(Snapshot {
        counts,
        schema: serde_json::to_string(&rows)?,
        insert_trigger,
        outbox_seq,
        other_sequences: sequences,
    })
}

fn require_no_sidecars(path: &Path) -> Result<()> {
    for suffix in SIDECARS {
        match std::fs::symlink_metadata(sidecar_of(path, suffix)) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(
                    format!("refusing {}: a {suffix} is beside the copy", path.display()).into(),
                );
            }
        }
    }
    Ok(())
}

fn guard_lock(path: &Path) -> Result<()> {
    let lock = crate::serving_lock::path(path)?;
    match std::fs::symlink_metadata(&lock) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Ok(plain_file(&lock, "the serving lock")?),
    }
}

fn assert_counts(before: &Snapshot, now: &Snapshot, migration_rows: i64, outbox_rows: i64) {
    let mut expected = before.counts.clone();
    *expected.get_mut("schema_migrations").unwrap() += migration_rows;
    *expected.get_mut(OUTBOX).unwrap() += outbox_rows;
    *expected.get_mut("sqlite_sequence").unwrap() +=
        i64::from(now.outbox_seq.is_some()) - i64::from(before.outbox_seq.is_some());
    assert_eq!(now.counts, expected, "unexpected table row counts");
    assert_eq!(now.other_sequences, before.other_sequences);
}

fn millis(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn rehearse(path: &Path, mode: &str, expected_unsent: Option<i64>) -> Result<()> {
    let total = Instant::now();
    let step = Instant::now();
    require_no_sidecars(path)?;
    guard_lock(path)?;
    let conn = immutable(path)?;
    let version = live_schema_version(&conn)?;
    if version != BEFORE {
        return Err(format!(
            "refusing {}: expected schema {BEFORE}, found {version}",
            path.display()
        )
        .into());
    }
    println!(
        "[rehearse-118] step=guard mode={mode} version={version} wal=absent ms={:.3}",
        millis(step)
    );

    let step = Instant::now();
    let before = snapshot(&conn)?;
    let unsent: i64 = conn.query_row(
        "SELECT count(*) FROM memories WHERE level = 'agent' AND global_id IS NULL",
        [],
        |row| row.get(0),
    )?;
    if let Some(expected) = expected_unsent {
        assert_eq!(unsent, expected, "wrong generated fixture");
    }
    drop(conn);
    println!(
        "[rehearse-118] step=snapshot tables={} schema_bytes={} outbox={} outbox_seq={:?} unsent_agent={unsent} ms={:.3}",
        before.counts.len(), before.schema.len(), before.counts[OUTBOX], before.outbox_seq, millis(step)
    );

    let step = Instant::now();
    let mut conn = crate::sqlite_checkpoint::open_context(path, rusqlite::OpenFlags::default())?;
    crate::context_migrations::upgrade_through(&mut conn, BEFORE, AFTER as u32)?;
    let open_ms = millis(step);
    assert_eq!(live_schema_version(&conn)?, AFTER);
    let after = snapshot(&conn)?;
    assert_counts(&before, &after, 1, unsent);
    let limit = before.outbox_seq.unwrap_or(0) + unsent;
    let expected_seq = if unsent == 0 {
        before.outbox_seq
    } else {
        Some(limit)
    };
    assert_eq!(
        after.outbox_seq, expected_seq,
        "unexpected backfill sequence"
    );
    assert_ne!(after.insert_trigger, before.insert_trigger);
    assert!(
        after
            .insert_trigger
            .lines()
            .any(|line| { line.trim() == "WHEN NOT EXISTS (SELECT 1 FROM replica_applying)" }),
        "the new memory insert trigger must also capture agent rows"
    );
    drop(conn);
    println!(
        "[rehearse-118] step=upgrade {BEFORE}->{AFTER} backfilled={unsent} outbox={} outbox_seq={:?} open_ms={open_ms:.3} ms={:.3}",
        after.counts[OUTBOX], after.outbox_seq, millis(step)
    );

    let step = Instant::now();
    check_rollback_context_118(path)?;
    let check_ms = millis(step);
    let rollback = Instant::now();
    rollback_context_118(path)?;
    let rollback_ms = millis(rollback);
    require_no_sidecars(path)?;
    let conn = immutable(path)?;
    assert_eq!(live_schema_version(&conn)?, BEFORE);
    let restored = snapshot(&conn)?;
    assert!(
        restored.schema == before.schema,
        "schema text differs after 118 rollback"
    );
    assert_counts(&before, &restored, 0, 0);
    if unsent == 0 {
        assert_eq!(restored.outbox_seq, before.outbox_seq);
    } else {
        // Deleting the queued rows need not rewind SQLite's row-id allocator.
        let floor = before.outbox_seq.unwrap_or(0);
        assert!(
            restored.outbox_seq >= before.outbox_seq
                && (floor..=limit).contains(&restored.outbox_seq.unwrap_or(0)),
            "rollback outbox sequence {:?} is outside {floor}..={limit}",
            restored.outbox_seq
        );
    }
    println!(
        "[rehearse-118] step=rollback {AFTER}->{BEFORE} schema=identical outbox={} outbox_seq={:?} check_ms={check_ms:.3} rollback_ms={rollback_ms:.3} ms={:.3}",
        restored.counts[OUTBOX], restored.outbox_seq, millis(step)
    );
    println!("[rehearse-118] step=done ms={:.3}", millis(total));
    Ok(())
}

#[test]
#[ignore = "manual migration-118 rehearsal over a guarded store copy; see MC_REHEARSE_CONTEXT_COPY"]
fn migration_118_rehearse_on_store_copy() -> Result<()> {
    match std::env::var("MC_REHEARSE_CONTEXT_COPY") {
        Ok(given) => {
            let scratch = crate::harness_switch::rehearsal_tests::operator_scratch()?;
            let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
            let path = guarded_copy(&given, &scratch, &home)?;
            rehearse(&path, "copy", None)
        }
        Err(std::env::VarError::NotPresent) => {
            for (mode, count) in [("generated-empty", 0), ("generated-agent", 1)] {
                let dir = tempfile::tempdir()?;
                let path = dir.path().join("mc.db");
                let conn = store_117(&path);
                if count == 1 {
                    insert(&conn, "agent", "agent_0000000000000002");
                }
                drop(conn);
                rehearse(&path, mode, Some(count))?;
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}
