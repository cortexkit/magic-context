use mc_share::{
    store::Credit,
    test_support::{FakeHub, Keys, SimTime},
    Activity, Engine,
};
use rusqlite::Transaction;

use crate::shared_store::{may_relay, WinnerHook};

use super::{chunks::mail, *};

const NEW_LEVEL: &str = "future-level";

struct NewProjection(TableProjection);

fn adapt_level(version: &Version) -> Version {
    let Content::Body { fields } = version.content() else {
        return version.clone();
    };
    if fields.get("level").and_then(Value::as_str) != Some(NEW_LEVEL) {
        return version.clone();
    }
    let mut fields = fields.clone();
    fields.insert("level".into(), json!("workspace"));
    Version::new(
        version.id().to_owned(),
        version.rank(),
        Content::Body { fields },
    )
    .unwrap()
}

impl WinnerHook for NewProjection {
    fn undisplayable_reason(&self, version: &Version) -> Option<&'static str> {
        self.0.undisplayable_reason(&adapt_level(version))
    }

    fn begin(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        self.0.begin(tx)
    }

    fn changed(
        &self,
        tx: &Transaction<'_>,
        old: Option<&Version>,
        new: Option<&Version>,
    ) -> rusqlite::Result<()> {
        self.0.changed(
            tx,
            old.map(adapt_level).as_ref(),
            new.map(adapt_level).as_ref(),
        )
    }

    fn finish(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        self.0.finish(tx)
    }
}

fn contains(snapshot: &mut impl SnapshotReader, expected: &Version) -> bool {
    while let Some(part) = snapshot.next_part().unwrap() {
        if part.versions.contains(expected) {
            return true;
        }
    }
    false
}

#[test]
fn the_exact_received_rank_relays_through_the_hub_and_an_update_retries_it_once() {
    let author = Computer::new("author");
    author.memory("target", "a future memory");
    author.memory("source", "points to the future memory");
    let future = edited(&author.winner("target"), |f| {
        f.insert("level".into(), json!(NEW_LEVEL));
    });
    let source = edited(&author.winner("source"), |f| {
        f.insert("overrides_memory_id".into(), json!("target"));
    });
    let mut old = Computer::new("old");
    old.store = store(old.db.clone(), "old").with_display_build("v1");
    // A copy without a usable hub credit needs publishing again.
    old.merge([source, future.clone()]);
    assert_eq!(old.value::<i64>("SELECT count(*) FROM memories"), 1);
    assert_eq!(
        old.value::<i64>("SELECT count(*) FROM replica_pending_links"),
        1
    );
    assert!(old.store.pending(10).unwrap().contains(&future));
    assert!(contains(&mut old.store.snapshot().unwrap(), &future));
    assert!(old
        .db
        .with_connection(|conn| may_relay(conn, &future, None)));
    let changed = edited(&future, |_| {});
    assert!(!old
        .db
        .with_connection(|conn| may_relay(conn, &changed, None)));

    let mut new = Computer::new("new");
    new.store = SqliteStore::new(new.db.clone())
        .with_winner_hook(NewProjection(TableProjection::new("new".into())))
        .with_project_eligibility(|_, _| Ok(true))
        .with_display_build("v2");
    let mut hub = FakeHub::new(1, 8 << 20, 128 << 20);
    let keys = Keys::new([1]);
    let mut clock = SimTime::seed(4);
    let mut sender = Engine::new("old".into());
    let mut receiver = Engine::new("new".into());
    for _ in 0..50 {
        for (engine, store) in [
            (&mut sender, &mut old.store),
            (&mut receiver, &mut new.store),
        ] {
            let mut step = std::pin::pin!(engine.step(&mut hub, store, &keys, &mut clock));
            let std::task::Poll::Ready(result) = std::future::Future::poll(
                step.as_mut(),
                &mut std::task::Context::from_waker(std::task::Waker::noop()),
            ) else {
                panic!("the in-memory hub yielded")
            };
            assert_ne!(result, Activity::Retry);
        }
        if new.value::<i64>("SELECT count(*) FROM memories") == 2 {
            break;
        }
    }
    let link = "SELECT target.global_id FROM memories source JOIN memories target ON source.overrides_memory_id = target.id WHERE source.global_id = 'source'";
    assert_eq!(new.winner("target"), future);
    assert_eq!(new.value::<String>(link), "target");

    assert_eq!(old.store.retry_undisplayed(200).unwrap(), 0);
    let still_old = store(old.db.clone(), "old").with_display_build("v1.1");
    assert_eq!(still_old.retry_undisplayed(200).unwrap(), 1);
    assert_eq!(
        old.value::<String>("SELECT undisplayed_build FROM shared_rows WHERE id = 'target'"),
        "v1.1"
    );
    assert_eq!(still_old.retry_undisplayed(200).unwrap(), 0);
    let without_version = SqliteStore::new(old.db.clone())
        .with_winner_hook(NewProjection(TableProjection::new("old".into())));
    assert_eq!(without_version.retry_undisplayed(200).unwrap(), 0);
    assert_eq!(
        old.value::<i64>("SELECT count(*) FROM replica_pending_links"),
        1
    );
    old.store = without_version.with_display_build("v2");
    assert_eq!(old.store.retry_undisplayed(1).unwrap(), 1);
    assert_eq!(old.store.retry_undisplayed(1).unwrap(), 0);
    assert_eq!(old.value::<String>(link), "target");
    assert_eq!(
        old.value::<i64>("SELECT count(*) FROM replica_pending_links"),
        0
    );
    assert_eq!(old.winner("target"), future);
}

#[test]
fn a_known_ineligible_project_or_primer_never_gets_the_received_rank_exception() {
    let author = Computer::new("author");
    author.memory("memory", "project fact");
    let memory = edited(&author.winner("memory"), |f| {
        f.insert("authority".into(), json!("future"));
    });
    let primer = Version::new(
        "primer".into(),
        memory.rank(),
        Content::Body {
            fields: [
                ("row_kind".into(), json!("primer")),
                ("project_path".into(), json!("p")),
                ("answer".into(), json!(7)),
            ]
            .into_iter()
            .collect(),
        },
    )
    .unwrap();
    let mut old = Computer::new("old");
    old.store = SqliteStore::new(old.db.clone())
        .with_winner_hook(TableProjection::new("old".into()))
        .with_project_eligibility(|_, project| {
            assert_eq!(project, "p");
            Ok(false)
        });
    old.merge([memory.clone(), primer.clone()]);
    assert!(!old.store.has_pending().unwrap());
    assert!(old.store.snapshot().unwrap().next_part().unwrap().is_none());
    old.db.with_connection(|conn| {
        for version in [memory, primer] {
            assert!(!may_relay(conn, &version, None));
            assert!(may_relay(conn, &version, Some(&|_, _| Ok(true))));
        }
    });
}

#[test]
fn a_version_built_here_does_not_acquire_relay_permission_from_its_echo() {
    let author = Computer::new("author");
    author.memory("m", "fact");
    let future = edited(&author.winner("m"), |f| {
        f.insert("level".into(), json!(NEW_LEVEL));
    });
    let mut local = Computer::new("local");
    assert!(local
        .store
        .commit_local(None, future.clone(), true)
        .unwrap());
    assert!(!local.store.has_pending().unwrap());
    local.store.apply(mail(vec![future.clone()])).unwrap();
    assert!(!local
        .db
        .with_connection(|conn| may_relay(conn, &future, None)));
    assert!(local
        .store
        .snapshot()
        .unwrap()
        .next_part()
        .unwrap()
        .is_none());
}

#[test]
fn an_echo_cannot_grant_relay_permission_to_a_rank_that_was_private_here() {
    let author = Computer::new("author");
    author.memory("m", "fact");
    let future = edited(&author.winner("m"), |f| {
        f.insert("level".into(), json!(NEW_LEVEL));
    });
    let mut local = Computer::new("local");
    assert!(local
        .store
        .commit_local(None, future.clone(), false)
        .unwrap());
    assert_eq!(local.store.private_count().unwrap(), 1);
    local.store.apply(mail(vec![future.clone()])).unwrap();
    assert_eq!(local.store.private_count().unwrap(), 0);
    assert!(!local
        .db
        .with_connection(|conn| may_relay(conn, &future, None)));
    assert!(local
        .store
        .snapshot()
        .unwrap()
        .next_part()
        .unwrap()
        .is_none());
}

#[test]
fn unknown_kinds_relay_only_when_their_recognizable_project_is_eligible() {
    let author = Computer::new("author");
    author.memory("base", "the fact");
    let mut local = Computer::new("local");
    local.store = local.project_store()("local")
        .with_project_eligibility(|_, project| Ok(project == "allowed"));
    let version = |id: &str, level: &str, owner: &str| {
        let fields = [
            ("row_kind".into(), json!("future-memory")),
            ("level".into(), json!(level)),
            ("owner_id".into(), json!(owner)),
        ]
        .into_iter()
        .collect();
        Version::new(
            id.into(),
            author.winner("base").rank(),
            Content::Body { fields },
        )
        .unwrap()
    };
    let denied = version("denied", "project", "private");
    let allowed = version("allowed", "project", "allowed");
    let without_project = version("without-project", "future-level", "");
    local.merge([denied, allowed.clone(), without_project.clone()]);
    assert_eq!(
        local.store.pending(10).unwrap(),
        [allowed.clone(), without_project.clone()]
    );
    let mut snapshot = local.store.snapshot().unwrap();
    let mut copied = Vec::new();
    while let Some(part) = snapshot.next_part().unwrap() {
        copied.extend(part.versions);
    }
    assert_eq!(copied, [allowed, without_project]);
}

#[test]
fn an_undisplayable_body_does_not_stop_a_message_or_a_part_in_any_position() {
    let author = Computer::new("author");
    let baseline: Vec<_> = ["a", "b", "c"]
        .into_iter()
        .map(|id| {
            author.memory(id, id);
            author.winner(id)
        })
        .collect();
    for (part, position) in [false, true]
        .into_iter()
        .flat_map(|part| (0..3).map(move |pos| (part, pos)))
    {
        let mut rows = baseline.clone();
        let bad = edited(&rows[position], |fields| match position {
            0 => {
                fields.insert("row_kind".into(), json!("future-memory"));
            }
            1 => {
                fields.remove("content");
            }
            _ => {
                fields.insert("level".into(), json!("future-level"));
            }
        });
        rows[position] = bad.clone();
        let id = bad.id();
        let mut peer = Computer::new("peer");
        peer.store = store(peer.db.clone(), "peer").with_display_build("v1");
        peer.store.set_batch_rows(2);
        peer.store
            .apply(if part {
                Update::Merge {
                    source: Some(Credit::File("file".into())),
                    versions: rows,
                    carried: vec![],
                }
            } else {
                mail(rows)
            })
            .unwrap();
        assert_eq!(peer.value::<i64>("SELECT count(*) FROM memories"), 2);
        assert_eq!(peer.store.row_ids(None, 10).unwrap(), ["a", "b", "c"]);
        if !part {
            assert_eq!(peer.store.state().unwrap().position.number, 1);
            assert!(peer.store.opened("receipt").unwrap());
        }
        peer.db.with_connection(|conn| {
            assert_eq!(
                records::get_row(conn, id).unwrap().credit,
                Some(if part {
                    Credit::File("file".into())
                } else {
                    Credit::Message(1)
                })
            );
            assert!(crate::shared_store::is_undisplayed(conn, &bad).unwrap());
        });
        assert_eq!(peer.winner(id), bad);

        let good = bad
            .edit_body(
                edited(&bad, |_| {}).rank(),
                fields(&baseline[position]).clone(),
            )
            .unwrap();
        peer.merge([good.clone()]);
        assert_eq!(peer.value::<i64>("SELECT count(*) FROM memories"), 3);
        assert_eq!(peer.rebuild(&good), *fields(&good));
        assert_eq!(
            peer.value::<i64>(
                "SELECT count(*) FROM shared_rows WHERE undisplayed_rank IS NOT NULL"
            ),
            0
        );
    }
}

#[test]
fn a_constraint_rolls_back_only_that_projection_then_the_next_winner_writes_in_full() {
    let author = Computer::new("author");
    author.memory("bad", "visible before failure");
    author.memory("good", "other row");
    let old = author.winner("bad");
    let mut peer = Computer::new("peer");
    peer.merge([old.clone()]);
    peer.sql(
        "CREATE TRIGGER reject_mapping BEFORE INSERT ON memory_verifications
        WHEN NEW.file_path = 'blocked' BEGIN SELECT RAISE(ABORT, 'fixture constraint'); END",
    );
    let bad = edited(&old, |fields| {
        fields.insert("importance".into(), json!(99));
        fields.insert("files".into(), json!([{"file_path": "blocked", "verified_at": 0, "mapped_at": 1, "mapping_origin": "mapper"}]));
    });
    let revision = peer.value::<i64>("SELECT revision FROM memories WHERE global_id = 'bad'");
    peer.store
        .apply(mail(vec![bad.clone(), author.winner("good")]))
        .unwrap();
    assert_eq!(peer.store.state().unwrap().position.number, 1);
    assert_eq!(peer.winner("bad"), bad);
    assert_eq!(peer.value::<i64>("SELECT count(*) FROM memories"), 2);
    assert_eq!(
        peer.value::<i64>("SELECT importance FROM memories WHERE global_id = 'bad'"),
        10
    );
    assert_eq!(
        peer.value::<i64>("SELECT revision FROM memories WHERE global_id = 'bad'"),
        revision
    );
    assert_eq!(peer.value::<i64>("SELECT count(*) FROM memory_history"), 0);
    assert_eq!(
        peer.value::<i64>("SELECT count(*) FROM memory_verifications"),
        0
    );

    let good = edited(&bad, |fields| {
        fields.insert("files".into(), json!([]));
    });
    peer.merge([good.clone()]);
    assert_eq!(
        peer.value::<i64>("SELECT importance FROM memories WHERE global_id = 'bad'"),
        99
    );
    assert_eq!(
        peer.value::<i64>("SELECT revision FROM memories WHERE global_id = 'bad'"),
        revision + 1
    );
    assert_eq!(peer.value::<i64>("SELECT count(*) FROM memory_history"), 1);
    assert_eq!(peer.rebuild(&good), *fields(&good));
}

#[test]
fn the_person_editing_the_row_builds_from_what_is_displayed_not_the_held_body() {
    let author = Computer::new("author");
    author.memory("m", "visible fact");
    let old = author.winner("m");
    let held = edited(&old, |fields| {
        fields.insert("level".into(), json!("future"));
        fields.insert("future_member".into(), json!("cannot display"));
        fields.insert("content".into(), json!("hidden fact"));
    });
    let mut peer = Computer::new("peer");
    peer.merge([old]);
    peer.merge([held.clone()]);
    person_importance(&peer, 57);
    let own = peer.winner("m");
    assert!(own.rank().person > held.rank().person);
    assert_eq!(fields(&own)["content"], "visible fact");
    assert_eq!(fields(&own)["importance"], 57);
    assert_eq!(fields(&own)["level"], "project");
    assert!(!fields(&own).contains_key("future_member"));
    assert_eq!(peer.value::<i64>("SELECT count(*) FROM shared_rows WHERE undisplayed_rank IS NOT NULL OR received_rank IS NOT NULL"), 0);
}

#[test]
fn only_the_person_replaces_a_version_this_release_cannot_show() {
    let author = Computer::new("author");
    author.memory("m", "The old rule.");
    let old = author.winner("m");
    let held = edited(&old, |fields| {
        fields.insert("status".into(), json!("a later state"));
        fields.insert("content".into(), json!("The newer rule."));
    });
    let mut peer = Computer::new("peer");
    peer.merge([old]);
    peer.merge([held.clone()]);
    let named = |actor: &str| {
        peer.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            replica_writer::name_writer(&tx, actor, None, &[]).unwrap();
            tx.execute("UPDATE memories SET importance = importance + 1", [])
                .unwrap();
            replica_writer::unname_writer(&tx).unwrap();
            tx.commit().unwrap();
        });
    };
    type Work<'a> = (&'a str, &'a dyn Fn());
    let works: [Work<'_>; 5] = [
        ("nightly", &|| {
            peer.night("UPDATE memories SET importance = 70", 7)
        }),
        ("nightly without a lease", &|| named("dreamer")),
        ("agent", &|| named("agent")),
        ("automatic", &|| {
            peer.sql("UPDATE memories SET verified_at = 5")
        }),
        ("automatic delete", &|| peer.sql("DELETE FROM memories")),
    ];
    for (who, work) in works {
        work();
        assert_eq!(peer.winner("m"), held, "{who}");
        assert_eq!(
            peer.value::<i64>("SELECT count(*) FROM shared_changes"),
            0,
            "{who}"
        );
    }
    // The version is still held, so a release that can display its state will.
    assert_eq!(
        peer.value::<i64>("SELECT count(*) FROM shared_rows WHERE undisplayed_rank IS NOT NULL"),
        1
    );
}

#[test]
fn a_real_database_error_retries_the_chunk_without_marking_any_row_undisplayable() {
    struct RejectAfterWrite {
        projection: TableProjection,
        sqlite_code: i32,
    }
    impl WinnerHook for RejectAfterWrite {
        fn begin(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
            self.projection.begin(tx)
        }

        fn changed(
            &self,
            tx: &Transaction<'_>,
            old: Option<&Version>,
            new: Option<&Version>,
        ) -> rusqlite::Result<()> {
            self.projection.changed(tx, old, new)?;
            if new.is_some_and(|version| version.id() == "z") {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(self.sqlite_code),
                    None,
                ));
            }
            Ok(())
        }

        fn row_constraint(&self, error: &rusqlite::Error) -> Option<&'static str> {
            self.projection.row_constraint(error)
        }

        fn finish(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
            self.projection.finish(tx)
        }
    }

    let author = Computer::new("author");
    author.memory("a", "First fact.");
    author.memory("z", "Last fact.");
    let message = mail(vec![author.winner("a"), author.winner("z")]);
    for sqlite_code in [rusqlite::ffi::SQLITE_BUSY, rusqlite::ffi::SQLITE_FULL] {
        let mut peer = Computer::new("peer");
        peer.store = SqliteStore::new(peer.db.clone()).with_winner_hook(RejectAfterWrite {
            projection: TableProjection::new("peer".into()),
            sqlite_code,
        });
        peer.store.set_batch_rows(200);
        assert_eq!(peer.store.apply(message.clone()), Err(Unavailable));
        assert_eq!(peer.store.state().unwrap().position.number, 0);
        assert!(!peer.store.opened("receipt").unwrap());
        assert!(peer.store.row_ids(None, 10).unwrap().is_empty());
        assert_eq!(peer.value::<i64>("SELECT count(*) FROM memories"), 0);

        peer.store = peer.project_store()("peer");
        peer.store.apply(message.clone()).unwrap();
        assert_eq!(peer.store.state().unwrap().position.number, 1);
        assert!(peer.store.opened("receipt").unwrap());
        assert_eq!(peer.value::<i64>("SELECT count(*) FROM memories"), 2);
        assert_eq!(
            peer.value::<i64>(
                "SELECT count(*) FROM shared_rows WHERE undisplayed_rank IS NOT NULL"
            ),
            0
        );
    }
}
