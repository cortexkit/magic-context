use super::*;

const SECOND: &str = "1123456789abcdef0123456789abcdef";

async fn with_ahead_sessions(machine: Machine) -> Machine {
    let path = machine.dir.path().join("sessions.db");
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("ALTER TABLE sessions ADD COLUMN future_data TEXT;")
        .unwrap();
    conn.pragma_update(None, "user_version", crate::store::SCHEMA_VERSION + 1)
        .unwrap();
    drop(conn);
    machine.restart().await
}

async fn with_ahead_context(machine: Machine) -> Machine {
    machine.conn().execute(
        "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, 'future', 0)",
        [crate::context_db::SCHEMA_VERSION + 1],
    ).unwrap();
    machine.restart().await
}

#[tokio::test]
async fn ahead_sessions_refuse_prepare_but_allow_release_of_an_exported_move() {
    let (a, b) = machines(&["s1", "s2"]);
    seed(&a.conn(), "s1", PROJECT);
    seed(&a.conn(), "s2", PROJECT);
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();
    let a = with_ahead_sessions(a).await;
    a.shared
        .ready_participants
        .lock()
        .unwrap()
        .push(RUNNER.into());
    let describe = a.call("agent_data.describe", json!({})).await.unwrap();
    assert!(describe["ref_kinds"]
        .as_array()
        .unwrap()
        .contains(&json!("pi-session")));

    let refused = a.op("prepare", SECOND, &["s2"]).await.unwrap_err();
    assert_eq!(refused.code.as_str(), "unavailable");
    assert!(refused
        .message
        .contains("incompatible_version: sessions.db"));
    assert_eq!(a.status(SECOND).await, "none");
    assert_eq!(a.moving("s2"), None);

    a.release(CUT, &["s1"], "machine-b").await;
    b.op("activate", CUT, &["s1"]).await.unwrap();
    assert_eq!(a.status(CUT).await, "released");
    assert_eq!(b.status(CUT).await, "activated");
}

#[tokio::test]
async fn ahead_context_still_declares_its_kinds_but_refuses_a_move() {
    let (a, _) = machines(&["s1"]);
    a.shared
        .ready_participants
        .lock()
        .unwrap()
        .push(RUNNER.into());
    let a = with_ahead_context(a).await;
    let describe = a.call("agent_data.describe", json!({})).await.unwrap();
    assert!(describe["ref_kinds"]
        .as_array()
        .unwrap()
        .contains(&json!("pi-session")));
    let refused = a.op("prepare", CUT, &["s1"]).await.unwrap_err();
    assert!(refused.message.contains("incompatible_version: mc.db"));
    assert_eq!(a.status(CUT).await, "none");
}

#[tokio::test]
async fn ahead_sessions_refuse_import_and_activation_but_allow_abort_and_receipt_replay() {
    const THIRD: &str = "2123456789abcdef0123456789abcdef";
    let (a, b) = machines(&["s1", "s2", "s3"]);
    for session in ["s1", "s2", "s3"] {
        seed(&a.conn(), session, PROJECT);
    }
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();
    a.release(CUT, &["s1"], "machine-b").await;
    let activated = b.op("activate", CUT, &["s1"]).await.unwrap();
    a.send_out(SECOND, &["s2"]).await;
    b.op("import", SECOND, &["s2"]).await.unwrap();
    a.send_out(THIRD, &["s3"]).await;
    let b = with_ahead_sessions(b).await;

    let import = b.op("import", THIRD, &["s3"]).await.unwrap_err();
    assert_eq!(import.code.as_str(), "incompatible_version");
    assert!(import.message.contains("sessions.db"));
    assert_eq!(b.status(THIRD).await, "none");
    assert_eq!(b.moving("s3"), None);
    assert!(!source::cut_folder(&b.db, THIRD).exists());

    let activate = b.op("activate", SECOND, &["s2"]).await.unwrap_err();
    assert_eq!(activate.code.as_str(), "unavailable");
    assert!(activate
        .message
        .contains("incompatible_version: sessions.db"));
    assert_eq!(b.status(SECOND).await, "imported");
    assert_eq!(b.moving("s2").unwrap().1, MovingState::Staged);

    b.op("abort", SECOND, &["s2"]).await.unwrap();
    assert_eq!(b.moving("s2"), None);
    assert_eq!(b.op("activate", CUT, &["s1"]).await.unwrap(), activated);
}

#[tokio::test]
async fn an_ahead_context_store_takes_no_activation_but_the_move_can_be_aborted() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();
    a.release(CUT, &["s1"], "machine-b").await;
    let b = with_ahead_context(b).await;

    let refused = b.op("activate", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(refused.code.as_str(), "unavailable");
    assert!(refused.message.contains("incompatible_version: mc.db"));
    assert_eq!(b.status(CUT).await, "imported");
    assert_eq!(b.moving("s1").unwrap().1, MovingState::Staged);

    b.op("abort", CUT, &["s1"]).await.unwrap();
    assert_eq!(b.moving("s1"), None);
}
