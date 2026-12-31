use super::*;
use mc_db::shared_store::change_over::{
    begin, convert_with_policy, finish, stage, OldStream, Stage,
};

fn set_stage(folder: &Path, target: Stage) {
    let context = ContextDb::open(&folder.join("mc.db")).unwrap();
    if target == Stage::Legacy {
        return;
    }
    begin(
        &context,
        OldStream {
            last_seq: 17,
            gap: false,
        },
    )
    .unwrap();
    if target == Stage::Converting {
        return;
    }
    while !convert_with_policy(&context, 1, Some(&|_, _| Ok(true)))
        .unwrap()
        .finished
    {}
    assert!(finish(&context).unwrap().is_some());
}

const DONE: Stage = Stage::Done(OldStream {
    last_seq: 17,
    gap: false,
});

#[test]
fn a_kept_memory_with_an_unsent_edit_keeps_its_link_to_an_unknown_memory() {
    use mc_db::shared_store::{SqliteStore, TableProjection};
    use mc_share::{
        store::{Credit, Store, Update},
        Change, Content, Entropy,
    };

    let f = Fixture::new();
    let undo = db(&f.undo);
    memory(
        &undo,
        1,
        ("global", "global"),
        "Kept only from the undo store",
        2,
    );
    undo.execute_batch(
        "UPDATE memories SET global_id = 'link-source' WHERE id = 1;
        DELETE FROM replica_outbox;",
    )
    .unwrap();
    drop(undo);
    set_stage(&f.undo, DONE);
    set_stage(&f.backup, DONE);

    let undo = Arc::new(ContextDb::open(&f.undo.join("mc.db")).unwrap());
    let original = mc_db::shared_changes::test_support::shared_versions(&undo)
        .into_iter()
        .next()
        .unwrap();
    let Content::Body { fields } = original.content() else {
        panic!("expected a memory body");
    };
    let mut fields = fields.clone();
    fields.insert("overrides_memory_id".into(), "link-target".into());
    let rank = original
        .rank()
        .advance(
            Change::Agent,
            1_798_000_000_000,
            Entropy {
                actor: 1,
                last: 2,
                tie: 3,
            },
        )
        .unwrap();
    let arrival = original.edit_body(rank, fields).unwrap();
    SqliteStore::new(undo.clone())
        .with_winner_hook(TableProjection::new("restoring-computer".into()))
        .apply(Update::Merge {
            source: Some(Credit::Message(1)),
            versions: vec![arrival],
            carried: vec![],
        })
        .unwrap();
    undo.with_connection(|conn| {
        let target = conn.query_row(
            "SELECT target_global_id FROM replica_pending_links WHERE field = 'overrides_memory_id'",
            [], |row| row.get::<_, String>(0),
        ).unwrap();
        assert_eq!(target, "link-target");
        conn.execute("UPDATE memories SET importance = 55, revision = revision + 65536", [])
            .unwrap();
    });
    drop(undo);

    let (restored, _) = f.finish();
    let restored = Arc::new(restored);
    SqliteStore::new(restored.clone())
        .settle_local(200)
        .unwrap();
    let body = mc_db::shared_changes::test_support::shared_versions(&restored)
        .into_iter()
        .find(|version| version.id() == "link-source")
        .unwrap();
    let Content::Body { fields } = body.content() else {
        panic!("expected the edited memory body");
    };
    assert_eq!(fields["importance"], 55);
    assert_eq!(fields["overrides_memory_id"], "link-target");
}

#[test]
fn keeps_sharing_rows_for_every_pair_of_stages() {
    for backup in [Stage::Legacy, Stage::Converting, DONE] {
        for kept in [Stage::Legacy, Stage::Converting, DONE] {
            let f = Fixture::new();
            let undo = db(&f.undo);
            memory(&undo, 1, ("global", "global"), "Undelivered own text", 2);
            undo.execute_batch("UPDATE memories SET global_id = 'restored-row' WHERE id = 1;
                INSERT INTO replica_ids(global_id, kind, local_id, revision, seq)
                    VALUES ('restored-row', 'memory', 1, 4, 3);
                DELETE FROM replica_outbox WHERE kind = 'memory' AND local_id = 1;
                INSERT INTO replica_outbox(kind, local_id, global_id, revision, base_revision, change, created_at, actor)
                    VALUES ('memory', 1, 'restored-row', 5, 4, 'update', 2, 'ck-mc');").unwrap();
            drop(undo);
            set_stage(&f.backup, backup);
            set_stage(&f.undo, kept);
            let (restored, _) = f.finish();
            restored.with_connection(|conn| {
                assert_eq!(conn.query_row("SELECT content FROM memories WHERE global_id = 'restored-row'", [], |r| r.get::<_, String>(0)).unwrap(), "Undelivered own text");
                let expected_legacy = backup == Stage::Legacy && kept == Stage::Legacy;
                assert_eq!(stage(conn).unwrap() == Stage::Legacy, expected_legacy);
                let queued: i64 = conn.query_row("SELECT count(*) FROM replica_outbox WHERE global_id = 'restored-row'", [], |r| r.get(0)).unwrap();
                assert_eq!(queued, i64::from(expected_legacy));
                let waiting: i64 = conn.query_row("SELECT count(*) FROM shared_rows WHERE id = 'restored-row' AND shared_rank IS NOT NULL AND credit_number IS NULL AND credit_file IS NULL", [], |r| r.get(0)).unwrap();
                assert_eq!(waiting, i64::from(!expected_legacy));
            });
        }
    }
}

#[test]
fn a_kept_memory_without_an_identity_settles_as_the_persons_edit() {
    let f = Fixture::new();
    let undo = db(&f.undo);
    memory(
        &undo,
        1,
        ("global", "global"),
        "An unshared personal edit",
        2,
    );
    undo.execute(
        "UPDATE memories SET source_type = 'person' WHERE id = 1",
        [],
    )
    .unwrap();
    assert!(undo
        .query_row("SELECT global_id IS NULL FROM memories", [], |r| r
            .get::<_, bool>(0))
        .unwrap());
    drop(undo);
    set_stage(&f.backup, DONE);

    let (restored, _) = f.finish();
    restored.with_connection(|conn| {
        let (id, actor) = conn.query_row("SELECT m.global_id, n.actor FROM memories m
            LEFT JOIN shared_changes n ON n.global_id = m.global_id WHERE m.content = 'An unshared personal edit'", [],
            |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?))).unwrap();
        assert!(id.is_some(), "a newly kept memory must get an identity");
        assert_eq!(actor.as_deref(), Some("person"));
    });
    let restored = Arc::new(restored);
    mc_db::shared_store::SqliteStore::new(restored.clone())
        .settle_local(200)
        .unwrap();
    let versions = mc_db::shared_changes::test_support::shared_versions(&restored);
    assert_eq!(versions.len(), 1);
    assert_ne!(versions[0].rank().person, Default::default());
}

#[test]
fn a_kept_private_winner_is_projected_without_replacing_the_shared_body() {
    let f = Fixture::new();
    let undo = db(&f.undo);
    memory(&undo, 1, ("project", "p"), "The last shared body", 2);
    undo.execute_batch(
        "UPDATE memories SET global_id = 'kept-private' WHERE id = 1;
        INSERT INTO replica_ids(global_id, kind, local_id, revision, seq)
            VALUES ('kept-private', 'memory', 1, 4, 3);
        DELETE FROM replica_outbox;",
    )
    .unwrap();
    drop(undo);
    set_stage(&f.undo, DONE);
    set_stage(&f.backup, DONE);
    let undo = Arc::new(ContextDb::open(&f.undo.join("mc.db")).unwrap());
    undo.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO context_store_meta(key, value)
        VALUES ('ck_mc_local_project:p', 'unchecked');
        UPDATE memories SET content = 'The private winner', revision = revision + 65536;",
        )
        .unwrap()
    });
    mc_db::shared_store::SqliteStore::new(undo.clone())
        .settle_local(200)
        .unwrap();
    let versions = |conn: &Connection| {
        conn.query_row(
            "SELECT shared_body, private_body, credit_number IS NULL AND credit_file IS NULL
        FROM shared_rows WHERE id = 'kept-private'",
            [],
            |r| {
                Ok((
                    r.get::<_, Option<Vec<u8>>>(0)?,
                    r.get::<_, Option<Vec<u8>>>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            },
        )
        .unwrap()
    };
    let (shared, private, _) = undo.with_connection(|conn| versions(conn));
    assert!(shared.is_some() && private.is_some());
    // Simulate a stale display cache, not another pending edit.
    undo.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO replica_applying VALUES (1);
        UPDATE memories SET content = 'Stale displayed body'; DELETE FROM replica_applying;",
        )
        .unwrap()
    });
    drop(undo);

    let (restored, _) = f.finish();
    restored.with_connection(|conn| {
        let (next_shared, next_private, uncredited) = versions(conn);
        assert!(
            next_private == private,
            "the restored private winner must stay private"
        );
        assert!(
            next_shared == shared,
            "the shared body must not change to the private winner"
        );
        assert!(uncredited);
        assert_eq!(
            conn.query_row(
                "SELECT content FROM memories WHERE global_id = 'kept-private'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "The private winner"
        );
    });
}

#[test]
fn a_real_126_undo_store_keeps_its_unsent_edit_in_a_converted_backup() {
    let f = Fixture::new();
    let undo = db(&f.undo);
    memory(
        &undo,
        1,
        ("global", "global"),
        "Waiting edit from schema 126",
        2,
    );
    undo.execute_batch("UPDATE memories SET global_id = 'legacy-kept' WHERE id = 1;
        INSERT INTO replica_ids(global_id, kind, local_id, revision, seq)
            VALUES ('legacy-kept', 'memory', 1, 4, 3);
        DELETE FROM replica_outbox;
        INSERT INTO replica_outbox(kind, local_id, global_id, revision, base_revision, change, created_at, actor)
            VALUES ('memory', 1, 'legacy-kept', 5, 4, 'update', 2, 'ck-mc');").unwrap();
    drop(undo);
    let old_path = f.undo.join("mc.db");
    mc_db::context_db::rewind_127_for_tests(&old_path);
    assert_eq!(
        mc_db::context_db::live_schema_version(&db(&f.undo)).unwrap(),
        126
    );
    assert!(!mc_db::shared_store::restore::has_versions(&db(&f.undo)).unwrap());
    set_stage(&f.backup, DONE);

    let (restored, _) = f.finish();
    assert_eq!(
        mc_db::context_db::live_schema_version(&db(&f.undo)).unwrap(),
        126
    );
    assert_eq!(
        mc_db::shared_changes::test_support::shared_versions(&restored).len(),
        1
    );
    let assert_kept = |conn: &Connection| {
        let (text, uncredited): (String, bool) = conn.query_row(
            "SELECT content, credit_number IS NULL AND credit_file IS NULL
             FROM memories JOIN shared_rows ON global_id = shared_rows.id WHERE global_id = 'legacy-kept'",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(text, "Waiting edit from schema 126");
        assert!(uncredited);
    };
    restored.with_connection(|conn| {
        assert_kept(conn);

        // Startup upgrades supported older sources on private copies. Also
        // use the original file to exercise the path with no version tables.
        let uri = crate::sqlite_checkpoint::immutable_uri(&old_path).unwrap();
        let original = crate::sqlite_checkpoint::immutable(&old_path).unwrap();
        conn.execute("ATTACH ?1 AS import_source", [uri]).unwrap();
        let tx = conn.transaction().unwrap();
        let local = tx
            .query_row(
                "SELECT id FROM memories WHERE global_id = 'legacy-kept'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        tx.execute("DELETE FROM shared_rows WHERE id = 'legacy-kept'", [])
            .unwrap();
        super::super::sharing::finish_rows(
            &tx,
            Some(&original),
            &crate::context_migrations::replica_schema::MEMORIES,
            std::iter::once(local),
            2,
        )
        .unwrap();
        assert_kept(&tx);
        tx.rollback().unwrap();
        conn.execute("DETACH import_source", []).unwrap();
    });
}

#[test]
fn kept_notes_leave_the_visible_edit_or_delete_in_place_until_settled() {
    use mc_db::shared_changes::test_support::TransitionHub;

    for kept in [Stage::Converting, DONE] {
        for edit in ["person", "agent", "delete"] {
            let f = Fixture::new();
            let undo = db(&f.undo);
            memory(&undo, 1, ("global", "global"), "Original version", 2);
            undo.execute_batch(
                "UPDATE memories SET global_id = 'kept-note' WHERE id = 1;
                INSERT INTO replica_ids(global_id, kind, local_id, revision, seq)
                    VALUES ('kept-note', 'memory', 1, 4, 3);
                DELETE FROM replica_outbox WHERE kind = 'memory' AND local_id = 1;",
            )
            .unwrap();
            drop(undo);
            set_stage(&f.undo, kept);
            let old = ContextDb::open(&f.undo.join("mc.db")).unwrap();
            while !old.with_connection(|conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM shared_rows WHERE id = 'kept-note')",
                    [],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap()
            }) {
                convert_with_policy(&old, 1, Some(&|_, _| Ok(true))).unwrap();
            }
            old.with_connection(|conn| {
                let tx = conn.transaction().unwrap();
                if edit == "delete" {
                    tx.execute("DELETE FROM memories WHERE global_id = 'kept-note'", []).unwrap();
                } else {
                    let named = edit == "agent" && mc_db::shared_changes::name_agent(&tx).unwrap();
                    tx.execute("UPDATE memories SET content = ?1, normalized_hash = ?2, revision = revision + ?3 WHERE global_id = 'kept-note'",
                        params!["Newest unsettled version", crate::memory_writes::normalized_hash("Newest unsettled version"), if named {1} else {65536}]).unwrap();
                    mc_db::shared_changes::commit_agent(tx, named).unwrap();
                    return;
                }
                tx.commit().unwrap();
            });
            drop(old);
            let (restored, _) = f.finish();
            let visible = |conn: &Connection| {
                use rusqlite::OptionalExtension;
                conn.query_row(
                    "SELECT content FROM memories WHERE global_id = 'kept-note'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .unwrap()
            };
            let expected = (edit != "delete").then(|| "Newest unsettled version".to_owned());
            restored.with_connection(|conn| {
                assert_eq!(visible(conn), expected);
                assert_eq!(conn.query_row("SELECT COALESCE(actor, change) FROM shared_changes WHERE global_id = 'kept-note' ORDER BY sequence DESC LIMIT 1", [], |r| r.get::<_, String>(0)).unwrap(), edit);
            });
            let neighbor =
                Arc::new(ContextDb::create_for_tests(&f._dir.path().join("neighbor.db")).unwrap());
            neighbor.with_connection(|conn| {
                memory(conn, 1, ("global", "global"), "Original version", 2);
                conn.execute_batch(
                    "UPDATE memories SET global_id = 'kept-note' WHERE id = 1;
                    INSERT INTO replica_ids(global_id, kind, local_id, revision, seq)
                        VALUES ('kept-note', 'memory', 1, 4, 3);
                    DELETE FROM replica_outbox WHERE kind = 'memory' AND local_id = 1;",
                )
                .unwrap();
            });
            begin(
                &neighbor,
                OldStream {
                    last_seq: 17,
                    gap: true,
                },
            )
            .unwrap();
            while !convert_with_policy(&neighbor, 10, Some(&|_, _| Ok(true)))
                .unwrap()
                .finished
            {}
            assert!(finish(&neighbor).unwrap().is_some());
            if edit == "person" {
                neighbor.with_connection(|conn| {
                    let tx = conn.transaction().unwrap();
                    mc_db::replica_writer::name_writer(&tx, "dreamer", Some(10), &[]).unwrap();
                    let body = "A nightly edit on the other computer";
                    tx.execute("UPDATE memories SET content = ?1, normalized_hash = ?2, revision = revision + 1",
                        params![body, crate::memory_writes::normalized_hash(body)]).unwrap();
                    mc_db::replica_writer::unname_writer(&tx).unwrap();
                    tx.commit().unwrap();
                });
            }
            let mut hub = TransitionHub::new(1);
            hub.join(Arc::new(restored), "a".repeat(32));
            hub.join(neighbor.clone(), "b".repeat(32));
            hub.rest();
            assert_eq!(neighbor.with_connection(|conn| visible(conn)), expected);
        }
    }
}

/// The person changed memory 1 a second time, and that waits to be sent.
const WAITING_EDIT: &str = "UPDATE memories SET global_id = 'waited' WHERE id = 1;
    INSERT INTO replica_ids(global_id, kind, local_id, revision, seq) VALUES ('waited', 'memory', 1, 65539, 3);
    DELETE FROM replica_outbox;
    INSERT INTO replica_outbox(kind, local_id, global_id, revision, base_revision, change, created_at, actor)
    VALUES ('memory', 1, 'waited', 131072, 65539, 'update', 1790000000000, 'ck-mc');";

#[test]
fn a_kept_waiting_edit_takes_a_stamp_only_if_its_store_had_read_the_old_stream() {
    for (undo, stamped) in [(Stage::Legacy, false), (Stage::Converting, true)] {
        let f = Fixture::new();
        let kept = db(&f.undo);
        memory(&kept, 1, ("global", "global"), "A kept edit", 2);
        kept.execute_batch(WAITING_EDIT).unwrap();
        drop(kept);
        set_stage(&f.undo, undo);
        set_stage(&f.backup, DONE);
        let (restored, _) = f.finish();
        let versions = mc_db::shared_changes::test_support::shared_versions(&restored);
        let waited = versions
            .iter()
            .find(|version| version.id() == "waited")
            .unwrap();
        let person = waited.rank().person;
        if stamped {
            assert_eq!(person.millis(), 1_790_000_000_000, "{undo:?}");
        } else {
            assert_eq!(person.packed(), 2, "{undo:?}");
        }
    }
}

#[test]
fn an_edit_that_waited_in_an_older_backup_takes_no_stamp_in_the_restore() {
    for backup in [Stage::Legacy, Stage::Converting] {
        let f = Fixture::new();
        let placed = db(&f.backup);
        memory(
            &placed,
            1,
            ("global", "global"),
            "An edit from the backup",
            2,
        );
        placed.execute_batch(WAITING_EDIT).unwrap();
        drop(placed);
        set_stage(&f.backup, backup);
        set_stage(&f.undo, DONE);
        let (restored, _) = f.finish();
        let versions = mc_db::shared_changes::test_support::shared_versions(&restored);
        let waited = versions
            .iter()
            .find(|version| version.id() == "waited")
            .unwrap();
        // The person's second change: a count, as for settled edits.
        assert_eq!(waited.rank().person.packed(), 2, "{backup:?}");
        assert_eq!(waited.rank().agent.packed(), 0, "{backup:?}");
    }
}

#[test]
fn restore_resumes_after_each_backup_conversion_commit() {
    use std::cell::Cell;

    for stop_at in 1..50 {
        let f = Fixture::new();
        memory(
            &db(&f.undo),
            1,
            ("global", "global"),
            "Kept across the stop",
            2,
        );
        memory(
            &db(&f.backup),
            1,
            ("global", "global"),
            "Already in the backup",
            2,
        );
        set_stage(&f.undo, DONE);
        let commits = Cell::new(0);
        let placed = ContextDb::open(&f.backup.join("mc.db")).unwrap();
        let undo = db(&f.undo);
        let stopped = super::super::sharing::prepare_backup(
            &placed,
            Some(&undo),
            &|| {
                if commits.get() >= stop_at {
                    Err(crate::restore::startup::Stopped)
                } else {
                    Ok(())
                }
            },
            &|boundary| {
                assert_eq!(boundary, Kept::Sharing);
                commits.set(commits.get() + 1);
            },
        );
        drop(undo);
        drop(placed);
        let (restored, _) = match stopped {
            Ok(()) => {
                assert!(commits.get() > 2);
                assert!(
                    commits.get() < stop_at,
                    "a requested stop must not finish the conversion"
                );
                return;
            }
            Err(error) => {
                assert!(error.is::<crate::restore::startup::Stopped>(), "{error}");
                assert_eq!(
                    commits.get(),
                    stop_at,
                    "no conversion page may commit after the stop"
                );
                assert!(f.backup.join("format-floor.json").is_file());
                let placed = db(&f.backup);
                let count: i64 = placed
                    .query_row(
                        "SELECT count(*) FROM memories WHERE content = 'Kept across the stop'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 0);
                drop(placed);
                f.finish()
            }
        };
        restored.with_connection(|conn| {
            assert_eq!(
                stage(conn).unwrap(),
                Stage::Done(OldStream {
                    last_seq: 0,
                    gap: true
                })
            );
            let count: i64 = conn
                .query_row("SELECT count(*) FROM memories", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 2);
        });
    }
    panic!("the conversion never completed without a stop");
}

#[test]
fn the_legacy_reread_evidence_controls_the_rank_of_a_kept_body() {
    use mc_db::shared_changes::test_support::TransitionHub;

    let text = |store: &ContextDb| {
        store.with_connection(|conn| {
            conn.query_row(
                "SELECT content FROM memories WHERE global_id = 'old-reread'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        })
    };
    for resolved in [false, true] {
        let f = Fixture::new();
        let undo = db(&f.undo);
        memory(
            &undo,
            1,
            ("global", "global"),
            if resolved {
                "The deciding remote body"
            } else {
                "Body overwritten by the losing send"
            },
            2,
        );
        let evidence = "UPDATE memories SET global_id = 'old-reread' WHERE id = 1;
          INSERT INTO replica_ids(global_id, kind, local_id, revision, seq)
              VALUES ('old-reread', 'memory', 1, 5, 3);
          DELETE FROM replica_outbox WHERE kind = 'memory' AND local_id = 1;";
        undo.execute_batch(evidence).unwrap();
        if !resolved {
            undo.execute_batch("INSERT INTO replica_restore(global_id, seq) VALUES ('old-reread', 3);
              INSERT INTO replica_outbox(kind, local_id, global_id, revision, base_revision, change, created_at, actor, state)
                 VALUES ('memory', 1, 'old-reread', 4, 3, 'update', 2, 'dreamer', 'published');").unwrap();
        }
        drop(undo);
        set_stage(&f.backup, DONE);

        let neighbor_dir = f._dir.path().join("neighbor");
        std::fs::create_dir(&neighbor_dir).unwrap();
        let other = ContextDb::create_for_tests(&neighbor_dir.join("mc.db")).unwrap();
        other.with_connection(|conn| {
            memory(conn, 1, ("global", "global"), "The deciding remote body", 2);
            conn.execute_batch(evidence).unwrap();
        });
        drop(other);
        set_stage(&neighbor_dir, DONE);
        let peer = Arc::new(ContextDb::open(&neighbor_dir.join("mc.db")).unwrap());
        let (restored, _) = f.finish();
        let rank = |store: &ContextDb| {
            store.with_connection(|conn| {
                conn.query_row(
                    "SELECT shared_rank FROM shared_rows WHERE id='old-reread'",
                    [],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .unwrap()
            })
        };
        if resolved {
            assert_eq!(rank(&restored), rank(&peer));
        } else {
            assert_eq!(text(&restored), "Body overwritten by the losing send");
            assert!(rank(&restored) < rank(&peer));
        }
        let restored = Arc::new(restored);
        let mut hub = TransitionHub::new(1);
        hub.join(restored.clone(), "a".repeat(32));
        hub.join(peer.clone(), "b".repeat(32));
        hub.rest();
        assert_eq!(text(&restored), "The deciding remote body");
        assert_eq!(text(&peer), "The deciding remote body");
    }
}
