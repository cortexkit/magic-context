use std::sync::atomic::AtomicBool;

use super::*;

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
                note_removal(&tx, &MEMORIES, local, &["a".into(), "b".into()]).unwrap();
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
