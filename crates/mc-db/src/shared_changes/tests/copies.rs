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
    node.db.with_connection(|conn| shown_in(conn))
}

fn shown_in(conn: &Connection) -> (i64, i64) {
    conn.query_row(
        "SELECT id, revision FROM memories WHERE global_id = 'a' AND status = 'active'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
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
fn an_imported_correction_that_archives_a_memory_archives_its_copies() {
    for text in [None, Some(NEW)] {
        let here = with_copies("here");
        let (id, revision) = shown(&here);
        here.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            let edit = person::Edit {
                content: text.map(str::to_owned),
                ..person::Edit::default()
            };
            let target = Target { id, revision };
            person::edit_imported_in(&tx, &owner(), target, &edit, ("archived", None)).unwrap();
            tx.commit().unwrap();
        });
        for id in ["a", "b", "c"] {
            let version = here.winner(id);
            assert_eq!(fields(&version)["status"], "archived", "{text:?}: {id}");
            assert_ne!(version.rank().person.packed(), 0, "{text:?}: {id}");
        }
        assert_eq!(texts(&here), "", "{text:?}");
        assert_eq!(texts(&elsewhere(&here)), "", "{text:?}");
    }
}

/// An agent merged `a` into `b`, and the person undid that. Then another
/// computer gave `b` the text of `a`, so it is hidden behind `a`. Undoing the
/// undo leaves `b` as the memory to show.
#[test]
fn undoing_back_to_a_merge_shows_its_survivor_although_it_was_a_hidden_copy() {
    let mut here = Computer::new("here");
    let targets = [here.memory("a", OLD), here.memory("b", NEW)].map(|id| (id, 1));
    let id = targets[0].0;
    here.db.with_connection(|conn| {
        let writer = Writer {
            harness: "oc2",
            session: "session",
            project: "p",
            authority: None,
            line: None,
        };
        let merge = memory_writes::Change {
            operation: Operation::Merge,
            targets: &targets,
            content: Some(NEW),
            category: None,
            reason: None,
        };
        memory_writes::mutate(conn, &writer, &merge).unwrap();
    });
    let undo_last = |here: &Computer| {
        here.db.with_connection(|conn| {
            let revision = memory_writes::get_memory(conn, id)
                .unwrap()
                .unwrap()
                .revision;
            let entry = person::entry(conn, id, revision).unwrap().unwrap();
            person::undo(conn, &owner(), Target { id, revision }, &entry).unwrap();
        });
    };
    undo_last(&here);
    assert_eq!(texts(&here), format!("{NEW} | {OLD}"));

    let mut author = Computer::new("author");
    author.merge([here.winner("b")]);
    author.sql(&format!(
        "UPDATE memories SET content = '{OLD}', normalized_hash = '{}'",
        normalized_hash(OLD)
    ));
    here.winner("a");
    here.merge([author.winner("b")]);
    assert_eq!(shown(&here).0, id);
    assert_eq!(texts(&here), OLD);

    undo_last(&here);
    assert_eq!(fields(&here.winner("a"))["superseded_by_memory_id"], "b");
    assert_eq!(fields(&here.winner("b"))["status"], "active");
    assert_eq!(texts(&here), OLD);
}

#[test]
fn merging_a_memory_archives_the_copies_hidden_behind_it() {
    let here = with_copies("here");
    let other = here.value("SELECT id FROM memories WHERE global_id = 'other'");
    here.db.with_connection(|conn| {
        let writer = Writer {
            harness: "oc2",
            session: "session",
            project: "p",
            authority: None,
            line: None,
        };
        let merge = memory_writes::Change {
            operation: Operation::Merge,
            targets: &[shown_in(conn), (other, 1)],
            content: Some("Both facts in one."),
            category: None,
            reason: None,
        };
        memory_writes::mutate(conn, &writer, &merge).unwrap();
    });
    for id in ["b", "c"] {
        let version = here.winner(id);
        assert_eq!(fields(&version)["status"], "archived", "{id}");
        assert_ne!(version.rank().agent.packed(), 0, "{id}");
    }
    assert_eq!(texts(&here), "Both facts in one.");
    // That computer hasn't received the merged memory.
    assert_eq!(elsewhere(&here).value::<i64>(LIVE), 0);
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

const OLD: &str = "The same fact, saved on three computers.";
const NEW: &str = "The fact, corrected.";

/// Change the shown memory the way a person's or an agent's command does.
fn change(node: &Computer, by_person: bool, text: Option<&str>, category: Option<(&str, &str)>) {
    let (id, revision) = shown(node);
    node.db.with_connection(|conn| {
        if by_person {
            let edit = person::Edit {
                content: text.map(str::to_owned),
                category: category.map(|(id, tag)| (id.to_owned(), tag.to_owned())),
                importance: None,
            };
            person::edit(conn, &owner(), Target { id, revision }, &edit).unwrap();
        } else {
            let writer = Writer {
                harness: "oc2",
                session: "session",
                project: "p",
                authority: None,
                line: None,
            };
            let change = memory_writes::Change {
                operation: Operation::Update,
                targets: &[(id, revision)],
                content: text.or(Some(OLD)),
                category: category.map(|(_, tag)| tag),
                reason: None,
            };
            memory_writes::mutate(conn, &writer, &change).unwrap();
        }
    });
}

/// The live texts, without the unrelated memory.
fn texts(node: &Computer) -> String {
    node.value(
        "SELECT COALESCE(group_concat(content, ' | '), '') FROM
           (SELECT content FROM memories WHERE status IN ('active', 'permanent')
               AND global_id <> 'other' ORDER BY content, id)",
    )
}

/// `text` is shown once, here and on a computer that receives everything, and
/// each of `copies` is archived with the changed memory as its successor.
fn shown_once(node: &Computer, text: &str, copies: &[&str], by_person: bool, case: &str) {
    for id in copies {
        let version = node.winner(id);
        let fields = fields(&version);
        assert_eq!(fields["status"], "archived", "{case}: {id}");
        assert_eq!(fields["superseded_by_memory_id"], "a", "{case}: {id}");
        assert_eq!(
            fields.contains_key("person_edited"),
            by_person,
            "{case}: {id}"
        );
        let rank = version.rank();
        let stamps = (rank.person.packed() != 0, rank.agent.packed() != 0);
        assert_eq!(stamps, (by_person, !by_person), "{case}: {id}");
    }
    assert_eq!(texts(node), text, "{case}: here");
    let mut peer = with_copies("peer");
    peer.merge(
        ["a", "b", "c", "other"]
            .iter()
            .chain(copies)
            .map(|id| node.winner(id)),
    );
    assert_eq!(texts(&peer), text, "{case}: elsewhere");
}

#[test]
fn changing_a_memory_archives_the_copies_of_the_text_it_had() {
    let category = ("swe:constraints", "CONSTRAINTS");
    for by_person in [true, false] {
        for (text, category) in [
            (Some(NEW), None),
            (None, Some(category)),
            (Some(NEW), Some(category)),
        ] {
            let here = with_copies("here");
            change(&here, by_person, text, category);
            let case = format!("person {by_person}, {text:?}, {category:?}");
            shown_once(&here, text.unwrap_or(OLD), &["b", "c"], by_person, &case);
        }
    }
}

#[test]
fn a_change_that_keeps_the_text_leaves_its_copies_hidden() {
    let here = with_copies("here");
    let (id, revision) = shown(&here);
    here.db.with_connection(|conn| {
        let edit = person::Edit {
            importance: Some(80),
            // Only the spaces differ, so it is the same fact.
            content: Some(format!("{OLD} ")),
            ..person::Edit::default()
        };
        person::edit(conn, &owner(), Target { id, revision }, &edit).unwrap();
    });
    assert_eq!(fields(&here.winner("b"))["status"], "active");
    assert_eq!(fields(&here.winner("c"))["status"], "permanent");
    assert_eq!(here.value::<i64>("SELECT count(*) FROM replica_derived"), 2);
    assert_eq!(here.value::<i64>(LIVE), 2);
}

#[test]
fn a_text_that_comes_back_is_shown_once() {
    for by_undo in [true, false] {
        let here = with_copies("here");
        change(&here, true, Some(NEW), None);
        here.store.settle_local(200).unwrap();
        let (id, revision) = shown(&here);
        if by_undo {
            here.db.with_connection(|conn| {
                let entry = person::entry(conn, id, revision).unwrap().unwrap();
                person::undo(conn, &owner(), Target { id, revision }, &entry).unwrap();
            });
        } else {
            change(&here, true, Some(OLD), None);
        }
        shown_once(&here, OLD, &["b", "c"], true, &format!("undo {by_undo}"));
    }
}

#[test]
fn undoing_a_change_archives_the_copies_of_the_text_it_takes_away() {
    let mut here = with_copies("here");
    change(&here, true, Some(NEW), None);
    here.store.settle_local(200).unwrap();
    let (id, revision) = shown(&here);
    // Another computer saved the corrected text, too, and it hides here.
    let author = Computer::new("d");
    author.memory("d", NEW);
    here.merge([author.winner("d")]);
    assert_eq!(texts(&here), NEW);
    here.db.with_connection(|conn| {
        let entry = person::entry(conn, id, revision).unwrap().unwrap();
        person::undo(conn, &owner(), Target { id, revision }, &entry).unwrap();
    });
    shown_once(&here, OLD, &["b", "c", "d"], true, "undo");
}

#[test]
fn undoing_a_run_archives_the_copies_a_memory_leaves_behind() {
    // The run created the memory, or moved it here from the global level.
    for created in [true, false] {
        let here = with_copies("here");
        let (id, revision) = shown(&here);
        here.db.with_connection(|conn| {
            let mut to = memory_writes::history_snapshot(conn, id).unwrap().unwrap();
            to["level"] = "global".into();
            to["projectPath"] = "self".into();
            let plan = person::RunUndo {
                restore: vec![(Target { id, revision }, (!created).then_some(to))],
                ..person::RunUndo::default()
            };
            let owner = if created { owner() } else { person::global() };
            person::undo_run(conn, &owner, 1, &plan).unwrap();
        });
        for id in ["b", "c"] {
            assert_eq!(fields(&here.winner(id))["status"], "archived");
        }
        let shown = if created { "" } else { OLD };
        assert_eq!(texts(&here), shown, "created {created}");
        assert_eq!(texts(&elsewhere(&here)), shown, "created {created}");
    }
}

#[test]
fn nightly_work_changes_only_the_copy_it_decided_on() {
    let here = with_copies("here");
    here.night(
        &format!(
            "UPDATE memories SET content = '{NEW}', normalized_hash = '{}' WHERE global_id = 'a'",
            normalized_hash(NEW)
        ),
        7,
    );
    here.store.settle_local(200).unwrap();
    assert_eq!(texts(&here), format!("{NEW} | {OLD}"));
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
