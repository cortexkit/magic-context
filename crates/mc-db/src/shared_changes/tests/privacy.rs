use std::sync::atomic::AtomicBool;

use super::*;

fn chat_project_rows(store: &Computer) {
    store.memory("memory", "a memory from this project");
    store.sql(
        "INSERT INTO primers(global_id,project_path,question,answer,created_at,updated_at)
               VALUES ('primer','p','why?','because',1,1);
               INSERT INTO memory_observations(global_id,project_id,content,session_id,created_at)
               VALUES ('observation','p','an observation','chat',1);",
    );
}

fn mark_local(store: &Computer) {
    store.sql("INSERT INTO context_store_meta(key,value) VALUES ('ck_mc_local_project:p','')");
    store.store.reset_export_eligibility();
}

#[test]
fn own_chat_project_holds_all_placed_versions_and_received_relays() {
    use crate::shared_store::may_relay;

    let mut before = Computer::new("before");
    mark_local(&before);
    chat_project_rows(&before);
    before.store.settle_local(200).unwrap();
    assert_eq!(before.store.private_count().unwrap(), 3);
    assert!(before.store.pending(10).unwrap().is_empty());

    let mut sender = Computer::new("sender");
    chat_project_rows(&sender);
    sender.store.settle_local(200).unwrap();
    let shareable = sender.store.pending(10).unwrap();
    assert_eq!(shareable.len(), 3);

    for marked_at_receive in [false, true] {
        let mut peer = Computer::new("peer");
        if marked_at_receive {
            mark_local(&peer);
        }
        peer.merge(shareable.clone());
        if !marked_at_receive {
            assert_eq!(peer.store.pending(10).unwrap().len(), 3);
            mark_local(&peer);
        }
        peer.db.with_connection(|conn| {
            for version in &shareable {
                assert!(
                    !may_relay(conn, version, Some(&|_, _| Ok(true))),
                    "{}",
                    version.id()
                );
            }
        });
        assert!(peer.store.pending(10).unwrap().is_empty());
        assert!(peer
            .store
            .snapshot()
            .unwrap()
            .next_part()
            .unwrap()
            .is_none());
    }

    mark_local(&sender);
    sender.sql(
        "UPDATE memories SET importance = 20;
                UPDATE primers SET answer = 'different';
                UPDATE memory_observations SET content = 'different';",
    );
    sender.store.settle_local(200).unwrap();
    assert_eq!(sender.store.private_count().unwrap(), 3);
    assert!(sender.store.pending(10).unwrap().is_empty());
    for prior in shareable {
        let stored = sender
            .db
            .with_connection(|conn| records::get_row(conn, prior.id()).unwrap());
        assert_eq!(
            stored.shared,
            Some(prior),
            "do not erase the old shared rank"
        );
    }
}

#[test]
fn one_pending_eligibility_pass_removes_fifty_project_holds_without_a_hub() {
    let mut replica = Computer::new("local");
    for row in 0..50 {
        replica.memory(&format!("memory-{row}"), &format!("fact {row}"));
    }
    assert_eq!(
        replica.store.sharing_counts().unwrap().waiting,
        50,
        "unsettled versions count"
    );
    replica.store.settle_local(200).unwrap();
    assert_eq!(
        replica.store.sharing_counts().unwrap().waiting,
        50,
        "uncredited eligible ranks count"
    );
    mark_local(&replica);
    let mut cursor = None;
    loop {
        cursor = replica
            .store
            .check_pending_eligibility(cursor.as_deref(), 8)
            .unwrap();
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(replica.store.sharing_counts().unwrap().waiting, 0);
    assert!(replica.store.pending(10).unwrap().is_empty());
    replica.sql("DELETE FROM context_store_meta WHERE key = 'ck_mc_local_project:p'");
    replica.store.reset_export_eligibility();
    assert_eq!(replica.store.sharing_counts().unwrap().waiting, 50);
}

#[test]
fn a_private_delete_or_reviewed_removal_does_not_replace_the_last_shared_rank() {
    use memory_writes::person::{purge_approved, ReviewedDelete};

    for remove in [false, true] {
        let mut a = Computer::new("a");
        let eligible = Arc::new(AtomicBool::new(true));
        let policy = eligible.clone();
        a.store = a.project_store()("a")
            .with_project_eligibility(move |_, _| Ok(policy.load(Ordering::SeqCst)));
        let local = a.memory("m", "fact");
        let shared = a.winner("m");
        let mut b = Computer::new("b");
        b.merge([shared.clone()]);

        eligible.store(false, Ordering::SeqCst);
        person_importance(&a, 42);
        assert_ne!(a.winner("m"), shared);
        assert_eq!(a.store.private_count().unwrap(), 1);
        a.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            if remove {
                tx.execute("INSERT INTO replica_applying(applying) VALUES (1)", [])
                    .unwrap();
                note_removal(
                    &tx,
                    &MEMORIES,
                    local,
                    &["a".into(), "b".into()],
                    &"a".repeat(32),
                )
                .unwrap();
                memory_writes::person::purge_replica_tombstone(&tx, local).unwrap();
                tx.execute("DELETE FROM replica_applying", []).unwrap();
            } else {
                purge_approved(&tx, ReviewedDelete::from_approved_review("p", &[local])).unwrap();
            }
            tx.commit().unwrap();
        });
        let local_winner = a.winner("m");
        assert_eq!(local_winner.content().is_deleted(), !remove);
        assert_eq!(
            matches!(local_winner.content(), Content::Removed { .. }),
            remove
        );
        a.db.with_connection(|conn| {
            let row = records::get_row(conn, "m").unwrap();
            assert_eq!(row.private, Some(local_winner));
            assert_eq!(row.shared, Some(shared.clone()));
        });
        a.store.reset_export_eligibility();
        assert!(a.store.pending(10).unwrap().is_empty());
        assert!(a.store.snapshot().unwrap().next_part().unwrap().is_none());
        assert_eq!(b.winner("m"), shared);
        assert_eq!(b.value::<i64>("SELECT count(*) FROM memories"), 1);
    }
}

#[test]
fn a_private_overlay_does_not_win_a_fact_against_a_shared_row() {
    let mut a = Computer::new("a");
    let eligible = Arc::new(AtomicBool::new(true));
    let policy = eligible.clone();
    a.store = a.project_store()("a")
        .with_project_eligibility(move |_, _| Ok(policy.load(Ordering::SeqCst)));
    a.memory("a", "one fact");
    a.winner("a");
    eligible.store(false, Ordering::SeqCst);
    person_importance(&a, 42);
    let private = a.winner("a");
    assert_eq!(a.store.private_count().unwrap(), 1);

    let b = Computer::new("b");
    b.memory("z", "one fact");
    let shared = b.winner("z");
    a.merge([shared.clone()]);
    assert_eq!(a.winner("a"), private);
    assert_eq!(a.winner("z"), shared);
    assert_eq!(
        a.value::<String>("SELECT global_id FROM memories WHERE status = 'active'"),
        "z"
    );
    assert_eq!(
        a.value::<String>(
            "SELECT m.global_id FROM memories m JOIN replica_derived d ON d.local_id = m.id"
        ),
        "a"
    );

    let wakes = Arc::new(AtomicU8::new(0));
    let received = wakes.clone();
    let path = a.db.path.clone();
    a.db.wake_on_memory_changes(move |level, owner| {
        assert_eq!((level, owner), ("project", "p"));
        let reader = ContextDb::diagnostics_reader(&path).unwrap();
        let live: String = reader
            .query_row(
                "SELECT global_id FROM memories WHERE status = 'active'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live, "a");
        received.fetch_add(1, Ordering::SeqCst);
    });
    eligible.store(true, Ordering::SeqCst);
    a.store.reconsider_private(None, 200).unwrap();
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    assert_eq!(
        a.value::<String>("SELECT global_id FROM memories WHERE status = 'active'"),
        "a"
    );
}
