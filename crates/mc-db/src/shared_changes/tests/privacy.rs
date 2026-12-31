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

/// Take steps against the in-memory hub, which always answers at once.
fn steps(
    count: usize,
    engine: &mut mc_share::Engine,
    store: &mut SqliteStore,
    hub: &mut mc_share::test_support::FakeHub,
    clock: &mut mc_share::test_support::SimTime,
) {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    let keys = mc_share::test_support::Keys::new([1]);
    for _ in 0..count {
        let Poll::Ready(activity) = pin!(engine.step(hub, store, &keys, clock))
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("the in-memory hub yielded");
        };
        assert_ne!(activity, mc_share::Activity::Retry);
    }
}

#[test]
fn a_full_set_gives_no_credit_to_a_row_it_left_out() {
    use mc_share::{
        test_support::{FakeHub, SimTime},
        Engine,
    };

    let mut author = Computer::new("author");
    author.memory("rule", "Shared again once its project may be.");
    author.winner("rule");
    mark_local(&author);
    let mut peer = Computer::new("peer");
    let mut hub = FakeHub::new(1, 8 << 20, 128 << 20);
    let mut clock = SimTime::seed(4);
    let (mut sender, mut receiver) = (Engine::new("author".into()), Engine::new("peer".into()));
    steps(8, &mut sender, &mut author.store, &mut hub, &mut clock);
    assert_eq!(author.store.state().unwrap().merged.unwrap().parts, 0);

    author.sql("DELETE FROM context_store_meta WHERE key = 'ck_mc_local_project:p'");
    author.store.reconsider_private(None, 200).unwrap();
    for _ in 0..24 {
        steps(1, &mut sender, &mut author.store, &mut hub, &mut clock);
        steps(1, &mut receiver, &mut peer.store, &mut hub, &mut clock);
    }
    assert_eq!(
        peer.value::<i64>("SELECT count(*) FROM memories WHERE global_id = 'rule'"),
        1
    );
}

#[test]
fn a_row_loses_its_credit_when_the_next_full_set_leaves_it_out() {
    use mc_share::{
        test_support::{FakeHub, SimTime},
        Engine,
    };

    let mut author = Computer::new("author");
    author.memory("rule", "In the first full set only.");
    author.winner("rule");
    // A small mailbox: a few changes fill it, which asks for a new full set.
    let mut hub = FakeHub::new(1, 60_000, 128 << 20);
    let mut clock = SimTime::seed(4);
    let mut sender = Engine::new("author".into());
    steps(8, &mut sender, &mut author.store, &mut hub, &mut clock);
    let uncredited = "SELECT count(*) FROM shared_rows
        WHERE id = 'rule' AND credit_number IS NULL AND credit_file IS NULL";
    assert_eq!(author.value::<i64>(uncredited), 0);
    let first = author.store.state().unwrap().merged;

    mark_local(&author);
    'written: for n in 0..12 {
        author.sql(&format!(
            "INSERT INTO memory_observations(global_id, content, session_id, created_at)
             VALUES ('o{n}', hex(randomblob(10000)), 's', 1)"
        ));
        author.store.settle_local(200).unwrap();
        for _ in 0..6 {
            steps(1, &mut sender, &mut author.store, &mut hub, &mut clock);
            if author.store.state().unwrap().merged != first {
                break 'written;
            }
        }
    }
    assert_ne!(author.store.state().unwrap().merged, first);
    // In the same step: a later check of the file's parts would take the
    // credit too, but that check can be days away.
    assert_eq!(author.value::<i64>(uncredited), 1);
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
fn settling_a_held_delete_before_change_over_keeps_the_last_shared_rank() {
    use memory_writes::person::{purge_approved, ReviewedDelete};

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
        purge_approved(&tx, ReviewedDelete::from_approved_review("p", &[local])).unwrap();
        tx.commit().unwrap();
    });
    let local_winner = a.winner("m");
    assert!(local_winner.content().is_deleted());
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
