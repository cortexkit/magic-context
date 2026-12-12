// Measure a complete fleet join and its backstop against the same rows
// with different numbers of closed chats.
use super::*;
use std::time::{Duration, Instant};

const OLD: &str = "pj-0000000000000001";
const NEW: &str = "pj-0000000000000002";

fn fixture(closed: usize) -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    let tx = conn.transaction().unwrap();
    for i in 0..5_000 {
        let text = format!("memory number {i}");
        tx.prepare_cached(
                "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                     first_seen_at, created_at, updated_at, last_seen_at, source_agent_id)
                 VALUES ('project', ?1, 'swe:naming', 'NAMING', ?2, ?3, 1, 1, 1, 1, 'agent-old')",
            )
            .unwrap()
            .execute(params![OLD, text, crate::memory_writes::normalized_hash(&text)])
            .unwrap();
    }
    // 300 chats of 1,000 project-keyed rows each: 300,000 chat rows.
    for s in 0..300 {
        let session = format!("chat-{s:03}");
        let publication = format!("pub-{s:03}");
        tx.prepare_cached("INSERT INTO session_projects(session_id, harness, project_path, updated_at) VALUES (?1,'pi',?2,1)")
                .unwrap().execute(params![session, OLD]).unwrap();
        tx.prepare_cached("INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at) VALUES (?1, ?2, ?3, ?4, 1)")
                .unwrap().execute(params![publication, OLD, session, s + 1]).unwrap();
        tx.prepare_cached("INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt, stage, session_id, harness, carrier, state, request_json, started_at)
                 VALUES (?1, ?2, ?3, 1, 'turn_one', ?4, 'pi', 'ck-mc', 'published', '{}', 1)")
                .unwrap().execute(params![format!("[\"{OLD}\",\"{publication}\",1,\"turn_one\"]"), OLD, publication, session]).unwrap();
        for k in 0..2 {
            tx.prepare_cached("INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content, state) VALUES (?1, ?2, ?3, 'Decisions', 'fact', 'applied')")
                    .unwrap().execute(params![OLD, publication, k]).unwrap();
        }
        for i in 0..995 {
            tx.prepare_cached("INSERT INTO notes(type, status, content, session_id, project_path, created_at, updated_at, harness) VALUES ('session','active',?1,?2,?3,1,1,'pi')")
                    .unwrap().execute(params![format!("note {i}"), session, OLD]).unwrap();
        }
    }
    tx.commit().unwrap();
    if closed > 0 {
        use crate::agent_data::journal::{Journal, Moving, MovingState};
        let journal = Journal::load(crate::agent_data::journal::path(&path));
        journal
            .change(|c| {
                for s in 0..closed {
                    c.session_mut("thalamus-harness", "pi", &format!("chat-{s:03}"))
                        .moving = Some(Moving {
                        cut: "0123456789abcdef0123456789abcdef".into(),
                        state: MovingState::Frozen,
                    });
                }
            })
            .unwrap();
    }
    (dir, db)
}

struct Measured {
    total: Duration,
    longest_hold: Duration,
    longest_write: Duration,
    steps: usize,
}

fn measure(db: &ContextDb, join: &FinishedJoin) -> Measured {
    let started = Instant::now();
    let mut movement = Move::new(db, std::slice::from_ref(join)).unwrap();
    let mut longest_hold = Duration::ZERO;
    let mut steps = 0;
    loop {
        let t = Instant::now();
        let step = db
            .with_connection(|conn| movement.step_with(conn, None, || {}))
            .unwrap();
        longest_hold = longest_hold.max(t.elapsed());
        steps += 1;
        if let Step::Settled { .. } = step {
            break;
        }
    }
    Measured {
        total: started.elapsed(),
        longest_hold,
        longest_write: movement.pace.longest.elapsed,
        steps,
    }
}

#[test]
#[ignore]
fn r2_join_cost() {
    let join = FinishedJoin {
        seq: 1,
        hub_id: "cd".repeat(32),
        done_at_ms: 700,
        id_changes: vec![IdChange {
            kind: Kind::Project,
            old_id: OLD.into(),
            new_id: NEW.into(),
        }],
    };
    let closed_list: Vec<usize> = std::env::var("R2_CLOSED")
        .unwrap_or_else(|_| "0,1,50".into())
        .split(',')
        .map(|v| v.parse().unwrap())
        .collect();
    let trials: usize = std::env::var("R2_TRIALS").map_or(2, |v| v.parse().unwrap());
    for closed in closed_list {
        for trial in 0..trials {
            let (_dir, db) = fixture(closed);
            let first = measure(&db, &join);
            let second = measure(&db, &join);
            let left: i64 = db
                .with_connection(|c| {
                    c.query_row(
                        "SELECT count(*) FROM notes WHERE project_path=?1",
                        [OLD],
                        |r| r.get(0),
                    )
                })
                .unwrap();
            let moved: i64 = db
                .with_connection(|c| {
                    c.query_row(
                        "SELECT count(*) FROM notes WHERE project_path=?1",
                        [NEW],
                        |r| r.get(0),
                    )
                })
                .unwrap();
            assert_eq!(
                (first.steps, second.steps, left, moved),
                (3051, 1, 0, 298_500)
            );
            eprintln!(
                    "R2JOIN closed={closed} trial={trial} first_total_ms={} first_steps={} first_longest_connection_hold_ms={} first_longest_write_ms={} second_total_ms={} second_steps={} second_longest_connection_hold_ms={} notes_left_old={left} notes_new={moved}",
                    first.total.as_millis(),
                    first.steps,
                    first.longest_hold.as_millis(),
                    first.longest_write.as_millis(),
                    second.total.as_millis(),
                    second.steps,
                    second.longest_hold.as_millis(),
                );
        }
    }
}
