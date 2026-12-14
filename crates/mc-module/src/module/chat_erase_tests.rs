use super::*;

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
