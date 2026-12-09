//! Rehearse the mc.db migration to schema 115 and its offline rollback on a copy.
//!
//! Run from the repository root on macOS, with closed store copies under
//! this checkout's `target/scratch/`:
//!
//! ```sh
//! MC_REHEARSE_CONTEXT_COPY=/absolute/checkout/target/scratch/mc.db \
//! MC_REHEARSE_SESSIONS_COPY=/absolute/checkout/target/scratch/sessions.db \
//! nice -n 10 out/mc-rehearse-115 --ignored --nocapture migration_115_rehearse_on_store_copy
//! ```
//!
//! Or through cargo (same directory, same copies):
//!
//! ```sh
//! MC_REHEARSE_CONTEXT_COPY=/absolute/checkout/target/scratch/mc.db \
//! MC_REHEARSE_SESSIONS_COPY=/absolute/checkout/target/scratch/sessions.db \
//! nice -n 10 cargo test -p mc-module --lib --locked \
//!   --features agent-data,managed-settings,memory-replica \
//!   migration_115_rehearse_on_store_copy -- --ignored --nocapture
//! ```
//!
//! Without `MC_REHEARSE_CONTEXT_COPY` the test builds a small generated
//! store at schema 114 in a temporary directory and rehearses on that
//! instead, so the gate can prove the test itself without real data:
//!
//! ```sh
//! cargo test -p mc-module --lib --locked \
//!   --features agent-data,managed-settings,memory-replica \
//!   migration_115_rehearse_on_store_copy -- --ignored --nocapture
//! ```
//!
//! Close every program using the stores before copying, and copy the main
//! file only: the test refuses a copy with a `-wal` beside it, and it never
//! opens any path outside the guarded copies (never the live stores).
//!
//! What a pass proves: opening the copy the way startup opens it migrates a
//! schema-114 store to 115 without changing any earlier table's rows, the
//! four import bookkeeping tables arrive empty, and the offline rollback
//! returns the store to byte-identical schema text and row counts, in a
//! shape a 114 build still reads. What it does not prove: how long the
//! migration takes on any other store (the longest write-lock hold it
//! reports is for this copy only), or anything about the rows' meaning.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::{Connection, OpenFlags};

use crate::context_db::live_schema_version;
use crate::context_migrations::{
    check_rollback_context_114, check_rollback_context_115, rollback_context_115,
};
use crate::rehearsal_test_support::{guarded_copy, sidecar_of};

const BEFORE_VERSION: i64 = 114;
const AFTER_VERSION: i64 = 115;

/// The bookkeeping tables migration 115 adds ([`crate::import::tables`]).
const IMPORT_TABLES: [&str; 4] = [
    "mc_import_decisions",
    "mc_import_origins",
    "mc_import_records",
    "mc_import_replies",
];

/// Per-table row counts plus the schema text, so the rollback can prove it
/// returned the store byte for byte. The schema text names every schema
/// object and its DDL in a fixed order; page numbers are layout, not schema,
/// and are deliberately left out.
struct Snapshot {
    counts: BTreeMap<String, i64>,
    schema_text: String,
}

fn open_read_only(path: &Path) -> super::Result<Connection> {
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}

fn snapshot(conn: &Connection) -> super::Result<Snapshot> {
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut counts = BTreeMap::new();
    for table in &tables {
        let rows: i64 =
            conn.query_row(&format!("SELECT count(*) FROM \"{table}\""), [], |row| {
                row.get(0)
            })?;
        counts.insert(table.clone(), rows);
    }
    let mut schema_text = String::new();
    let lines = conn
        .prepare("SELECT type, tbl_name, name, COALESCE(sql, '') FROM sqlite_schema ORDER BY name")?
        .query_map([], |row| {
            Ok(format!(
                "{}|{}|{}|{}",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for line in &lines {
        schema_text.push_str(line);
        schema_text.push('\n');
    }
    Ok(Snapshot {
        counts,
        schema_text,
    })
}

/// A small generated store at schema 114, made the way the migration tests
/// make one, with rows in the tables a real store holds.
fn generated_copy_114(dir: &Path) -> super::Result<PathBuf> {
    let path = dir.join("mc.db");
    let conn = crate::context_migrations::tests_114::store_at_114(&path);
    conn.execute_batch(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 200)
         INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                                   title, content, created_at)
         SELECT 'ses', 'pi', n, n * 10, n * 10 + 9, 'Work ' || n, 'Summary ' || n, n FROM seq;
         WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 200)
         INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
         SELECT 'ses', 'pi', 'msg_' || n, 'message', n, 100 FROM seq;
         INSERT INTO memories (level, owner_id, category, origin_category, content,
                               normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
         VALUES ('project', 'proj', 'swe:project-rules', 'PROJECT_RULES',
                 'Generated memory', 'hash', 1, 1, 1, 1);
         INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
         VALUES ('runner', 'pi', 'ses', 'agent', 'head', 1);",
    )?;
    drop(conn);
    Ok(path)
}

/// The guarded context copy, at schema 114 with no WAL beside it.
fn guarded_context_copy(given: &str, scratch: &Path, home: &Path) -> super::Result<PathBuf> {
    let real = guarded_copy(given, scratch, home)
        .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })?;
    if std::fs::symlink_metadata(sidecar_of(&real, "-wal")).is_ok() {
        return Err(format!(
            "refusing {}: a -wal is beside the copy; close the store first",
            real.display()
        )
        .into());
    }
    let version = live_schema_version(&open_read_only(&real)?)?;
    if version != BEFORE_VERSION {
        return Err(format!(
            "refusing {}: expected schema version {BEFORE_VERSION}, found {version}",
            real.display()
        )
        .into());
    }
    Ok(real)
}

#[test]
#[ignore = "manual migration-115 rehearsal over a guarded store copy; see MC_REHEARSE_* in the module comment"]
fn migration_115_rehearse_on_store_copy() -> super::Result<()> {
    let total_started = Instant::now();

    // Step 1: inputs. A real copy comes only through the shared guards (under
    // target/scratch/, never the live stores); without one, rehearse on a
    // generated schema-114 store.
    let step_started = Instant::now();
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    let context_given = std::env::var("MC_REHEARSE_CONTEXT_COPY").ok();
    let sessions_given = std::env::var("MC_REHEARSE_SESSIONS_COPY").ok();
    let _generated_dir;
    let (context, mode) = match context_given {
        Some(given) => {
            let scratch = super::operator_scratch()?;
            let context = guarded_context_copy(&given, &scratch, &home)?;
            (context, "copy")
        }
        None => {
            if sessions_given.is_some() {
                return Err("MC_REHEARSE_SESSIONS_COPY needs MC_REHEARSE_CONTEXT_COPY".into());
            }
            let dir = tempfile::tempdir()?;
            let context = generated_copy_114(dir.path())?;
            _generated_dir = Some(dir);
            // The generated file is fresh from the migration helpers; prove
            // it passes the same guards a real copy must pass.
            let version = live_schema_version(&open_read_only(&context)?)?;
            assert_eq!(version, BEFORE_VERSION, "generated store is not at 114");
            assert!(
                std::fs::symlink_metadata(sidecar_of(&context, "-wal")).is_err(),
                "generated store has a -wal"
            );
            (context, "generated")
        }
    };
    let sessions = sessions_given
        .map(|given| -> super::Result<PathBuf> {
            let scratch = super::operator_scratch()?;
            let real = guarded_copy(&given, &scratch, &home)
                .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })?;
            if real == context {
                return Err("the sessions copy must be a different file".into());
            }
            if std::fs::symlink_metadata(sidecar_of(&real, "-wal")).is_ok() {
                return Err(format!(
                    "refusing {}: a -wal is beside the sessions copy",
                    real.display()
                )
                .into());
            }
            Ok(real)
        })
        .transpose()?;
    let sessions_before = sessions
        .as_ref()
        .map(|path| -> super::Result<Snapshot> { snapshot(&open_read_only(path)?) })
        .transpose()?;
    println!(
        "[rehearse-115] step=guard mode={mode} context={} version={BEFORE_VERSION} wal=absent sessions={} guard_ms={:.3}",
        context.display(),
        sessions
            .as_ref()
            .map_or_else(|| "absent".to_owned(), |path| path.display().to_string()),
        super::millis(step_started.elapsed())
    );

    // Step 2: record every table's row count and the schema text.
    let step_started = Instant::now();
    let before = snapshot(&open_read_only(&context)?)?;
    let total_rows: i64 = before.counts.values().sum();
    println!(
        "[rehearse-115] step=snapshot tables={} rows={total_rows} schema_bytes={} snapshot_ms={:.3}",
        before.counts.len(),
        before.schema_text.len(),
        super::millis(step_started.elapsed())
    );

    // Step 3: open the copy the way startup opens it, so migration 115 runs
    // exactly as it would live. The rehearsal write meter (the existing
    // test-only trace on the opener connection) counts the upgrade's write
    // transactions and keeps their longest write-lock hold.
    let step_started = Instant::now();
    let meter = super::timing::Meter::for_path(&context);
    let db = crate::context_store_startup::open(&context)?;
    let open_elapsed = step_started.elapsed();
    let (upgrade_writes, upgrade_hold) = meter.result();
    drop(meter);
    let result: super::Result<_> = db.with_connection(|conn| {
        let version = live_schema_version(conn)?;
        let after = snapshot(conn)?;
        Ok((version, after))
    });
    let (after_version, after) = result?;
    assert_eq!(
        after_version, AFTER_VERSION,
        "the upgrade did not reach 115"
    );
    for (table, before_rows) in &before.counts {
        if table == "schema_migrations" {
            assert_eq!(
                after.counts.get(table),
                Some(&(before_rows + 1)),
                "schema_migrations should gain exactly the 115 row"
            );
            continue;
        }
        assert_eq!(
            after.counts.get(table),
            Some(before_rows),
            "row count changed for {table}"
        );
    }
    for table in IMPORT_TABLES {
        let count = after.counts.get(table).copied().unwrap_or(-1);
        assert_eq!(count, 0, "new import table {table} is not empty");
    }
    println!(
        "[rehearse-115] step=upgrade {BEFORE_VERSION}->{AFTER_VERSION} open_ms={:.3} writes={upgrade_writes} longest_hold_ms={:.3} new_tables_empty=4",
        super::millis(open_elapsed),
        super::millis(upgrade_hold)
    );
    drop(db);

    // Step 4: the offline rollback must pass with no import rows, and must
    // return the store to the recorded schema text and row counts. Then the
    // 114 build's own read-only check says whether a 114 build still opens
    // the result; it is reported, not asserted, because a real store may
    // hold deleted-chat records that need consent to give up.
    let step_started = Instant::now();
    check_rollback_context_115(&context)?;
    let check_elapsed = step_started.elapsed();
    println!(
        "[rehearse-115] step=check-rollback-115 ok check_ms={:.3}",
        super::millis(check_elapsed)
    );
    let step_started = Instant::now();
    rollback_context_115(&context)?;
    let rollback_elapsed = step_started.elapsed();
    let restored = snapshot(&open_read_only(&context)?)?;
    let restored_version = live_schema_version(&open_read_only(&context)?)?;
    assert_eq!(
        restored_version, BEFORE_VERSION,
        "rollback did not return to 114"
    );
    assert_eq!(
        restored.schema_text, before.schema_text,
        "schema text differs after the rollback"
    );
    assert_eq!(
        restored.counts, before.counts,
        "row counts differ after the rollback"
    );
    if let (Some(path), Some(expected)) = (sessions.as_ref(), sessions_before.as_ref()) {
        let now = snapshot(&open_read_only(path)?)?;
        assert_eq!(now.counts, expected.counts, "sessions copy changed");
        assert_eq!(
            now.schema_text, expected.schema_text,
            "sessions schema changed"
        );
    }
    println!(
        "[rehearse-115] step=rollback {AFTER_VERSION}->{BEFORE_VERSION} rollback_ms={:.3} schema=identical counts=identical sessions={}",
        super::millis(rollback_elapsed),
        sessions.as_ref().map_or("absent", |_| "unchanged")
    );
    let step_started = Instant::now();
    let check_114 = check_rollback_context_114(&context);
    let check_114_elapsed = step_started.elapsed();
    match &check_114 {
        Ok(()) => println!(
            "[rehearse-115] step=check-rollback-114 ok check_ms={:.3} version={BEFORE_VERSION}",
            super::millis(check_114_elapsed)
        ),
        Err(error) => println!(
            "[rehearse-115] step=check-rollback-114 refused ({error}) check_ms={:.3} version={BEFORE_VERSION}",
            super::millis(check_114_elapsed)
        ),
    }

    println!(
        "[rehearse-115] done total_ms={:.3}",
        super::millis(total_started.elapsed())
    );
    Ok(())
}
