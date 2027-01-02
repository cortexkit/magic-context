use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rusqlite::{params, Connection};
use serde_json::json;

use super::{joins, pool, ContextDb};
use crate::replica::join_history::{self, FinishedJoin, JoinHistoryReader};
use crate::replica::join_status::{IdChange, Kind};

const OLD: &str = "pj-0000000000000001";
const NEW: &str = "pj-0000000000000002";

fn join() -> FinishedJoin {
    FinishedJoin {
        seq: 1,
        hub_id: "cd".repeat(32),
        done_at_ms: 700,
        id_changes: vec![
            IdChange {
                kind: Kind::Project,
                old_id: OLD.into(),
                new_id: NEW.into(),
            },
            IdChange {
                kind: Kind::Agent,
                old_id: "agent-old".into(),
                new_id: "agent-new".into(),
            },
        ],
    }
}

struct History(Mutex<Option<Vec<FinishedJoin>>>);

#[async_trait]
impl JoinHistoryReader for History {
    async fn read(&self) -> Option<Vec<FinishedJoin>> {
        self.0.lock().unwrap().take()
    }
}

fn memory(conn: &Connection, level: &str, owner: &str, text: &str) {
    conn.execute(
        "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                               first_seen_at, created_at, updated_at, last_seen_at, source_agent_id)
         VALUES (?1, ?2, 'swe:naming', 'NAMING', ?3, ?4, 1, 1, 1, 1, 'agent-old')",
        params![level, owner, text, crate::memory_writes::normalized_hash(text)],
    ).unwrap();
}

fn count(conn: &Connection, sql: &str, key: &str) -> i64 {
    conn.query_row(sql, [key], |r| r.get(0)).unwrap()
}

#[test]
fn fleet_join_project_notices_are_spaced_and_every_moved_project_gets_one_final_notice() {
    use crate::app_read::Change;
    use std::time::{Duration, Instant};

    let start = Instant::now();
    let mut notices = joins::Notices::default();
    let mut sent = Vec::new();
    for (millis, project) in [
        (0, "pj-one"),
        (1, "pj-two"),
        (2, "pj-one"),
        (4999, "pj-one"),
        (5000, "pj-one"),
        (5001, "pj-one"),
    ] {
        notices.changed(
            Change::project_memories(project),
            start + Duration::from_millis(millis),
            |event| sent.push(event),
        );
    }
    let one = Change::project_memories("pj-one");
    let two = Change::project_memories("pj-two");
    assert_eq!(sent, [one.clone(), two.clone(), one.clone()]);
    notices.finish(|event| sent.push(event));
    assert_eq!(sent, [one.clone(), two.clone(), one.clone(), one, two]);
}

#[test]
fn fleet_join_settle_scan_finds_a_row_inserted_behind_the_walk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let other = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    other.execute("INSERT INTO notes (id, type, content, project_path, created_at, updated_at) VALUES (10, 'smart', 'first', ?1, 1, 1)", [OLD]).unwrap();
    let stamp = join();
    let mut movement = joins::Move::new(&db, std::slice::from_ref(&stamp)).unwrap();
    assert!(matches!(
        db.with_connection(|conn| movement.step(conn, 1)).unwrap(),
        joins::Step::Moved { .. }
    ));
    other.execute("INSERT INTO notes (id, type, content, project_path, created_at, updated_at) VALUES (5, 'smart', 'late', ?1, 1, 1)", [OLD]).unwrap();
    assert!(matches!(
        db.with_connection(|conn| movement.step(conn, 1)).unwrap(),
        joins::Step::Moved { .. }
    ));
    assert!(!joins::applied(&other, &stamp).unwrap());
    assert_eq!(
        count(
            &other,
            "SELECT count(*) FROM notes WHERE project_path = ?1",
            NEW
        ),
        2
    );
    assert!(matches!(
        db.with_connection(|conn| movement.step(conn, 1)).unwrap(),
        joins::Step::Settled {
            newly_applied: true
        }
    ));
}

#[test]
fn fleet_join_crossing_change_over_moves_rows_without_old_cleanup() {
    use mc_db::shared_store::change_over::{begin, convert, finish, OldStream};

    for before_begin in [0, 1, 2, 3] {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        db.with_connection(|conn| {
            memory(conn, "project", OLD, "Keep the first address");
            memory(conn, "project", OLD, "Keep the second address");
            conn.execute(
                "INSERT INTO replica_ids(global_id, kind, owner, level, subject, revision, seq)
              VALUES ('old-address', 'memory', ?1, 'project', 'old.subject', 2, 1)",
                [OLD],
            )
            .unwrap();
        });
        let stamp = join();
        let mut movement = joins::Move::new(&db, std::slice::from_ref(&stamp)).unwrap();
        for _ in 0..before_begin {
            assert!(matches!(
                db.with_connection(|conn| movement.step(conn, 1)).unwrap(),
                joins::Step::Moved { .. }
            ));
        }
        let legacy_owner = |conn: &mut Connection| {
            conn.query_row(
                "SELECT owner FROM replica_ids WHERE global_id = 'old-address'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        };
        let old_owner_at_begin = db.with_connection(legacy_owner);
        begin(
            &db,
            OldStream {
                last_seq: 5,
                gap: true,
            },
        )
        .unwrap();
        if before_begin == 0 {
            while !convert(&db, 1).unwrap().finished {}
            assert!(finish(&db).unwrap().is_some());
            db.with_connection(|conn| {
                conn.execute("DELETE FROM replica_outbox WHERE kind = 'memory' AND local_id =
                    (SELECT id FROM memories WHERE owner_id = ?1 ORDER BY id LIMIT 1)", [OLD]).unwrap();
                conn.execute("INSERT INTO replica_outbox(kind,local_id,global_id,level,owner,revision,base_revision,change,created_at,actor)
                    SELECT 'memory',id,'old-waiting-snapshot','project',owner_id,revision,revision,'update',1,'ck-mc'
                    FROM memories WHERE owner_id = ?1 ORDER BY id LIMIT 1", [OLD]).unwrap();
            });
        }
        while let joins::Step::Moved { .. } =
            db.with_connection(|conn| movement.step(conn, 1)).unwrap()
        {}
        db.with_connection(|conn| {
            assert_eq!(legacy_owner(conn), old_owner_at_begin);
            assert_eq!(
                count(
                    conn,
                    "SELECT count(*) FROM memories WHERE owner_id = ?1",
                    NEW
                ),
                2
            );
            assert!(joins::applied(conn, &stamp).unwrap());
            if before_begin == 0 {
                assert_eq!(
                    count(
                        conn,
                        "SELECT count(*) FROM replica_outbox WHERE global_id = ?1",
                        "old-waiting-snapshot"
                    ),
                    1,
                    "moving live rows must not retire an old-format snapshot"
                );
            }
        });
    }
}

#[test]
fn fleet_join_restores_checkpoint_policy_when_a_write_fails() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.pragma_update(None, "wal_autocheckpoint", 37).unwrap();
        conn.execute(
            "INSERT INTO notes (type, content, project_path, created_at, updated_at)
             VALUES ('smart', 'kept on error', ?1, 1, 1)",
            [OLD],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TEMP TRIGGER fail_join BEFORE UPDATE OF project_path ON notes BEGIN
                SELECT RAISE(ABORT, 'injected join write failure');
             END;",
        )
        .unwrap();
    });
    let stamp = join();
    let error = joins::apply(&db, &stamp).err().unwrap();
    assert!(
        error.to_string().contains("injected join write failure"),
        "{error}"
    );
    db.with_connection(|conn| {
        assert_eq!(
            conn.pragma_query_one::<i32>(None, "wal_autocheckpoint")
                .unwrap(),
            37
        );
        assert!(conn.is_autocommit());
        assert!(!joins::applied(conn, &stamp).unwrap());
        assert_eq!(
            count(
                conn,
                "SELECT count(*) FROM notes WHERE project_path = ?1",
                OLD
            ),
            1
        );
        conn.execute_batch("DROP TRIGGER fail_join").unwrap();
    });
    joins::apply(&db, &stamp).unwrap();
    db.with_connection(|conn| {
        assert_eq!(
            conn.pragma_query_one::<i32>(None, "wal_autocheckpoint")
                .unwrap(),
            37
        );
        assert_eq!(
            count(
                conn,
                "SELECT count(*) FROM notes WHERE project_path = ?1",
                NEW
            ),
            1
        );
    });
}

#[test]
fn fleet_join_generic_rows_advance_the_wake_revision_once_per_batch() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let before = db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO notes (type, content, project_path, created_at, updated_at)
             VALUES ('smart', 'one', ?1, 1, 1), ('smart', 'two', ?1, 1, 1)",
            [OLD],
        )
        .unwrap();
        crate::memory_changed::revision(conn).unwrap()
    });
    let stamp = join();
    let mut movement = joins::Move::new(&db, std::slice::from_ref(&stamp)).unwrap();
    db.with_connection(|conn| {
        assert!(matches!(
            movement.step(conn, 2).unwrap(),
            joins::Step::Moved { .. }
        ));
        assert_eq!(
            count(
                conn,
                "SELECT count(*) FROM notes WHERE project_path = ?1",
                NEW
            ),
            2
        );
        assert_eq!(crate::memory_changed::revision(conn).unwrap(), before + 1);
        assert_eq!(
            count(
                conn,
                "SELECT count(*) FROM identity_merge_log WHERE from_identity = ?1",
                OLD
            ),
            1
        );
        assert!(matches!(
            movement.step(conn, 2).unwrap(),
            joins::Step::Settled { .. }
        ));
        assert_eq!(crate::memory_changed::revision(conn).unwrap(), before + 1);
    });
}

#[test]
#[ignore = "file-store timing with large filing ledgers"]
fn fleet_join_measure_filing_ledger_batches() {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    #[derive(Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
    struct Sample {
        commit_and_checkpoint: Duration,
        table: String,
        statements: Duration,
        commit: Duration,
        checkpoint: Duration,
        frames: i32,
    }

    thread_local! {
        static WAL_SAMPLE: Cell<Option<(Instant, i32, Duration)>> = const { Cell::new(None) };
    }

    let dir = tempfile::tempdir().unwrap();
    let seeded = dir.path().join("seeded.db");
    let db = ContextDb::create_for_tests(&seeded).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(&format!(
            "BEGIN;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 50000)
             INSERT INTO memory_decision_receipts (decision_key, project_path, receipt_json, resolved_at)
               SELECT 'decision-' || i, CASE WHEN i % 6 = 0 THEN '{OLD}' ELSE 'other' END,
                       json_object('state', 'applied', 'reason', 'synthetic data'), i FROM n;
             INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at, before_json, after_json)
               SELECT project_path, decision_key, 'new', receipt_json, resolved_at,
                       json_object('text', printf('%03072d', resolved_at)),
                       json_object('text', printf('%03072d', resolved_at)) FROM memory_decision_receipts;
             COMMIT;
             PRAGMA wal_checkpoint(TRUNCATE);"
        )).unwrap();
    });
    drop(db);

    for (mode, instrument, in_commit) in [
        ("native", false, true),
        ("inline", true, true),
        ("between", true, false),
    ] {
        let path = dir.path().join(format!("{mode}.db"));
        std::fs::copy(&seeded, &path).unwrap();
        let db = ContextDb::open(&path).unwrap();
        db.with_connection(|conn| {
            let threshold: i32 = conn.pragma_query_one(None, "wal_autocheckpoint").unwrap();
            let synchronous: i32 = conn.pragma_query_one(None, "synchronous").unwrap();
            println!("{mode}: SQLite {}, threshold {threshold}, synchronous {synchronous}", rusqlite::version());
            if instrument {
                conn.wal_hook(Some(move |wal: &mut rusqlite::hooks::Wal, frames| {
                    let released = Instant::now();
                    let checkpoint = if in_commit && frames >= threshold {
                        wal.checkpoint()?;
                        released.elapsed()
                    } else {
                        Duration::ZERO
                    };
                    WAL_SAMPLE.set(Some((released, frames, checkpoint)));
                    Ok(())
                })).unwrap();
            }
            let started = Instant::now();
            let mut progress = pool::Progress::default();
            let mut samples = Vec::new();
            let mut longest_hold = Duration::ZERO;
            loop {
                let selected = progress.find(conn, OLD, Some(Kind::Project), false, 1).unwrap();
                if selected.is_empty() {
                    break;
                }
                let begin = Instant::now();
                let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
                let batch = pool::move_batch(&tx, &mut progress, pool::Pair {
                    from: OLD, to: NEW, join_kind: Some(Kind::Project),
                }, 701, &selected).unwrap();
                let end = Instant::now();
                tx.commit().unwrap();
                let returned = Instant::now();
                let (released, frames, mut checkpoint) = WAL_SAMPLE.take().unwrap_or_else(|| (returned,
                    conn.query_row("PRAGMA main.wal_checkpoint(NOOP)", [], |row| row.get(1)).unwrap(), Duration::ZERO));
                if !in_commit && frames >= threshold {
                    let started = Instant::now();
                    conn.wal_checkpoint_v2(Some("main"), rusqlite::wal::CheckpointMode::PASSIVE).unwrap();
                    checkpoint = started.elapsed();
                }
                let commit = returned.duration_since(end);
                longest_hold = longest_hold.max(released.duration_since(begin));
                assert_eq!(batch.count, 1);
                samples.push(Sample {
                    commit_and_checkpoint: if in_commit { commit } else { commit + checkpoint },
                    table: batch.rows[NEW].keys().next().unwrap().clone(),
                    statements: end.duration_since(begin),
                    commit,
                    checkpoint,
                    frames,
                });
            }
            samples.sort_unstable_by(|a, b| b.cmp(a));
            println!("{mode}: {} one-row batches, total {:?} (no pauses), longest measured begin-to-release {longest_hold:?}, slowest commits including checkpoint: {:?}", samples.len(), started.elapsed(), &samples[..5]);
            for table in ["memory_journal", "memory_decision_receipts"] {
                let sql = format!("SELECT count(*) FROM {table} WHERE project_path = ?1");
                assert_eq!(count(conn, &sql, NEW), 8_333);
                assert_eq!(count(conn, &sql, OLD), 0);
                assert_eq!(count(conn, &sql, "other"), 41_667);
            }
        });
    }
}

#[tokio::test]
async fn fleet_join_moves_project_and_agent_rows_at_start_and_keeps_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    db.with_connection(|conn| {
        memory(conn, "project", OLD, "Keep the joiner's project edits");
        memory(conn, "agent", "agent-new", "The agent has one copy");
        memory(conn, "agent", "agent-old", "The agent has one copy");
        conn.execute_batch(&format!(
            "
            INSERT INTO session_projects VALUES ('ses', 'opencode', '{OLD}', 1);
            INSERT INTO notes (type, content, session_id, project_path, created_at, updated_at)
                VALUES ('session', 'note', 'ses', '{OLD}', 1, 1);
            INSERT INTO memory_observations (content, session_id, agent_id, project_id, created_at)
                VALUES ('observation', 'ses', 'agent-old', '{OLD}', 1);
            INSERT INTO dream_schedules (level, owner_id, task, schedule) VALUES
                ('agent', 'agent-old', 'task', 'old'), ('agent', 'agent-new', 'task', 'new'),
                ('project', '{OLD}', 'task', 'project');
            INSERT INTO dream_locks VALUES ('agent', 'agent-old', 'holder', 'task', 1, 2);
            INSERT INTO dream_task_runs (task, kind, level, owner_id, profile, started_at)
                VALUES ('task', 'kind', 'agent', 'agent-old', 'profile', 1);"
        ))
        .unwrap();
    });
    drop(db);

    let db = Arc::new(ContextDb::open(&path).unwrap());
    let status = History(Mutex::new(Some(vec![join()])));
    assert!(joins::round(&status, &db).await);
    db.with_connection(|conn| {
        assert!(joins::applied(conn, &join()).unwrap());
        for (table, key, new) in [
            ("session_projects", "project_path", NEW),
            ("notes", "project_path", NEW),
            ("memory_observations", "project_id", NEW),
            ("dream_locks", "owner_id", "agent-new"),
            ("dream_task_runs", "owner_id", "agent-new"),
        ] {
            assert_eq!(count(conn, &format!("SELECT count(*) FROM {table} WHERE {key} = ?1"), new), 1, "{table}");
        }
        assert_eq!(count(conn, "SELECT count(*) FROM memories WHERE owner_id IN (?1, 'agent-old')", OLD), 0);
        assert_eq!(count(conn, "SELECT count(*) FROM memories WHERE level = 'agent' AND owner_id = ?1 AND status = 'active'", "agent-new"), 1);
        assert_eq!(count(conn, "SELECT count(*) FROM memories WHERE owner_id = ?1 AND status = 'archived' AND superseded_by_memory_id IS NOT NULL", "agent-new"), 1);
        assert_eq!(count(conn, "SELECT count(*) FROM memories WHERE owner_id = ?1 AND source_agent_id = 'agent-old'", NEW), 1);
        assert_eq!(count(conn, "SELECT count(*) FROM memory_observations WHERE agent_id = ?1", "agent-old"), 1);
        assert_eq!(count(conn, "SELECT count(*) FROM dream_schedules WHERE owner_id = ?1 AND schedule = 'new'", "agent-new"), 1);
        assert_eq!(count(conn, "SELECT count(*) FROM dream_schedules WHERE owner_id = ?1 AND schedule = 'project'", NEW), 1);
    });
}

/// Which old rows were imported into a project follows it to its new id. A row
/// both projects imported is recorded once there.
#[test]
fn fleet_join_moves_the_import_entries_of_a_project() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(&format!(
            "INSERT INTO mc_import_origins (namespace, source_table, source_key, destination_key, import_id) VALUES
                ('{OLD}', 'memories', '1', '5', 'old'), ('{OLD}', 'memories', '2', '6', 'old'),
                ('{OLD}', 'notes', '1', '7', 'old'), ('{NEW}', 'memories', '1', '9', 'new'),
                ('user', 'user_memories', '1', '3', 'old');"
        ))
        .unwrap();
    });
    joins::apply(&db, &join()).unwrap();
    db.with_connection(|conn| {
        let entries = conn
            .prepare(
                "SELECT namespace || ' ' || source_table || ' ' || source_key || ' ' || destination_key
                   FROM mc_import_origins ORDER BY 1",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            entries,
            [
                format!("{NEW} memories 1 9"),
                format!("{NEW} memories 2 6"),
                format!("{NEW} notes 1 7"),
                "user user_memories 1 3".to_owned(),
            ]
        );
    });
}

#[test]
fn fleet_join_keeps_workspace_cache_while_the_legacy_source_keeps_its_guard() {
    for conflicting in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        db.with_connection(|conn| {
            conn.execute_batch(&format!("
                INSERT INTO workspaces (id, name, created_at, updated_at) VALUES (1, 'old', 1, 1), (2, 'fleet', 1, 1);
                INSERT INTO workspace_members VALUES (1, 'git:source', 'legacy', '/legacy', 1), (1, '{OLD}', 'joiner', '/joiner', 1);
            ")).unwrap();
            if conflicting {
                conn.execute_batch(&format!("INSERT INTO workspace_members VALUES
                    (2, 'pj-legacy', 'legacy', '/legacy', 1), (2, '{NEW}', 'fleet', '/fleet', 1)")).unwrap();
            }
            memory(conn, "project", "git:source", "Legacy fact");
            memory(conn, "project", OLD, "Join fact");
            let result = pool::move_step(conn, &mut pool::Progress::default(), "git:source", "pj-legacy", &Default::default(), 1, 10).unwrap();
            assert_eq!(matches!(result, pool::Outcome::Held(_)), conflicting);
            assert_eq!(count(conn, "SELECT count(*) FROM workspace_members WHERE project_path = ?1 AND workspace_id = 1", "pj-legacy"), i64::from(!conflicting));
        });
        joins::apply(&db, &join()).unwrap();
        db.with_connection(|conn| {
            assert!(joins::applied(conn, &join()).unwrap());
            assert_eq!(count(conn, "SELECT count(*) FROM memories WHERE owner_id = ?1", NEW), 1);
            assert_eq!(count(conn, "SELECT count(*) FROM workspace_members WHERE project_path = ?1 AND workspace_id = 1", OLD), 1);
            assert_eq!(count(conn, "SELECT count(*) FROM workspace_members WHERE project_path = ?1 AND workspace_id = 1", NEW), 0);
        });
    }
}

#[tokio::test]
async fn fleet_join_empty_or_unavailable_history_does_not_move_anything() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    db.with_connection(|conn| memory(conn, "project", OLD, "Keep the old id for now"));
    // The reader's contract test supplies none, join_pending and applying
    // and a refused call; the mover only sees inactive or unavailable.
    for (status, succeeded) in [(Some(Vec::new()), true), (None, false)] {
        assert_eq!(
            joins::round(&History(Mutex::new(status)), &db).await,
            succeeded
        );
        db.with_connection(|conn| {
            assert_eq!(
                count(
                    conn,
                    "SELECT count(*) FROM memories WHERE owner_id = ?1",
                    OLD
                ),
                1
            );
            assert!(joins::recorded(conn).unwrap().is_empty());
        });
    }
}

fn wire_history(stamps: &[FinishedJoin], with_rename: bool) -> History {
    let mut entries = serde_json::to_value(stamps).unwrap();
    if with_rename {
        entries[stamps.len() - 1]["id_changes"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "kind": "agent_name", "agent_id": "agent-carried",
                "old_name": "agent-carried", "new_name": "agent-renamed"
            }));
    }
    let reply = json!({"result": {"incarnation": "run", "joins": entries}});
    History(Mutex::new(join_history::decode(
        &serde_json::to_vec(&reply).unwrap(),
    )))
}

#[tokio::test]
async fn fleet_join_name_only_matches_empty_changes_and_replays_the_same_stamp() {
    let mut arrival = join();
    arrival.seq += 1;
    arrival.done_at_ms += 1;
    arrival.id_changes.clear();

    for with_rename in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let first = join();
        joins::apply(&db, &first).unwrap();
        db.with_connection(|conn| {
            memory(
                conn,
                "project",
                OLD,
                "Written by a session still using the old id",
            );
            memory(conn, "agent", "agent-carried", "Keep this agent's owner id");
        });
        let before = db.with_connection(|conn| conn.total_changes());
        let stamps = [first, arrival.clone()];

        assert!(joins::round(&wire_history(&stamps, with_rename), &db).await);
        db.with_connection(|conn| {
            assert_eq!(
                conn.total_changes() - before,
                1,
                "only the arrival mark is written"
            );
            assert!(joins::applied(conn, &arrival).unwrap());
            assert_eq!(joins::recorded(conn).unwrap(), stamps);
        });

        // A later poll with the same stamp checks for writes from old sessions,
        // rather than recording a new arrival, even if the rename is absent now.
        assert!(joins::round(&wire_history(&stamps, !with_rename), &db).await);
        db.with_connection(|conn| {
            assert_eq!(joins::recorded(conn).unwrap(), stamps);
            assert_eq!(
                count(
                    conn,
                    "SELECT count(*) FROM memories WHERE owner_id = ?1",
                    NEW
                ),
                1
            );
            assert_eq!(
                count(
                    conn,
                    "SELECT count(*) FROM memories WHERE owner_id = ?1",
                    "agent-carried"
                ),
                1
            );
        });
    }
}

#[tokio::test]
async fn fleet_join_agent_name_leaves_the_store_bytes_identical() {
    let dir = tempfile::tempdir().unwrap();
    let seed = dir.path().join("seed.db");
    let db = ContextDb::create_for_tests(&seed).unwrap();
    db.with_connection(|conn| {
        memory(conn, "project", OLD, "Keep the joiner's project edits");
        memory(
            conn,
            "agent",
            "agent-old",
            "Move the agent's edits to its new id",
        );
        memory(
            conn,
            "agent",
            "agent-carried",
            "A name collision must not move this row",
        );
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    });
    drop(db);

    let stamp = join();
    let mut snapshots = Vec::new();
    for with_rename in [false, true] {
        let path = dir.path().join(format!("{with_rename}.db"));
        std::fs::copy(&seed, &path).unwrap();
        let db = Arc::new(ContextDb::open(&path).unwrap());
        assert!(
            joins::round(
                &wire_history(std::slice::from_ref(&stamp), with_rename),
                &db
            )
            .await
        );
        let snapshot = dir.path().join(format!("snapshot-{with_rename}.db"));
        db.with_connection(|conn| {
            assert!(joins::applied(conn, &stamp).unwrap());
            for id in [NEW, "agent-new"] {
                assert_eq!(
                    count(
                        conn,
                        "SELECT count(*) FROM memories WHERE owner_id = ?1",
                        id
                    ),
                    1
                );
            }
            // The move timestamps its log and the outbox trigger timestamps
            // its captures. Normalize those clocks before copying every table.
            conn.execute_batch(
                "UPDATE identity_merge_log SET merged_at = 0;
                 UPDATE replica_outbox SET created_at = 0;",
            )
            .unwrap();
            conn.execute("VACUUM INTO ?1", [snapshot.to_str().unwrap()])
                .unwrap();
        });
        snapshots.push(std::fs::read(snapshot).unwrap());
    }
    assert!(
        snapshots[0] == snapshots[1],
        "an agent rename changed the store bytes"
    );
}

#[test]
fn fleet_join_repeated_stamp_does_not_write_and_newer_join_keeps_earlier_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| memory(conn, "project", OLD, "Original fact"));
    let first = join();
    joins::apply(&db, &first).unwrap();
    let writes = db.with_connection(|conn| conn.total_changes());
    joins::apply(&db, &first).unwrap();
    assert_eq!(db.with_connection(|conn| conn.total_changes()), writes);

    let end = "pj-0000000000000003";
    let mut second = first;
    second.seq += 1;
    second.done_at_ms += 1;
    second.id_changes = vec![IdChange {
        kind: Kind::Project,
        old_id: NEW.into(),
        new_id: end.into(),
    }];
    db.with_connection(|conn| memory(conn, "project", OLD, "Arrived from a pre-join session"));
    joins::apply(&db, &second).unwrap();
    db.with_connection(|conn| {
        assert_eq!(joins::recorded(conn).unwrap().len(), 2);
        assert_eq!(
            count(
                conn,
                "SELECT count(*) FROM memories WHERE owner_id = ?1",
                end
            ),
            2
        );
        assert_eq!(
            count(
                conn,
                "SELECT count(*) FROM memories WHERE owner_id IN (?1, 'pj-0000000000000002')",
                OLD
            ),
            0
        );
    });
}

#[tokio::test]
async fn fleet_join_registry_wakes_the_worker_without_any_legacy_rows() {
    struct Source(Mutex<Vec<FinishedJoin>>, tokio::sync::Notify);
    #[async_trait]
    impl JoinHistoryReader for Source {
        async fn read(&self) -> Option<Vec<FinishedJoin>> {
            let status = self.0.lock().unwrap().clone();
            self.1.notify_one();
            Some(status)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    db.with_connection(|conn| memory(conn, "project", OLD, "Move after the registry changes"));
    let wake = Arc::new(super::Wake::default());
    let reader = Arc::new(Source(Mutex::new(Vec::new()), Default::default()));
    let changed = Arc::new(tokio::sync::Notify::new());
    db.wake_replica_on_memory_changes(Arc::clone(&changed));
    let worker = tokio::spawn({
        let reader = Arc::clone(&reader);
        let db = Arc::clone(&db);
        let wake = Arc::clone(&wake);
        async move { joins::run(reader.as_ref(), db, wake).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        reader.1.notified().await;
        *reader.0.lock().unwrap() = vec![join()];
        wake.registry_changed();
        loop {
            changed.notified().await;
            if db.with_connection(|conn| joins::applied(conn, &join()).unwrap()) {
                break;
            }
        }
    })
    .await
    .unwrap();
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
}

#[test]
#[ignore = "destructive rehearsal: requires an explicitly provided store copy under target/scratch"]
fn fleet_join_rehearse_on_store_copy() {
    let path = std::path::PathBuf::from(
        std::env::var_os("MC_JOIN_COPY")
            .expect("set MC_JOIN_COPY to the store copy under target/scratch"),
    );
    let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/scratch")
        .canonicalize()
        .expect("create target/scratch first");
    assert!(
        path.is_absolute() && path.starts_with(&scratch),
        "use an absolute path under target/scratch"
    );
    let path = path.canonicalize().expect("the copy must exist");
    assert!(
        path.starts_with(&scratch),
        "the copy cannot resolve outside target/scratch"
    );
    #[cfg(unix)]
    for suffix in ["", "-wal", "-shm", "-journal"] {
        use std::os::unix::fs::MetadataExt;
        let mut candidate = path.clone().into_os_string();
        candidate.push(suffix);
        let candidate = std::path::PathBuf::from(candidate);
        if let Ok(meta) = candidate.symlink_metadata() {
            assert!(
                meta.is_file() && meta.nlink() == 1,
                "refusing a linked database file"
            );
        }
    }
    let mut stamp = join();
    stamp.hub_id = "rehearsal".into();
    stamp.done_at_ms = super::now_ms();
    stamp.seq = stamp.done_at_ms;
    stamp.id_changes = vec![IdChange {
        kind: Kind::Project,
        old_id: std::env::var("MC_JOIN_OLD_PROJECT").expect("set MC_JOIN_OLD_PROJECT"),
        new_id: std::env::var("MC_JOIN_NEW_PROJECT").expect("set MC_JOIN_NEW_PROJECT"),
    }];
    let db = ContextDb::open(&path).unwrap();
    println!("rehearsal: {:?}", joins::apply(&db, &stamp).unwrap());
}
