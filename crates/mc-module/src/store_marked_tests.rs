use super::*;

#[test]
fn released_session_steps_keep_their_classifications() {
    let released = include_str!("../testdata/released-session-steps.txt");
    let mut actual: String = (1..=8)
        .map(|version| format!("{version} needed\n"))
        .collect();
    for migration in MIGRATIONS {
        let word = match migration.step.harmless {
            None => "needed",
            Some(reason) => {
                assert!(!reason.trim().is_empty(), "harmless steps need a reason");
                "harmless"
            }
        };
        actual.push_str(&format!("{} {word}\n", migration.step.version));
    }
    assert_eq!(
        actual, released,
        "record new steps without reclassifying released ones"
    );
    assert!(MIGRATIONS
        .windows(2)
        .all(|pair| pair[0].step.version < pair[1].step.version));
}

#[test]
fn session_9_stamps_user_version_and_needed_together() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    drop(Store::open(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "PRAGMA user_version=8;
         DELETE FROM cortexkit_schema_needed;
         CREATE TRIGGER reject_mark BEFORE INSERT ON cortexkit_schema_needed BEGIN
             SELECT RAISE(ABORT, 'cannot write mark');
         END;",
    )
    .unwrap();
    drop(conn);
    let err = Store::open(&path).err().unwrap();
    assert!(err.contains("cannot write mark"), "{err}");
    let conn = Connection::open(&path).unwrap();
    let version = |conn: &Connection| {
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
            .unwrap()
    };
    assert_eq!(version(&conn), 8);
    conn.execute_batch("DROP TRIGGER reject_mark; DROP TABLE cortexkit_schema_needed;")
        .unwrap();
    drop(conn);

    drop(Store::open(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    assert_eq!(version(&conn), SCHEMA_VERSION);
    let needed: u32 = conn
        .query_row(
            "SELECT version FROM cortexkit_schema_needed WHERE namespace = 'sessions'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(needed, 9);
}

#[test]
fn an_ahead_store_serves_chats_but_no_restore_and_no_offline_move() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    drop(Store::open(&path).unwrap());
    let ahead = SCHEMA_VERSION + 1;
    Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", ahead)
        .unwrap();

    // Both write rows of other stores through this build's columns.
    for refused in [Store::open_for_restore(&path), Store::open_for_move(&path)] {
        let error = refused.err().unwrap();
        assert!(error.contains("store_too_new"), "{error}");
    }
    assert_eq!(Store::open(&path).unwrap().found_schema_version, ahead);
}
