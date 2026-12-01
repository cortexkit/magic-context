//! The third independent review's probes, each turned into a test of the
//! required result: a store with a table this build does not know, a merge
//! list that contradicts itself, the offline commands, the Engram discard
//! for a chat released by a move or into an archive, the rollback of 114, and the copies of a
//! chat being sent or rescored. (The probe of two serving processes is the
//! serving lock's refusal, in `serving_lock_tests.rs`.)

use std::sync::atomic::Ordering;
use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use super::fixture_tests::{seed_session, store, AGENT, GONE, HARNESS};
use super::support_tests::{keep_state, listed, Scripted, TestHost};
use crate::retire::rows::{self, Role, Row};
use crate::retire::wire::{ListedGone, Resolution, SessionsPage};
use crate::retire::Retire;

const RUNNER: &str = "thalamus-harness";

fn stamp(conn: &Connection, runner: &str, harness: &str, session: &str, agent: &str) {
    rows::insert(
        conn,
        &Row {
            session: SessionRef::new(runner, harness, session),
            agent_id: agent.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
}

/// A retire over a test host, the host, and the folder of its stores.
type Fixture<H> = (
    Arc<Retire<Arc<Scripted>, Arc<H>>>,
    Arc<TestHost>,
    tempfile::TempDir,
);

fn stamped_fixture() -> Fixture<TestHost> {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    stamp(&conn, RUNNER, HARNESS, GONE, AGENT);
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
    let retire = Retire::new(Arc::new(Scripted::default()), Arc::clone(&host));
    (retire, host, dir)
}

fn state(host: &TestHost, session: &str) -> Option<(String, String)> {
    rows::decided(&host.conn.lock().unwrap(), session).unwrap()
}

fn left_stored_for(host: &TestHost, session: &str) -> Option<String> {
    host.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT reason FROM retire_chats WHERE session = ?1 AND state = 'left_stored'",
            [session],
            |row| row.get(0),
        )
        .ok()
}

/// A table this build does not know, named like a full-text index's own
/// tables, leaves the chat stored whole.
#[tokio::test]
async fn a_table_named_like_a_full_text_shadow_table_leaves_the_chat_stored() {
    let (retire, host, _dir) = stamped_fixture();
    host.conn
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TABLE message_history_fts_future (session_id TEXT, body TEXT);
             INSERT INTO message_history_fts_future VALUES ('ses_retired', 'retired secret');",
        )
        .unwrap();
    retire.delete_agent(AGENT).await;
    assert_eq!(
        left_stored_for(&host, GONE).as_deref(),
        Some("unknown_table")
    );
    assert!(host
        .store
        .memory_context(&SessionRef::new(RUNNER, HARNESS, GONE))
        .is_some());
}

/// A table this build does not know that refers to the chat only through
/// another row (a summary's id) leaves the chat stored whole.
#[tokio::test]
async fn a_table_referring_to_the_chat_only_indirectly_leaves_the_chat_stored() {
    let (retire, host, _dir) = stamped_fixture();
    host.conn
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TABLE summary_quotes (compartment_id INTEGER, quote TEXT);
             INSERT INTO summary_quotes
               SELECT id, 'retired secret' FROM compartments WHERE session_id = 'ses_retired' LIMIT 1;",
        )
        .unwrap();
    let log = crate::test_log::capture();
    retire.delete_agent(AGENT).await;
    assert_eq!(
        left_stored_for(&host, GONE).as_deref(),
        Some("unknown_table")
    );
    // The log names the table, so the inventory can name it next.
    assert_eq!(
        log.count("unknown_tables=context.summary_quotes"),
        1,
        "{}",
        log.text()
    );
    let quotes: i64 = host
        .conn
        .lock()
        .unwrap()
        .query_row("SELECT count(*) FROM summary_quotes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(quotes, 1);
}

/// A table of `sessions.db` this build does not know leaves the chat stored
/// too: the chat's state there could be left behind.
#[tokio::test]
async fn a_sessions_store_table_this_build_does_not_know_leaves_the_chat_stored() {
    let (retire, host, dir) = stamped_fixture();
    Connection::open(dir.path().join("sessions.db"))
        .unwrap()
        .execute_batch("CREATE TABLE future_session_notes (runner TEXT, body TEXT);")
        .unwrap();
    retire.delete_agent(AGENT).await;
    assert_eq!(
        left_stored_for(&host, GONE).as_deref(),
        Some("unknown_table")
    );
    assert!(host
        .store
        .memory_context(&SessionRef::new(RUNNER, HARNESS, GONE))
        .is_some());
}

/// The retired agent listed as merged into an agent that is merged back
/// into it: the list contradicts the two `retired` answers and itself, so
/// the round deletes nothing and settles nobody, even for a chat listed
/// only under the loop.
#[tokio::test(start_paused = true)]
async fn a_merge_loop_in_the_list_of_gone_agents_deletes_nothing_and_settles_nobody() {
    const LOOP: &str = "agent-loop";
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    stamp(&conn, RUNNER, HARNESS, "proof-stamp", AGENT);
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
    let registry = Arc::new(Scripted::default());
    registry.answer(AGENT, [Resolution::Deleted]);
    *registry.gone.lock().unwrap() = Some(Ok(vec![
        (AGENT.into(), ListedGone::Merged(LOOP.into())),
        (LOOP.into(), ListedGone::Merged(AGENT.into())),
    ]));
    registry.page(
        AGENT,
        None,
        Ok(SessionsPage {
            sessions: vec![],
            next_cursor: None,
        }),
    );
    registry.page(
        LOOP,
        None,
        Ok(SessionsPage {
            sessions: vec![listed(Some(RUNNER), HARNESS, GONE)],
            next_cursor: None,
        }),
    );
    let retire = Retire::new(Arc::clone(&registry), Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(crate::retire::REPEAT_AFTER).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    retire.step().await;
    assert_eq!(registry.resolves.load(Ordering::SeqCst), 2);
    assert_eq!(state(&host, GONE), None);
    assert_eq!(state(&host, "proof-stamp"), None);
    assert!(!rows::settled(&host.conn.lock().unwrap(), AGENT).unwrap());
}

/// The list's checks alone: a cycle among predecessors, an agent with two
/// fates, and the retired agent listed as merged are contradictions; a
/// chain into the retired agent is not.
#[test]
fn a_list_of_gone_agents_that_contradicts_itself_names_no_predecessor() {
    use crate::retire::merged_into;
    let merged = |into: &str| ListedGone::Merged(into.into());
    let chain = [
        ("b".to_owned(), merged("c")),
        ("c".to_owned(), merged(AGENT)),
    ];
    assert_eq!(merged_into(&chain, AGENT).unwrap(), ["b", "c"]);
    let cycle = [
        ("b".to_owned(), merged("c")),
        ("c".to_owned(), merged("b")),
        ("d".to_owned(), merged(AGENT)),
    ];
    assert!(merged_into(&cycle, AGENT).is_err());
    let two_fates = [
        ("b".to_owned(), merged(AGENT)),
        ("b".to_owned(), ListedGone::Deleted),
    ];
    assert!(merged_into(&two_fates, AGENT).is_err());
    let self_merged = [(AGENT.to_owned(), merged("b"))];
    assert!(merged_into(&self_merged, AGENT).is_err());
}

/// On the row side the same walk: another agent a chat names whose merges,
/// as `agent.resolve` answers them, come back to an agent passed before
/// leaves the chat undecided, and the round deletes nothing more: a chat of
/// the retired agent that comes after it in the round is not deleted either.
#[tokio::test]
async fn a_merge_loop_in_resolve_answers_decides_nothing_for_the_chat() {
    const AFTER: &str = "zz_after_the_loop";
    let (_, host, _dir) = stamped_fixture();
    {
        let conn = host.conn.lock().unwrap();
        stamp(&conn, "broca", HARNESS, GONE, "agent-x");
        assert!(seed_session(&conn, AFTER, HARNESS, 1).is_empty());
        stamp(&conn, RUNNER, HARNESS, AFTER, AGENT);
    }
    let registry = Arc::new(Scripted::default());
    registry.answer("agent-x", [Resolution::Merged("agent-y".into())]);
    registry.answer("agent-y", [Resolution::Merged("agent-x".into())]);
    *registry.gone.lock().unwrap() = Some(Ok(Vec::new()));
    let retire = Retire::new(registry, Arc::clone(&host));
    retire.delete_agent(AGENT).await;
    assert_eq!(state(&host, GONE), None);
    assert_eq!(state(&host, AFTER), None);
    assert!(!rows::settled(&host.conn.lock().unwrap(), AGENT).unwrap());
    // The chat is served again.
    assert!(host.gate.retired(GONE).is_none());
}

/// `ck-mc move-in` and `ck-mc rekey-runner` read the store's record of
/// deleted chats: a chat id being deleted or deleted is refused, with no
/// module running.
#[test]
fn the_offline_commands_refuse_a_chat_id_being_deleted_or_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let conn = store(dir.path());
    assert!(rows::begin_delete(&conn, GONE, AGENT, 1).unwrap());
    assert!(rows::begin_delete(&conn, "ses_done", AGENT, 1).unwrap());
    rows::finish_delete(&conn, "ses_done", 2).unwrap();
    drop(conn);
    for session in [GONE, "ses_done"] {
        let refused = crate::agent_data::refuse_offline(&path, [(HARNESS, session)]).unwrap_err();
        assert!(refused.starts_with("session_moved:"), "{refused}");
        assert!(refused.contains("retired agent"), "{refused}");
    }
    crate::agent_data::refuse_offline(&path, [(HARNESS, "ses_other")]).unwrap();
}

/// A TestHost whose Gate comes from a real move journal.
struct JournalHost {
    inner: Arc<TestHost>,
    journal: Arc<crate::agent_data::Journal>,
}

impl crate::retire::Host for Arc<JournalHost> {
    fn write(&self, job: crate::search::background::ContextJob) -> bool {
        crate::retire::Host::write(&self.inner, job)
    }
    fn frozen(&self, session: &str) -> bool {
        match self.journal.gate().check_moves_session(session) {
            Ok(()) => false,
            Err(gated) => gated.code != crate::agent_data::SESSION_MOVED,
        }
    }
    fn hold_deciding(&self, session: &str) -> bool {
        self.journal.gate().try_hold_deciding(session)
    }
    fn hold(&self, session: &str, state: crate::agent_data::gate::Retired) {
        self.journal.gate().hold_retired(session, state);
    }
    fn release(&self, session: &str) {
        self.journal.gate().release_retired(session);
    }
    fn stop(&self, session: &str) -> crate::retire::Stopped {
        crate::retire::Host::stop(&self.inner, session)
    }
    fn clear_sessions_db(&self, runner: &str, harness: &str, session: &str) -> Result<u64, String> {
        self.inner
            .store
            .clear_session_counted(&SessionRef::new(runner, harness, session))
    }
    fn holders(&self, session: &str) -> Result<Vec<(String, String)>, String> {
        self.inner.store.session_holders(session)
    }
    fn unknown_session_tables(&self) -> Result<Vec<String>, String> {
        self.inner.store.unknown_tables()
    }
    fn discard(&self, session_ref: String) -> crate::retire::Discarding {
        crate::retire::Host::discard(&self.inner, session_ref)
    }
}

/// A retired agent's chat that this computer released, by a move or into
/// an archive, as the move journal records it: its local rows here are
/// deleted, and a `session.discard` is recorded for it. `first` is Engram's
/// answer to the first discard.
async fn released_and_retired(
    archived: bool,
    first: Result<serde_json::Value, crate::client::DoorRefusal>,
) -> Fixture<JournalHost> {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 1).is_empty());
    stamp(&conn, RUNNER, HARNESS, GONE, AGENT);
    let inner = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&inner.store, &SessionRef::new(RUNNER, HARNESS, GONE));
    inner.discard_answers.lock().unwrap().push_back(first);
    let journal = Arc::new(crate::agent_data::Journal::in_memory());
    journal
        .change(|contents| {
            contents.session_mut(RUNNER, HARNESS, GONE).released =
                Some(crate::agent_data::journal::Released {
                    cut: "0123456789abcdef0123456789abcdef".into(),
                    holder: if archived { "archive" } else { "receiver" }.into(),
                    holder_box: None,
                    archive: archived.then(|| {
                        cortexkit_role_agent_data::release::ArchiveId::new(
                            "112233445566778899aabbccddeeff00",
                        )
                        .unwrap()
                    }),
                });
        })
        .unwrap();
    let host = Arc::new(JournalHost {
        inner: Arc::clone(&inner),
        journal,
    });
    let retire = Retire::new(Arc::new(Scripted::default()), host);
    retire.delete_agent(AGENT).await;
    assert_eq!(
        rows::decided(&inner.conn.lock().unwrap(), GONE)
            .unwrap()
            .map(|(state, _)| state)
            .as_deref(),
        Some("deleted"),
        "archived: {archived}"
    );
    (retire, inner, dir)
}

/// A chat this computer released, by a move or into an archive, has its
/// local leftovers deleted and Engram's discard sent. Engram's contract
/// makes that safe: on the computer that released the chat the call clears
/// only this computer's local copy and makes no cloud request, so it cannot
/// reach the receiver's stream or change the archive, which still restores
/// elsewhere.
#[tokio::test]
async fn a_discard_is_sent_for_a_chat_released_by_a_move_or_into_an_archive() {
    for archived in [false, true] {
        let (retire, inner, _dir) =
            released_and_retired(archived, Ok(serde_json::json!({"floor": 9}))).await;
        retire.discard_pending().await;
        assert_eq!(
            *inner.discarded.lock().unwrap(),
            [crate::retire::engram_ref(RUNNER, HARNESS, GONE)],
            "archived: {archived}"
        );
        assert!(rows::pending_discards(&inner.conn.lock().unwrap())
            .unwrap()
            .is_empty());
    }
}

/// While the move is still in flight, or before the archive's release,
/// Engram answers `trim_cut_reserved`: the discard stays pending and is
/// asked again at a later check, as for any other chat.
#[tokio::test]
async fn a_released_chats_discard_refused_for_an_unreleased_cut_is_asked_again_later() {
    for archived in [false, true] {
        let refused = crate::client::DoorRefusal {
            code: "trim_cut_reserved".into(),
            message: "trim_cut_reserved".into(),
            detail: None,
        };
        let (retire, inner, _dir) = released_and_retired(archived, Err(refused)).await;
        retire.discard_pending().await;
        let pending = rows::pending_discards(&inner.conn.lock().unwrap()).unwrap();
        assert_eq!(
            pending,
            [(
                GONE.to_owned(),
                vec![crate::retire::engram_ref(RUNNER, HARNESS, GONE)]
            )],
            "archived: {archived}"
        );
        retire.discard_pending().await;
        assert_eq!(
            inner.discarded.lock().unwrap().len(),
            2,
            "archived: {archived}"
        );
        assert!(rows::pending_discards(&inner.conn.lock().unwrap())
            .unwrap()
            .is_empty());
    }
}

/// Rollback of 114 refuses, in its check and its run, while a chat is
/// being deleted: it would drop the fence and the only record a later
/// start finishes the delete from.
#[test]
fn rollback_of_114_refuses_while_a_chat_is_being_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 3).is_empty());
    assert!(rows::begin_delete(&conn, GONE, AGENT, 1).unwrap());
    crate::retire::delete::interrupt::after(1);
    assert_eq!(
        crate::retire::delete::delete_session(
            &mut conn,
            crate::retire::delete::Target {
                session: GONE,
                agent: AGENT
            },
        )
        .unwrap_err(),
        "interrupted"
    );
    crate::retire::delete::interrupt::clear();
    drop(conn);
    for give_up in [false, true] {
        let check =
            crate::context_migrations::check_rollback_context_114_with(&path, give_up).unwrap_err();
        assert!(
            check.contains("1 chat(s) of a retired agent are being deleted"),
            "{check}"
        );
        let run = crate::context_migrations::rollback_context_114_with(&path, give_up).unwrap_err();
        assert!(run.contains("being deleted"), "{run}");
    }
    let conn = Connection::open(&path).unwrap();
    assert_eq!(crate::context_db::live_schema_version(&conn).unwrap(), 114);
    assert_eq!(rows::deleting(&conn).unwrap().len(), 1);
    // The fence is still whole.
    assert!(crate::context_migrations::retire_114::missing_fence(&conn)
        .unwrap()
        .is_empty());
}

/// With deleted chats on record, rollback refuses unless the record is
/// given up explicitly; the refusal names the count and what is lost.
#[test]
fn rollback_of_114_with_deleted_chats_on_record_needs_the_record_given_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let conn = store(dir.path());
    for session in [GONE, "ses_done"] {
        assert!(rows::begin_delete(&conn, session, AGENT, 1).unwrap());
        rows::finish_delete(&conn, session, 2).unwrap();
    }
    drop(conn);
    let check = crate::context_migrations::check_rollback_context_114(&path).unwrap_err();
    assert!(
        check.contains("2 chat(s) of a retired agent were deleted"),
        "{check}"
    );
    assert!(check.contains("could then be started again"), "{check}");
    let run = crate::context_migrations::rollback_context_114(&path).unwrap_err();
    assert!(run.contains("--give-up-deleted-record"), "{run}");
    assert_eq!(
        rows::decided(&Connection::open(&path).unwrap(), GONE)
            .unwrap()
            .map(|(state, _)| state)
            .as_deref(),
        Some("deleted")
    );
    crate::context_migrations::check_rollback_context_114_with(&path, true).unwrap();
    crate::context_migrations::rollback_context_114_with(&path, true).unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!(crate::context_db::live_schema_version(&conn).unwrap(), 113);
}

/// No Rust code writes a rescore attempt's reasons (`payload`) but the
/// retire, which clears them: the only other writer is the 0.49 plugin,
/// which cannot open a store above version 105. A Rust writer added later
/// fails this test until it is put behind the retire's guard.
#[test]
fn no_rust_code_but_the_retire_writes_a_rescore_attempts_reasons() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut writers = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".rs") || name.ends_with("_tests.rs") || name == "tests.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&path)
                .unwrap()
                .replace(['\n', ' '], "");
            if text.contains("UPDATErescore_attempts") || text.contains("INTOrescore_attempts") {
                writers.push(path.strip_prefix(&root).unwrap().display().to_string());
            }
        }
    }
    writers.sort();
    assert_eq!(writers, ["retire/rescore.rs"]);
}
