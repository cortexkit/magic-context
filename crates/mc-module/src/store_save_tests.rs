//! What one save of a chat's state writes to `sessions.db`.

use super::*;

/// Count the rows of `table` a save inserts, updates and deletes from now
/// on, through triggers added on a connection of the test's own.
fn count_rows(conn: &Connection, table: &str) {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS row_writes (what TEXT NOT NULL);
         CREATE TRIGGER count_insert_{table} AFTER INSERT ON {table} BEGIN INSERT INTO row_writes VALUES ('insert {table}'); END;
         CREATE TRIGGER count_update_{table} AFTER UPDATE ON {table} BEGIN INSERT INTO row_writes VALUES ('update {table}'); END;
         CREATE TRIGGER count_delete_{table} AFTER DELETE ON {table} BEGIN INSERT INTO row_writes VALUES ('delete {table}'); END;"
    ))
    .unwrap();
}

/// The row writes counted since the last call.
fn take_rows(conn: &Connection) -> Vec<String> {
    let rows = conn
        .prepare("SELECT what FROM row_writes ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    conn.execute_batch("DELETE FROM row_writes").unwrap();
    rows
}

fn with_head(text: &str, version: u64) -> Durable {
    Durable {
        version,
        baseline: Some(Arc::new(Baseline {
            m0: text.repeat(1_000).into(),
            ..Baseline::default()
        })),
        ..Durable::default()
    }
}

#[test]
fn a_save_writes_only_the_text_references_that_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = Store::open(&path).unwrap();
    let key = SessionRef::new("runner", "pi", "one");
    store.save(&key, &with_head("old history ", 1)).unwrap();
    let conn = Connection::open(&path).unwrap();
    count_rows(&conn, "state_text_refs");

    let same_head = with_head("old history ", 2);
    store.save(&key, &same_head).unwrap();
    assert_eq!(take_rows(&conn), Vec::<String>::new());
    assert_eq!(store.load(&key), Some(same_head));

    let new_head = with_head("new history ", 3);
    store.save(&key, &new_head).unwrap();
    assert_eq!(
        take_rows(&conn),
        ["insert state_text_refs", "delete state_text_refs"]
    );
    assert_eq!(store.load(&key), Some(new_head));
    let texts: i64 = conn
        .query_row("SELECT count(*) FROM state_texts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(texts, 1, "the text no chat refers to any more is gone");
}

/// A decision record only the apps read must not keep a chat's state from
/// being saved with it, and is written by the next save instead.
#[test]
fn a_state_is_saved_although_its_view_decisions_cannot_be() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = Store::open(&path).unwrap();
    let key = SessionRef::new("runner", "pi", "one");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TRIGGER refuse_decision BEFORE INSERT ON view_decisions BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
    let record = serde_json::json!({"view_version": 1, "at_ms": crate::app_read::now_ms(), "status": "offered"});
    let writes = [(DecisionWrite::Offered, &record)];
    let state = with_head("a history ", 1);
    let decided = store.save_with_decisions(&key, &state, &writes).unwrap();
    assert!(decided.unwrap_err().contains("injected"));
    assert_eq!(store.load(&key), Some(state.clone()));
    assert!(store.app_decisions(&key).is_empty());

    // The state is stored already: only the decision is left to write.
    conn.execute_batch("DROP TRIGGER refuse_decision").unwrap();
    store
        .save_with_decisions(&key, &state, &writes)
        .unwrap()
        .unwrap();
    assert_eq!(store.app_decisions(&key), [record]);
}

/// A panic while one chat's state is saved holds every lock of the store. The
/// other chats are saved as before, and so is that chat's next state.
#[test]
fn a_panic_in_one_chats_save_leaves_the_other_chats_saved() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("sessions.db")).unwrap();
    let one = SessionRef::new("runner", "pi", "one");
    let two = SessionRef::new("runner", "pi", "two");
    let head = with_head("shared history ", 1);
    store.save(&one, &head).unwrap();
    BEFORE_SAVE.set(Some(Box::new(|_| panic!("the save of one chat"))));
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.save(&one, &with_head("shared history ", 2))
    }));
    assert!(ended.is_err());
    assert!(store.last_saved.is_poisoned() && store.text_cache.is_poisoned());

    store.save(&two, &head).unwrap();
    assert_eq!(store.load(&two), Some(head));
    let newer = with_head("newer history ", 3);
    store.save(&one, &newer).unwrap();
    assert_eq!(store.load(&one), Some(newer));
    assert!(!store.last_saved.is_poisoned() && !store.text_cache.is_poisoned());
    store.clear_session(&two).unwrap();
}
