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
