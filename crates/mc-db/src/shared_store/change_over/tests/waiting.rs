//! What an edit is worth that was still waiting for the old stream when its
//! store changed over.

use super::*;

const EARLIER: i64 = 1_780_000_000_000;
const LATER: i64 = 1_790_000_000_000;

/// A memory as the previous version left it: settled from the old stream,
/// with that version's triggers still filling the outbox. The edits below
/// are therefore queued the way the previous version queues them.
fn settled_before(content: &str) -> Fixture {
    let f = Fixture::new();
    f.settled(1, "old.rule", content);
    f.sql(
        "INSERT INTO replica_applying VALUES (1);
         UPDATE memories SET revision = 65539;
         DELETE FROM replica_applying;",
    );
    f
}

fn queued_edit(f: &Fixture, content: &str, person: bool, at: i64) {
    let hash = crate::memory_writes::normalized_hash(content);
    if person {
        f.sql("UPDATE memories SET revision = ((revision >> 16) + 1) << 16");
    }
    f.sql(&format!(
        "UPDATE memories SET content = '{content}', normalized_hash = '{hash}';
         UPDATE replica_outbox SET created_at = {at};"
    ));
}

/// A change made by a nightly run that holds the lease for these memories.
fn nightly_change(f: &Fixture) {
    f.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        crate::replica_writer::name_writer(
            &tx,
            "dreamer",
            Some(10),
            &[("dreamer.global".into(), 5)],
        )
        .unwrap();
        tx.execute("UPDATE memories SET importance = 70", [])
            .unwrap();
        crate::replica_writer::unname_writer(&tx).unwrap();
        tx.commit().unwrap();
    });
}

fn change_over(f: &Fixture) -> Version {
    f.begin();
    f.complete();
    f.version("old.rule")
}

/// The text the first computer shows once it has read the other version.
fn shown_after(f: &Fixture, version: Version) -> String {
    SqliteStore::new(f.db.clone())
        .with_winner_hook(crate::shared_store::TableProjection::new("a".into()))
        .apply(Update::Merge {
            source: None,
            versions: vec![version],
            carried: vec![],
        })
        .unwrap();
    f.value("SELECT content FROM memories")
}

/// Both computers must agree, and on the text returned here.
fn agreed((a, on_a): (Fixture, Version), (b, on_b): (Fixture, Version)) -> String {
    let shown = [shown_after(&a, on_b), shown_after(&b, on_a)];
    assert_eq!(shown[0], shown[1]);
    let [shown, _] = shown;
    shown
}

fn moved(f: Fixture) -> (Fixture, Version) {
    let version = change_over(&f);
    (f, version)
}

#[test]
fn a_nightly_change_on_top_leaves_the_persons_waiting_edit_its_priority() {
    for night in [false, true] {
        let a = settled_before("The old rule.");
        queued_edit(&a, "The later rule of the person.", true, LATER);
        if night {
            nightly_change(&a);
        }
        let b = settled_before("The old rule.");
        queued_edit(&b, "An earlier rule of the person.", true, EARLIER);
        let a = moved(a);
        assert_eq!(a.1.rank().person.millis(), LATER as u64);
        assert_eq!(agreed(a, moved(b)), "The later rule of the person.");
    }
}

#[test]
fn a_nightly_change_on_top_leaves_the_agents_waiting_edit_its_priority() {
    for night in [false, true] {
        let a = settled_before("The old rule.");
        queued_edit(&a, "The rule an agent was told.", false, LATER);
        if night {
            nightly_change(&a);
        }
        // Another computer has changed over already. Its nightly run hasn't
        // seen the agent's edit.
        let b = settled_before("The old rule.");
        change_over(&b);
        nightly_change(&b);
        SqliteStore::new(b.db.clone()).settle_local(200).unwrap();
        let on_b = b.version("old.rule");
        assert_eq!(on_b.rank().agent, Stamp::default());
        assert_eq!(agreed(moved(a), (b, on_b)), "The rule an agent was told.");
    }
}

#[test]
fn an_agents_edit_on_top_of_the_persons_keeps_both_stamps() {
    let a = settled_before("The old rule.");
    queued_edit(&a, "The rule of the person.", true, EARLIER);
    // Sending freezes the person's edit, so the next one waits beside it.
    a.sql("UPDATE replica_outbox SET state = 'sending', frozen = '{}'");
    a.sql(
        "UPDATE memories SET importance = 40;
         UPDATE replica_outbox SET created_at = 1790000000000 WHERE frozen IS NULL;",
    );
    let (_a, version) = moved(a);
    assert_eq!(
        (
            version.rank().person.millis(),
            version.rank().agent.millis()
        ),
        (EARLIER as u64, LATER as u64)
    );
}

/// Bring a store over that has not read the old stream to its end.
fn moved_from(f: Fixture, stamped_from: i64) -> (Fixture, Version) {
    let old = OldStream {
        last_seq: 17,
        gap: true,
    };
    begin_from(&f.db, old, stamped_from).unwrap();
    f.complete();
    let version = f.version("old.rule");
    (f, version)
}

/// The person changed this memory twice after the waiting edit, and the old
/// stream settled both. Settled edits carry no time, only their count.
fn settled_twice_since() -> Fixture {
    let f = settled_before("The rule of last week.");
    f.sql(
        "INSERT INTO replica_applying VALUES (1);
         UPDATE memories SET revision = 4 << 16;
         DELETE FROM replica_applying;
         UPDATE replica_ids SET revision = 4 << 16, seq = 16;",
    );
    f
}

#[test]
fn an_edit_waiting_in_an_old_backup_loses_to_what_was_settled_since() {
    for person in [true, false] {
        let restored = settled_before("The old rule.");
        queued_edit(&restored, "The rule of last spring.", person, LATER);
        assert_eq!(
            agreed(moved_from(restored, i64::MAX), moved(settled_twice_since())),
            "The rule of last week."
        );
    }
}

#[test]
fn an_edit_waiting_in_an_old_backup_still_beats_what_it_was_built_on() {
    let restored = settled_before("The old rule.");
    queued_edit(&restored, "An edit nobody else has.", true, EARLIER);
    assert_eq!(
        agreed(
            moved_from(restored, i64::MAX),
            moved(settled_before("The old rule."))
        ),
        "An edit nobody else has."
    );
}

#[test]
fn without_the_old_stream_only_edits_younger_than_it_take_a_stamp() {
    let shown = |at| {
        let late = settled_before("The old rule.");
        queued_edit(&late, "Written while away.", true, at);
        agreed(moved_from(late, LATER), moved(settled_twice_since()))
    };
    assert_eq!(shown(LATER), "Written while away.");
    assert_eq!(shown(LATER - 1), "The rule of last week.");

    // The same holds for a memory of the person that was never sent.
    let created = |at| {
        let late = Fixture::new();
        late.memory(1, Some("old.rule"), "Written while away.");
        late.sql(&format!(
            "UPDATE memories SET source_type = 'person', created_at = {at};
             DELETE FROM replica_outbox;
             INSERT INTO replica_ids(kind, global_id, local_id) VALUES ('memory', 'old.rule', 1);"
        ));
        let (_late, version) = moved_from(late, LATER);
        version.rank().person.millis()
    };
    assert_eq!(created(LATER), LATER as u64);
    assert_eq!(created(LATER - 1), 0);

    // The agent's younger edit takes its stamp although the person's older
    // edit under it doesn't.
    let late = settled_before("The old rule.");
    queued_edit(&late, "The rule of the person.", true, EARLIER);
    late.sql("UPDATE replica_outbox SET state = 'sending', frozen = '{}'");
    late.sql(&format!(
        "UPDATE memories SET importance = 40;
         UPDATE replica_outbox SET created_at = {LATER} WHERE frozen IS NULL;"
    ));
    let (_late, version) = moved_from(late, LATER);
    assert_eq!(version.rank().person.packed(), 2);
    assert_eq!(version.rank().agent.millis(), LATER as u64);
}

/// A backup from before the move is brought back after it, so the same
/// waiting edit is converted a second time.
#[test]
fn converting_the_same_waiting_edit_again_does_not_undo_what_was_built_on_it() {
    for round in 0..8 {
        let waiting = || {
            let f = settled_before("The old rule.");
            queued_edit(&f, "The rule as the person left it.", true, EARLIER);
            f
        };
        let (fleet, first) = moved(waiting());
        let (_restored, again) = moved_from(waiting(), i64::MAX);
        let Content::Body { fields } = first.content() else {
            panic!("expected a body");
        };
        let mut fields = fields.clone();
        fields.insert("importance".into(), 99.into());
        let entropy = Entropy {
            actor: round,
            last: round,
            tie: round,
        };
        let later = first
            .rank()
            .advance(mc_share::Change::Agent, LATER, entropy)
            .and_then(|rank| first.edit_body(rank, fields))
            .unwrap();
        shown_after(&fleet, later);
        shown_after(&fleet, again);
        assert_eq!(fleet.value::<i64>("SELECT importance FROM memories"), 99);
    }
}

#[test]
fn the_persons_waiting_edit_keeps_its_time_under_a_later_automatic_change() {
    use crate::memory_writes::person::{edit, Edit, OwnerRef, Target};

    let a = settled_before("The old rule.");
    a.db.with_connection(|conn| {
        edit(
            conn,
            &OwnerRef {
                level: "global".into(),
                owner_id: "global".into(),
            },
            Target {
                id: 1,
                revision: 65539,
            },
            &Edit {
                content: Some("The earlier rule of the person.".into()),
                ..Edit::default()
            },
        )
        .unwrap();
    });
    a.sql(&format!(
        "UPDATE memory_history SET applied_at = {EARLIER};
         UPDATE replica_outbox SET created_at = {EARLIER};
         UPDATE memories SET verified_at = 5;"
    ));
    assert!(a.value::<i64>("SELECT max(created_at) FROM replica_outbox") > EARLIER);
    let b = settled_before("The old rule.");
    queued_edit(&b, "The later rule of the person.", true, LATER);
    let a = moved(a);
    assert_eq!(a.1.rank().person.millis(), EARLIER as u64);
    assert_eq!(agreed(a, moved(b)), "The later rule of the person.");
}
