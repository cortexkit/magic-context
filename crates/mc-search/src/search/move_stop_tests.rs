use super::*;

fn moving(conn: &Connection, key: &SessionRef) {
    let fence = serde_json::json!({
        "state": "moving", "runner": key.runner, "harness": key.harness,
        "session": "destination", "source_harness": key.harness, "source_session": key.session,
    });
    conn.execute(
        "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
        params![
            mc_db::metadata_keys::move_in::fence_key(&key.harness, &key.session),
            fence.to_string()
        ],
    )
    .unwrap();
}

fn seed_index(f: &Fixture, conn: &mut Connection) {
    let transcript = f.client.entries.lock().unwrap();
    super::super::super::messages::index(conn, &f.key.harness, &f.key.session, &transcript)
        .unwrap();
}

fn index_rows(conn: &Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
    [
        "message_history_fts",
        "message_fts_rowid_map",
        "message_history_source",
        "message_history_index",
    ]
    .iter()
    .map(|table| {
        let mut query = conn
            .prepare(&format!("SELECT rowid,* FROM {table} ORDER BY rowid"))
            .unwrap();
        let cols = query.column_count();
        query
            .query_map([], |row| (0..cols).map(|i| row.get(i)).collect())
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    })
    .collect()
}

#[tokio::test]
async fn parked_move_revert_notice_truncates_nothing() {
    let f = Fixture::new(6);
    let mut conn = Connection::open(&f.path).unwrap();
    seed_index(&f, &mut conn);
    let before = index_rows(&conn);
    assert!(before.iter().all(|table| !table.is_empty()));
    moving(&conn, &f.key);

    // Call the index batch directly to exercise the check inside truncation.
    let result = index_batch(
        f.client.as_ref(),
        &mut conn,
        &Default::default(),
        &f.key,
        &mut f.client.mark(Some(3)),
        &mut Activity::default(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        index_rows(&conn),
        before,
        "the parked old name was truncated"
    );
    assert!(matches!(result, Progress::Stopped(LocalMoveHold::Moving)));
}

#[tokio::test]
async fn parked_move_does_not_publish_already_indexed_activity() {
    let f = Fixture::new(6);
    let mut conn = Connection::open(&f.path).unwrap();
    seed_index(&f, &mut conn);
    moving(&conn, &f.key);
    let mut mark = f.client.mark(None);
    mark.entries = Arc::new(f.client.entries.lock().unwrap().clone());
    let mut activity = Activity::default();
    let result = index_batch(
        f.client.as_ref(),
        &mut conn,
        &Default::default(),
        &f.key,
        &mut mark,
        &mut activity,
        false,
    )
    .await
    .unwrap();
    assert!(matches!(result, Progress::Indexed(false)));
    assert_eq!(activity.newest, Some(6));

    let result = activity
        .publish(&mut conn, &f.key, false, Instant::now())
        .unwrap();
    assert_eq!(
        last_active(&conn, &f.key),
        None,
        "the parked old name's activity was published"
    );
    assert!(matches!(result, Progress::Stopped(LocalMoveHold::Moving)));
}

#[tokio::test]
async fn a_move_that_starts_during_a_sealed_read_prevents_the_skip_write() {
    let f = Fixture::new(4);
    let mut error = ClientError::refused("sealed_part_unreadable", "missing part");
    error.detail = Some(serde_json::json!({"through":2,"reason":"missing"}));
    f.client.sealed.lock().unwrap().push((1..=2, error));
    let pause = Arc::new(tokio::sync::Semaphore::new(0));
    *f.client.pause.lock().unwrap() = Some(pause.clone());
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    f.client.started.notified().await;
    let conn = Connection::open(&f.path).unwrap();
    moving(&conn, &f.key);
    pause.add_permits(1);
    worker.idle(&f.key).await.unwrap();
    assert_eq!(f.client.reads.load(Ordering::SeqCst), 1);
    f.assert_rows(0);
    assert!(search_gaps::read(&conn, &f.key.session).unwrap().is_empty());
}

#[tokio::test]
async fn held_move_notice_skips_runner_read_and_write_transaction() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    thread_local! {
        static IMMEDIATE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    let f = Fixture::new(4);
    let mut conn = Connection::open(&f.path).unwrap();
    moving(&conn, &f.key);
    IMMEDIATE.set(0);
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(|event: TraceEvent<'_>| {
            if matches!(event, TraceEvent::Stmt(stmt, _) if stmt.sql().trim() == "BEGIN IMMEDIATE")
            {
                IMMEDIATE.set(IMMEDIATE.get() + 1);
            }
        }),
    )
    .unwrap();

    let result = batch(
        f.client.as_ref(),
        &mut conn,
        &Default::default(),
        &f.key,
        &mut f.client.mark(None),
        &mut Activity::default(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        (f.client.reads.load(Ordering::SeqCst), IMMEDIATE.get()),
        (0, 0),
        "a held notice reached the runner or the write lock"
    );
    assert!(matches!(result, Progress::Stopped(LocalMoveHold::Moving)));
}
