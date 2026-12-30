use mc_db::{
    shared_changes::test_support::{apply_versions, pending_versions},
    shared_store::change_over::{begin, convert_with_policy, finish, OldStream},
};

use super::*;

mod courses;

fn convert(db: &crate::context_db::ContextDb, limit: usize) -> rusqlite::Result<bool> {
    convert_with_policy(db, limit, Some(&|_, _| Ok(true))).map(|progress| progress.finished)
}

fn finish_at(computer: &Computer, seq: u64) -> OldStream {
    begin(
        &computer.db,
        OldStream {
            last_seq: seq,
            gap: false,
        },
    )
    .unwrap();
    while !convert(&computer.db, 1).unwrap() {}
    finish(&computer.db).unwrap().unwrap()
}

fn last(hub: &InMemoryHub) -> u64 {
    hub.messages().last().unwrap().seq
}

#[tokio::test]
async fn settled_bytes_from_the_old_stream_do_not_name_local_ids() {
    let hub = InMemoryHub::new();
    let computers: Vec<_> = (1..=3).map(|id| Computer::new(&hub, id)).collect();
    for (index, computer) in computers.iter().enumerate() {
        for pad in 0..index {
            memory(computer, "pj-a", &format!("Discarded fixture {pad}."));
        }
        computer.execute("DELETE FROM memories");
    }
    let a = &computers[0];
    memory(a, "pj-a", "First settled memory.");
    memory(a, "pj-a", "Second settled memory.");
    for computer in &computers {
        computer.sync().await;
    }
    assert_ne!(
        computers[0].texts("SELECT CAST(id AS TEXT) FROM memories"),
        computers[2].texts("SELECT CAST(id AS TEXT) FROM memories")
    );
    for computer in &computers {
        finish_at(computer, last(&hub));
        assert!(computer.replica.follow().await.is_err());
        assert!(computer.replica.publish().await.is_err());
    }
    let expected = serde_json::to_vec(&pending_versions(a.db.clone())).unwrap();
    assert_eq!(pending_versions(a.db.clone()).len(), 2);
    for computer in &computers[1..] {
        assert_eq!(
            serde_json::to_vec(&pending_versions(computer.db.clone())).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn a_waiting_nightly_edit_wins_even_if_it_passed_the_last_message_at_equal_revision() {
    let hub = InMemoryHub::new();
    let computers = [Computer::new(&hub, 1), Computer::new(&hub, 2)];
    shared_at_seven(&computers).await;
    let [a, b] = &computers;
    rewrite(a, "Another arrival at the same revision.");
    a.publish_all().await;
    a.follow_all().await;
    dreamer_writes(
        b,
        5,
        "UPDATE memories SET content='This version lands later.', normalized_hash='later'",
    );
    b.follow_all().await;
    assert_eq!(count(b, "replica_passed"), 1);
    assert_eq!(
        b.value::<i64>("SELECT revision FROM replica_passed"),
        b.value::<i64>("SELECT revision FROM replica_outbox")
    );
    for computer in &computers {
        assert!(!finish_at(computer, last(&hub)).gap);
    }
    let settled = pending_versions(a.db.clone());
    let nightly = pending_versions(b.db.clone());
    assert!(nightly[0].rank() > settled[0].rank());
    apply_versions(a.db.clone(), nightly);
    apply_versions(b.db.clone(), settled);
    assert_eq!(a.live(), ["This version lands later."]);
    assert_eq!(a.live(), b.live());
    assert_eq!(count(b, "replica_passed"), 1);
}

#[tokio::test]
async fn conversion_ranks_the_frozen_snapshot_reinstated_by_legacy_reconcile() {
    let hub = InMemoryHub::new();
    let computers = [Computer::new(&hub, 1), Computer::new(&hub, 2)];
    shared_at_seven(&computers).await;
    let [new_holder, x] = &computers;
    rewrite(x, "The older own text.");
    dreamer_writes(
        x,
        5,
        "UPDATE memories SET content='The fenced text.', normalized_hash='fenced'",
    );
    dreamer_writes(new_holder, 6, "UPDATE memories SET importance=80");
    new_holder.publish_all().await;
    let last_usable = last(&hub);
    x.publish_all().await;
    let closed = last(&hub);
    for seq in last_usable + 1..=closed {
        hub.forget(seq);
    }
    x.follow_all().await;
    assert_eq!(x.live(), ["The older own text."]);
    assert_eq!(
        x.value::<i64>("SELECT count(*) FROM replica_outbox WHERE state='published'"),
        2
    );
    assert!(
        x.value::<i64>("SELECT undone FROM replica_ids")
            > x.value::<i64>("SELECT min(id) FROM replica_outbox")
    );
    finish_at(x, closed);
    let versions = pending_versions(x.db.clone());
    assert_eq!(versions.len(), 1);
    let rank = versions[0].rank();
    assert!(rank.agent.packed() > 0);
    assert_eq!(rank.person.packed(), 0);
    assert_eq!(rank.last.packed(), (8 << 33) | (last_usable << 1));
}

#[tokio::test]
async fn overwritten_published_outbox_does_not_change_the_settled_rank() {
    let hub = InMemoryHub::new();
    let computers = [Computer::new(&hub, 1), Computer::new(&hub, 2)];
    shared_at_seven(&computers).await;
    let [a, b] = &computers;
    rewrite(b, "The older waiting text.");
    person_rewrite(a, "The person changed this.");
    a.publish_all().await;
    a.follow_all().await;
    b.publish_all().await;
    let closed = last(&hub);
    hub.forget(closed);
    b.follow_all().await;
    assert_eq!(b.live(), a.live());
    assert_eq!(b.texts("SELECT state FROM replica_outbox"), ["published"]);
    for computer in &computers {
        finish_at(computer, closed);
    }
    assert_eq!(
        pending_versions(b.db.clone()),
        pending_versions(a.db.clone())
    );
}
