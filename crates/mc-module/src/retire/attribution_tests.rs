//! The one-time attribution pass.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{seed_row, store, HARNESS};
use super::support_tests::{keep_state, listed, Scripted, TestHost};
use crate::retire::attribution;
use crate::retire::rows::Role;
use crate::retire::wire::{ListedSession, SessionsPage, SESSIONS_PAGES};

const RUNNER: &str = "thalamus-harness";

fn page(sessions: Vec<ListedSession>, next: Option<&str>) -> Result<SessionsPage, String> {
    Ok(SessionsPage {
        sessions,
        next_cursor: next.map(str::to_owned),
    })
}

/// Give `context.db` a summary of the session, so this computer holds it.
fn hold(conn: &Connection, session: &str) {
    seed_row(conn, "compartments", session, HARNESS, 1).unwrap();
}

fn recorded(host: &TestHost) -> Vec<(String, String, String, String)> {
    host.conn
        .lock()
        .unwrap()
        .prepare("SELECT runner, session, agent_id, role FROM session_agent ORDER BY session")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn done(host: &TestHost) -> bool {
    host.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key = 'retire_session_agent_attributed')",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn the_pass_records_only_sessions_held_here_and_follows_pages() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    for session in [
        "held",
        "context-only",
        "runnerless-one",
        "runnerless-two",
        "runnerless-none",
    ] {
        hold(&conn, session);
    }
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, "held"));
    keep_state(
        &host.store,
        &SessionRef::new(RUNNER, HARNESS, "runnerless-one"),
    );
    keep_state(
        &host.store,
        &SessionRef::new(RUNNER, HARNESS, "runnerless-two"),
    );
    keep_state(
        &host.store,
        &SessionRef::new("broca", HARNESS, "runnerless-two"),
    );
    let registry = Arc::new(Scripted::default());
    *registry.fleet.lock().unwrap() = Some(Ok(vec!["agent-a".into()]));
    let mut delegated = listed(Some(RUNNER), HARNESS, "context-only");
    delegated.role = Role::Delegated;
    let no_session = ListedSession {
        session: None,
        ..listed(Some(RUNNER), HARNESS, "x")
    };
    let no_harness = ListedSession {
        harness: None,
        ..listed(Some(RUNNER), HARNESS, "held")
    };
    registry.page(
        "agent-a",
        None,
        page(
            vec![
                listed(Some(RUNNER), HARNESS, "held"),
                no_session,
                no_harness,
            ],
            Some("c1"),
        ),
    );
    registry.page(
        "agent-a",
        Some("c1"),
        page(
            vec![
                delegated,
                listed(Some(RUNNER), HARNESS, "not-held"),
                listed(None, HARNESS, "runnerless-one"),
                listed(None, HARNESS, "runnerless-two"),
                listed(None, HARNESS, "runnerless-none"),
                listed(None, HARNESS, "runnerless-absent"),
                listed(Some(""), HARNESS, "held"),
            ],
            None,
        ),
    );
    let stats = attribution::run(&registry, &host).await.unwrap();
    assert_eq!(
        recorded(&host),
        [
            (
                RUNNER.into(),
                "context-only".into(),
                "agent-a".into(),
                "delegated".into()
            ),
            (
                RUNNER.into(),
                "held".into(),
                "agent-a".into(),
                "head".into()
            ),
            // Held only in context.db: recorded under no runner.
            (
                "".into(),
                "runnerless-none".into(),
                "agent-a".into(),
                "head".into()
            ),
            (
                RUNNER.into(),
                "runnerless-one".into(),
                "agent-a".into(),
                "head".into()
            ),
        ]
    );
    // The null-session, null-harness, two-runner and empty-runner rows;
    // the runnerless binding held nowhere is not recorded either.
    assert_eq!(stats.unmatched, 4);
    assert_eq!(stats.failed_agents, 0);
    assert!(done(&host));
    // Once done, a later start asks nothing.
    let calls = registry.calls.load(Ordering::SeqCst);
    assert!(attribution::run(&registry, &host).await.is_none());
    assert_eq!(registry.calls.load(Ordering::SeqCst), calls);
}

#[tokio::test]
async fn agents_named_by_the_modules_own_rows_are_asked_too() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    hold(&conn, "s1");
    conn.execute(
        "INSERT INTO memory_observations (content, session_id, agent_id, created_at) VALUES ('x', 's1', 'agent-retired-before', 1)",
        [],
    )
    .unwrap();
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let registry = Arc::new(Scripted::default());
    registry.page(
        "agent-retired-before",
        None,
        page(vec![listed(Some(RUNNER), HARNESS, "s1")], None),
    );
    attribution::run(&registry, &host).await.unwrap();
    assert_eq!(recorded(&host)[0].2, "agent-retired-before");
}

#[tokio::test]
async fn a_failing_agent_leaves_the_pass_to_run_again() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    hold(&conn, "s1");
    hold(&conn, "s2");
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let registry = Arc::new(Scripted::default());
    *registry.fleet.lock().unwrap() = Some(Ok(vec![
        "looping".into(),
        "fine".into(),
        "endless".into(),
        "broken".into(),
    ]));
    // A cursor that comes back again.
    registry.page(
        "looping",
        None,
        page(vec![listed(Some(RUNNER), HARNESS, "s2")], Some("c")),
    );
    registry.page("looping", Some("c"), page(vec![], Some("c")));
    // A list longer than the page bound.
    registry.page("endless", None, page(vec![], Some("0")));
    for n in 0..SESSIONS_PAGES {
        let next = (n + 1).to_string();
        registry.page("endless", Some(&n.to_string()), page(vec![], Some(&next)));
    }
    // An answer that does not decode.
    registry.page("broken", None, Err("the answer does not decode".into()));
    registry.page(
        "fine",
        None,
        page(vec![listed(Some(RUNNER), HARNESS, "s1")], None),
    );
    let stats = attribution::run(&registry, &host).await.unwrap();
    assert_eq!(stats.failed_agents, 3);
    // The agent that answered is recorded; nothing of the failed ones.
    assert_eq!(recorded(&host).len(), 1);
    assert_eq!(recorded(&host)[0].2, "fine");
    assert!(!done(&host));

    // A failed fleet read records nothing and leaves the pass for later.
    *registry.fleet.lock().unwrap() = Some(Err("no answer".into()));
    assert!(attribution::run(&registry, &host).await.is_none());
    assert!(!done(&host));
}

/// Completion is recorded under the store's random retire id: after a
/// rollback to 113 and an upgrade, the pass runs again, even when the
/// upgrade happens in the same millisecond as the first one (the reviewer's
/// case, made certain here by giving both the same applied time).
#[tokio::test]
async fn a_rollback_and_upgrade_in_the_same_millisecond_run_the_pass_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let conn = store(dir.path());
    hold(&conn, "s1");
    let applied: i64 = conn
        .query_row(
            "SELECT applied_at FROM schema_migrations WHERE version = 114",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let registry = Arc::new(Scripted::default());
    *registry.fleet.lock().unwrap() = Some(Ok(vec!["agent-a".into()]));
    registry.page(
        "agent-a",
        None,
        page(vec![listed(Some(RUNNER), HARNESS, "s1")], None),
    );
    attribution::run(&registry, &host).await.unwrap();
    assert!(done(&host));
    drop(host);

    crate::context_db::rollback_context_114(&path).unwrap();
    drop(crate::context_db::ContextDb::open(&path).unwrap());
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE schema_migrations SET applied_at = ?1 WHERE version = 114",
        [applied],
    )
    .unwrap();
    let host = Arc::new(TestHost::new(conn, dir.path()));
    assert!(recorded(&host).is_empty());
    assert!(!done(&host));
    attribution::run(&registry, &host).await.unwrap();
    assert_eq!(recorded(&host).len(), 1);
}

/// 30,000 stored sessions of 40 agents: one fleet read and two pages per
/// agent, all recorded, in the background.
#[tokio::test]
async fn the_pass_over_30000_sessions_and_40_agents() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 29999)
         INSERT INTO compartments (session_id, harness, sequence, start_message, end_message, title, content, created_at)
         SELECT 'ses_' || i, ?1, 1, 0, 9, 'Work', 'Summary', 1 FROM n",
        params![HARNESS],
    )
    .unwrap();
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let registry = Arc::new(Scripted::default());
    let agents: Vec<String> = (0..40).map(|agent| format!("agent-{agent:02}")).collect();
    *registry.fleet.lock().unwrap() = Some(Ok(agents.clone()));
    for (index, agent) in agents.iter().enumerate() {
        let sessions: Vec<ListedSession> = (0..750)
            .map(|n| listed(Some(RUNNER), HARNESS, &format!("ses_{}", index * 750 + n)))
            .collect();
        registry.page(agent, None, page(sessions[..500].to_vec(), Some("next")));
        registry.page(agent, Some("next"), page(sessions[500..].to_vec(), None));
    }
    let started = Instant::now();
    let stats = attribution::run(&registry, &host).await.unwrap();
    let elapsed = started.elapsed();
    eprintln!(
        "Attribution pass: {} sessions of {} agents recorded in {elapsed:?} with {} Entorhinal calls",
        stats.recorded, stats.agents, stats.calls
    );
    assert_eq!(stats.recorded, 30_000);
    assert_eq!(stats.calls, 81);
    assert_eq!(registry.calls.load(Ordering::SeqCst), 81);
}

/// A chat held only in `context.db`, recorded under no runner, is deleted
/// with its agent; a Setup of it under a real runner while it is still
/// recorded re-keys the one row; once deleted, it is never recorded for that
/// agent again under any runner.
#[test]
fn a_context_only_chat_is_one_row_rekeyed_by_setup_and_never_recorded_again_once_deleted() {
    use crate::retire::rows::{self, Row};
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    hold(&conn, "ctx");
    assert!(rows::insert_context_only(&conn, HARNESS, "ctx", "agent-a", Role::Head, 1).unwrap());
    // Only once per harness and id.
    assert!(!rows::insert_context_only(&conn, HARNESS, "ctx", "agent-a", Role::Head, 1).unwrap());
    let setup = |runner: &str| Row {
        session: SessionRef::new(runner, HARNESS, "ctx"),
        agent_id: "agent-a".into(),
        role: Role::Head,
    };
    // An empty runner from a Setup or a move is refused.
    assert!(!rows::insert(&conn, &setup(""), 2).unwrap());
    assert!(!rows::insert(&conn, &setup("  "), 2).unwrap());
    // A Setup under a real runner re-keys the one row.
    assert!(rows::insert(&conn, &setup(RUNNER), 2).unwrap());
    let all = |conn: &Connection| -> Vec<(String, String)> {
        conn.prepare("SELECT runner, state FROM session_agent ORDER BY runner")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(all(&conn), [(RUNNER.to_owned(), "recorded".to_owned())]);

    // Deleted under no runner: no Setup records it for the agent again.
    std::fs::create_dir_all(dir.path().join("second")).unwrap();
    let conn2 = store(&dir.path().join("second"));
    hold(&conn2, "ctx");
    rows::insert_context_only(&conn2, HARNESS, "ctx", "agent-a", Role::Head, 1).unwrap();
    let key = SessionRef::new("", HARNESS, "ctx");
    assert!(rows::begin_delete(&conn2, &key, "agent-a", 2, 3).unwrap());
    rows::finish_delete(&conn2, &key, "agent-a", 4).unwrap();
    for runner in [RUNNER, "broca"] {
        assert!(
            !rows::insert(&conn2, &setup(runner), 5).unwrap(),
            "{runner}"
        );
    }
    assert_eq!(all(&conn2), [(String::new(), "deleted".to_owned())]);
}

/// The reviewer's runnerless context-only chat: attributed under no runner
/// and deleted with its agent.
#[tokio::test(start_paused = true)]
async fn a_runnerless_context_only_chat_is_attributed_and_deleted() {
    use crate::retire::wire::Resolution;
    use crate::retire::{Retire, REPEAT_AFTER};
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    hold(&conn, "ctx");
    seed_row(&conn, "source_contents", "ctx", HARNESS, 1).unwrap();
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let registry = Arc::new(Scripted::default());
    *registry.fleet.lock().unwrap() = Some(Ok(vec!["agent-a".into()]));
    registry.page(
        "agent-a",
        None,
        page(vec![listed(None, HARNESS, "ctx")], None),
    );
    attribution::run(&registry, &host).await.unwrap();
    assert_eq!(
        recorded(&host),
        [("".into(), "ctx".into(), "agent-a".into(), "head".into())]
    );
    registry.answer("agent-a", [Resolution::Deleted, Resolution::Deleted]);
    let retire = Retire::new(Arc::clone(&registry), Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    retire.step().await;
    let conn = host.conn.lock().unwrap();
    for table in ["compartments", "source_contents"] {
        let left: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE session_id = 'ctx'"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "{table}");
    }
    let state: String = conn
        .query_row(
            "SELECT state FROM session_agent WHERE session = 'ctx'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "deleted");
}
