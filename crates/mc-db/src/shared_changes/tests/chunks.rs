use mc_share::{store::ReadEntry, wire::Position};

use super::*;

pub(super) fn mail(versions: Vec<Version>) -> Update {
    Update::Read {
        position: Position {
            number: 1,
            id: Some("message-one".into()),
        },
        entry: ReadEntry {
            bytes: 42,
            key_epoch: Some(3),
        },
        digest: "receipt".into(),
        versions,
        carried: None,
        broken: false,
    }
}

#[test]
fn a_stop_between_chunks_rechecks_an_intervening_person_or_nightly_edit() {
    use memory_writes::person::{self, Edit, OwnerRef, Target};
    let a = Computer::new("a");
    let initial: Vec<_> = ["a", "b", "c"]
        .into_iter()
        .map(|id| {
            a.memory(id, id);
            a.winner(id)
        })
        .collect();
    let arriving: Vec<_> = initial
        .iter()
        .map(|version| {
            edited(version, |fields| {
                fields.insert("importance".into(), json!(65));
            })
        })
        .collect();

    for (stop, person_edit) in [(1, true), (2, true), (1, false), (2, false)] {
        let id = initial[stop].id();
        let mut b = Computer::new("b");
        b.merge(initial.clone());
        b.store.set_batch_rows(1);
        b.store.stop_after_chunks(stop);
        assert_eq!(b.store.apply(mail(arriving.clone())), Err(Unavailable));
        assert_eq!(b.store.state().unwrap().position.number, 0);
        assert!(!b.store.opened("receipt").unwrap());
        assert_eq!(b.winner(id), initial[stop]);
        let first_rev = b.value::<i64>("SELECT revision FROM memories WHERE global_id = 'a'");

        let Computer {
            store: old,
            db,
            dir,
        } = b;
        drop(old);
        drop(db);
        let db = Arc::new(ContextDb::open(&dir.path().join("mc.db")).unwrap());
        b = Computer {
            store: store(db.clone(), "b"),
            db,
            dir,
        };
        b.store.set_batch_rows(1);
        if person_edit {
            b.db.with_connection(|conn| {
                let target = conn
                    .query_row(
                        "SELECT id, revision FROM memories WHERE global_id = ?1",
                        [id],
                        |row| {
                            Ok(Target {
                                id: row.get(0)?,
                                revision: row.get(1)?,
                            })
                        },
                    )
                    .unwrap();
                let owner = OwnerRef {
                    level: "project".into(),
                    owner_id: "p".into(),
                };
                person::edit(
                    conn,
                    &owner,
                    target,
                    &Edit {
                        importance: Some(90),
                        ..Edit::default()
                    },
                )
                .unwrap();
            });
        } else {
            b.night(
                &format!("UPDATE memories SET importance = 80 WHERE global_id = '{id}'"),
                19,
            );
        }
        let local = b.winner(id);
        b.store.apply(mail(arriving.clone())).unwrap();
        assert_eq!(b.store.state().unwrap().position.number, 1);
        assert!(b.store.opened("receipt").unwrap());
        assert_eq!(
            b.value::<i64>("SELECT revision FROM memories WHERE global_id = 'a'"),
            first_rev
        );
        assert_eq!(
            fields(&b.winner(id))["importance"],
            if person_edit { 90 } else { 65 }
        );
        let mut c = Computer::new("c");
        c.merge(initial.clone());
        c.merge(arriving.clone());
        c.merge([local]);
        for id in ["a", "b", "c"] {
            let winner = b.winner(id);
            assert_eq!(c.winner(id), winner);
            assert_eq!(b.rebuild(&winner), c.rebuild(&winner));
        }
    }
}

#[test]
fn dependent_rows_project_the_same_together_or_apart_in_both_id_orders() {
    for (source, target) in [("a", "z"), ("z", "a")] {
        let a = Computer::new("author");
        a.memory(source, "source fact");
        a.memory(target, "target fact");
        let first = a.winner(source);
        let second = a.winner(target);
        let facts = [
            first.clone(),
            edited(&second, |f| {
                f.insert("content".into(), json!("source fact"));
                f.insert(
                    "normalized_hash".into(),
                    json!(normalized_hash("source fact")),
                );
            }),
        ];
        let linked = [
            edited(&first, |f| {
                f.insert("overrides_memory_id".into(), json!(target));
            }),
            second.clone(),
        ];
        let merged = [
            edited(&first, |f| {
                f.insert("status".into(), json!("archived"));
                f.insert("status_before_archive".into(), json!("active"));
                f.insert("superseded_by_memory_id".into(), json!(target));
            }),
            edited(&second, |f| {
                f.insert("merged_from".into(), json!([source]));
            }),
        ];

        for (arrivals, expected) in [(facts, "fact"), (linked, "link"), (merged, "merge")] {
            let mut b = Computer::new("b");
            let mut c = Computer::new("c");
            c.store.set_batch_rows(1);
            b.merge(arrivals.clone());
            c.merge(arrivals.clone());
            for version in &arrivals {
                assert_eq!(b.rebuild(version), *fields(version));
                assert_eq!(c.rebuild(version), *fields(version));
            }
            for node in [&b, &c] {
                assert_eq!(
                    node.value::<i64>("SELECT count(*) FROM replica_pending_links"),
                    0
                );
                match expected {
                    "fact" => assert_eq!(node.value::<String>("SELECT global_id FROM memories WHERE status = 'active'"), "a"),
                    "link" => assert_eq!(node.value::<String>("SELECT t.global_id FROM memories m JOIN memories t ON t.id = m.overrides_memory_id"), target),
                    _ => assert_eq!(node.value::<String>("SELECT t.global_id FROM memories m JOIN memories t ON t.id = m.superseded_by_memory_id"), target),
                }
            }
        }
    }
}

#[test]
fn a_damaged_row_stops_neither_the_other_changes_nor_what_arrives() {
    let author = Computer::new("author");
    author.memory("damaged", "This text will be damaged.");
    author.memory("sound", "This one is fine.");
    let mut peer = Computer::new("peer");
    peer.merge([author.winner("damaged"), author.winner("sound")]);
    // Text that isn't UTF-8, as a bad disk can leave it.
    peer.sql(
        "INSERT INTO replica_applying VALUES (1);
         UPDATE memories SET content = CAST(x'66ff66' AS TEXT) WHERE global_id = 'damaged';
         DELETE FROM replica_applying;
         UPDATE memories SET importance = 55 WHERE global_id = 'damaged';
         UPDATE memories SET importance = 66 WHERE global_id = 'sound';",
    );
    peer.store.settle_local(200).unwrap();
    assert_eq!(fields(&peer.winner("sound"))["importance"], 66);
    assert_eq!(peer.winner("damaged"), author.winner("damaged"));

    // A whole version takes the damaged row's place.
    author.sql("UPDATE memories SET importance = 77 WHERE global_id = 'damaged'");
    let whole = author.winner("damaged");
    peer.merge([whole.clone()]);
    assert_eq!(peer.winner("damaged"), whole);
    assert_eq!(peer.rebuild(&whole), *fields(&whole));
    assert_eq!(
        peer.value::<String>("SELECT content || status FROM memories WHERE global_id = 'damaged'"),
        "This text will be damaged.active"
    );
}
