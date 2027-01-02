//! A parked delete takes the retire's fence down, but the chat stays
//! closed: an index call that was already running for it when the retire
//! began writes nothing after the park, whether the delete stopped before
//! or after the search index's steps. The order is forced with barriers on
//! the indexer's thread, after its first 200-message write transaction
//! commits and before it opens the next.

use std::sync::{Arc, Barrier};
use std::time::Duration;

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role, SessionRef};
use rusqlite::Connection;

use crate::retire::rows::{Role as StampRole, Row as Stamp};
use crate::retire::tests::fixture_tests::{seed_row, AGENT, GONE, HARNESS};
use crate::retire::tests::support_tests::{keep_state, nothing_listed, TestHost};
use crate::retire::{Done, Retire};

/// Messages whose text is the chat's own; 201 of them make the indexer
/// write two transactions, 200 and 1.
fn secret_entries(count: u64) -> Vec<Entry> {
    (1..=count)
        .map(|ordinal| {
            Entry::new(
                ordinal,
                format!("park-probe-message-{ordinal}"),
                Role::User,
                ordinal,
                vec![Part::new(
                    format!("park-probe-part-{ordinal}"),
                    PartBody::Text {
                        text: format!("retired chat secret ordinal {ordinal}").into(),
                    },
                )],
            )
        })
        .collect()
}

fn text_rows(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM message_history_fts
          WHERE session_id = ?1 AND content LIKE 'retired chat secret%'",
        [GONE],
        |row| row.get(0),
    )
    .unwrap()
}

/// How the retire's delete of the chat ends while the indexer waits.
#[derive(Clone, Copy)]
enum Ending {
    /// The delete finishes.
    Deleted,
    /// Every attempt fails at `table` until the delete is parked.
    ParkedAt(&'static str),
}

/// Index 201 messages of the chat on another thread, stop it after its
/// first write transaction, run the real delete to its `ending`, then let
/// the indexer go on. Returns the chat's text rows in the search index.
async fn index_across_a_delete(ending: Ending) -> i64 {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let conn = crate::retire::tests::fixture_tests::store(dir.path());
    if let Ending::ParkedAt(table) = ending {
        seed_row(&conn, table, GONE, HARNESS, 1).unwrap();
        conn.execute_batch(&format!(
            "CREATE TEMP TRIGGER park_probe_stuck BEFORE DELETE ON {table}
             BEGIN SELECT RAISE(ABORT, 'the probe refuses this delete'); END;"
        ))
        .unwrap();
    }
    assert!(crate::retire::rows::insert(
        &conn,
        &Stamp {
            session: SessionRef::new("thalamus", HARNESS, GONE),
            agent_id: AGENT.into(),
            role: StampRole::Head,
        },
        1,
    )
    .unwrap());
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new("thalamus", HARNESS, GONE));
    let retire = Retire::new(nothing_listed(), Arc::clone(&host));

    let committed = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let indexer = std::thread::spawn({
        let (committed, release) = (Arc::clone(&committed), Arc::clone(&release));
        move || {
            let mut conn = Connection::open(path).unwrap();
            conn.busy_timeout(Duration::from_secs(120)).unwrap();
            crate::search::messages::after_next_index_commit(Box::new(move || {
                committed.wait();
                release.wait();
            }));
            crate::search::messages::index(&mut conn, HARNESS, GONE, &secret_entries(201)).unwrap();
        }
    });

    committed.wait();
    assert_eq!(text_rows(&host.conn.lock().unwrap()), 200);
    let named = std::collections::BTreeSet::from([AGENT.to_owned()]);
    match ending {
        Ending::Deleted => assert_eq!(
            retire.delete_chat(AGENT, GONE, &named).await.unwrap(),
            Done::Deleted
        ),
        Ending::ParkedAt(_) => {
            for _ in 0..crate::retire::rows::PARK_AFTER {
                assert!(retire.delete_chat(AGENT, GONE, &named).await.is_err());
            }
            let conn = host.conn.lock().unwrap();
            assert_eq!(
                crate::retire::rows::decided(&conn, GONE)
                    .unwrap()
                    .map(|(state, _)| state)
                    .as_deref(),
                Some("parked")
            );
            // The park took the fence down: the triggers cannot be what
            // keeps the indexer out.
            assert_eq!(
                crate::context_migrations::retire_114::missing_fence(&conn)
                    .unwrap()
                    .len(),
                crate::context_migrations::retire_114::triggers().len()
            );
        }
    }
    release.wait();
    indexer.join().unwrap();
    let rows = text_rows(&host.conn.lock().unwrap());
    rows
}

/// The control: a delete that finishes leaves no text behind the indexer.
#[tokio::test]
async fn a_running_index_call_writes_nothing_after_a_completed_delete() {
    assert_eq!(index_across_a_delete(Ending::Deleted).await, 0);
}

/// The delete stops before the search index's steps: the 200 rows the
/// indexer wrote before the retire stay (the delete never reached them) and
/// the 201st is not written after the park.
#[tokio::test]
async fn a_running_index_call_writes_nothing_after_a_delete_is_parked_early() {
    assert_eq!(
        index_across_a_delete(Ending::ParkedAt("memory_publications")).await,
        200
    );
}

/// The delete stops after the search index's steps removed the chat's text:
/// none of it comes back after the park.
#[tokio::test]
async fn a_running_index_call_puts_no_text_back_after_a_delete_is_parked_late() {
    assert_eq!(
        index_across_a_delete(Ending::ParkedAt("compartments")).await,
        0
    );
}
