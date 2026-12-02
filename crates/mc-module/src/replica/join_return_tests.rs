//! Join histories that bring an id back: the joins are composed in
//! sequence order, so a returning id keeps its rows and only the ids the
//! history places elsewhere move or wait.

use std::sync::{Arc, Mutex};

use super::hub::InMemoryHub;
use super::join_history::FinishedJoin;
use super::join_status::{IdChange, Kind};
use super::join_tests::{done, drain, owns, status_for, with_reader, JoinReader, NEW, OLD};
use super::test_support::{memory, Computer};
use super::wire;
use crate::legacy_projects::joins;

/// A third project id, for a history that moves on after a return.
const THIRD: &str = "pj-0000000000000009";

/// `A -> B` is [`done`]; this is the join back, `B -> A`.
fn back() -> FinishedJoin {
    FinishedJoin {
        seq: 2,
        hub_id: "fleet Y again".into(),
        done_at_ms: 200,
        id_changes: vec![IdChange {
            kind: Kind::Project,
            old_id: NEW.into(),
            new_id: OLD.into(),
        }],
    }
}

fn with_agents(mut join: FinishedJoin, old: &str, new: &str) -> FinishedJoin {
    join.id_changes.push(IdChange {
        kind: Kind::Agent,
        old_id: old.into(),
        new_id: new.into(),
    });
    join
}

fn reader(history: &[FinishedJoin]) -> Arc<JoinReader> {
    Arc::new(JoinReader(Mutex::new((
        Some(status_for(history.last().unwrap())),
        Some(history.to_vec()),
    ))))
}

/// Every memory under `owner`, column by column.
fn rows_of(computer: &Computer, owner: &str) -> Vec<String> {
    computer.texts(&format!(
        "SELECT json_array(id, level, owner_id, content, normalized_hash, status, revision,
                updated_at, superseded_by_memory_id, metadata_json, source_project_id)
           FROM memories WHERE owner_id = '{owner}' ORDER BY id"
    ))
}

#[tokio::test]
async fn fleet_join_there_and_back_together_leaves_the_returning_id_untouched() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    memory(&a, OLD, "Stays under A");
    memory(&a, NEW, "Arrived under B");
    let before = rows_of(&a, OLD);
    // Any write to a row under A during the move is recorded here.
    a.execute(&format!(
        "CREATE TEMP TABLE touched (id INTEGER);
         CREATE TEMP TRIGGER watch_a AFTER UPDATE ON memories WHEN OLD.owner_id = '{OLD}'
         BEGIN INSERT INTO touched VALUES (OLD.id); END;"
    ));
    let history = [done(), back()];
    let reader = reader(&history);
    assert!(joins::round(reader.as_ref(), &a.db).await);
    assert_eq!(a.value::<i64>("SELECT count(*) FROM touched"), 0);
    let after = rows_of(&a, OLD);
    assert_eq!(after[0], before[0]);
    assert_eq!(after.len(), 2);
    assert_eq!(owns(&a, NEW), 0);
    assert_eq!(
        a.db.with_connection(|conn| joins::recorded(conn).unwrap()),
        history
    );

    let gate = with_reader(&a, reader);
    assert!(gate.may_use_stream(Some(super::join_tests::HUB)).await);
    drain(&a, &gate).await;
    let subjects: Vec<String> = hub.messages().into_iter().map(|m| m.subject).collect();
    assert_eq!(subjects.len(), 2);
    let a_subject = wire::subject("memory", Some("project"), OLD).unwrap();
    assert!(
        subjects.iter().all(|subject| *subject == a_subject),
        "{subjects:?}"
    );
}

#[tokio::test]
async fn fleet_join_there_restart_and_back_ends_with_every_fact_once_under_a() {
    let texts = [
        (OLD, "Only learned under A"),
        (OLD, "Same words on both sides"),
        (NEW, "Same words on both sides"),
        (NEW, "Only learned under B"),
    ];
    let hub = InMemoryHub::new();
    let mut a = Computer::new(&hub, 1);
    let reference = Computer::new(&InMemoryHub::new(), 2);
    for (owner, text) in texts {
        memory(&a, owner, text);
        memory(&reference, owner, text);
    }
    let total = a.value::<i64>("SELECT count(*) FROM memories");
    assert!(joins::round(reader(&[done()]).as_ref(), &a.db).await);
    assert_eq!((owns(&a, OLD), owns(&a, NEW)), (0, 4));

    a = Computer::open(&hub, 1, a.copy());
    assert!(joins::round(reader(&[done(), back()]).as_ref(), &a.db).await);
    assert_eq!((owns(&a, OLD), owns(&a, NEW)), (4, 0));
    assert_eq!(a.value::<i64>("SELECT count(*) FROM memories"), total);
    let mut expected = reference.live();
    expected.dedup();
    assert_eq!(a.live(), expected);
    assert_eq!(
        a.value::<i64>(&format!(
            "SELECT count(*) FROM memories WHERE owner_id = '{OLD}' AND status = 'archived'
               AND superseded_by_memory_id IS NOT NULL"
        )),
        1
    );
}

#[tokio::test]
async fn fleet_join_after_a_return_holds_late_rows_under_b_and_sends_late_rows_under_a() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    let history = [done(), back()];
    let reader = reader(&history);
    assert!(joins::round(reader.as_ref(), &a.db).await);
    let gate = with_reader(&a, reader.clone());
    memory(&a, NEW, "Late row from a session that still says B");
    memory(&a, OLD, "Late row under A");
    drain(&a, &gate).await;
    let a_subject = wire::subject("memory", Some("project"), OLD).unwrap();
    let subjects = || -> Vec<String> { hub.messages().into_iter().map(|m| m.subject).collect() };
    assert_eq!(subjects(), std::slice::from_ref(&a_subject));
    assert_eq!(owns(&a, NEW), 1);

    assert!(joins::round(reader.as_ref(), &a.db).await);
    assert_eq!((owns(&a, OLD), owns(&a, NEW)), (2, 0));
    drain(&a, &gate).await;
    assert_eq!(subjects(), [a_subject.clone(), a_subject]);
}

#[tokio::test]
async fn fleet_join_agent_there_and_back_keeps_the_returning_head_and_historical_fields() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    a.execute(
        "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                               first_seen_at, created_at, updated_at, last_seen_at, source_agent_id)
         VALUES ('agent', 'h1', 'swe:naming', 'NAMING', 'Kept by h1', 'kept', 1, 1, 1, 1, 'h1'),
                ('agent', 'hX', 'swe:naming', 'NAMING', 'Learned as hX', 'learned', 1, 1, 1, 1, 'hX');
         INSERT INTO dream_schedules (level, owner_id, task, schedule) VALUES
             ('agent', 'h1', 'task', 'kept'), ('agent', 'hX', 'other', 'arrived');",
    );
    let before = rows_of(&a, "h1");
    let history = [
        with_agents(done(), "h1", "hX"),
        with_agents(back(), "hX", "h1"),
    ];
    assert!(joins::round(reader(&history).as_ref(), &a.db).await);
    let after = rows_of(&a, "h1");
    assert_eq!(after[0], before[0]);
    assert_eq!(after.len(), 2);
    assert_eq!(owns(&a, "hX"), 0);
    assert_eq!(
        a.value::<i64>(
            "SELECT count(*) FROM memories WHERE owner_id = 'h1' AND source_agent_id = 'hX'"
        ),
        1
    );
    assert_eq!(
        a.value::<i64>(
            "SELECT count(*) FROM dream_schedules WHERE level = 'agent' AND owner_id = 'h1'"
        ),
        2
    );
}

#[tokio::test]
async fn fleet_join_moving_on_after_a_return_takes_both_earlier_ids_along() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    memory(&a, OLD, "Under A");
    memory(&a, NEW, "Under B");
    let onward = FinishedJoin {
        seq: 3,
        hub_id: "fleet Z".into(),
        done_at_ms: 300,
        id_changes: vec![IdChange {
            kind: Kind::Project,
            old_id: OLD.into(),
            new_id: THIRD.into(),
        }],
    };
    let history = [done(), back(), onward];
    let reader = reader(&history);
    assert!(joins::round(reader.as_ref(), &a.db).await);
    assert_eq!((owns(&a, OLD), owns(&a, NEW), owns(&a, THIRD)), (0, 0, 2));
    let gate = with_reader(&a, reader);
    memory(&a, OLD, "Late under A");
    memory(&a, NEW, "Late under B");
    drain(&a, &gate).await;
    let third = wire::subject("memory", Some("project"), THIRD).unwrap();
    let subjects: Vec<String> = hub.messages().into_iter().map(|m| m.subject).collect();
    assert_eq!(subjects, [third.clone(), third]);
}
