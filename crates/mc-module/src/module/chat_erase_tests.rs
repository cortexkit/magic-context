use super::*;

#[tokio::test]
async fn project_removal_resumes_started_chat_and_keeps_a_chat_with_new_rows() {
    use crate::app_read::project_removal::{self, receipt, Scope};
    use crate::replica::sharing::State;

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

#[tokio::test]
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
        .insert(key.clone(), Slot::Running(send));
    let request = Request {
        harness: key.harness.clone(),
        session: key.session.clone(),
    };
    let (answer, sent) = tokio::join!(module.erase_chat(request.clone()), worker.recv());
    assert!(matches!(sent, Some(Job::Discard { .. })));
    assert_eq!(answer.unwrap_err().code, "chat_live");

    let gate = module.journal().gate();
    assert_eq!(
        gate.retired(&key.session),
        Some(crate::agent_data::gate::Retired::Erasing)
    );
    assert_eq!(
        module.erase_chat(request.clone()).await.unwrap_err().code,
        "chat_live"
    );
    let mut changes = gate.subscribe_changes();
    drop(worker);
    tokio::time::timeout(Duration::from_secs(2), changes.recv())
        .await
        .unwrap()
        .unwrap();
    // The timed-out attempt only drained the worker. The retry still has the
    // marker as evidence and erases the stored chat, rather than finding it absent.
    assert_eq!(
        module.erase_chat(request).await.unwrap(),
        json!({"erased": true})
    );
}
