use super::*;

use crate::agent_data::journal::{self, Cut, Moving, MovingState, Prepared};
use crate::agent_data::{source, Journal};
use crate::app_read::project_removal::{self, receipt, Scope};
use crate::context_db::damaged_summaries::tests::copy_of;
use crate::replica::sharing::State;
use cortexkit_role_agent_data::step::Step;

#[tokio::test]
async fn project_removal_resumes_started_chat_and_keeps_a_chat_with_new_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let write = |sql: &str| db.with_connection(|conn| conn.execute_batch(sql)).unwrap();
    write("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES
        ('resume', 'opencode', 'pj-remove', 1), ('keep', 'opencode', 'pj-remove', 1);
        INSERT INTO notes(type,status,content,harness,session_id,project_path,created_at,updated_at) VALUES
        ('session','active','covered','opencode','resume','pj-remove',1,1);");
    let box_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let kept =
        project_removal::review(&db, None, "pj-remove", box_id, State::Disabled, 100).unwrap();
    let removal = receipt::Receipt {
        removal_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        project_id: "pj-remove".into(),
        removed_at_ms: 101,
        owners: vec![receipt::Owner {
            computer: box_id.into(),
            module: crate::MODULE_ID.into(),
            scope: Scope::ThisComputer,
            review_digest: kept["review_digest"].as_str().unwrap().into(),
            selected: vec!["chats".into()],
            shared_with: None,
        }],
    };
    project_removal::local::apply_with_sharing(&db, &removal, box_id, 101, || false).unwrap();
    // A prior erase committed one batch before the process stopped.
    write("INSERT INTO project_removal_chats VALUES ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'resume', 'started');
        DELETE FROM notes WHERE session_id = 'resume';
        INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES
        ('new-chat', 'opencode', 'pj-remove', 2);
        INSERT INTO notes(type,status,content,harness,session_id,project_path,created_at,updated_at) VALUES
        ('session','active','new','opencode','keep','pj-remove',2,2);");
    assert!(crate::agent_data::refuse_offline(&path, [("opencode", "resume")]).is_err());
    let mut mover = rusqlite::Connection::open(&path).unwrap();
    let fence = mover
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    assert!(crate::move_batches::check_retire_closed(&fence, "resume").is_err());
    drop(fence);

    let module = Module::new(
        crate::transport::SubcRunnerClient::new(
            dir.path().join("unused.sock"),
            Arc::new(crate::child_scopes::ChildScopes::new("test")),
        ),
        Settings::default(),
        Some(ContextDb::open(&path).unwrap()),
        None,
    );
    assert_eq!(module.hold_closed_chats().unwrap(), 1);
    assert_eq!(
        module.journal().gate().retired("resume"),
        Some(Retired::Erasing)
    );
    module
        .erase_reviewed_project_chats(&db, &removal, box_id)
        .await
        .unwrap();
    assert_eq!(module.journal().gate().retired("resume"), None);
    db.with_connection(|conn| {
        let kept: Vec<String> = conn
            .prepare("SELECT session_id FROM session_projects ORDER BY session_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(kept, ["keep", "new-chat"]);
        let outcome: (i64, i64) = conn
            .query_row(
                "SELECT deleted, kept_changed FROM project_removal_groups WHERE group_id = 'chats'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(outcome, (1, 2));
    });
}

#[tokio::test(start_paused = true)]
async fn chat_erase_times_out_without_deleting_under_a_running_worker() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let key = SessionRef::new("broca", "broca", "running-quick-chat");
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO session_meta(harness,session_id,is_subagent) VALUES (?1,?2,?3)",
            rusqlite::params![
                key.harness,
                key.session,
                HistorySource::CleanSlate.column_value()
            ],
        )
        .unwrap()
    });
    let module = Module::new(
        crate::transport::SubcRunnerClient::new(
            dir.path().join("unused.sock"),
            Arc::new(crate::child_scopes::ChildScopes::new("test")),
        ),
        Settings::default(),
        Some(db),
        None,
    );
    let (send, mut worker) = mpsc::unbounded_channel();
    module
        .inner
        .workers
        .lock()
        .unwrap()
        .insert(key.clone(), Slot::Running(send.into()));
    let request = Request {
        harness: key.harness.clone(),
        session: key.session.clone(),
    };
    let gate = module.journal().gate();
    let has_marker = || {
        module.inner.db.as_ref().unwrap().with_connection(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM session_meta WHERE harness=?1 AND session_id=?2)",
                rusqlite::params![key.harness, key.session],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        })
    };

    // The SQLite writer runs outside Tokio. Only spend the erase deadline
    // after the fake worker receives Discard, not while waiting for disk I/O.
    crate::embedding::circuit_tests::without_auto_advance("chat erase", async {
        let (answer, ()) = tokio::join!(module.erase_chat(request.clone()), async {
            assert!(matches!(worker.recv().await, Some(Job::Discard { .. })));
            tokio::time::advance(WAIT + Duration::from_millis(1)).await;
        });
        assert_eq!(answer.unwrap_err().code, "chat_live");
        assert_eq!(gate.retired(&key.session), Some(Retired::Erasing));
        assert_eq!(
            module.erase_chat(request.clone()).await.unwrap_err().code,
            "chat_live"
        );

        let mut changes = gate.subscribe_changes();
        drop(worker);
        while gate.retired(&key.session).is_some() {
            changes.recv().await.unwrap();
        }
        assert!(!module.inner.workers.lock().unwrap().contains_key(&key));
        assert!(
            has_marker(),
            "the timed-out erase must leave the chat stored"
        );

        assert_eq!(
            module.erase_chat(request).await.unwrap(),
            json!({"erased": true})
        );
        assert!(!has_marker(), "the retry must delete the stored chat");
    })
    .await;
}

pub(super) const BOX_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn reviewed_chats(db: &ContextDb) -> receipt::Receipt {
    reviewed_chats_in(db, None)
}

pub(super) fn reviewed_chats_in(
    db: &ContextDb,
    sessions: Option<&std::path::Path>,
) -> receipt::Receipt {
    db.with_connection(|conn| conn.execute_batch(
        "INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES
            ('a-first', 'opencode', 'pj-remove', 1), ('b-other', 'opencode', 'pj-remove', 1);
         INSERT INTO notes(type,status,content,harness,session_id,project_path,created_at,updated_at) VALUES
            ('session','active','first','opencode','a-first','pj-remove',1,1),
            ('session','active','other','opencode','b-other','pj-remove',1,1);",
    )).unwrap();
    let kept =
        project_removal::review(db, sessions, "pj-remove", BOX_ID, State::Disabled, 100).unwrap();
    let removal = receipt::Receipt {
        removal_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        project_id: "pj-remove".into(),
        removed_at_ms: 101,
        owners: vec![receipt::Owner {
            computer: BOX_ID.into(),
            module: crate::MODULE_ID.into(),
            scope: Scope::ThisComputer,
            review_digest: kept["review_digest"].as_str().unwrap().into(),
            selected: vec!["chats".into()],
            shared_with: None,
        }],
    };
    project_removal::local::apply_with_sharing(db, &removal, BOX_ID, 101, || false).unwrap();
    removal
}

/// Save what the chat's Setup leaves in `sessions.db`, with or without a project.
fn set_up_in(
    module: &Module<crate::transport::SubcRunnerClient>,
    session: &str,
    project: Option<&str>,
) {
    let state = crate::store::Durable {
        preset: Some(Preset::Head.as_str().into()),
        setup_scope: Some(crate::store::SetupScope {
            project: project.map(|project| crate::route::Project {
                id: project.into(),
                root: "/work".into(),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let key = SessionRef::new("thalamus-harness", "opencode", session);
    module.serving_store().unwrap().save(&key, &state).unwrap();
}

/// `session_projects` names the project of a chat's newest summary. A chat
/// that went on in another project since is no part of the removal, and one
/// that has no summary yet is. The answer is the same just before deleting.
#[tokio::test]
async fn project_removal_goes_by_the_project_a_chat_is_set_up_in_now() {
    let dir = tempfile::tempdir().unwrap();
    let module = module_in(dir.path());
    let db = module.inner.db.clone().unwrap();
    db.with_connection(|conn| {
        for session in ["went-on", "reopened", "no-state", "moves-on"] {
            conn.execute(
                "INSERT INTO session_projects(session_id,harness,project_path,updated_at)
                 VALUES (?1,'opencode','pj-remove',1)",
                [session],
            )
            .unwrap();
        }
        for session in ["went-on", "reopened", "no-state", "moves-on", "no-summary"] {
            conn.execute(
                "INSERT INTO notes(type,status,content,harness,session_id,project_path,created_at,updated_at)
                 VALUES ('session','active','A note.','opencode',?1,'pj-remove',1,1)",
                [session],
            )
            .unwrap();
        }
        crate::search::messages::index(
            conn,
            "opencode",
            "no-summary",
            &crate::base_joined_tests::storage_name_chat_tests::entries(1..=3),
        )
        .unwrap();
    });
    set_up_in(&module, "went-on", Some("pj-other"));
    set_up_in(&module, "reopened", None);
    set_up_in(&module, "moves-on", Some("pj-remove"));
    set_up_in(&module, "no-summary", Some("pj-remove"));

    let sessions = dir.path().join("sessions.db");
    let review = project_removal::review(
        &db,
        Some(&sessions),
        "pj-remove",
        BOX_ID,
        State::Disabled,
        100,
    )
    .unwrap();
    let group = review["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["group"] == "chats")
        .unwrap();
    let listed: Vec<_> = group["chats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|chat| chat["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["moves-on", "no-state", "no-summary"]);
    assert_eq!(group["counts"]["chats"], 3);
    assert_eq!(group["counts"]["notes_in_chats"], 3);

    let removal = receipt::Receipt {
        removal_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        project_id: "pj-remove".into(),
        removed_at_ms: 101,
        owners: vec![receipt::Owner {
            computer: BOX_ID.into(),
            module: crate::MODULE_ID.into(),
            scope: Scope::ThisComputer,
            review_digest: review["review_digest"].as_str().unwrap().into(),
            selected: vec!["chats".into()],
            shared_with: None,
        }],
    };
    project_removal::local::apply_with_sharing(&db, &removal, BOX_ID, 101, || false).unwrap();
    set_up_in(&module, "moves-on", None);
    module
        .erase_reviewed_project_chats(&db, &removal, BOX_ID)
        .await
        .unwrap();
    assert_eq!(chat_progress(&db), ("done".into(), 2, 1));
    db.with_connection(|conn| {
        let kept: Vec<String> = conn
            .prepare("SELECT session_id FROM notes ORDER BY session_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(kept, ["moves-on", "reopened", "went-on"]);
        assert_eq!(
            crate::base_joined_tests::storage_name_chat_tests::rows_of(conn, "no-summary"),
            0
        );
    });
    let store = module.serving_store().unwrap();
    let saved = |session: &str| {
        store
            .has_rows(&SessionRef::new("thalamus-harness", "opencode", session))
            .unwrap()
    };
    assert!(saved("went-on") && saved("reopened") && saved("moves-on") && !saved("no-summary"));
}

fn chat_fixture() -> (
    tempfile::TempDir,
    ContextDb,
    Module<crate::transport::SubcRunnerClient>,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let module = Module::new(
        crate::transport::SubcRunnerClient::new(
            dir.path().join("unused.sock"),
            Arc::new(crate::child_scopes::ChildScopes::new("test")),
        ),
        Settings::default(),
        Some(ContextDb::open(&path).unwrap()),
        None,
    );
    (dir, db, module)
}

fn chat_progress(db: &ContextDb) -> (String, i64, i64) {
    db.with_connection(|conn| {
        conn.query_row(
        "SELECT state, deleted, kept_changed FROM project_removal_groups WHERE group_id = 'chats'",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    })
    .unwrap()
}

#[tokio::test]
async fn project_removal_finishes_when_a_reviewed_chat_was_retired_or_is_absent() {
    for retired in [true, false] {
        let (_dir, db, module) = chat_fixture();
        let removal = reviewed_chats(&db);
        db.with_connection(|conn| {
            conn.execute_batch(
                "DELETE FROM notes WHERE session_id = 'a-first';
             DELETE FROM session_projects WHERE session_id = 'a-first';",
            )
        })
        .unwrap();
        if retired {
            module
                .journal()
                .gate()
                .hold_retired("a-first", Retired::Deleted);
        }
        for round in 0..2 {
            let result = module
                .erase_reviewed_project_chats(&db, &removal, BOX_ID)
                .await;
            assert!(result.is_ok(), "round {round}: {result:?}");
        }
        assert_eq!(chat_progress(&db), ("done".into(), 2, 0));
    }
}

/// A finished retire keeps the chat's agent stamp and its import record's
/// tombstone on purpose. Those rows alone must not keep the removal waiting
/// (which would also block rolling the store back), while a parked retire
/// that still holds real chat rows must.
#[tokio::test]
async fn project_removal_finishes_a_retired_chat_that_keeps_only_identity_evidence() {
    for (evidence, kept) in [
        (
            "INSERT INTO session_agent (runner,harness,session,agent_id,role,first_seen_at)
                VALUES ('thalamus-harness','opencode','a-first','agent-head','head',1)",
            "SELECT count(*) FROM session_agent WHERE session = 'a-first'",
        ),
        (
            "INSERT INTO mc_import_records (source_harness,source_session,destination_harness,
                destination_session,destination_runner,state,import_id,agent_id,session_ref,
                list_checksum,request_digest,completed_at_ms)
                VALUES ('pi','legacy','opencode','a-first','thalamus-harness','done','import',
                'agent-head','ref','sum','digest',1)",
            "SELECT count(*) FROM mc_import_records WHERE destination_session = 'a-first'
                AND state = 'retired' AND import_id IS NULL",
        ),
    ] {
        let (dir, db, module) = chat_fixture();
        db.with_connection(|conn| conn.execute_batch(evidence))
            .unwrap();
        let removal = reviewed_chats(&db);
        // The retire closed the chat but parked its delete: the notes remain.
        module
            .journal()
            .gate()
            .hold_retired("a-first", Retired::Deleted);
        let held = module
            .erase_reviewed_project_chats(&db, &removal, BOX_ID)
            .await
            .expect_err("a parked retire still holds the chat's rows");
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].kind, ProjectChatFailureKind::RetireHoldsChat);
        assert_eq!(chat_progress(&db), ("deleting".into(), 0, 0));
        assert!(
            crate::context_migrations::removal_120::check_rollback_on_a_copy(&db.path).is_err()
        );

        db.with_connection(|conn| {
            let records = crate::retire::move_records::MoveRecords::read(conn).unwrap();
            crate::retire::delete::delete_with_harnesses(
                conn,
                crate::retire::delete::Target {
                    session: "a-first",
                    agent: "agent-head",
                },
                &records,
                std::collections::BTreeSet::from(["opencode".to_owned()]),
                &crate::retire::delete::DeleteRound::default(),
            )
            .unwrap();
            assert_eq!(
                conn.query_row(kept, [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                1,
                "retire keeps the identity evidence"
            );
        });
        module
            .erase_reviewed_project_chats(&db, &removal, BOX_ID)
            .await
            .unwrap();
        assert_eq!(chat_progress(&db), ("done".into(), 2, 0));
        crate::context_migrations::removal_120::check_rollback_on_a_copy(&db.path).unwrap();
        drop(dir);
    }
}

#[tokio::test]
async fn project_removal_waits_for_both_stores_when_retire_gate_says_deleted() {
    let (dir, db, _) = chat_fixture();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let key = SessionRef::new("thalamus-harness", "opencode", "a-first");
    store.save(&key, &crate::store::Durable::default()).unwrap();
    let module = Module::new(
        crate::transport::SubcRunnerClient::new(
            dir.path().join("unused.sock"),
            Arc::new(crate::child_scopes::ChildScopes::new("test")),
        ),
        Settings::default(),
        Some(ContextDb::open(&db.path).unwrap()),
        Some(store),
    );
    let removal = reviewed_chats(&db);
    module
        .journal()
        .gate()
        .hold_retired(&key.session, Retired::Deleted);

    let held = module
        .erase_reviewed_project_chats(&db, &removal, BOX_ID)
        .await
        .expect_err("a parked retire can leave the chat intact");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].kind, ProjectChatFailureKind::RetireHoldsChat);
    assert_eq!(chat_progress(&db), ("deleting".into(), 0, 0));
    db.with_connection(|conn| {
        assert_eq!(
            conn.query_row("SELECT session_id FROM notes", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            key.session
        );
        conn.execute_batch(
            "DELETE FROM notes WHERE session_id = 'a-first';
             DELETE FROM session_projects WHERE session_id = 'a-first';",
        )
        .unwrap();
    });
    let held = module
        .erase_reviewed_project_chats(&db, &removal, BOX_ID)
        .await
        .expect_err("the session store still has the chat");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].kind, ProjectChatFailureKind::RetireHoldsChat);
    assert_eq!(chat_progress(&db), ("deleting".into(), 0, 0));

    module
        .retire_host()
        .unwrap()
        .clear_sessions_db(&key.runner, &key.harness, &key.session)
        .unwrap();
    module
        .erase_reviewed_project_chats(&db, &removal, BOX_ID)
        .await
        .unwrap();
    assert_eq!(chat_progress(&db), ("done".into(), 2, 0));
}

fn moved_ref(key: &SessionRef, end: u64) -> Prepared {
    Prepared {
        ref_kind: "opencode2-session".into(),
        reference: "ref-moved".into(),
        runner: key.runner.clone(),
        harness: key.harness.clone(),
        session: key.session.clone(),
        session_ref: format!("ref-{}", key.session),
        start: 0,
        end,
        digest: "d".repeat(64),
        body: "b".repeat(64),
    }
}

/// Record a move from another computer that brought `key` here, as running
/// or as finished. A finished one stays in the journal for good.
fn import_of(module: &Module<crate::transport::SubcRunnerClient>, key: &SessionRef, step: Step) {
    let imported = moved_ref(key, 10);
    module
        .journal()
        .change(|contents| {
            contents
                .session_mut(&key.runner, &key.harness, &key.session)
                .moving = (step != Step::Activated).then(|| Moving {
                cut: "cut-in".into(),
                state: MovingState::Staged,
            });
            contents.cuts.insert(
                "cut-in".into(),
                Cut {
                    step,
                    imported: vec![imported],
                    ..Cut::default()
                },
            );
        })
        .unwrap();
}

#[tokio::test]
async fn project_removal_waits_for_a_running_import_only() {
    let (_dir, db, module) = chat_fixture();
    let removal = reviewed_chats(&db);
    let key = SessionRef::new("thalamus-harness", "opencode", "a-first");
    import_of(&module, &key, Step::Imported);
    let held = module
        .erase_reviewed_project_chats(&db, &removal, BOX_ID)
        .await
        .expect_err("the import still installs the chat");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].kind, ProjectChatFailureKind::Frozen);
    assert_eq!(chat_progress(&db).0, "deleting");

    import_of(&module, &key, Step::Activated);
    module
        .erase_reviewed_project_chats(&db, &removal, BOX_ID)
        .await
        .unwrap();
    assert_eq!(chat_progress(&db), ("done".into(), 2, 0));
}

#[tokio::test(start_paused = true)]
async fn chat_erase_erases_a_chat_that_was_moved_here() {
    let dir = tempfile::tempdir().unwrap();
    let module = module_in(dir.path());
    let key = SessionRef::new("broca", "broca", "moved-worker");
    import_of(&module, &key, Step::Imported);
    let refused = erase_worker(&module, &key).await.unwrap_err();
    assert_eq!(refused.code, "chat_live");

    import_of(&module, &key, Step::Activated);
    let erased = erase_worker(&module, &key).await;
    assert_eq!(erased.unwrap(), json!({"erased": true}));
    let store = module.retire_host().unwrap().store.unwrap();
    assert!(!store.has_rows(&key).unwrap());
}

/// The snapshot of `key` that an aborted move kept beside the journal of the
/// store in `dir`.
fn kept_snapshot(dir: &std::path::Path, journal: &Journal, key: &SessionRef) -> std::path::PathBuf {
    let one = moved_ref(key, 2 * crate::agent_data::door::PAGE as u64);
    let file = source::snapshot_file(&dir.join("mc.db"), "cut-aborted", &one.session_ref);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "the chat's text").unwrap();
    journal
        .change(|contents| {
            contents
                .cuts
                .entry("cut-aborted".into())
                .or_insert_with(|| Cut {
                    step: Step::Aborted,
                    ..Cut::default()
                })
                .prepared
                .push(one);
        })
        .unwrap();
    file
}

/// A module over the stores in `dir`, with its move journal on disk.
fn module_in(dir: &std::path::Path) -> Module<crate::transport::SubcRunnerClient> {
    module_with(
        dir,
        crate::transport::SubcRunnerClient::new(
            dir.join("unused.sock"),
            Arc::new(crate::child_scopes::ChildScopes::new("test")),
        ),
    )
}

pub(super) fn module_with<C: RunnerClient + Router + 'static>(
    dir: &std::path::Path,
    client: C,
) -> Module<C> {
    let path = dir.join("mc.db");
    let db = if path.exists() {
        ContextDb::open(&path)
    } else {
        ContextDb::create_for_tests(&path)
    };
    Module::with_journal(
        client,
        Settings::default(),
        Some(db.unwrap()),
        Some(crate::store::Store::open(&dir.join("sessions.db")).unwrap()),
        Arc::new(Journal::load(journal::path(&path))),
        false,
    )
}

async fn retire_chat(module: &Module<crate::transport::SubcRunnerClient>, session: &str) {
    let named = BTreeSet::from(["agent".to_owned()]);
    let done = module
        .retire()
        .unwrap()
        .delete_chat("agent", session, &named)
        .await
        .unwrap();
    assert_eq!(done, retire::Done::Deleted);
}

/// The erase of a worker's chat, without the clock running out on the disk.
pub(super) async fn erase_worker<C: RunnerClient + Router + 'static>(
    module: &Module<C>,
    key: &SessionRef,
) -> Result<Value, Refusal> {
    let store = module.retire_host().unwrap().store.unwrap();
    let state = crate::store::Durable {
        preset: Some(Preset::Worker.as_str().into()),
        ..Default::default()
    };
    store.save(key, &state).unwrap();
    crate::embedding::circuit_tests::without_auto_advance(
        "chat erase",
        module.erase_chat(Request {
            harness: key.harness.clone(),
            session: key.session.clone(),
        }),
    )
    .await
}

#[tokio::test]
async fn project_removal_and_retire_delete_a_snapshot_an_aborted_move_kept() {
    for retired in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let module = module_in(dir.path());
        let db = module.inner.db.clone().unwrap();
        let removal = reviewed_chats(&db);
        let key = SessionRef::new("thalamus-harness", "opencode", "a-first");
        let other = SessionRef::new("thalamus-harness", "opencode", "elsewhere");
        let file = kept_snapshot(dir.path(), module.journal(), &key);
        let left = kept_snapshot(dir.path(), module.journal(), &other);
        if retired {
            retire_chat(&module, &key.session).await;
        } else {
            module
                .erase_reviewed_project_chats(&db, &removal, BOX_ID)
                .await
                .unwrap();
        }
        assert!(!file.exists(), "retired: {retired}");
        assert!(left.exists(), "retired: {retired}");
    }
}

/// Only the move journal names the snapshots an aborted move kept. While it
/// can't be read, an erase that had begun fails and keeps the rest of the
/// chat for the next try, which deletes the snapshot too.
#[tokio::test]
async fn a_chats_erase_waits_for_an_unreadable_move_journal() {
    for retired in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let module = module_in(dir.path());
        let db = module.inner.db.clone().unwrap();
        let removal = reviewed_chats(&db);
        let key = SessionRef::new("thalamus-harness", "opencode", "a-first");
        let file = kept_snapshot(dir.path(), module.journal(), &key);
        db.with_connection(|conn| {
            if retired {
                assert!(rows::begin_delete(conn, &key.session, "agent", 1).unwrap());
            } else {
                set_project_chat_progress(
                    conn,
                    &removal.removal_id,
                    BOX_ID,
                    &key.session,
                    "started",
                )
                .unwrap();
            }
        });
        drop((module, db));

        let journal = journal::path(&dir.path().join("mc.db"));
        let readable = std::fs::read(&journal).unwrap();
        for damaged in [true, false] {
            let bytes: &[u8] = if damaged { b"{" } else { &readable };
            std::fs::write(&journal, bytes).unwrap();
            let module = module_in(dir.path());
            let db = module.inner.db.clone().unwrap();
            module.hold_closed_chats().unwrap();
            if retired {
                module.retire().unwrap().resume().await;
            } else {
                let result = module
                    .erase_reviewed_project_chats(&db, &removal, BOX_ID)
                    .await;
                assert_eq!(result.is_err(), damaged);
            }
            let notes: i64 = db
                .with_connection(|conn| {
                    conn.query_row(
                        "SELECT count(*) FROM notes WHERE session_id = 'a-first'",
                        [],
                        |row| row.get(0),
                    )
                })
                .unwrap();
            let state = format!("retired: {retired}, damaged: {damaged}");
            assert_eq!(file.exists(), damaged, "{state}");
            assert_eq!(notes, i64::from(damaged), "{state}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn chat_erase_deletes_a_snapshot_an_aborted_move_kept() {
    let dir = tempfile::tempdir().unwrap();
    let module = module_in(dir.path());
    let key = SessionRef::new("broca", "broca", "worker-chat");
    let file = kept_snapshot(dir.path(), module.journal(), &key);
    let erased = erase_worker(&module, &key).await;
    assert_eq!(erased.unwrap(), json!({"erased": true}));
    assert!(!file.exists());
}

#[tokio::test]
async fn project_removal_and_retire_delete_the_copies_of_damaged_summaries() {
    for retired in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let module = module_in(dir.path());
        let db = module.inner.db.clone().unwrap();
        let file = copy_of(&db, "opencode", "a-first");
        let left = copy_of(&db, "opencode", "elsewhere");
        let removal = reviewed_chats(&db);
        if retired {
            retire_chat(&module, "a-first").await;
        } else {
            module
                .erase_reviewed_project_chats(&db, &removal, BOX_ID)
                .await
                .unwrap();
        }
        assert!(!file.exists(), "retired: {retired}");
        assert!(left.exists(), "retired: {retired}");
    }
}

/// A copy keeps the name the chat had when it was made.
#[tokio::test(start_paused = true)]
async fn chat_erase_deletes_the_copies_of_damaged_summaries_under_every_name() {
    let dir = tempfile::tempdir().unwrap();
    let module = module_in(dir.path());
    let db = module.inner.db.clone().unwrap();
    let now = SessionRef::new("broca", "broca", "worker-chat");
    let old = ("pi", "before-switch");
    let files = [
        copy_of(&db, &now.harness, &now.session),
        copy_of(&db, old.0, old.1),
    ];
    let namesake = copy_of(&db, "namesake", old.1);
    switched_from(dir.path(), &db, old, &now);
    let erased = erase_worker(&module, &now).await;
    assert_eq!(erased.unwrap(), json!({"erased": true}));
    assert_eq!(files.each_ref().map(|file| file.exists()), [false, false]);
    assert!(namesake.exists());
}

/// Record that the chat `now` had the name `old` before a harness switch,
/// with a state saved under `old` and a text that both names refer to. A
/// chat of a third harness with the old id is not part of it.
fn switched_from(dir: &std::path::Path, db: &ContextDb, old: (&str, &str), now: &SessionRef) {
    let fence = json!({
        "version": 3, "state": "moved", "source_runner_entries": true,
        "source_harness": old.0, "source_session": old.1,
        "runner": now.runner, "harness": now.harness, "session": now.session,
    })
    .to_string();
    db.with_connection(|conn| {
        for (harness, session) in [old, (now.harness.as_str(), now.session.as_str())] {
            conn.execute(
                "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
                [crate::move_in::fence_key(harness, session), fence.clone()],
            )
            .unwrap();
        }
    });
    let sessions = rusqlite::Connection::open(dir.join("sessions.db")).unwrap();
    sessions
        .execute(
            "INSERT INTO sessions(runner,harness,session,state) VALUES ('thalamus',?1,?2,'{}')",
            [old.0, old.1],
        )
        .unwrap();
    let now_as = (
        now.runner.as_str(),
        now.harness.as_str(),
        now.session.as_str(),
    );
    let old_as = ("thalamus", old.0, old.1);
    for (id, (runner, harness, session)) in [("old", old_as), ("both", old_as), ("both", now_as)] {
        sessions
            .execute(
                "INSERT OR IGNORE INTO state_texts(id,text) VALUES (?1,'words of the chat')",
                [id],
            )
            .unwrap();
        sessions
            .execute(
                "INSERT INTO state_text_refs(runner,harness,session,id) VALUES (?1,?2,?3,?4)",
                [runner, harness, session, id],
            )
            .unwrap();
    }
    if old.1 != now.session {
        sessions
            .execute(
                "INSERT INTO sessions(runner,harness,session,state) VALUES ('broca','namesake',?1,'{}')",
                [old.1],
            )
            .unwrap();
    }
}

/// How many rows of the name `old` and of the chats' texts are saved, and how
/// many of the chat of a third harness with that id.
fn left_of(dir: &std::path::Path, old: (&str, &str)) -> (i64, i64) {
    rusqlite::Connection::open(dir.join("sessions.db"))
        .unwrap()
        .query_row(
            "SELECT (SELECT count(*) FROM sessions WHERE harness=?1 AND session=?2)
                  + (SELECT count(*) FROM state_text_refs WHERE harness=?1 AND session=?2)
                  + (SELECT count(*) FROM state_texts),
                    (SELECT count(*) FROM sessions WHERE harness='namesake' AND session=?2)",
            [old.0, old.1],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

/// The review counts what a switched chat left under its earlier name as the
/// chat's own, and the removal deletes it, also when an earlier run of the
/// removal stopped after it had begun with the chat.
#[tokio::test]
async fn project_removal_and_retire_clear_the_earlier_name_of_a_switched_chat() {
    let now = SessionRef::new("thalamus", "opencode", "a-first");
    for way in ["removal", "resumed removal", "retire"] {
        // A switch can also keep the session id.
        for old in [("pi", "before-switch"), ("pi", "a-first")] {
            let dir = tempfile::tempdir().unwrap();
            let module = module_in(dir.path());
            let db = module.inner.db.clone().unwrap();
            switched_from(dir.path(), &db, old, &now);
            let removal = reviewed_chats_in(&db, Some(&dir.path().join("sessions.db")));
            let listed: (i64, i64) = db.with_connection(|conn| {
                conn.query_row(
                    "SELECT count(DISTINCT c.value ->> 'session_id'),
                            count(*) FILTER (WHERE i.value ->> 'kind' IN
                                ('sessions','state_text_refs','state_texts'))
                       FROM project_removal_reviews, json_each(groups_json) g,
                            json_each(g.value, '$.chats') c, json_each(c.value, '$.items') i",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
            });
            assert_eq!(listed, (2, 6), "{way} {old:?}");
            assert_eq!(left_of(dir.path(), old).0, 5, "{way} {old:?}");
            if way == "retire" {
                retire_chat(&module, &now.session).await;
            } else {
                if way == "resumed removal" {
                    db.with_connection(|conn| {
                        set_project_chat_progress(
                            conn,
                            &removal.removal_id,
                            BOX_ID,
                            &now.session,
                            "started",
                        )
                        .unwrap()
                    });
                    module.hold_closed_chats().unwrap();
                }
                module
                    .erase_reviewed_project_chats(&db, &removal, BOX_ID)
                    .await
                    .unwrap();
                assert_eq!(
                    chat_progress(&db),
                    ("done".into(), 2, 0),
                    "{way} {old:?}: the review matches what is stored"
                );
            }
            let namesake = i64::from(old.1 != now.session);
            assert_eq!(left_of(dir.path(), old), (0, namesake), "{way} {old:?}");
        }
    }
}

/// Let the move journal say that a move put `key` into a stream.
pub(super) fn moved_once(journal: &Journal, key: &SessionRef, released: bool) {
    journal
        .change(|contents| {
            contents
                .session_mut(&key.runner, &key.harness, &key.session)
                .released = released.then(|| journal::Released {
                cut: "cut-out".into(),
                holder: "elsewhere".into(),
                holder_box: None,
                archive: None,
            });
        })
        .unwrap();
}

/// The Engram session refs of erased chats that still wait for a discard.
fn streams_to_discard(db: &ContextDb) -> BTreeSet<String> {
    db.with_connection(|conn| rows::erased_streams(conn))
        .unwrap()
        .into_iter()
        .map(|(session_ref, _)| session_ref)
        .collect()
}

/// Engram keeps a snapshot of every chat that was moved or archived. When
/// the chat is deleted here, those are to go too, also the ones it left under
/// the name it had before a harness switch. Only the journal names them; one
/// that feeds another computer or an archive stays.
#[tokio::test(start_paused = true)]
async fn an_erase_remembers_which_streams_of_the_chat_engram_is_to_discard() {
    let old = SessionRef::new("thalamus", "pi", "before-switch");
    for way in ["removal", "retire", "chat.erase"] {
        for moved in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let module = module_in(dir.path());
            let db = module.inner.db.clone().unwrap();
            let now = if way == "chat.erase" {
                SessionRef::new("broca", "broca", "worker-chat")
            } else {
                SessionRef::new("thalamus", "opencode", "a-first")
            };
            switched_from(dir.path(), &db, (&old.harness, &old.session), &now);
            if moved {
                let journal = module.journal();
                moved_once(journal, &now, false);
                moved_once(journal, &old, false);
                let archived = SessionRef::new("another-runner", "pi", "before-switch");
                moved_once(journal, &archived, true);
                let other = SessionRef::new("thalamus", "namesake", "before-switch");
                moved_once(journal, &other, false);
            }
            match way {
                "removal" => {
                    let sessions = dir.path().join("sessions.db");
                    let removal = reviewed_chats_in(&db, Some(&sessions));
                    crate::embedding::circuit_tests::without_auto_advance(
                        "project removal",
                        module.erase_reviewed_project_chats(&db, &removal, BOX_ID),
                    )
                    .await
                    .unwrap();
                }
                "retire" => retire_chat(&module, &now.session).await,
                _ => {
                    let erased = erase_worker(&module, &now).await;
                    assert_eq!(erased.unwrap(), json!({"erased": true}));
                }
            }
            let wanted = match (moved, way) {
                (false, _) => vec![],
                // The retire keeps the ref of the present name in its own row.
                (true, "retire") => vec![&old],
                (true, _) => vec![&old, &now],
            };
            let wanted = wanted
                .into_iter()
                .map(|key| retire::engram_ref(&key.runner, &key.harness, &key.session))
                .collect();
            assert_eq!(streams_to_discard(&db), wanted, "{way}, moved: {moved}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn chat_erase_clears_the_earlier_name_of_a_switched_chat() {
    let now = SessionRef::new("broca", "broca", "worker-chat");
    for old in [("pi", "before-switch"), ("pi", "worker-chat")] {
        let dir = tempfile::tempdir().unwrap();
        let module = module_in(dir.path());
        switched_from(dir.path(), module.inner.db.as_ref().unwrap(), old, &now);
        let erased = erase_worker(&module, &now).await;
        assert_eq!(erased.unwrap(), json!({"erased": true}), "{old:?}");
        let namesake = i64::from(old.1 != now.session);
        assert_eq!(left_of(dir.path(), old), (0, namesake), "{old:?}");
    }
}

#[tokio::test]
async fn project_removal_retries_held_chat_without_stopping_other_chats() {
    let (_dir, db, module) = chat_fixture();
    let removal = reviewed_chats(&db);
    // What an import into the project recorded goes with its last group, here
    // after the memories, which ended first.
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO project_removal_groups(removal_id, computer, group_id, scope, state)
             VALUES (?1, ?2, 'memories_local', 'this_computer', 'done')",
            [removal.removal_id.as_str(), BOX_ID],
        )
    })
    .unwrap();
    let imported = || -> i64 {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT (SELECT count(*) FROM mc_import_origins) + (SELECT count(*) FROM mc_import_decisions)",
                [],
                |row| row.get(0),
            )
        })
        .unwrap()
    };
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO mc_import_origins (namespace, source_table, source_key, destination_key, import_id) VALUES ('pj-remove','memories','1','1','import');
             INSERT INTO mc_import_decisions VALUES ('pj-remove','project_key_files','import','copy');",
        )
    })
    .unwrap();
    let gate = module.journal().gate().clone();
    assert!(gate.try_hold_erasing("a-first"));
    assert!(module
        .erase_reviewed_project_chats(&db, &removal, BOX_ID)
        .await
        .is_err());
    assert_eq!(chat_progress(&db).0, "deleting");
    assert_eq!(imported(), 2);
    db.with_connection(|conn| {
        let chats: String = conn
            .query_row("SELECT group_concat(session_id) FROM notes", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(chats, "a-first");
    });
    gate.release_erasing("a-first");
    module
        .erase_reviewed_project_chats(&db, &removal, BOX_ID)
        .await
        .unwrap();
    assert_eq!(chat_progress(&db), ("done".into(), 2, 0));
    assert_eq!(imported(), 0);
}

#[tokio::test]
async fn project_removal_retries_held_receipt_without_stopping_next_receipt() {
    let (_dir, db, module) = chat_fixture();
    let held = reviewed_chats(&db);
    let gate = module.journal().gate().clone();
    assert!(gate.try_hold_erasing("a-first"));

    db.with_connection(|conn| {
        conn.execute_batch(
        "INSERT INTO primers(project_path,question,answer,created_at,updated_at,last_observed_at)
         VALUES ('pj-other','What?','Reviewed answer',1,1,1);",
    )
    })
    .unwrap();
    let now = crate::memory_writes::now_ms();
    let review =
        project_removal::review(&db, None, "pj-other", BOX_ID, State::Disabled, now).unwrap();
    let mut next = held.clone();
    next.removal_id = "cccccccccccccccccccccccccccccccc".into();
    next.project_id = "pj-other".into();
    next.removed_at_ms = now;
    next.owners[0].review_digest = review["review_digest"].as_str().unwrap().into();
    next.owners[0].selected = vec!["answers_local".into()];

    let db = module.inner.db.as_ref().unwrap();
    let mut failures = super::super::project_removal::RemovalFailures::default();
    module
        .apply_project_removal_receipts(db, vec![held.clone(), next], BOX_ID, &mut failures)
        .await;
    assert_eq!(chat_progress(db).0, "deleting");
    assert_eq!(
        db.with_connection(
            |conn| conn.query_row("SELECT count(*) FROM primers", [], |row| row
                .get::<_, i64>(0))
        )
        .unwrap(),
        0
    );

    gate.release_erasing("a-first");
    module
        .apply_project_removal_receipts(db, vec![held], BOX_ID, &mut failures)
        .await;
    assert_eq!(chat_progress(db), ("done".into(), 2, 0));
}

#[tokio::test]
async fn project_removal_takes_write_lock_before_checking_chat_revision() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let (_dir, db, module) = chat_fixture();
    let removal = reviewed_chats(&db);
    let path = db.path.clone();
    let (observed, attempted) = std::sync::mpsc::channel();
    let mut observed = Some(observed);
    let host = module.retire_host().unwrap();
    retire::on_writer(&host, move |conn| {
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Read {
                    table_name: "notes",
                    column_name: "content",
                    ..
                }
            ) {
                if let Some(observed) = observed.take() {
                    let other = rusqlite::Connection::open(&path).unwrap();
                    other.busy_timeout(Duration::ZERO).unwrap();
                    let write = other.execute(
                        "UPDATE notes SET content = 'edited' WHERE session_id = 'a-first'",
                        [],
                    );
                    observed
                        .send(write.map_err(|error| error.sqlite_error_code()))
                        .unwrap();
                }
            }
            Authorization::Allow
        }))
        .map_err(|error| error.to_string())
    })
    .await
    .unwrap();
    module
        .erase_reviewed_project_chats(&db, &removal, BOX_ID)
        .await
        .unwrap();
    assert_eq!(
        attempted
            .try_recv()
            .expect("revision scan reached notes.content"),
        Err(Some(rusqlite::ErrorCode::DatabaseBusy))
    );
    assert_eq!(chat_progress(&db), ("done".into(), 2, 0));
}
#[test]
fn chat_erase_index_only_evidence_uses_rowids() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.execute(
        "INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content)
        VALUES ('chat','one',1,'user','only index evidence')",
        [],
    )
    .unwrap();
    crate::search::messages::row_map_tests::assert_fts_seeks(&mut conn, true, |conn| {
        assert!(super::index_ownership(conn, "chat", true).unwrap());
        assert!(!super::index_ownership(conn, "elsewhere", true).unwrap());
    });
}

/// `chat.erase` for the session a harness switch left answers as for a chat
/// this computer never held, and for the chat that went on it erases the
/// rows stored under that earlier name.
#[tokio::test(start_paused = true)]
async fn chat_erase_follows_a_chat_through_its_harness_switch() {
    use crate::base_joined_tests::storage_name_chat_tests::{rows_of, Twins, LEFT, NOW};
    let twins = Twins::new();
    twins.moved.with_connection(|conn| {
        conn.execute(
            "UPDATE session_meta SET is_subagent = ?2 WHERE session_id = ?1",
            rusqlite::params![NOW.1, HistorySource::CleanSlate.column_value()],
        )
        .unwrap()
    });
    let db = &twins.moved;
    let dir = tempfile::tempdir().unwrap();
    let module = Module::new(
        crate::transport::SubcRunnerClient::new(
            dir.path().join("unused.sock"),
            Arc::new(crate::child_scopes::ChildScopes::new("test")),
        ),
        Settings::default(),
        Some(ContextDb::open(&db.path).unwrap()),
        None,
    );
    // The clock stands still: a slow disk must not use up the caller's wait.
    let erase = |name: (&str, &str)| {
        crate::embedding::circuit_tests::without_auto_advance(
            "chat erase",
            module.erase_chat(Request {
                harness: name.0.into(),
                session: name.1.into(),
            }),
        )
    };
    let rows = db.with_connection(|conn| rows_of(conn, LEFT.1));
    assert!(rows > 0);
    let unknown = erase(("pi", "never-seen")).await.unwrap();
    assert_eq!(erase(LEFT).await.unwrap(), unknown);
    assert_eq!(db.with_connection(|conn| rows_of(conn, LEFT.1)), rows);

    assert_eq!(erase(NOW).await.unwrap(), json!({"erased": true}));
    db.with_connection(|conn| {
        for name in [LEFT, NOW] {
            assert_eq!(rows_of(conn, name.1), 0, "{name:?}");
        }
        let mapped: i64 = conn
            .query_row("SELECT count(*) FROM chat_storage_names", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(mapped, 0);
    });
}

/// A project removal reviews and erases the rows of a chat that switched
/// harness, and one of the session it left takes none of them.
#[tokio::test]
async fn project_removal_follows_a_chat_through_its_harness_switch() {
    use crate::base_joined_tests::storage_name_chat_tests::{rows_of, Twins, LEFT, NOW, PROJECT};
    for removed in [NOW, LEFT] {
        let twins = Twins::new();
        let db = &twins.moved;
        let project = if removed == NOW {
            PROJECT
        } else {
            db.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,'pj-left',1)",
                    [LEFT.1, LEFT.0],
                )
                .unwrap()
            });
            "pj-left"
        };
        let review =
            project_removal::review(db, None, project, BOX_ID, State::Disabled, 100).unwrap();
        let reviewed: i64 = db.with_connection(|conn| {
            conn.query_row(
                "SELECT count(*) FROM project_removal_reviews, json_each(groups_json) g,
                    json_each(g.value, '$.chats') c, json_each(c.value, '$.items') i
                  WHERE i.value ->> 'kind' IN ('message_history_fts','message_fts_rowid_map','message_history_source','tags')",
                [],
                |row| row.get(0),
            )
            .unwrap()
        });
        let rows = db.with_connection(|conn| rows_of(conn, LEFT.1));
        assert_eq!(reviewed, if removed == NOW { rows } else { 0 });
        // The review's reply names no chat by an earlier name.
        assert_eq!(review.to_string().contains(LEFT.1), removed == LEFT);
        let removal = receipt::Receipt {
            removal_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            project_id: project.into(),
            removed_at_ms: 101,
            owners: vec![receipt::Owner {
                computer: BOX_ID.into(),
                module: crate::MODULE_ID.into(),
                scope: Scope::ThisComputer,
                review_digest: review["review_digest"].as_str().unwrap().into(),
                selected: vec!["chats".into()],
                shared_with: None,
            }],
        };
        project_removal::local::apply_with_sharing(db, &removal, BOX_ID, 101, || false).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let module = Module::new(
            crate::transport::SubcRunnerClient::new(
                dir.path().join("unused.sock"),
                Arc::new(crate::child_scopes::ChildScopes::new("test")),
            ),
            Settings::default(),
            Some(ContextDb::open(&db.path).unwrap()),
            None,
        );
        module
            .erase_reviewed_project_chats(db, &removal, BOX_ID)
            .await
            .unwrap();
        assert_eq!(chat_progress(db), ("done".into(), 1, 0), "{removed:?}");
        let left = db.with_connection(|conn| rows_of(conn, LEFT.1));
        assert_eq!(left, if removed == NOW { 0 } else { rows }, "{removed:?}");
    }
}

/// Two harnesses have a chat under one session id, and neither could be given
/// a storage name. An erase of either is refused, and both keep their words.
#[tokio::test(start_paused = true)]
async fn chat_erase_leaves_two_chats_that_share_an_id_alone() {
    use crate::base_joined_tests::storage_name_chat_tests::{entries, rows_of};
    use crate::storage_name::{set, StorageName};
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        use crate::search::messages::{as_pre_fence_indexer, index};
        for (harness, numbers) in [("pi", 1..=5), ("codex", 6..=9)] {
            as_pre_fence_indexer(|| index(conn, harness, "a", &entries(numbers))).unwrap();
        }
        for harness in ["pi", "codex"] {
            let own = StorageName::own(harness, "a");
            assert!(set(conn, ("broca", "new"), &own).is_err());
        }
    });
    let module = Module::new(
        crate::transport::SubcRunnerClient::new(
            dir.path().join("unused.sock"),
            Arc::new(crate::child_scopes::ChildScopes::new("test")),
        ),
        Settings::default(),
        Some(ContextDb::open(&db.path).unwrap()),
        None,
    );
    let rows = db.with_connection(|conn| rows_of(conn, "a"));
    for harness in ["pi", "codex"] {
        let refused = crate::embedding::circuit_tests::without_auto_advance(
            "chat erase",
            module.erase_chat(Request {
                harness: harness.into(),
                session: "a".into(),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, "not_a_session", "{harness}");
        assert_eq!(
            db.with_connection(|conn| rows_of(conn, "a")),
            rows,
            "{harness}"
        );
    }
}
