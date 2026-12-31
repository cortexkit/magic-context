use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

use mc_share::{
    store::{SnapshotReader, State, Store, Unavailable, Update},
    Content, Version,
};
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::{
    context_db::ContextDb,
    memory_writes::{self, normalized_hash},
    replica_writer,
    shared_store::{records, SqliteStore, TableProjection},
};

use super::*;

mod chunks;
mod concurrent;
mod copies;
mod generated;
mod person;
mod privacy;
mod projection;
mod undisplayed;

struct Computer {
    store: SqliteStore,
    db: Arc<ContextDb>,
    dir: tempfile::TempDir,
}

fn store(db: Arc<ContextDb>, computer: &str) -> SqliteStore {
    SqliteStore::new(db)
        .with_winner_hook(TableProjection::new(computer.into()))
        .with_project_eligibility(|_, _| Ok(true))
}

impl Computer {
    fn new(computer: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap());
        db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            install(&tx).unwrap();
            tx.commit().unwrap();
        });
        let store = store(db.clone(), computer);
        store.set_batch_rows(200);
        Self { store, db, dir }
    }

    fn project_store(&self) -> impl FnOnce(&str) -> SqliteStore + '_ {
        |computer| store(self.db.clone(), computer)
    }

    fn sql(&self, sql: &str) {
        self.db
            .with_connection(|conn| conn.execute_batch(sql).unwrap());
    }

    fn value<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        self.db
            .with_connection(|conn| conn.query_row(sql, [], |row| row.get(0)).unwrap())
    }

    fn memory(&self, id: &str, text: &str) -> i64 {
        self.db.with_connection(|conn| {
            conn.execute("INSERT INTO memories(global_id, level, owner_id, category, origin_category, content,
                normalized_hash, importance, first_seen_at, last_seen_at, created_at, updated_at, status)
                VALUES (?1, 'project', 'p', 'swe:architecture', 'ARCHITECTURE', ?2, ?3, 10, 1, 1, 1, 1, 'active')",
                params![id, text, normalized_hash(text)]).unwrap();
            conn.last_insert_rowid()
        })
    }

    fn merge(&mut self, versions: impl IntoIterator<Item = Version>) {
        self.store
            .apply(Update::Merge {
                source: None,
                versions: versions.into_iter().collect(),
                carried: vec![],
            })
            .unwrap();
    }

    fn winner(&self, id: &str) -> Version {
        self.store.settle_local(200).unwrap();
        self.db.with_connection(|conn| {
            records::get_row(conn, id)
                .unwrap()
                .winner()
                .unwrap()
                .clone()
        })
    }

    fn rebuild(&self, version: &Version) -> Map<String, Value> {
        self.db.with_connection(|conn| {
            let local = conn
                .query_row(
                    "SELECT id FROM memories WHERE global_id = ?1",
                    [version.id()],
                    |row| row.get(0),
                )
                .unwrap();
            build_body(conn, "memory", local, Some(version))
                .unwrap()
                .unwrap()
        })
    }

    fn night(&self, sql: &str, lease: i64) {
        self.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            replica_writer::name_writer(&tx, "dreamer", Some(10), &[("dreamer.p".into(), lease)])
                .unwrap();
            tx.execute_batch(sql).unwrap();
            replica_writer::unname_writer(&tx).unwrap();
            tx.commit().unwrap();
        });
    }
}

fn fields(version: &Version) -> &Map<String, Value> {
    let Content::Body { fields } = version.content() else {
        panic!("expected a body")
    };
    fields
}

fn edited(version: &Version, f: impl FnOnce(&mut Map<String, Value>)) -> Version {
    let mut fields = fields(version).clone();
    f(&mut fields);
    let rank = version
        .rank()
        .advance(
            mc_share::Change::Agent,
            1_800_000_000_000,
            mc_share::Entropy {
                actor: 7,
                last: 9,
                tie: 11,
            },
        )
        .unwrap();
    version.edit_body(rank, fields).unwrap()
}

#[test]
fn unknown_link_survives_a_nightly_edit_before_its_target_arrives() {
    let a = Computer::new("a");
    a.memory("source", "source");
    a.memory("target", "target");
    let version = edited(&a.winner("source"), |f| {
        f.insert("overrides_memory_id".into(), json!("target"));
    });
    let mut b = Computer::new("b");
    b.merge([version]);
    assert_eq!(
        b.value::<i64>("SELECT count(*) FROM replica_pending_links"),
        1
    );
    b.night("UPDATE memories SET importance = 70", 7);
    let newer = b.winner("source");
    assert_eq!(fields(&newer)["overrides_memory_id"], "target");
    b.merge([a.winner("target")]);
    assert_eq!(
        b.value::<i64>("SELECT count(*) FROM replica_pending_links"),
        0
    );
    assert_eq!(b.rebuild(&newer), *fields(&newer));
}

#[test]
fn unknown_body_members_survive_a_nightly_edit() {
    let a = Computer::new("a");
    a.memory("source", "source");
    let version = edited(&a.winner("source"), |f| {
        f.insert("new_member".into(), json!({"value": [2, 3]}));
        f.insert(
            "files".into(),
            json!([{"file_path": "src/lib.rs", "verified_at": 0, "mapped_at": 1,
            "mapping_origin": "mapper", "new_member": [4]}]),
        );
    });
    let mut b = Computer::new("b");
    b.merge([version.clone()]);
    b.night("UPDATE memories SET importance = 70", 7);
    let newer = b.winner("source");
    assert_eq!(fields(&newer)["new_member"], fields(&version)["new_member"]);
    assert_eq!(fields(&newer)["files"], fields(&version)["files"]);
}

#[test]
fn a_memory_set_aside_keeps_its_own_status_and_successor() {
    let a = Computer::new("a");
    a.memory("a", "same fact");
    let mut b = Computer::new("b");
    b.memory("b", "same fact");
    b.memory("target", "another fact");
    b.sql("UPDATE memories SET superseded_by_memory_id = (SELECT id FROM memories WHERE global_id = 'target') WHERE global_id = 'b'");
    let prior = b.winner("b");
    b.merge([a.winner("a")]);
    assert_eq!(
        b.value::<String>("SELECT status FROM memories WHERE global_id = 'b'"),
        "archived"
    );
    assert_eq!(b.rebuild(&prior), *fields(&prior));
    b.night(
        "UPDATE memories SET importance = 77 WHERE global_id = 'b'",
        3,
    );
    let newer = b.winner("b");
    assert_eq!(fields(&newer)["status"], "active");
    assert_eq!(fields(&newer)["superseded_by_memory_id"], "target");
}

#[test]
fn two_rows_can_swap_facts_in_one_batch() {
    let mut b = Computer::new("b");
    b.memory("a", "first");
    b.memory("b", "second");
    let (a, c) = (b.winner("a"), b.winner("b"));
    let swapped = |own: &Version, other: &Version| {
        edited(own, |f| {
            for column in ["content", "normalized_hash"] {
                f.insert(column.into(), fields(other)[column].clone());
            }
        })
    };
    b.merge([swapped(&a, &c), swapped(&c, &a)]);
    assert_eq!(b.value::<String>("SELECT group_concat(content, ' ') FROM (SELECT content FROM memories WHERE status = 'active' ORDER BY global_id)"), "second first");
}

#[test]
fn editing_the_survivor_releases_the_old_fact() {
    let a = Computer::new("a");
    a.memory("a", "same fact");
    let mut b = Computer::new("b");
    b.memory("b", "same fact");
    b.merge([a.winner("a")]);
    b.sql(
        "UPDATE memories SET content = 'edited', normalized_hash = 'edited' WHERE global_id = 'a'",
    );
    b.winner("a");
    assert_eq!(
        b.value::<String>("SELECT status FROM memories WHERE global_id = 'b'"),
        "active"
    );
}

#[test]
fn settling_a_derived_status_wakes_apps_only_after_the_commit() {
    for apply in [false, true] {
        let author = Computer::new("author");
        author.memory("a", "same fact");
        author.memory("z", "another fact");
        let winner = author.winner("a");
        let aside = edited(&author.winner("z"), |fields| {
            fields.insert("content".into(), json!("same fact"));
            fields.insert(
                "normalized_hash".into(),
                json!(normalized_hash("same fact")),
            );
        });
        let mut peer = Computer::new("peer");
        peer.merge([winner.clone(), aside]);
        assert_eq!(
            peer.value::<String>("SELECT status FROM memories WHERE global_id = 'z'"),
            "archived"
        );
        let wakes = Arc::new(AtomicU8::new(0));
        let observed = wakes.clone();
        let db = Arc::downgrade(&peer.db);
        peer.db.wake_on_memory_changes(move |level, owner| {
            assert_eq!((level, owner), ("project", "p"));
            let db = db.upgrade().unwrap();
            let reader = ContextDb::diagnostics_reader(&db.path).unwrap();
            let status: String = reader
                .query_row(
                    "SELECT status FROM memories WHERE global_id = 'z'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "active");
            observed.fetch_add(1, Ordering::SeqCst);
        });

        peer.sql("UPDATE memories SET content = 'edited fact', normalized_hash = 'edited' WHERE global_id = 'a'");
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
        if apply {
            peer.merge([winner]);
        } else {
            assert_eq!(peer.store.settle_local(200).unwrap(), 1);
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }
}

fn person_importance(db: &Computer, value: i64) {
    db.sql(&format!("BEGIN IMMEDIATE;
        UPDATE memories SET revision = (((revision >> 16) + 1) << 16) | MIN((revision & 65535) + 1, 65535);
        UPDATE memories SET importance = {value};
        COMMIT;"));
}

#[test]
fn later_person_note_wins_even_when_the_earlier_note_settles_last() {
    let a = Computer::new("a");
    let mut b = Computer::new("b");
    a.memory("m", "fact");
    b.merge([a.winner("m")]);
    person_importance(&a, 11);
    person_importance(&b, 22);
    a.sql("UPDATE shared_changes SET noted_at = 1800000000000");
    b.sql("UPDATE shared_changes SET noted_at = 1800000001000");
    let later = b.winner("m");
    let earlier = a.winner("m");
    assert_eq!(later.rank().person.millis(), 1_800_000_001_000);
    assert_eq!(earlier.rank().person.millis(), 1_800_000_000_000);
    b.merge([earlier]);
    assert_eq!(b.value::<i64>("SELECT importance FROM memories"), 22);
}

#[test]
fn snapshot_after_reopening_settles_the_committed_note() {
    let a = Computer::new("a");
    let Computer {
        store: before,
        db,
        dir,
    } = a;
    db.with_connection(|conn| {
        conn.execute("INSERT INTO primers(project_path,question,answer,created_at,updated_at) VALUES ('p','why?','because',1,1)", []).unwrap();
    });
    drop(before);
    drop(db);
    let reopened = Arc::new(ContextDb::open(&dir.path().join("mc.db")).unwrap());
    let mut after = store(reopened.clone(), "a");
    let mut snapshot = after.snapshot().unwrap();
    let part = snapshot.next_part().unwrap().unwrap();
    assert_eq!(fields(&part.versions[0])["answer"], "because");
    assert!(snapshot.next_part().unwrap().is_none());
    assert!(!reopened.with_connection(|conn| has_notes(conn).unwrap()));
}

#[test]
fn a_person_stamp_survives_a_named_nightly_write_before_settlement() {
    let a = Computer::new("a");
    a.memory("m", "fact");
    a.winner("m");
    person_importance(&a, 29);
    a.sql("UPDATE shared_changes SET noted_at = 1800000010000");
    a.night("UPDATE memories SET importance = 55", 12);
    let winner = a.winner("m");
    assert_eq!(winner.rank().person.millis(), 1_800_000_010_000);
    assert_eq!(winner.rank().lease_number, 12);
    assert_eq!(fields(&winner)["importance"], 55);
}

#[test]
fn archive_restore_and_undo_use_the_writers_actual_revision_reservations() {
    use memory_writes::{
        person::{self, Edit, OwnerRef, Target},
        Change, Operation, Writer,
    };
    let a = Computer::new("a");
    let local = a.memory("m", "fact");
    let original = a.winner("m");
    a.db.with_connection(|conn| {
        let revision = conn
            .query_row(
                "SELECT revision FROM memories WHERE id = ?1",
                [local],
                |r| r.get(0),
            )
            .unwrap();
        let receipt = memory_writes::mutate(
            conn,
            &Writer {
                harness: "oc2",
                session: "session",
                project: "p",
                authority: None,
                line: None,
            },
            &Change {
                operation: Operation::Archive,
                targets: &[(local, revision)],
                content: None,
                category: None,
                reason: Some("not current"),
            },
        )
        .unwrap();
        assert!(receipt.applied);
    });
    let archived = a.winner("m");
    assert_eq!(fields(&archived)["status"], "archived");
    assert!(archived.rank().agent > original.rank().agent);
    a.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        let reader = crate::memory_profile::visibility::Reader::for_session(None);
        memory_writes::restore::restore(tx, "p", local, None, &reader).unwrap();
    });
    let restored = a.winner("m");
    assert_eq!(fields(&restored)["status"], "active");
    assert!(restored.rank().agent > archived.rank().agent);
    let owner = OwnerRef {
        level: "project".into(),
        owner_id: "p".into(),
    };
    a.db.with_connection(|conn| {
        let revision = |conn: &Connection| {
            conn.query_row(
                "SELECT revision FROM memories WHERE id = ?1",
                [local],
                |r| r.get(0),
            )
            .unwrap()
        };
        person::edit(
            conn,
            &owner,
            Target {
                id: local,
                revision: revision(conn),
            },
            &Edit {
                content: Some("amended fact".into()),
                ..Edit::default()
            },
        )
        .unwrap();
        let rev = revision(conn);
        let edit = person::entry(conn, local, rev).unwrap().unwrap();
        person::undo(
            conn,
            &owner,
            Target {
                id: local,
                revision: rev,
            },
            &edit,
        )
        .unwrap();
    });
    let undone = a.winner("m");
    assert_eq!(fields(&undone)["content"], "fact");
    assert!(undone.rank().person > restored.rank().person);
}

#[test]
fn old_writer_sql_distinguishes_automatic_work_from_the_persons_reservation() {
    let a = Computer::new("a");
    a.memory("m", "fact");
    let start = a.winner("m");
    let old = Connection::open(a.dir.path().join("mc.db")).unwrap();
    old.execute("UPDATE memories SET importance = 18 WHERE id = 1", [])
        .unwrap();
    let automatic = a.winner("m");
    assert_eq!(automatic.rank().person, start.rank().person);
    assert_eq!(automatic.rank().agent, start.rank().agent);
    let revision: i64 = old
        .query_row("SELECT revision FROM memories WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    // The person's importance command reserves the high part in its own
    // statement, then writes the field without changing that revision.
    old.execute_batch("BEGIN IMMEDIATE").unwrap();
    old.execute(
        "UPDATE memories SET revision = ?3 WHERE id = ?1 AND revision = ?2",
        params![1, revision, memory_writes::person::next_person(revision)],
    )
    .unwrap();
    old.execute(
        "UPDATE memories SET importance = ?2, updated_at = ?3 WHERE id = ?1",
        params![1, 71, 5],
    )
    .unwrap();
    old.execute_batch("COMMIT").unwrap();
    a.sql("UPDATE shared_changes SET noted_at = CASE WHEN actor = 'person' THEN 1800000020000 ELSE 1800000021000 END");
    let person = a.winner("m");
    assert_eq!(person.rank().person.millis(), 1_800_000_020_000);
    assert_eq!(person.rank().last.millis(), 1_800_000_020_000);
    assert_eq!(fields(&person)["importance"], 71);
}

#[test]
fn project_policy_rechecks_private_rows_and_blocks_previously_shared_bodies() {
    let mut a = Computer::new("a");
    let eligible = Arc::new(AtomicU8::new(0));
    let policy = eligible.clone();
    a.store = SqliteStore::new(a.db.clone()).with_project_eligibility(move |_, project| {
        assert_eq!(project, "p");
        match policy.load(Ordering::Relaxed) {
            1 => Ok(true),
            2 => Err(rusqlite::Error::InvalidQuery),
            _ => Ok(false),
        }
    });
    a.memory("m", "project fact");
    let private = a.winner("m");
    assert_eq!(a.store.private_count().unwrap(), 1);
    assert!(!a.store.has_pending().unwrap());
    assert!(a.store.snapshot().unwrap().next_part().unwrap().is_none());
    eligible.store(2, Ordering::Relaxed);
    a.store.reconsider_private(None, 200).unwrap();
    assert!(!a.store.has_pending().unwrap());
    eligible.store(1, Ordering::Relaxed);
    a.store.reconsider_private(None, 200).unwrap();
    assert_eq!(a.store.pending(10).unwrap(), [private]);
    assert_eq!(a.store.private_count().unwrap(), 0);
    eligible.store(0, Ordering::Relaxed);
    assert!(!a.store.has_pending().unwrap());
    assert!(a.store.snapshot().unwrap().next_part().unwrap().is_none());
}

#[test]
fn pending_skips_a_passed_over_rank_before_opening_its_body() {
    let mut node = Computer::new("peer");
    node.memory("m", "fact");
    let old = node.winner("m");
    let calls = Arc::new(AtomicU8::new(0));
    let eligible = Arc::new(AtomicU8::new(0));
    node.store = SqliteStore::new(node.db.clone()).with_project_eligibility({
        let calls = calls.clone();
        let eligible = eligible.clone();
        move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(eligible.load(Ordering::SeqCst) != 0)
        }
    });
    assert!(!node.store.has_pending().unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    node.sql(
        "CREATE TEMP TABLE saved_body AS SELECT shared_body FROM shared_rows;
        UPDATE shared_rows SET shared_body = x'00'",
    );
    assert!(!node.store.has_pending().unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    node.sql("UPDATE shared_rows SET shared_body = (SELECT shared_body FROM saved_body)");

    let new = edited(&old, |fields| {
        fields.insert("importance".into(), json!(75));
    });
    assert!(node
        .store
        .commit_local(Some(old.rank()), new.clone(), true)
        .unwrap());
    assert!(!node.store.has_pending().unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    eligible.store(1, Ordering::SeqCst);
    node.store.reconsider_private(None, 200).unwrap();
    assert_eq!(node.store.pending(10).unwrap(), [new]);
    eligible.store(0, Ordering::SeqCst);
    assert!(!node.store.has_pending().unwrap());
    eligible.store(1, Ordering::SeqCst);
    node.store.reset_export_eligibility();
    assert!(node.store.has_pending().unwrap());
}

#[test]
fn placement_policy_covers_all_levels_primers_and_observations() {
    let a = Computer::new("a");
    a.db.with_connection(|conn| {
        let fleet = |_: &Connection, project: &str| Ok(project == "p");
        for (fields, expected) in [
            (json!({"row_kind": "memory", "level": "global"}), true),
            (json!({"row_kind": "memory", "level": "workspace", "owner_id": "w"}), true),
            (json!({"row_kind": "memory", "level": "workspace", "owner_id": ""}), false),
            (json!({"row_kind": "memory", "level": "agent", "owner_id": "agent_0000000000000001"}), true),
            (json!({"row_kind": "memory", "level": "agent", "owner_id": crate::memory_levels::agent_staging_key("agent_0000000000000001")}), false),
            (json!({"row_kind": "memory", "level": "project", "owner_id": "unknown"}), false),
            (json!({"row_kind": "memory", "level": "project", "owner_id": "p"}), true),
            (json!({"row_kind": "memory", "level": "project", "owner_id": null}), false),
            (json!({"row_kind": "primer", "project_path": "p"}), true),
            (json!({"row_kind": "primer", "project_path": "old-id"}), false),
            (json!({"row_kind": "observation"}), true),
        ] {
            let version = Version::new("m".into(), mc_share::Rank::default(), Content::Body {
                fields: fields.as_object().unwrap().clone(),
            }).unwrap();
            assert_eq!(may_leave(conn, &version, Some(&fleet)), expected, "{fields}");
        }
    });
}

#[test]
fn a_bound_failure_keeps_that_rank_private_without_blocking_a_later_edit() {
    let mut a = Computer::new("a");
    a.memory("m", "fact");
    let version = a.winner("m");
    a.store
        .apply(Update::HoldOversize {
            id: version.id().into(),
            rank: version.rank(),
        })
        .unwrap();
    assert_eq!(a.store.private_count().unwrap(), 1);
    a.store.reconsider_private(None, 200).unwrap();
    assert!(!a.store.has_pending().unwrap());
    assert!(a.store.snapshot().unwrap().next_part().unwrap().is_none());
    assert_eq!(a.winner("m"), version);
    person_importance(&a, 57);
    let newer = a.winner("m");
    assert!(newer.rank() > version.rank());
    assert_eq!(a.store.pending(10).unwrap(), [newer]);
}

#[test]
fn project_removal_hides_only_listed_copies_and_an_edit_can_share_the_body_again() {
    let mut a = Computer::new("a");
    let local = a.memory("m", "fact");
    let start = edited(&a.winner("m"), |f| {
        f.insert("overrides_memory_id".into(), json!("missing"));
        f.insert("files".into(), json!([{"file_path": "src/lib.rs", "verified_at": 0, "mapped_at": 1, "mapping_origin": "mapper"}]));
    });
    a.merge([start.clone()]);
    let mut b = Computer::new("b");
    let mut c = Computer::new("c");
    b.merge([start.clone()]);
    c.merge([start.clone()]);
    a.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        tx.execute("INSERT INTO replica_applying(applying) VALUES (1)", [])
            .unwrap();
        crate::shared_store::hide_target(&tx, local, "m").unwrap();
        memory_writes::person::purge_replica_tombstone(&tx, local).unwrap();
        tx.execute("DELETE FROM replica_applying", []).unwrap();
        crate::shared_store::overwriting(&tx, || {
            crate::shared_store::erase_reviewed(
                &tx,
                "m",
                &"a".repeat(32),
                &["a".into(), "c".into()],
            )
        })
        .unwrap();
        tx.commit().unwrap();
    });
    let removal = a.winner("m");
    assert!(matches!(removal.content(), Content::Removed { .. }));
    for bad_id in ["a".repeat(31), "g".repeat(32)] {
        let mut d = Computer::new("d");
        d.merge([start.clone()]);
        let bad_receipt = Version::new(
            "m".into(),
            removal.rank(),
            Content::Removed {
                computers: vec!["d".into()],
                extra: [("removal_id".into(), json!(bad_id))].into_iter().collect(),
            },
        )
        .unwrap();
        d.merge([bad_receipt]);
        assert_eq!(d.value::<i64>("SELECT count(*) FROM memories"), 0);
        assert_eq!(
            d.value::<i64>("SELECT count(*) FROM project_removal_tombstones"),
            0,
            "a malformed receipt id must not produce an applied row"
        );
    }
    b.merge([removal.clone()]);
    c.merge([removal]);
    assert_eq!(b.value::<i64>("SELECT count(*) FROM memories"), 1);
    assert_eq!(a.value::<i64>("SELECT count(*) FROM memories"), 0);
    assert_eq!(c.value::<i64>("SELECT count(*) FROM memories"), 0);
    assert_eq!(c.value::<i64>("SELECT count(*) FROM replica_ids WHERE global_id = 'm' AND local_id IS NULL AND deleted_at IS NULL"), 1);
    person_importance(&b, 22);
    let next = b.winner("m");
    assert_eq!(fields(&next)["overrides_memory_id"], "missing");
    assert_eq!(fields(&next)["files"][0]["file_path"], "src/lib.rs");
    a.merge([next.clone()]);
    c.merge([next.clone()]);
    assert_eq!(a.rebuild(&next), *fields(&next));
    assert_eq!(c.rebuild(&next), *fields(&next));
}

#[test]
fn replaying_a_winner_does_not_repeat_history() {
    let mut a = Computer::new("a");
    a.memory("m", "fact");
    let arrival = edited(&a.winner("m"), |f| {
        f.insert("importance".into(), json!(55));
    });
    a.merge([arrival.clone()]);
    let revision: i64 = a.value("SELECT revision FROM memories");
    a.merge([arrival]);
    assert_eq!(a.value::<i64>("SELECT revision FROM memories"), revision);
    assert_eq!(a.value::<i64>("SELECT count(*) FROM memory_history"), 1);
}

#[test]
fn projecting_an_incoming_winner_does_not_note_a_local_edit() {
    let a = Computer::new("a");
    a.memory("m", "fact");
    let version = a.winner("m");
    let mut b = Computer::new("b");
    b.merge([version.clone()]);
    assert_eq!(b.value::<i64>("SELECT count(*) FROM shared_changes"), 0);
    assert_eq!(b.winner("m"), version);
}

#[test]
fn a_deletion_purges_history_vectors_search_and_the_visible_reverse_link() {
    let a = Computer::new("a");
    a.memory("gone", "deleteduniqueword");
    a.memory("kept", "the remaining memory");
    let kept = edited(&a.winner("kept"), |f| {
        f.insert("overrides_memory_id".into(), json!("gone"));
    });
    let gone = a.winner("gone");
    let mut b = Computer::new("b");
    b.merge([gone.clone(), kept.clone()]);
    b.merge([edited(&gone, |f| {
        f.insert("importance".into(), json!(69));
    })]);
    b.sql(
        "INSERT INTO memory_embeddings(memory_id, embedding, model_id)
        SELECT id, x'00', 'model' FROM memories WHERE global_id = 'gone'",
    );
    assert_eq!(b.value::<i64>("SELECT count(*) FROM memory_history"), 1);
    assert_eq!(
        b.value::<i64>(
            "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'deleteduniqueword'"
        ),
        1
    );
    assert!(b
        .value::<Option<i64>>("SELECT overrides_memory_id FROM memories WHERE global_id = 'kept'")
        .is_some());
    b.merge([Version::deleted("gone".into())]);
    assert_eq!(
        b.value::<i64>("SELECT count(*) FROM memories WHERE global_id = 'gone'"),
        0
    );
    assert_eq!(b.value::<i64>("SELECT count(*) FROM memory_history"), 0);
    assert_eq!(b.value::<i64>("SELECT count(*) FROM memory_embeddings"), 0);
    assert_eq!(
        b.value::<i64>(
            "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'deleteduniqueword'"
        ),
        0
    );
    assert_eq!(
        b.value::<Option<i64>>("SELECT overrides_memory_id FROM memories WHERE global_id = 'kept'"),
        None
    );
    assert_eq!(b.rebuild(&kept), *fields(&kept));
}

#[test]
fn shared_capture_ignores_local_columns_and_can_be_removed() {
    let a = Computer::new("a");
    a.memory("m", "fact");
    let version = a.winner("m");
    let key = crate::context_migrations::replica_schema::LOCAL_METADATA_KEYS[0];
    a.sql(&format!(
        "UPDATE memories SET retrieval_count = 5, metadata_json = json_object('{key}', 12)"
    ));
    assert_eq!(a.value::<i64>("SELECT count(*) FROM shared_changes"), 0);
    a.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        remove(&tx).unwrap();
        tx.commit().unwrap();
    });
    a.sql("UPDATE memories SET importance = 75");
    assert_eq!(a.value::<i64>("SELECT count(*) FROM shared_changes"), 0);
    assert_eq!(a.winner("m"), version);
}

#[test]
fn an_owner_move_resets_that_owners_nightly_lease_space() {
    let a = Computer::new("a");
    a.memory("m", "fact");
    a.night("UPDATE memories SET importance = 67", 51);
    let project = a.winner("m");
    a.sql("UPDATE memories SET level = 'workspace', owner_id = 'workspace'");
    let moved = a.winner("m");
    assert_eq!(moved.rank().moves, 1);
    assert_eq!(moved.rank().lease_number, 0);
    assert!(moved.rank() > project.rank());
    let mut b = Computer::new("b");
    b.merge([project, moved]);
    assert_eq!(
        b.value::<String>("SELECT level || ':' || owner_id FROM memories"),
        "workspace:workspace"
    );
}

#[test]
fn a_lower_lease_building_on_a_newer_winner_advances_its_rank() {
    let a = Computer::new("a");
    a.memory("m", "fact");
    a.night("UPDATE memories SET importance = 55", 12);
    let newer = a.winner("m");
    let mut b = Computer::new("b");
    b.merge([newer.clone()]);
    b.night("UPDATE memories SET importance = 70", 7);
    let later = b.winner("m");
    assert_eq!(later.rank().lease_number, 12);
    assert!(later.rank() > newer.rank());
    let mut peer = (a.project_store())("a");
    peer.apply(Update::Merge {
        source: None,
        versions: vec![later],
        carried: vec![],
    })
    .unwrap();
    assert_eq!(a.value::<i64>("SELECT importance FROM memories"), 70);
}

#[test]
fn a_snapshot_refuses_a_cut_while_a_second_settlement_batch_is_needed() {
    let mut a = Computer::new("a");
    a.sql("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 201)
       INSERT INTO memory_observations(content,session_id,created_at) SELECT 'fact', 'here', i FROM n");
    assert!(matches!(a.store.snapshot(), Err(Unavailable)));
    assert_eq!(a.value::<i64>("SELECT count(*) FROM shared_changes"), 1);
    let mut cut = a.store.snapshot().unwrap();
    let mut count = 0;
    while let Some(part) = cut.next_part().unwrap() {
        count += part.versions.len();
    }
    assert_eq!(count, 201);
    drop(cut);
    assert_eq!(a.store.state().unwrap(), State::default());
}
