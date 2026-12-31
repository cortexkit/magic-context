//! The same fact saved under several ids: one is shown, the others are hidden.

use super::*;
use crate::memory_writes::{
    person::{self, OwnerRef, Status, Target},
    Operation, Writer,
};

const LIVE: &str = "SELECT count(*) FROM memories WHERE status IN ('active', 'permanent')";

fn owner() -> OwnerRef {
    OwnerRef {
        level: "project".into(),
        owner_id: "p".into(),
    }
}

/// A computer that shows `a` and hides `b` and `c` behind it, and the version
/// of `other`, an unrelated memory of the same project.
fn with_copies(name: &str) -> Computer {
    let mut here = Computer::new(name);
    here.sql(
        "INSERT INTO shared_change_over(singleton, stage, last_seq, gap, phase, conversion_id)
         VALUES (1, 'done', 0, 0, 9, 'done')",
    );
    here.memory("other", "Another fact.");
    let copies = ["a", "b", "c"].map(|id| {
        let author = Computer::new(id);
        author.memory(id, "The same fact, saved on three computers.");
        if id == "c" {
            author.sql("UPDATE memories SET status = 'permanent'");
        }
        author.winner(id)
    });
    here.merge(copies);
    here.store.settle_local(200).unwrap();
    assert_eq!(here.value::<i64>(LIVE), 2);
    here
}

fn shown(node: &Computer) -> (i64, i64) {
    node.db.with_connection(|conn| {
        conn.query_row(
            "SELECT id, revision FROM memories WHERE global_id = 'a' AND status = 'active'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    })
}

/// What a computer shows that receives every version of this one.
fn elsewhere(node: &Computer) -> Computer {
    let mut peer = with_copies("peer");
    peer.merge(["a", "b", "c", "other"].map(|id| node.winner(id)));
    peer
}

#[test]
fn archiving_a_memory_archives_the_copies_hidden_behind_it() {
    for by_person in [true, false] {
        let here = with_copies("here");
        let (id, revision) = shown(&here);
        here.db.with_connection(|conn| {
            if by_person {
                let decision =
                    person::set_status(conn, &owner(), &[Target { id, revision }], Status::Archive)
                        .unwrap();
                // The command reports what the person chose.
                assert_eq!(decision["rows"].as_array().unwrap().len(), 1);
            } else {
                let receipt = memory_writes::mutate(
                    conn,
                    &Writer {
                        harness: "oc2",
                        session: "session",
                        project: "p",
                        authority: None,
                        line: None,
                    },
                    &memory_writes::Change {
                        operation: Operation::Archive,
                        targets: &[(id, revision)],
                        content: None,
                        category: None,
                        reason: Some("no longer true"),
                    },
                )
                .unwrap();
                assert!(receipt.applied && receipt.superseded_ids.is_empty());
            }
        });
        let archived = ["a", "b", "c"].map(|id| here.winner(id));
        for version in &archived {
            assert_eq!(fields(version)["status"], "archived", "{by_person}");
            let rank = version.rank();
            let stamps = (rank.person.packed() != 0, rank.agent.packed() != 0);
            assert_eq!(stamps, (by_person, !by_person));
            assert_eq!(
                fields(version).contains_key("person_edited"),
                by_person,
                "{}",
                version.id()
            );
        }
        assert_eq!(fields(&archived[2])["status_before_archive"], "permanent");
        assert_eq!(here.value::<i64>(LIVE), 1);
        assert_eq!(elsewhere(&here).value::<i64>(LIVE), 1);

        // Bringing the chosen one back leaves the copies archived.
        if by_person {
            here.db.with_connection(|conn| {
                let revision = conn
                    .query_row("SELECT revision FROM memories WHERE id = ?1", [id], |r| {
                        r.get(0)
                    })
                    .unwrap();
                person::set_status(conn, &owner(), &[Target { id, revision }], Status::Restore)
                    .unwrap();
            });
            here.store.settle_local(200).unwrap();
            assert_eq!(shown(&here).0, id);
            assert_eq!(elsewhere(&here).value::<i64>(LIVE), 2);
        }
    }
}

#[test]
fn deleting_a_memory_for_good_deletes_the_copies_hidden_behind_it() {
    let here = with_copies("here");
    let (id, _) = shown(&here);
    here.db.with_connection(|conn| {
        let rows = [person::DeleteTarget::from(
            &memory_writes::get_memory(conn, id).unwrap().unwrap(),
        )];
        let owner = owner();
        let approved = person::Approval::approved_by_operator_confirm(&owner, "delete", &rows);
        person::delete(conn, &owner, &rows, approved, "delete").unwrap();
        // The versions are gone in the same transaction, not only later.
        for id in ["a", "b", "c"] {
            let row = records::get_row(conn, id).unwrap();
            assert!(row.winner().unwrap().content().is_deleted());
        }
    });
    assert_eq!(here.value::<i64>("SELECT count(*) FROM memories"), 1);
    assert_eq!(
        here.value::<String>(
            "SELECT json_extract(receipt_json, '$.memoryIds') FROM memory_journal
              WHERE operation = 'person_delete'"
        ),
        format!("[{id}]")
    );
    assert_eq!(
        elsewhere(&here).value::<i64>("SELECT count(*) FROM memories"),
        1
    );
}

#[test]
fn nightly_work_archives_only_the_copy_it_decided_on() {
    let here = with_copies("here");
    here.night(
        "UPDATE memories SET status = 'archived' WHERE global_id = 'a'",
        7,
    );
    here.store.settle_local(200).unwrap();
    assert_eq!(
        here.value::<String>(
            "SELECT group_concat(global_id) FROM memories
              WHERE status = 'active' AND global_id <> 'other'"
        ),
        "b"
    );
}
