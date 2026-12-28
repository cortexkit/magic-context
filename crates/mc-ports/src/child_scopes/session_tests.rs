use super::{tests::Recorder, *};
use crate::context_db::ContextDb;

fn child(folder: &Path, name: &str, payer: Payer) -> Child {
    Child {
        session: SessionRef::new("broca", "broca", name),
        project_root: Some(folder.to_str().unwrap().into()),
        payer,
    }
}

fn open(db: &ContextDb) -> (ChildScopes, Arc<Recorder>) {
    let scopes = ChildScopes::open("magic-context", &db.path).unwrap();
    let publisher = Arc::new(Recorder::default());
    scopes.set_publisher(publisher.clone());
    (scopes, publisher)
}

#[tokio::test]
async fn alpha4_folder_record_stays_byte_exact_and_projects_sharing_a_folder_get_distinct_scopes() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    let key = format!("{STORE_KEY_PREFIX}magic-context");
    // Alpha4 wrote one unnamed ephemeral scope for each folder under this key.
    let record = ScopeRecord::new("mc-child-project-from-alpha4", 1, ScopeKind::Ephemeral)
        .with_workdir(Some(dir.path().to_str().unwrap().to_owned()));
    let bytes = serde_json::to_string_pretty(&[&record]).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)",
            [&key, &bytes],
        )
    })
    .unwrap();

    let (scopes, _) = open(&db);
    let a = child(dir.path(), "new-a", Payer::Project("pj-a".into()));
    let b = child(dir.path(), "new-b", Payer::Project("pj-b".into()));
    let legacy = child(dir.path(), "old", a.payer.clone());
    let a_ref = scopes.for_session(&a, ChildUse::FirstSend).await.unwrap();
    let b_ref = scopes.for_session(&b, ChildUse::FirstSend).await.unwrap();
    assert_ne!(a_ref, b_ref);
    drop(scopes);

    let (scopes, recorded) = open(&db);
    assert_eq!(
        scopes
            .for_session(&legacy, ChildUse::Resume)
            .await
            .unwrap()
            .scope_ref,
        record.scope_ref
    );
    let mut changed = a;
    changed.payer = b.payer;
    changed.project_root = None;
    assert_eq!(
        scopes
            .for_session(&changed, ChildUse::Resume)
            .await
            .unwrap(),
        a_ref
    );
    let published = recorded.syncs.lock().unwrap();
    let records = &published[0].1;
    assert_eq!(
        records,
        &[
            record,
            records
                .iter()
                .find(|r| r.scope_ref == a_ref.scope_ref && r.project_id.as_deref() == Some("pj-a"))
                .unwrap()
                .clone(),
            records
                .iter()
                .find(|r| r.scope_ref == b_ref.scope_ref && r.project_id.as_deref() == Some("pj-b"))
                .unwrap()
                .clone(),
        ]
    );
    let read: String = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT value FROM schema_migrations_meta WHERE key = ?1",
                [&key],
                |row| row.get(0),
            )
        })
        .unwrap();
    assert_eq!(read.as_bytes(), bytes.as_bytes());
}

#[tokio::test]
async fn startup_and_later_syncs_sweep_only_idle_side_chats_without_open_work() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    let (scopes, _) = open(&db);
    let idle = child(dir.path(), "idle", Payer::Project("pj-a".into()));
    let open = child(dir.path(), "open", idle.payer.clone());
    let checking = child(dir.path(), "fact-check", idle.payer.clone());
    scopes
        .for_session(&idle, ChildUse::FirstSend)
        .await
        .unwrap();
    let open_scope = scopes
        .for_session(&open, ChildUse::FirstSend)
        .await
        .unwrap();
    scopes
        .for_session(&checking, ChildUse::FirstSend)
        .await
        .unwrap();
    let age = |state: &mut State| {
        for chat in &mut state.chats {
            chat.last_used_ms = 0;
        }
        state.save_chats(None).unwrap();
    };
    age(&mut *scopes.serial.state.lock().await);
    drop(scopes);
    db.with_connection(|conn| {
        conn.execute_batch("INSERT INTO memory_stage_attempts
            (stage_key, project_path, publication_id, run_attempt, stage, session_id, child_session_id, carrier, state, request_json, started_at)
            VALUES ('stage', 'pj-a', 'pub', 1, 'turn_one', 'head', 'open', 'ck-mc:broca', 'dispatched', '{}', 0);
            INSERT INTO memory_check_attempts
            (check_key, decision_key, session_id, kind, operand_ids_json, input_hash, request_profile_hash, request_json, state, started_at)
            VALUES ('check', 'decision', 'head', 'kind', '[]', '', '', '{\"childSession\":\"fact-check\"}', 'in_flight', 0)")
    }).unwrap();

    let (scopes, _) = self::open(&db);
    let state = scopes.serial.state.lock().await;
    assert_eq!(state.chats.len(), 2);
    assert_eq!(state.chats[0].session, open.session);
    assert_eq!(state.chats[0].scope_ref, open_scope.scope_ref);
    assert_eq!(state.chats[1].session, checking.session);
    drop(state);
    db.with_connection(|conn| {
        conn.execute_batch(
            "UPDATE memory_stage_attempts SET state = 'published';
                            UPDATE memory_check_attempts SET state = 'done';",
        )
    })
    .unwrap();
    scopes
        .for_child(dir.path().to_str().unwrap())
        .await
        .unwrap();
    assert!(scopes.serial.state.lock().await.chats.is_empty());
    assert!(self::open(&db).0.serial.state.lock().await.chats.is_empty());
}

struct SelectivePublisher {
    named_ref: String,
    calls: Mutex<Vec<(String, u64)>>,
}

#[async_trait]
impl ScopePublisher for SelectivePublisher {
    async fn sync(
        &self,
        _: u64,
        records: Vec<ScopeRecord>,
    ) -> Result<Vec<Result<(), ScopeError>>, ScopeError> {
        Ok(records
            .into_iter()
            .map(|record| {
                self.calls
                    .lock()
                    .unwrap()
                    .push((record.scope_ref.clone(), record.scope_epoch));
                let code = if record.scope_ref == self.named_ref && record.scope_epoch == 1 {
                    subc_protocol::error_codes::SCOPE_EPOCH_ENDED
                } else if record.project_id.as_deref() == Some("pj-invalid") {
                    "record_refused"
                } else {
                    return Ok(());
                };
                Err(ScopeError {
                    code: code.into(),
                    message: "fixture refusal".into(),
                })
            })
            .collect())
    }
}

#[tokio::test]
async fn a_refused_scope_does_not_stop_others_and_an_ended_epoch_recovers_under_the_same_ref() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    let (scopes, _) = open(&db);
    let folder = dir.path().to_str().unwrap();
    let legacy = scopes.for_child(folder).await.unwrap();
    let named = child(dir.path(), "named", Payer::Project("pj-example".into()));
    let invalid = child(dir.path(), "invalid", Payer::Project("pj-invalid".into()));
    let before = scopes
        .for_session(&named, ChildUse::FirstSend)
        .await
        .unwrap();
    let refused = scopes
        .for_session(&invalid, ChildUse::FirstSend)
        .await
        .unwrap();
    drop(scopes);

    let fresh = ChildScopes::open("magic-context", &db.path).unwrap();
    let publisher = Arc::new(SelectivePublisher {
        named_ref: before.scope_ref.clone(),
        calls: Mutex::default(),
    });
    fresh.set_publisher(publisher.clone());
    assert_eq!(fresh.for_child(folder).await.unwrap(), legacy);
    assert_eq!(
        fresh
            .for_session(&invalid, ChildUse::Resume)
            .await
            .unwrap_err()
            .code,
        "record_refused"
    );
    let after = fresh.for_session(&named, ChildUse::Resume).await.unwrap();
    assert_eq!(after.scope_ref, before.scope_ref);
    assert_eq!(after.scope_epoch, Some(2));
    assert_eq!(
        publisher
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(scope, _)| scope == &refused.scope_ref)
            .map(|(_, epoch)| *epoch)
            .collect::<Vec<_>>(),
        [1, 1, 1]
    );
    // Nothing else changes, but the daemon takes the record now.
    let (accepting, _) = {
        let recorder = Arc::new(Recorder::default());
        fresh.set_publisher(recorder.clone());
        (
            fresh.for_session(&invalid, ChildUse::Resume).await,
            recorder,
        )
    };
    assert_eq!(accepting.unwrap(), refused);
    drop(fresh);

    let (scopes, _) = open(&db);
    assert_eq!(
        scopes.for_session(&named, ChildUse::Resume).await.unwrap(),
        after
    );
}

#[tokio::test]
async fn a_side_chats_calls_rarely_write_its_last_use_and_go_on_when_that_fails() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    let (scopes, _) = open(&db);
    let named = child(dir.path(), "named", Payer::Project("pj-example".into()));
    let first = scopes
        .for_session(&named, ChildUse::FirstSend)
        .await
        .unwrap();
    let stored = || {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT value FROM schema_migrations_meta WHERE key LIKE 'ck_mc_child_scope_bindings:%'",
                [],
                |row| row.get::<_, String>(0),
            )
        })
        .unwrap()
    };
    let set_last_use = |state: &mut State, at: u64| state.chats[0].last_used_ms = at;

    // A use a moment ago is close enough.
    let now = crate::wall_clock::now_ms();
    set_last_use(
        &mut *scopes.serial.state.lock().await,
        now - LAST_USE_MS / 2,
    );
    let before = stored();
    scopes.for_session(&named, ChildUse::Resume).await.unwrap();
    assert_eq!(stored(), before);

    // An older one is written, long before the side chat counts as idle.
    set_last_use(
        &mut *scopes.serial.state.lock().await,
        now - 2 * LAST_USE_MS,
    );
    scopes.for_session(&named, ChildUse::Resume).await.unwrap();
    assert_ne!(stored(), before);

    // Neither that write nor forgetting idle side chats may stop a call.
    db.with_connection(|conn| conn.execute_batch("DROP TABLE schema_migrations_meta"))
        .unwrap();
    {
        let state = &mut *scopes.serial.state.lock().await;
        set_last_use(state, now - 2 * LAST_USE_MS);
        state.sweep_after = 0;
    }
    assert_eq!(
        scopes.for_session(&named, ChildUse::Resume).await.unwrap(),
        first
    );
    scopes.serial.state.lock().await.chats[0].last_used_ms = 0;
    scopes.forget_sync().await;
    assert_eq!(
        scopes.for_session(&named, ChildUse::Resume).await.unwrap(),
        first
    );
}
