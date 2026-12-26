//! What handing a view to the runner writes to `sessions.db`.

use super::*;

/// A session with a store whose old tool outputs a view can drop, and a
/// connection that counts the writes of the chat's state from now on.
fn saving_session(
    dir: &ScratchDir,
) -> (
    Session,
    Client,
    Settings,
    Arc<crate::store::Store>,
    rusqlite::Connection,
) {
    let (mut session, client, settings) = refusal_fixture();
    let store = Arc::new(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap());
    session.set_store(Some(Arc::clone(&store)));
    let conn = rusqlite::Connection::open(&store.path).unwrap();
    conn.execute_batch(
        "CREATE TABLE state_writes (state TEXT NOT NULL);
         CREATE TRIGGER count_state_insert AFTER INSERT ON sessions BEGIN INSERT INTO state_writes VALUES (new.state); END;
         CREATE TRIGGER count_state_update AFTER UPDATE ON sessions BEGIN INSERT INTO state_writes VALUES (new.state); END;",
    )
    .unwrap();
    (session, client, settings, store, conn)
}

fn state_writes(conn: &rusqlite::Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM state_writes", [], |row| row.get(0))
        .unwrap()
}

/// The state is saved before the view goes out. The runner's acceptance
/// changes the session, but nothing of what is saved, so the save that ends
/// the job writes nothing.
#[tokio::test]
async fn an_accepted_view_writes_the_chats_state_once() {
    let dir = scratch_dir("view-save");
    let (mut session, client, settings, store, conn) = saving_session(&dir);
    let (view, _) = session.build(&settings, None, false, None);
    assert!(session.publish(&client, view.unwrap()).await);
    assert!(session.unconfirmed[0].accepted);
    assert_eq!(state_writes(&conn), 1, "saved before the view went out");

    store.save(session.key(), &session.durable()).unwrap();
    assert_eq!(state_writes(&conn), 1, "the same text was written again");

    session.keep_requested = !session.keep_requested;
    store.save(session.key(), &session.durable()).unwrap();
    assert_eq!(state_writes(&conn), 2, "a state that changed is written");
    assert_eq!(
        store.load(session.key()).unwrap().keep_requested,
        session.keep_requested
    );

    // Whatever takes the row away also ends what the store knows of it.
    store.clear_session(session.key()).unwrap();
    store.save(session.key(), &session.durable()).unwrap();
    assert_eq!(state_writes(&conn), 3);
}
