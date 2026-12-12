//! Reading a join batch's pages before its write: the write then reads no
//! page from the file, and the move ends exactly as it does without it.

use std::path::Path;

use rusqlite::Connection;

use super::{joins, ContextDb};
use crate::replica::join_history::FinishedJoin;
use crate::replica::join_status::{IdChange, Kind};

const NEW: &str = "pj-00000000000000ff";

fn join(old: &str) -> FinishedJoin {
    FinishedJoin {
        seq: 1,
        hub_id: "cd".repeat(32),
        done_at_ms: 700,
        id_changes: vec![IdChange {
            kind: Kind::Project,
            old_id: old.into(),
            new_id: NEW.into(),
        }],
    }
}

/// A store far larger than a connection's page cache (2 MB by default),
/// with a few rows of each moved kind spread among other projects' rows:
/// memories with their sharing bookkeeping, journal rows (one holding a
/// 300 KB value), and commits whose vectors live in another table.
const SEED: &str = "
    BEGIN;
    WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM n WHERE i < 30000)
    INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                          first_seen_at, created_at, updated_at, last_seen_at)
    SELECT 'project', CASE WHEN i % 300 = 0 THEN 'pj-old-memories' ELSE 'pj-filler-' || (i % 40) END,
           'swe:naming', 'NAMING', printf('Memory %d %s', i, hex(randomblob(150))), 'hash-' || i,
           1, 1, 1, 1
      FROM n;
    WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
    INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at,
                                before_json, after_json)
    SELECT CASE WHEN i % 500 = 0 THEN 'pj-old-journal' ELSE 'pj-filler-' || (i % 40) END,
           'decision-' || i, 'new', json_object('state', 'applied'), i,
           json_object('text', hex(randomblob(150))), json_object('text', hex(randomblob(150)))
      FROM n;
    INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at,
                                before_json, after_json)
    VALUES ('pj-old-big', 'decision-big', 'new', '{}', 1,
            json_object('text', hex(randomblob(150000))), '{}');
    WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM n WHERE i < 10000)
    INSERT INTO git_commits (sha, project_path, short_sha, message, author, committed_at, indexed_at)
    SELECT printf('%040d', i), CASE WHEN i % 200 = 0 THEN 'pj-old-commits' ELSE 'pj-filler-' || (i % 40) END,
           printf('%07d', i), 'Commit ' || hex(randomblob(60)), 'author', i, i
      FROM n;
    INSERT INTO git_commit_embeddings (project_path, sha, embedding, model_id, created_at)
    SELECT c.project_path, c.sha, randomblob(1536), m.model, 1
      FROM git_commits c, (SELECT 'model-a' AS model UNION ALL SELECT 'model-b') m
     WHERE c.project_path = 'pj-old-commits' OR c.rowid % 5 = 0;
    COMMIT;";

fn seeded(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("seeded.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(SEED).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    });
    path
}

/// The page reads inside the first write of the join of `old`, `limit`
/// rows at most, on a connection opened fresh, so that nothing is in its
/// page cache before the batch.
#[cfg(target_os = "linux")]
fn first_write_reads(seeded: &Path, old: &str, limit: usize, reading: bool) -> u64 {
    let path = seeded.with_file_name(format!("{old}-{limit}-{reading}.db"));
    std::fs::copy(seeded, &path).unwrap();
    let stamp = join(old);
    let db = ContextDb::open(&path).unwrap();
    let mut movement = joins::Move::new(&db, std::slice::from_ref(&stamp)).unwrap();
    drop(db);
    let mut conn =
        crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default()).unwrap();
    conn.execute_batch("PRAGMA synchronous=NORMAL;").unwrap();
    movement.set_reading(reading);
    assert!(matches!(
        movement.step(&mut conn, limit).unwrap(),
        joins::Step::Moved { .. }
    ));
    let moved: i64 = conn
        .query_row(
            "SELECT (SELECT count(*) FROM memories WHERE owner_id = ?1)
                  + (SELECT count(*) FROM memory_journal WHERE project_path = ?1)
                  + (SELECT count(*) FROM git_commits WHERE project_path = ?1)",
            [NEW],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(moved, i64::try_from(limit).unwrap(), "{old}");
    movement.write_reads().expect("Linux counts read calls")
}

/// The pages a batch's write reads stay in the connection's page cache from
/// the pre-read to the write as long as the batch's pages fit in it (2 MB,
/// about 500 pages). What is left inside the write is the sibling pages a
/// full index page reads when it splits (two per split), which no lookup
/// can name beforehand. A batch of 100 memories spread over this store
/// touches more pages than the cache holds, so it is not measured here:
/// its write asks the file again for pages the pre-read just read, which the
/// operating system then still holds.
#[cfg(target_os = "linux")]
#[test]
fn fleet_join_pre_read_leaves_the_write_no_page_to_read() {
    let dir = tempfile::tempdir().unwrap();
    let seeded = seeded(dir.path());
    let mut lines = Vec::new();
    for (old, limit) in [
        ("pj-old-memories", 1),
        ("pj-old-memories", 10),
        ("pj-old-memories", 50),
        ("pj-old-journal", 1),
        ("pj-old-journal", 10),
        ("pj-old-big", 1),
        ("pj-old-commits", 1),
        ("pj-old-commits", 10),
    ] {
        let without = first_write_reads(&seeded, old, limit, false);
        let with = first_write_reads(&seeded, old, limit, true);
        lines.push(format!("{old} x{limit}: {without} without, {with} with"));
        if old == "pj-old-big" {
            // SQLite reads the overflow pages of a large value straight
            // from the file, past its page cache, in the pre-read and in the
            // write alike, so only the operating system keeps them between
            // the two: the count falls by the row's other pages only.
            assert!(with + 8 <= without, "{lines:#?}");
            continue;
        }
        assert!(with <= 8 + limit as u64 / 5, "{lines:#?}");
        assert!(with * 4 <= without, "{lines:#?}");
    }
    println!("page reads inside the first write: {lines:#?}");
}

/// Every seeded integer in these fixtures is far below this, so an integer at
/// or above it can only be a time the move wrote (milliseconds since 1970).
const WALL_CLOCK_FLOOR_MS: i64 = 1_000_000_000_000;

/// Every row of every table, with the times the move wrote shown as `now`.
///
/// The times are recognized by magnitude, not by a window measured around the
/// move: some are stamped by SQLite's own clock (`julianday('now')`, rounded),
/// which can read a millisecond outside a window taken with the process clock.
fn dump(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
              AND sql NOT LIKE '%VIRTUAL TABLE%' ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut rows = Vec::new();
    for table in tables {
        let mut statement = conn
            .prepare(&format!("SELECT * FROM \"{table}\" ORDER BY 1, 2"))
            .or_else(|_| conn.prepare(&format!("SELECT * FROM \"{table}\" ORDER BY 1")))
            .unwrap();
        let width = statement.column_count();
        let found: Vec<String> = statement
            .query_map([], |row| {
                let values: Vec<String> = (0..width)
                    .map(
                        |index| match row.get::<_, rusqlite::types::Value>(index).unwrap() {
                            rusqlite::types::Value::Integer(value)
                                if value >= WALL_CLOCK_FLOOR_MS =>
                            {
                                "now".to_owned()
                            }
                            value => format!("{value:?}"),
                        },
                    )
                    .collect();
                Ok(format!("{table}: {}", values.join(" | ")))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        rows.extend(found);
    }
    rows
}

#[test]
fn fleet_join_pre_read_changes_no_result() {
    let dir = tempfile::tempdir().unwrap();
    let seed = dir.path().join("seed.db");
    let db = ContextDb::create_for_tests(&seed).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(&format!(
            "
            INSERT INTO memories (id, level, owner_id, category, origin_category, content, normalized_hash,
                                  status, first_seen_at, created_at, updated_at, last_seen_at,
                                  seen_count, source_project_id)
            VALUES (1, 'project', 'pj-old', 'swe:naming', 'NAMING', 'Same words', 'same', 'active', 1, 1, 1, 1, 2, 'pj-old'),
                   (2, 'project', '{NEW}', 'swe:naming', 'NAMING', 'same   WORDS', 'same', 'active', 1, 1, 1, 1, 1, '{NEW}'),
                   (3, 'project', 'pj-old', 'swe:naming', 'NAMING', 'Old text', 'clash', 'active', 1, 1, 1, 1, 1, NULL),
                   (4, 'project', '{NEW}', 'swe:naming', 'NAMING', 'New text', 'clash', 'active', 1, 1, 1, 1, 1, NULL),
                   (5, 'project', 'pj-old', 'swe:naming', 'NAMING', 'Archived', 'gone', 'archived', 1, 1, 1, 1, 1, NULL),
                   (6, 'project', 'pj-old', 'swe:style', 'STYLE', 'Only here', 'only', 'active', 1, 1, 1, 1, 1, NULL);
            INSERT INTO memory_verifications (memory_id, file_path, verified_at, mapped_at, mapping_origin)
            VALUES (1, 'a.rs', 5, 5, 'x'), (2, 'a.rs', 3, 3, 'y'), (6, 'b.rs', 1, 1, 'z');
            INSERT INTO memory_classification_items
                (project_path, memory_id, saved_revision, source_session_id, tool_call_part_id, save_ordinal, state)
            VALUES ('pj-old', 1, 1, 'ses', 'p1', 1, 'pending'), ('{NEW}', 6, 1, 'ses', 'p2', 1, 'pending'),
                   ('pj-old', 6, 2, 'ses', 'p3', 1, 'pending'), ('pj-old', 3, 1, 'ses', 'p4', 1, 'pending');
            INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at, before_json, after_json)
            VALUES ('pj-old', 'one', 'new', '{{}}', 1, '{{}}', '{{}}'), ('pj-old', 'two', 'new', '{{}}', 2, '{{}}', '{{}}');
            INSERT INTO notes (type, content, session_id, project_path, created_at, updated_at)
            VALUES ('session', 'note', 'ses', 'pj-old', 1, 1), ('smart', 'smart', NULL, 'pj-old', 1, 1);
            INSERT INTO session_projects VALUES ('ses', 'opencode', 'pj-old', 1);
            INSERT INTO git_commits (sha, project_path, short_sha, message, author, committed_at, indexed_at)
            VALUES ('aaa', 'pj-old', 'a', 'moved commit', 'x', 1, 1), ('bbb', 'pj-old', 'b', 'colliding commit', 'x', 2, 2),
                   ('bbb', '{NEW}', 'b', 'colliding commit', 'x', 2, 2);
            INSERT INTO git_commit_embeddings (project_path, sha, embedding, model_id, created_at)
            VALUES ('pj-old', 'aaa', x'00', 'm', 1), ('pj-old', 'bbb', x'01', 'm', 1);
            INSERT INTO memory_observations (content, session_id, agent_id, project_id, created_at)
            VALUES ('observation', 'ses', 'agent', 'pj-old', 1);
            INSERT INTO primers (question, answer, project_path, created_at, updated_at)
            VALUES ('q', 'a', 'pj-old', 1, 1);
            INSERT INTO git_sweep_coordinator (project_path, lease_holder, lease_expires_at, last_swept_at)
            VALUES ('{NEW}', 'holder', 9, 9);"
        ))
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    });
    drop(db);
    let mut dumps = Vec::new();
    for reading in [false, true] {
        let path = dir.path().join(format!("{reading}.db"));
        std::fs::copy(&seed, &path).unwrap();
        let db = ContextDb::open(&path).unwrap();
        let stamp = join("pj-old");
        if reading {
            joins::apply(&db, &stamp).unwrap();
        } else {
            joins::apply_without_pre_read(&db, &stamp).unwrap();
        }
        db.with_connection(|conn| {
            assert!(joins::applied(conn, &stamp).unwrap());
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        });
        drop(db);
        dumps.push(dump(&path));
    }
    assert!(dumps[0].iter().any(|row| row.contains("superseded")));
    assert_eq!(dumps[0], dumps[1]);
}

#[test]
#[ignore = "timed move of a 5,000-memory store with and without the pre-read; run explicitly"]
fn fleet_join_measure_pre_read_cost_on_a_warm_store() {
    let dir = tempfile::tempdir().unwrap();
    let seed = dir.path().join("seed.db");
    let db = ContextDb::create_for_tests(&seed).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(
            "BEGIN;
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 5000)
            INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                first_seen_at, created_at, updated_at, last_seen_at)
            SELECT 'project', 'pj-old', 'swe:naming', 'NAMING', 'Memory ' || i, 'synthetic-' || i, 1, 1, 1, 1 FROM n;
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 500)
            INSERT INTO session_projects(session_id, harness, project_path, updated_at)
            SELECT 'session-' || i, 'opencode', 'pj-old', 1 FROM n;
            INSERT INTO compartments(session_id, sequence, start_message, end_message, title, content, created_at)
            SELECT session_id, 1, 1, 10, 'First summary', 'Earlier work', 1 FROM session_projects
            UNION ALL SELECT session_id, 2, 11, 20, 'Second summary', 'Later work', 2 FROM session_projects;
            INSERT INTO notes(type, content, session_id, project_path, created_at, updated_at)
            SELECT 'session', 'Note', session_id, project_path, 1, 1 FROM session_projects;
            INSERT INTO memory_observations(content, session_id, project_id, created_at)
            SELECT 'Observation', session_id, project_path, 1 FROM session_projects ORDER BY session_id LIMIT 100;
            COMMIT;
            PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    });
    drop(db);
    for (round, reading) in [false, true, false, true].into_iter().enumerate() {
        let path = dir.path().join(format!("{round}.db"));
        std::fs::copy(&seed, &path).unwrap();
        let db = ContextDb::open(&path).unwrap();
        // Read the whole file once, so both runs start from a warm cache.
        db.with_connection(|conn| {
            conn.query_row("SELECT count(*) FROM memories", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        });
        let stamp = join("pj-old");
        let timing = if reading {
            joins::apply(&db, &stamp)
        } else {
            joins::apply_without_pre_read(&db, &stamp)
        }
        .unwrap();
        db.with_connection(|conn| {
            let left: i64 = conn
                .query_row(
                    "SELECT count(*) FROM memories WHERE owner_id = 'pj-old'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(left, 0);
        });
        println!("pre-read {reading}: {timing:?}");
    }
}

/// The same comparison on a store larger than the connection's page cache,
/// opened fresh for each run, so that the move starts with nothing of the
/// store in SQLite's cache. The copy just written is still in the operating
/// system's file cache; no run here waits on the disk.
#[test]
#[ignore = "timed move on a store larger than the page cache, with and without the pre-read; run explicitly"]
fn fleet_join_measure_pre_read_cost_on_a_cold_store() {
    let dir = tempfile::tempdir().unwrap();
    let seeded = seeded(dir.path());
    let mut stamp = join("pj-old-memories");
    for old in ["pj-old-journal", "pj-old-big", "pj-old-commits"] {
        stamp.id_changes.push(IdChange {
            kind: Kind::Project,
            old_id: old.into(),
            new_id: NEW.into(),
        });
    }
    for (round, reading) in [false, true, false, true].into_iter().enumerate() {
        let path = dir.path().join(format!("cold-{round}.db"));
        std::fs::copy(&seeded, &path).unwrap();
        let db = ContextDb::open(&path).unwrap();
        let timing = if reading {
            joins::apply(&db, &stamp)
        } else {
            joins::apply_without_pre_read(&db, &stamp)
        }
        .unwrap();
        println!("cold store, pre-read {reading}: {timing:?}");
    }
}
