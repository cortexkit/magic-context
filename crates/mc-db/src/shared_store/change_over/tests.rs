use std::sync::Arc;

use mc_share::{
    store::{Store, Unavailable, Update},
    Stamp,
};

use super::*;
use crate::shared_store::SqliteStore;

mod measure;
mod waiting;

struct Fixture {
    db: Arc<ContextDb>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap());
        Self { db, _dir: dir }
    }

    fn sql(&self, sql: &str) {
        self.db
            .with_connection(|conn| conn.execute_batch(sql).unwrap());
    }

    fn value<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        self.db
            .with_connection(|conn| conn.query_row(sql, [], |row| row.get(0)).unwrap())
    }

    fn memory(&self, local: i64, id: Option<&str>, content: &str) {
        self.db.with_connection(|conn| {
            conn.execute("INSERT INTO memories(id, global_id, level, owner_id, category, origin_category, content,
                normalized_hash, importance, first_seen_at, last_seen_at, created_at, updated_at, status)
                VALUES (?1, ?2, 'global', 'global', 'swe:architecture', 'ARCHITECTURE', ?3,
                        ?4, 10, 1, 1, 1, 1, 'active')",
                params![local, id, content, crate::memory_writes::normalized_hash(content)]).unwrap();
        });
    }

    fn settled(&self, local: i64, global: &str, content: &str) {
        self.memory(local, Some(global), content);
        self.db.with_connection(|conn| {
            conn.execute(
                "DELETE FROM replica_outbox WHERE kind='memory' AND local_id=?1",
                [local],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO replica_ids(kind,global_id,local_id,revision,seq)
                          VALUES('memory',?2,?1,65539,17)",
                params![local, global],
            )
            .unwrap();
        });
    }

    fn begin(&self) {
        begin(
            &self.db,
            OldStream {
                last_seq: 17,
                gap: false,
            },
        )
        .unwrap();
    }

    fn complete(&self) -> OldStream {
        self.complete_with_policy(None)
    }

    fn complete_with_policy(&self, fleet: Option<&ProjectEligibility>) -> OldStream {
        for _ in 0..3 {
            while !convert_with_policy(&self.db, 1, fleet).unwrap().finished {}
            if let Some(old) = finish(&self.db).unwrap() {
                return old;
            }
        }
        panic!("the coverage certificate did not converge");
    }

    fn version(&self, id: &str) -> Version {
        self.db.with_connection(|conn| {
            records::get_row(conn, id)
                .unwrap()
                .winner()
                .unwrap()
                .clone()
        })
    }
}

#[test]
fn conversion_shows_the_same_copy_of_a_fact_as_a_new_computer() {
    let old = Fixture::new();
    old.settled(1, "z.settled", "One shared fact.");
    old.memory(2, Some("a.waiting"), "One other fact.");
    old.sql(
        "INSERT INTO replica_ids(kind, global_id, local_id) VALUES ('memory', 'a.waiting', 2);
         UPDATE memories SET status = 'archived', superseded_by_memory_id = 1,
             content = (SELECT content FROM memories WHERE id = 1),
             normalized_hash = (SELECT normalized_hash FROM memories WHERE id = 1) WHERE id = 2;
         INSERT INTO replica_derived(local_id, survivor, status) VALUES (2, 1, 'active');",
    );
    assert_eq!(
        old.value::<String>("SELECT global_id FROM memories WHERE status = 'active'"),
        "z.settled"
    );
    let reported = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reports = reported.clone();
    old.db
        .notify(move |change| reports.lock().unwrap().push(change));
    old.begin();
    old.complete();
    // Another copy is shown now, so open lists have to load again.
    assert!(matches!(
        reported.lock().unwrap().as_slice(),
        [Change::Memories { level, owner }] if level == "global" && owner == "global"
    ));
    let versions = [old.version("a.waiting"), old.version("z.settled")];
    for version in &versions {
        assert!(
            matches!(version.content(), Content::Body { fields } if fields["status"] == "active")
        );
    }

    let new = Fixture::new();
    new.begin();
    new.complete();
    SqliteStore::new(new.db.clone())
        .with_winner_hook(crate::shared_store::TableProjection::new("new".into()))
        .apply(Update::Merge {
            source: None,
            versions: versions.to_vec(),
            carried: vec![],
        })
        .unwrap();
    let live = "SELECT global_id FROM memories WHERE status = 'active'";
    assert_eq!(new.value::<String>(live), "a.waiting");
    assert_eq!(old.value::<String>(live), new.value::<String>(live));
}

#[test]
fn many_hidden_copies_are_settled_in_pages_and_across_a_stop() {
    let f = Fixture::new();
    for n in 0..5 {
        let (shown, hidden) = (n * 2 + 1, n * 2 + 2);
        f.settled(shown, &format!("z.{n}"), &format!("Fact {n}."));
        f.memory(hidden, Some(&format!("a.{n}")), &format!("Copy {n}."));
        f.sql(&format!(
            "INSERT INTO replica_ids(kind, global_id, local_id) VALUES ('memory', 'a.{n}', {hidden});
             UPDATE memories SET status = 'archived', superseded_by_memory_id = {shown},
                 content = (SELECT content FROM memories WHERE id = {shown}),
                 normalized_hash = (SELECT normalized_hash FROM memories WHERE id = {shown}) WHERE id = {hidden};
             INSERT INTO replica_derived(local_id, survivor, status) VALUES ({hidden}, {shown}, 'active');"
        ));
    }
    f.begin();
    let copies = "SELECT count(*) FROM memories WHERE status = 'active' AND global_id GLOB 'a.*'";
    let mut pages = Vec::new();
    while !convert(&f.db, 2).unwrap().finished {
        pages.push(f.value::<i64>(copies));
        // Each page commits its place, so a stop anywhere goes on from there.
        assert_eq!(f.value::<i64>("SELECT count(*) FROM replica_applying"), 0);
    }
    assert!(pages.windows(2).all(|page| page[1] - page[0] <= 2));
    // A page also ends when its time is up, so a slow computer can settle one
    // copy in a page of two.
    assert!(pages.iter().any(|&n| 0 < n && n < 5), "{pages:?}");
    assert!(finish(&f.db).unwrap().is_some());
    assert_eq!(f.value::<i64>(copies), 5);
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM memories WHERE status = 'active'"),
        5
    );
    // Which copy is shown is worked out here and is no change to share.
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_changes"), 0);
}

#[test]
fn converted_permanent_erasure_overwrites_the_bodies_and_beats_a_later_ordinary_rank() {
    use crate::memory_writes::person::{purge_approved, ReviewedDelete};
    use mc_share::{
        store::{Credit, Store, Update},
        Change, Entropy,
    };

    let f = Fixture::new();
    f.settled(
        1,
        "old.permanent",
        "The reviewed body must not survive permanent erasure.",
    );
    f.sql("UPDATE memories SET level = 'project', owner_id = 'p' WHERE id = 1; DELETE FROM replica_outbox;");
    f.begin();
    while !convert_with_policy(&f.db, 1, Some(&|_, _| Ok(true)))
        .unwrap()
        .finished
    {}
    assert!(finish(&f.db).unwrap().is_some());
    let old = f.version("old.permanent");
    let store = || {
        crate::shared_store::SqliteStore::new(f.db.clone())
            .with_project_eligibility(|_, _| Ok(true))
            .with_winner_hook(crate::shared_store::TableProjection::new("a".into()))
    };
    store()
        .apply(Update::Merge {
            source: Some(Credit::Message(1)),
            versions: vec![old.clone()],
            carried: vec![],
        })
        .unwrap();
    f.sql("INSERT INTO context_store_meta(key, value) VALUES ('ck_mc_local_project:p', 'unchecked');
        UPDATE memories SET content = 'The private overlay must not survive either.', revision = revision + 65536 WHERE id = 1;");
    store().settle_local(200).unwrap();
    let compressed: (Vec<u8>, Vec<u8>) = f.db.with_connection(|conn| conn.query_row(
        "SELECT substr(shared_body,9), substr(private_body,9) FROM shared_rows WHERE id='old.permanent'", [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap());
    f.sql("VACUUM;");
    f.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        purge_approved(&tx, ReviewedDelete::from_approved_review("p", &[1])).unwrap();
        tx.commit().unwrap();
    });
    // Nothing that follows the row delete has to run to remove either copy.
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_changes"), 0);
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_rows WHERE private_body IS NOT NULL OR oversize_rank IS NOT NULL"), 0);
    assert_eq!(f.version("old.permanent").rank(), Rank::DELETED);
    assert_eq!(f.value::<i64>("SELECT count(*) FROM replica_ids WHERE global_id = 'old.permanent' AND local_id IS NULL AND deleted_at IS NOT NULL"), 1);
    f.sql("PRAGMA wal_checkpoint(TRUNCATE);");
    let bytes = std::fs::read(&f.db.path).unwrap();
    for erased in [
        compressed.0.as_slice(),
        compressed.1.as_slice(),
        b"The private overlay must not survive either.",
    ] {
        assert!(!bytes.windows(erased.len()).any(|window| window == erased));
    }
    let later = Version::new(
        old.id().to_owned(),
        old.rank()
            .advance(
                Change::Person,
                2_000_000_000_000,
                Entropy {
                    actor: 1,
                    last: 2,
                    tie: 3,
                },
            )
            .unwrap(),
        old.content().clone(),
    )
    .unwrap();
    store()
        .apply(Update::Merge {
            source: Some(Credit::Message(2)),
            versions: vec![later],
            carried: vec![],
        })
        .unwrap();
    assert_eq!(f.value::<i64>("SELECT count(*) FROM memories"), 0);

    f.memory(2, Some("old.never-shared"), "Created in a personal project");
    f.sql("UPDATE memories SET level = 'project', owner_id = 'p' WHERE id = 2;");
    store().settle_local(200).unwrap();
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_rows WHERE id = 'old.never-shared' AND shared_rank IS NULL AND private_rank IS NOT NULL"), 1);
    f.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        purge_approved(&tx, ReviewedDelete::from_approved_review("p", &[2])).unwrap();
        tx.commit().unwrap();
    });
    assert!(f.version("old.never-shared").content().is_deleted());
    assert!(store()
        .pending(200)
        .unwrap()
        .iter()
        .all(|version| version.id() != "old.never-shared"));
}

#[test]
fn a_kept_body_with_no_known_position_claims_no_legacy_rank() {
    let undo = Fixture::new();
    undo.settled(
        1,
        "old.unknown-position",
        "A body with a recorded remote revision.",
    );
    let backup = Fixture::new();
    backup.settled(
        1,
        "old.unknown-position",
        "A body with a recorded remote revision.",
    );
    backup.begin();
    backup.complete();
    assert!(backup.version("old.unknown-position").rank().person > Stamp::default());
    backup.sql("DELETE FROM shared_rows WHERE id = 'old.unknown-position';");

    undo.db.with_connection(|source| {
        backup.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            convert_kept(&tx, source, "old.unknown-position", 0).unwrap();
            tx.commit().unwrap();
        })
    });
    let version = backup.version("old.unknown-position");
    assert_eq!(
        version.rank(),
        Rank {
            tie: version.rank().tie,
            ..Rank::default()
        }
    );
}

#[test]
fn a_confirmed_delete_erases_the_already_converted_body_before_returning() {
    use crate::memory_writes::person::{purge_approved, ReviewedDelete};

    let f = Fixture::new();
    f.settled(1, "old.first", "My invented memory to delete.");
    f.settled(2, "old.second", "The unrelated next page.");
    f.sql("UPDATE memories SET level = 'project', owner_id = 'p' WHERE id = 1; DELETE FROM replica_outbox;");
    f.begin();
    while f.value::<i64>("SELECT count(*) FROM shared_rows") == 0 {
        assert!(
            !convert_with_policy(&f.db, 1, Some(&|_, _| Ok(true)))
                .unwrap()
                .finished
        );
    }
    assert_eq!(f.value::<String>("SELECT id FROM shared_rows"), "old.first");
    assert!(matches!(
        f.version("old.first").content(),
        Content::Body { .. }
    ));

    f.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        purge_approved(&tx, ReviewedDelete::from_approved_review("p", &[1])).unwrap();
        tx.commit().unwrap();
    });
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM memories WHERE id = 1"),
        0
    );
    assert!(
        f.version("old.first").content().is_deleted(),
        "after the approved delete committed, the already-converted version still has a body",
    );
}

#[test]
fn a_conversion_delete_reaches_a_peer_with_or_without_a_restart() {
    use crate::{
        memory_writes::person::{purge_approved, ReviewedDelete},
        shared_changes::test_support::TransitionHub,
    };

    let policy: &ProjectEligibility = &|_, _| Ok(true);
    for (page_committed, restart) in [(false, false), (false, true), (true, false), (true, true)] {
        let project_memory = || {
            let f = Fixture::new();
            f.settled(1, "old.first", "An invented memory on both computers.");
            f.sql("UPDATE memories SET level = 'project', owner_id = 'p' WHERE id = 1; DELETE FROM replica_outbox;");
            f
        };
        let mut f = project_memory();
        f.settled(2, "old.second", "The unrelated next page.");
        f.begin();
        if page_committed {
            while f.value::<i64>("SELECT count(*) FROM shared_rows WHERE id = 'old.first'") == 0 {
                assert!(
                    !convert_with_policy(&f.db, 1, Some(policy))
                        .unwrap()
                        .finished
                );
            }
        }
        f.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            purge_approved(&tx, ReviewedDelete::from_approved_review("p", &[1])).unwrap();
            tx.commit().unwrap();
        });
        if restart {
            let Fixture { db, _dir } = f;
            drop(db);
            let db = Arc::new(ContextDb::open(&_dir.path().join("mc.db")).unwrap());
            f = Fixture { db, _dir };
        }
        assert!(f.db.with_connection(|conn| converting(conn)).unwrap());
        assert_eq!(
            f.value::<i64>("SELECT count(*) FROM memories WHERE id = 1"),
            0
        );
        assert_eq!(
            f.value::<i64>("SELECT count(*) FROM shared_changes WHERE global_id = 'old.first' AND change = 'delete'"),
            i64::from(!page_committed),
        );
        if page_committed {
            assert!(f.version("old.first").content().is_deleted());
        } else {
            assert_eq!(
                f.value::<i64>("SELECT count(*) FROM shared_rows WHERE id = 'old.first'"),
                0
            );
        }

        let peer = project_memory();
        peer.begin();
        peer.complete_with_policy(Some(policy));
        let mut hub = TransitionHub::new(1);
        hub.join(peer.db.clone(), "peer".into());
        hub.rest();
        assert_eq!(
            peer.value::<i64>("SELECT count(*) FROM memories WHERE id = 1"),
            1
        );

        f.complete_with_policy(Some(policy));
        assert!(f.version("old.first").content().is_deleted());
        hub.join(f.db.clone(), "source".into());
        hub.rest();
        assert!(peer.version("old.first").content().is_deleted());
        assert_eq!(
            peer.value::<i64>("SELECT count(*) FROM memories WHERE id = 1"),
            0
        );
    }
}

#[test]
fn a_delete_between_conversion_pages_overwrites_the_old_body_at_commit() {
    use crate::memory_writes::person::{purge_approved, ReviewedDelete};
    use std::fmt::Write as _;

    let f = Fixture::new();
    let prefix = "A confirmed delete should not leave this text during conversion.";
    let mut text = prefix.to_owned();
    let mut word = 42u64;
    // Force overflow pages. Reusing the SQLite cell for a tombstone can
    // overwrite part of a short blob even with secure deletion disabled.
    for _ in 0..2048 {
        word ^= word << 13;
        word ^= word >> 7;
        word ^= word << 17;
        write!(text, " {word:016x}").unwrap();
    }
    f.settled(1, "old.first", &text);
    f.settled(2, "old.second", "Unrelated next page");
    f.sql("UPDATE memories SET level = 'project', owner_id = 'p' WHERE id = 1; DELETE FROM replica_outbox;");
    f.begin();
    while f.value::<i64>("SELECT count(*) FROM shared_rows") == 0 {
        assert!(!convert(&f.db, 1).unwrap().finished);
    }
    assert_eq!(f.value::<String>("SELECT id FROM shared_rows"), "old.first");
    assert!(matches!(
        f.version("old.first").content(),
        Content::Body { .. }
    ));
    let compressed: Vec<u8> = f.value(
        "SELECT COALESCE(shared_body, private_body) FROM shared_rows WHERE id = 'old.first'",
    );
    f.sql("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA secure_delete=OFF;");
    let before = std::fs::read(&f.db.path).unwrap();
    let mut markers: Vec<&[u8]> = compressed
        .as_chunks::<96>()
        .0
        .iter()
        .step_by(11)
        .map(|chunk| chunk.as_slice())
        .filter(|chunk| before.windows(chunk.len()).any(|raw| raw == *chunk))
        .collect();
    assert!(
        markers.len() > 8,
        "the compressed body spans multiple pages"
    );
    markers.push(prefix.as_bytes());
    f.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        purge_approved(&tx, ReviewedDelete::from_approved_review("p", &[1])).unwrap();
        tx.commit().unwrap();
    });
    assert!(f.version("old.first").content().is_deleted());
    assert_erased(&f, &markers);
}

#[test]
fn incoming_permanent_delete_overwrites_the_projected_text_and_compressed_body() {
    use mc_share::store::Credit;

    let f = Fixture::new();
    let text = "An incoming final deletion must overwrite this remote copy.";
    f.settled(1, "old.remote", text);
    f.begin();
    f.complete();
    let compressed: Vec<u8> = f.value("SELECT substr(shared_body, 9) FROM shared_rows");
    f.sql("VACUUM; PRAGMA secure_delete=OFF;");
    let mut store = SqliteStore::new(f.db.clone())
        .with_winner_hook(crate::shared_store::TableProjection::new("b".into()));
    store
        .apply(Update::Merge {
            source: Some(Credit::File("a-file".into())),
            versions: vec![Version::deleted("old.remote".into())],
            carried: Vec::new(),
        })
        .unwrap();
    assert_eq!(f.value::<i64>("SELECT count(*) FROM memories"), 0);
    assert_erased(&f, &[text.as_bytes(), &compressed]);
}

fn assert_erased(f: &Fixture, original: &[&[u8]]) {
    f.sql("PRAGMA wal_checkpoint(TRUNCATE);");
    let bytes = std::fs::read(&f.db.path).unwrap();
    for erased in original {
        assert!(!erased.is_empty());
        assert!(!bytes.windows(erased.len()).any(|window| window == *erased));
    }
}

#[test]
fn conversion_carries_the_receipt_and_roster_of_a_waiting_legacy_removal() {
    let f = Fixture::new();
    f.sql("INSERT INTO replica_ids(kind, global_id, revision, seq) VALUES('memory', 'old.removal', 5, 3);
        INSERT INTO project_removal_tombstones(removal_id, computer, global_id, row_kind, subject, state, payload)
             VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'a', 'old.removal', 'memory', 'old', 'pending',
                     '{\"shared_with\":[\"a\",\"b\"]}');");
    f.begin();
    f.complete();
    assert!(
        matches!(f.version("old.removal").content(), Content::Removed { computers, extra }
        if computers == &["a", "b"] && extra["removal_id"] == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
}

#[test]
fn begin_fences_legacy_and_blocks_shared_engine_until_finish() {
    let f = Fixture::new();
    f.settled(
        1,
        "old.m1",
        "Read-only still serves after a plain migration.",
    );
    f.db.with_connection(|conn| {
        assert_eq!(
            schema_compat::compare(conn, schema_compat::CONTEXT, 127, 126),
            schema_compat::Compatibility::AheadUsable
        );
    });
    f.begin();
    begin(
        &f.db,
        OldStream {
            last_seq: 99,
            gap: true,
        },
    )
    .unwrap();
    f.db.with_connection(|conn| {
        assert_eq!(
            schema_compat::compare(conn, schema_compat::CONTEXT, 127, 126),
            schema_compat::Compatibility::TooNew
        );
        assert!(require_legacy(conn).is_err());
        let tx = conn.transaction().unwrap();
        assert!(schema::replace_memory_triggers(&tx, true).is_err());
    });
    assert_eq!(f.value::<i64>("SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND (name GLOB '*_replica_a*' OR name GLOB '*_replica_raised')"), 0);
    let mut store = SqliteStore::new(f.db.clone());
    assert!(matches!(store.pending(1), Err(Unavailable)));
    assert!(matches!(store.settle_local(1), Err(Unavailable)));
    assert!(matches!(store.snapshot(), Err(Unavailable)));
    assert!(matches!(
        store.apply(Update::Merge {
            source: None,
            versions: vec![Version::deleted("old.m1".into())],
            carried: vec![]
        }),
        Err(Unavailable)
    ));
    assert!(finish(&f.db).unwrap().is_none());
    let progress = convert(&f.db, 1).unwrap();
    assert!(!progress.finished && progress.pause >= Duration::from_millis(10));
    assert_eq!(
        f.complete(),
        OldStream {
            last_seq: 17,
            gap: false
        }
    );
    assert_eq!(store.pending(1).unwrap(), [f.version("old.m1")]);
    assert!(f.db.with_connection(|conn| require_legacy(conn)).is_err());
}

#[test]
fn settled_versions_are_canonical_and_strictly_below_real_stamps() {
    let a = Fixture::new();
    let b = Fixture::new();
    a.settled(1, "a.m1", "A fact.");
    b.settled(17, "a.m1", "A fact.");
    for (f, id) in [(&a, 1), (&b, 17)] {
        f.sql(&format!("UPDATE memories SET revision=999 WHERE id={id}"));
        f.begin();
        f.complete();
    }
    let a = a.version("a.m1");
    let b = b.version("a.m1");
    assert_eq!(
        serde_json::to_vec(&a).unwrap(),
        serde_json::to_vec(&b).unwrap()
    );
    assert_eq!(a.rank().person.packed(), 1);
    assert_eq!(a.rank().last.packed(), (3 << 33) | (17 << 1));
    assert_eq!(a.rank().tie, digest(a.content()).unwrap());
    let max = legacy::old_rank(i64::MAX, u32::MAX.into(), u64::MAX >> 1);
    let first = Stamp::default().advance(0, 0).unwrap();
    assert!(max.person < first && max.last < first);
}

#[test]
fn notes_raise_old_versions_but_new_inserts_wait_for_ordinary_settling() {
    let f = Fixture::new();
    f.settled(1, "old.person", "Old text.");
    f.settled(2, "old.deleted", "Delete me.");
    f.begin();
    f.sql(
        "UPDATE memories SET content='Person now',revision=131072 WHERE id=1;
           UPDATE memories SET importance=11 WHERE id=1;
           DELETE FROM memories WHERE id=2;",
    );
    f.memory(4, None, "Created after begin.");
    let new_id: String = f.value("SELECT global_id FROM memories WHERE id=4");
    f.complete();
    let edit = f.version("old.person");
    assert!(edit.rank().person.packed() > 2);
    assert!(
        matches!(edit.content(), Content::Body { fields } if fields["content"] == "Person now")
    );
    assert!(f.version("old.deleted").content().is_deleted());
    assert_eq!(
        f.value::<String>("SELECT global_id FROM shared_changes"),
        new_id
    );
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_rows"), 2);
    SqliteStore::new(f.db.clone()).settle_local(1).unwrap();
    assert_eq!(f.version(&new_id).id(), new_id);
}

#[test]
fn bad_sequence_refuses_before_changing_capture_or_fence() {
    let f = Fixture::new();
    f.settled(1, "bad", "A row.");
    assert!(begin(
        &f.db,
        OldStream {
            last_seq: u32::MAX.into(),
            gap: false
        }
    )
    .is_err());
    f.sql("UPDATE replica_ids SET seq=4294967296");
    assert!(begin(
        &f.db,
        OldStream {
            last_seq: 17,
            gap: false
        }
    )
    .is_err());
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_change_over"), 0);
    assert_eq!(
        f.value::<i64>("SELECT count(*) FROM sqlite_schema WHERE name='memories_replica_ai'"),
        1
    );
}

#[test]
fn waiting_roles_use_their_own_rank_and_no_version_gets_credit() {
    let f = Fixture::new();
    for (local, text) in [
        (1, "Person pending"),
        (2, "Agent sending"),
        (3, "Nightly published"),
        (4, "Raised only"),
        (5, "Private old row"),
        (6, "Too large old status"),
    ] {
        f.settled(local, &format!("old.{local}"), text);
    }
    f.memory(7, None, "Unaddressable without a global id");
    f.sql("UPDATE memories SET level='project',owner_id='local-project' WHERE id IN (5,7);
           DELETE FROM replica_outbox;
           INSERT INTO replica_outbox(kind,local_id,revision,base_revision,created_at,change,state,actor) VALUES
             ('memory',1,131072,65539,1800000000000,'update','pending','ck-mc'),
             ('memory',2,65540,65539,1800000000001,'update','sending','ck-mc'),
             ('memory',3,65540,65539,1800000000002,'update','published','dreamer'),
             ('memory',4,131072,65539,1800000000003,'metadata','raised','ck-mc'),
             ('memory',5,65540,65539,1800000000004,'update','unaddressable','dreamer'),
             ('memory',6,65540,65539,1800000000005,'update','too_large','ck-mc'),
             ('memory',7,1,0,1800000000006,'create','unaddressable','ck-mc');
           INSERT INTO replica_ids(kind,global_id,revision,seq,deleted_at) VALUES
             ('memory','old.delete',3,17,1),('memory','old.remove',65539,17,NULL);");
    f.begin();
    f.complete();
    assert_eq!(f.version("old.1").rank().person.millis(), 1_800_000_000_000);
    assert_eq!(f.version("old.2").rank().agent.millis(), 1_800_000_000_001);
    assert_eq!(
        f.version("old.3").rank().last.packed(),
        (4 << 33) | (18 << 1)
    );
    assert_eq!(
        f.version("old.4").rank().last.packed(),
        (3 << 33) | (17 << 1)
    );
    assert_eq!(f.version("old.6").rank().agent.millis(), 1_800_000_000_005);
    assert_eq!(f.version("old.delete").rank(), Rank::DELETED);
    let removal = f.version("old.remove");
    assert_eq!(removal.rank().last.packed(), (3 << 33) | (17 << 1) | 1);
    // SHA-256 of {"computers":[],"kind":"removed"}, taking the high 63 bits.
    assert_eq!(removal.rank().tie, 0x4ece_fcf9_17d8_8bdd_u64 >> 1);
    assert!(
        matches!(removal.content(), Content::Removed { computers, .. } if computers.is_empty())
    );
    let id: String = f.value("SELECT global_id FROM memories WHERE id=7");
    assert!(id.starts_with("r.") && id.len() == 34);
    assert_eq!(f.version(&id).rank().agent.millis(), 1_800_000_000_006);
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_rows WHERE shared_rank IS NULL AND private_rank IS NOT NULL"), 2);
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_rows WHERE credit_file IS NOT NULL OR credit_number IS NOT NULL"), 0);
    assert_eq!(f.value::<i64>("SELECT count(*) FROM replica_outbox"), 7);
}

#[test]
fn restore_fallback_loses_to_the_genuine_settled_body_but_can_travel_by_itself() {
    let genuine = Fixture::new();
    let fallback = Fixture::new();
    genuine.settled(1, "same", "The settled body.");
    fallback.settled(10, "same", "Only text remaining on this computer.");
    fallback.sql("INSERT INTO replica_restore VALUES('same', 17)");
    genuine.begin();
    genuine.complete();
    fallback.begin();
    assert!(fallback.complete().gap);
    assert_eq!(
        fallback.value::<i64>("SELECT count(*) FROM replica_restore"),
        1
    );
    let genuine = genuine.version("same");
    let visible = fallback.version("same");
    assert_eq!(
        visible.rank().last.packed() + 1,
        genuine.rank().last.packed()
    );
    assert!(visible.rank() < genuine.rank());
    let joined = Fixture::new();
    let mut store = SqliteStore::new(joined.db.clone());
    for version in [visible.clone(), genuine.clone()] {
        store
            .apply(Update::Merge {
                source: None,
                versions: vec![version.clone()],
                carried: vec![],
            })
            .unwrap();
        assert_eq!(joined.version("same"), version);
    }
}

#[test]
fn a_person_can_edit_again_while_a_restore_is_still_waiting() {
    let f = Fixture::new();
    f.settled(1, "same", "The newly edited local body.");
    f.sql("INSERT INTO replica_restore VALUES('same', 17);
           INSERT INTO replica_outbox(kind,local_id,revision,base_revision,created_at,change,state,actor) VALUES
               ('memory',1,5,4,1800000000000,'update','published','ck-mc'),
               ('memory',1,131072,65539,1800000000001,'update','pending','ck-mc');");
    f.begin();
    assert!(f.complete().gap);
    assert_eq!(f.version("same").rank().person.millis(), 1_800_000_000_001);
}

#[test]
fn a_passed_body_ahead_of_the_visible_change_lowers_the_rank_and_marks_a_gap() {
    let f = Fixture::new();
    f.settled(1, "same", "This computer's visible change.");
    f.sql("INSERT INTO replica_outbox(kind,local_id,revision,base_revision,created_at,change,state,actor)
               VALUES ('memory',1,65543,65539,1800000000000,'update','pending','dreamer');
           INSERT INTO replica_passed (global_id,seq,revision,body) VALUES ('same',17,65544,'{}');");
    f.begin();
    assert!(!f.value::<bool>("SELECT gap FROM shared_change_over"));

    let old = f.complete();
    let version = f.version("same");
    let passed_last = (8 << 33) | (17 << 1);
    assert_eq!(version.rank().last.packed(), passed_last - 1);
    assert!(
        old.gap,
        "conversion itself must record the missing deciding body"
    );
    assert!(matches!(version.content(), Content::Body { fields }
        if fields["content"] == "This computer's visible change."));
    assert_eq!(f.value::<i64>("SELECT count(*) FROM replica_passed"), 1);
}

#[test]
fn a_persons_new_memory_without_an_outbox_row_gets_a_person_stamp() {
    let f = Fixture::new();
    f.sql("INSERT INTO replica_applying VALUES (1)");
    f.memory(1, None, "Remember this, please.");
    f.sql(
        "UPDATE memories SET source_type='person', created_at=1800000000004 WHERE id=1;
           DELETE FROM replica_applying;",
    );
    assert!(f
        .value::<Option<String>>("SELECT global_id FROM memories WHERE id=1")
        .is_none());
    assert_eq!(f.value::<i64>("SELECT count(*) FROM replica_outbox"), 0);

    f.begin();
    f.complete();
    let id: String = f.value("SELECT global_id FROM memories WHERE id=1");
    assert!(id.starts_with("r."));
    assert_eq!(f.version(&id).rank().person.millis(), 1_800_000_000_004);
}

#[test]
fn bodies_keep_links_and_derived_row_state_for_settled_and_waiting_changes() {
    for waiting in [false, true] {
        let f = Fixture::new();
        f.settled(1, "old.source", "Source of links.");
        f.memory(2, None, "A target not yet given an id.");
        f.settled(
            4,
            "old.archived",
            "Archived independently of the duplicate.",
        );
        f.sql("UPDATE memories SET status='archived', merged_from='[2]', overrides_memory_id=2 WHERE id=1;
               UPDATE memories SET status='archived' WHERE id=4;
               INSERT INTO replica_derived(local_id,survivor,status) VALUES(1,2,'active');
               INSERT INTO memory_verifications VALUES(1,'src/tea.rs',3,2,'mapper');
               INSERT INTO replica_pending_links VALUES
                  ('memory',1,'superseded_by_memory_id','old.deleted',NULL),
                  ('memory',1,'merged_from','old.removed',NULL),
                  ('memory',1,'merged_from','old.unknown',NULL);
               INSERT INTO replica_ids(kind,global_id,revision,seq,deleted_at) VALUES
                  ('memory','old.deleted',3,17,1),('memory','old.removed',3,17,NULL);
               INSERT INTO memory_observations(content,session_id,created_at) VALUES('Observation', 'local', 1);
               INSERT INTO primers(project_path,question,answer,created_at,updated_at) VALUES('project','Why?','Because',1,1);");
        if !waiting {
            f.sql("DELETE FROM replica_outbox WHERE kind='memory' AND local_id IN (1,4)");
        }
        f.begin();
        while !convert_with_policy(&f.db, 1, Some(&|_, _| Ok(true)))
            .unwrap()
            .finished
        {}
        assert!(finish(&f.db).unwrap().is_some());
        let v = f.version("old.source");
        let Content::Body { fields } = v.content() else {
            panic!("expected a body")
        };
        let target: String = f.value("SELECT global_id FROM memories WHERE id=2");
        assert_eq!(fields["status"], "active");
        let archived = f.version("old.archived");
        assert!(matches!(archived.content(), Content::Body { fields }
            if fields["status"] == "archived" && fields["status_before_archive"].is_string()));
        assert_eq!(fields["overrides_memory_id"], target);
        assert_eq!(fields["superseded_by_memory_id"], "old.deleted");
        assert_eq!(
            fields["merged_from"],
            serde_json::json!(["old.removed", "old.unknown", target])
        );
        assert_eq!(fields["files"][0]["file_path"], "src/tea.rs");
        assert_eq!(fields["files"][0]["mapped_at"], 2);
        for (table, kind) in [
            ("memory_observations", "observation"),
            ("primers", "primer"),
        ] {
            let id: String = f.value(&format!("SELECT global_id FROM {table}"));
            assert!(
                matches!(f.version(&id).content(), Content::Body { fields } if fields["row_kind"] == kind)
            );
        }
    }
}

#[test]
fn malformed_rows_and_oversize_versions_do_not_block_later_rows() {
    let f = Fixture::new();
    f.settled(1, "a.bad", "The source has a malformed link.");
    f.settled(2, "b.big", "Initially short.");
    f.settled(3, "c.next", "The next row must still be converted.");
    f.sql("INSERT INTO replica_pending_links VALUES('memory',1,'merged_from',CAST(x'80' AS TEXT),NULL);
           INSERT INTO replica_applying VALUES(1);
           UPDATE memories SET content=lower(hex(randomblob(250000))) WHERE id=2;
           DELETE FROM replica_applying;");
    f.begin();
    f.complete();
    assert_eq!(
        f.value::<String>("SELECT id FROM shared_conversion_skipped"),
        "a.bad"
    );
    assert_eq!(
        f.value::<String>(
            "SELECT id FROM shared_rows WHERE oversize_rank=private_rank AND shared_rank IS NULL"
        ),
        "b.big"
    );
    assert!(matches!(
        f.version("c.next").content(),
        Content::Body { .. }
    ));
    assert_eq!(f.value::<i64>("SELECT count(*) FROM memories"), 3);
}

#[test]
fn a_child_edit_of_an_unidentified_old_row_captures_its_writer() {
    let f = Fixture::new();
    f.memory(1, None, "Old row that predates sharing.");
    f.sql("DELETE FROM replica_outbox");
    f.begin();
    f.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        let named = shared_changes::name_agent(&tx).unwrap();
        tx.execute(
            "INSERT INTO memory_verifications VALUES(1,'src/tea.rs',3,2,'mapper')",
            [],
        )
        .unwrap();
        shared_changes::commit_agent(tx, named).unwrap();
    });
    assert_eq!(
        f.value::<String>("SELECT actor FROM shared_changes"),
        "agent"
    );
    f.complete();
    let id: String = f.value("SELECT global_id FROM memories WHERE id=1");
    let v = f.version(&id);
    assert!(v.rank().agent.packed() > 0);
    assert!(
        matches!(v.content(), Content::Body { fields } if fields["files"][0]["file_path"] == "src/tea.rs")
    );
}

#[test]
fn the_coverage_certificate_cannot_survive_a_gap_in_capture() {
    for reinstall_before_finish in [false, true] {
        let f = Fixture::new();
        f.settled(1, "old", "Known and converted.");
        f.begin();
        while !convert(&f.db, 1).unwrap().finished {}
        write(&f.db, shared_changes::remove).unwrap();
        f.memory(33, None, "Inserted while capture was missing.");
        if reinstall_before_finish {
            write(&f.db, shared_changes::install).unwrap();
        }
        assert!(finish(&f.db).unwrap().is_none());
        assert_eq!(
            f.value::<String>("SELECT stage FROM shared_change_over"),
            "converting"
        );
        assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_changes"), 0);
        f.complete();
        let id: String = f.value("SELECT global_id FROM memories WHERE id=33");
        assert!(
            matches!(f.version(&id).content(), Content::Body { fields } if fields["content"] == "Inserted while capture was missing.")
        );
    }
}

#[test]
fn a_time_limited_page_checkpoints_the_last_row_it_converted() {
    let f = Fixture::new();
    for (local, id) in [(1, "a"), (2, "b"), (3, "c")] {
        f.settled(local, id, id);
    }
    f.sql("UPDATE memories SET level='project', owner_id='pj-a'; DELETE FROM replica_outbox");
    f.begin();
    while f.value::<i64>("SELECT phase FROM shared_change_over") < VERSION_PHASE {
        convert(&f.db, 3).unwrap();
    }

    let progress = convert_with_policy(
        &f.db,
        3,
        Some(&|_, _| {
            std::thread::sleep(PAGE_WORK + Duration::from_millis(5));
            Ok(true)
        }),
    )
    .unwrap();
    assert!(!progress.finished);
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_rows"), 1);
    assert_eq!(
        f.value::<String>("SELECT global_after FROM shared_change_over"),
        "a"
    );

    // A slow computer can need a page for each of the other two rows.
    for _ in 0..2 {
        if f.value::<i64>("SELECT count(*) FROM shared_rows") < 3 {
            convert(&f.db, 3).unwrap();
        }
    }
    assert_eq!(f.value::<i64>("SELECT count(*) FROM shared_rows"), 3);
    assert_eq!(
        f.value::<i64>("SELECT phase FROM shared_change_over"),
        VERSION_PHASE
    );
    f.complete();
}

#[test]
fn finish_checks_the_capture_text_even_with_a_current_certificate() {
    let f = Fixture::new();
    f.settled(1, "old", "Known and converted.");
    f.begin();
    while !convert(&f.db, 1).unwrap().finished {}
    write(&f.db, |tx| {
        tx.execute_batch(
            "DROP TRIGGER memories_shared_ai;
            CREATE TRIGGER memories_shared_ai AFTER INSERT ON memories BEGIN SELECT 1; END;",
        )?;
        // Isolate the SQL check: give the certificate the current schema
        // cookie even though the same-named trigger does not record inserts.
        let cookie: i64 = tx.pragma_query_value(None, "schema_version", |r| r.get(0))?;
        tx.execute("UPDATE shared_change_over SET proof_schema = ?1", [cookie])?;
        assert!(proof::certified(tx)?);
        Ok(())
    })
    .unwrap();

    assert!(finish(&f.db).unwrap().is_none());
    assert_eq!(
        f.value::<String>("SELECT stage FROM shared_change_over"),
        "converting"
    );
    assert_eq!(
        f.value::<i64>("SELECT phase FROM shared_change_over"),
        PROOF_START
    );
    f.complete();
}

#[test]
fn writer_naming_does_not_freeze_the_legacy_outbox_after_capture_switches() {
    let f = Fixture::new();
    f.settled(1, "old", "Waiting under an earlier lease.");
    f.sql("INSERT INTO replica_outbox (kind,local_id,revision,base_revision,change,created_at,actor,epoch,state)
           VALUES ('memory',1,65540,65539,'update',1,'dreamer',4,'pending')");
    f.begin();

    write(&f.db, |tx| {
        crate::replica_writer::name_writer(
            tx,
            "dreamer",
            Some(10),
            &[("dreamer.global".into(), 5)],
        )?;
        assert!(
            tx.query_row("SELECT frozen IS NULL FROM replica_outbox", [], |r| r
                .get::<_, bool>(0))?
        );
        crate::replica_writer::unname_writer(tx)
    })
    .unwrap();
    assert!(f.value::<bool>("SELECT frozen IS NULL FROM replica_outbox"));
    assert_eq!(f.value::<i64>("SELECT count(*) FROM replica_writer"), 0);
}
