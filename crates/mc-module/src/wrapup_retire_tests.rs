//! A retired chat does no session work, including what the wrap-up retry
//! timer and the summarizer status start, and what they stored for the chat
//! is deleted with it.

use super::*;
use crate::retire::Host as _;
use rusqlite::Connection;

const AGENT: &str = "agent-retired-wrapup";

/// The chat's saved state as `sessions.db` stores it.
fn stored_state(f: &Fixture) -> Option<Vec<u8>> {
    let key = f.key();
    let conn = Connection::open(&f.store.path).unwrap();
    conn.query_row(
        "SELECT CAST(state AS BLOB) FROM sessions WHERE runner = ?1 AND harness = ?2 AND session = ?3",
        [&key.runner, &key.harness, &key.session],
        |row| row.get(0),
    )
    .ok()
}

/// The store's file after a checkpoint that empties its write-ahead log.
fn file_bytes(path: &std::path::Path) -> Vec<u8> {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    drop(conn);
    std::fs::read(path).unwrap()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Move the paused clock to `ms` after the fixture's epoch and let every
/// task that wakes run. The fixture's own `at` waits on the chat's worker,
/// which a retire has stopped.
async fn advance_to(f: &Fixture, ms: i64) {
    let delay = u64::try_from(ms - f.script.at_ms()).expect("move the clock forward");
    tokio::time::advance(Duration::from_millis(delay)).await;
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}
/// Rows of every table of the store at `path` with a text value that names
/// `session`, by table. Left out: the retire's own records of the chat id
/// (`retire_chats`, which keeps the id closed, and `session_agent`, the
/// agent its Setup named, written once and kept), and `attribution_facts`,
/// the ids of the child sessions a summary started (no chat text), which
/// belong to no session and are kept for usage accounting.
fn rows_naming(path: &std::path::Path, session: &str) -> Vec<(String, i64)> {
    let conn = Connection::open(path).unwrap();
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table'
               AND name NOT LIKE 'sqlite_%' AND name NOT IN ('retire_chats', 'session_agent', 'attribution_facts')
               AND sql NOT LIKE 'CREATE VIRTUAL TABLE%'",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut found = Vec::new();
    for table in tables {
        let columns: Vec<String> = conn
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let test = columns
            .iter()
            .map(|column| format!("instr(CAST(\"{column}\" AS TEXT), ?1) > 0"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let count: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM \"{table}\" WHERE {test}"),
                [session],
                |row| row.get(0),
            )
            .unwrap();
        if count > 0 {
            found.push((table, count));
        }
    }
    let texts: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_history_fts WHERE session_id = ?1",
            [session],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if texts > 0 {
        found.push(("message_history_fts".into(), texts));
    }
    found
}

#[tokio::test(start_paused = true)]
async fn a_wrapup_waiting_on_its_retry_timer_does_nothing_once_its_agent_is_retired_and_goes_with_the_chat(
) {
    let mut f = Fixture::new(Mode::Failed).await;
    f.route.agent_id = Some(AGENT.into());
    let module = f.start().await;
    f.command(&module).await;
    // The wrap-up failed and waits on its retry timer; the chat's saved
    // state carries the retry and the summarizer status.
    let sends = f.sends();
    assert!(!sends.is_empty());
    let saved = f.saved();
    let deadline = saved.wrapup_retry.as_ref().unwrap().next().unwrap();
    assert_eq!(deadline.at_ms, EPOCH + MS_PER_MINUTE);
    assert!(saved.summarizer_status.is_some());
    let state = stored_state(&f).expect("the chat's state is saved");
    let session = f.key().session.clone();
    let retire = module.retire().unwrap();

    // The retire holds the chat and stops its work, as a round does before
    // it decides; then the retry's time comes and goes.
    assert!(retire.host.hold_deciding(&session));
    retire.host.stop(&session).await;
    f.mode(Mode::Publish);
    advance_to(&f, MS_PER_MINUTE + 1).await;
    assert_eq!(f.sends(), sends, "a wrap-up ran for a retired chat");
    assert_eq!(
        stored_state(&f).as_deref(),
        Some(state.as_slice()),
        "state was saved for a retired chat"
    );

    // The delete. Let the paused clock run on its own for the delete's
    // waits: nothing of the chat is left that a timer could start.
    retire.host.release(&session);
    drop(std::mem::replace(
        &mut f._clock,
        std::sync::mpsc::channel().0,
    ));
    let sessions_path = f.store.path.clone();
    let window = &state[state.len() / 2..(state.len() / 2 + 32).min(state.len())];
    assert!(
        contains(&file_bytes(&sessions_path), window),
        "the check below can find the stored state"
    );
    let done = crate::retire::tests::support_tests::delete_recorded(&retire, AGENT).await;
    assert_eq!(done, [Ok(crate::retire::Done::Deleted)]);
    advance_to(&f, 2 * MS_PER_MINUTE + 1).await;
    assert_eq!(f.sends(), sends, "a wrap-up ran after the delete");

    // Nothing of the chat is left: no saved state, no row that names it in
    // either store, and not the bytes of its stored state.
    assert!(stored_state(&f).is_none());
    assert!(f.store.load(f.key()).is_none());
    assert_eq!(rows_naming(&sessions_path, &session), []);
    // What stays has to outlive the chat: its side chat still waits to be
    // deleted at the runner, and the mark stops a result that comes late.
    assert_eq!(
        rows_naming(&f.db, &session),
        [
            ("side_chat_releases".to_owned(), 1),
            ("side_chat_deletion_generations".to_owned(), 1)
        ]
    );
    assert!(!contains(&file_bytes(&sessions_path), window));
}
