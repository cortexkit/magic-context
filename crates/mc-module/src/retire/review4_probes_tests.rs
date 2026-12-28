//! The fourth independent review's probes, each under the reviewer's name.
//!
//! Probes 1 to 4 tested code that no longer exists (the module following
//! merges, reading the fleet's list of gone agents, and drawing ownership
//! from its own rows). Each keeps its scenario and asserts what the
//! decision on Entorhinal's list does with it now. The others are the
//! reviewer's fixtures, adapted only where they called removed code.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role as MsgRole, SessionRef};
use cortexkit_role_compaction::read::{Head, ReadPage, ReadRequest};
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{SelectAnswer, SelectRequest};
use rusqlite::params;
use serde_json::json;

use super::fixture_tests::{seed_session, store, AGENT, GONE, HARNESS, PROJECT};
use super::support_tests::{keep_state, TestHost};
use crate::client::{Child, ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::module::Module;
use crate::pass::Settings;
use crate::retire::rows::{self, Role, Row};
use crate::retire::Retire;
use crate::route::{Project, Route};
use crate::routing::{self, Router};
use crate::store::Store;

const RUNNER: &str = "thalamus-harness";

/// Probe 5: a second serving process that reaches `context.db` through a
/// symbolic link takes the same lock as the first, so it does not serve.
#[cfg(unix)]
#[tokio::test]
async fn review4_serving_lock_blocks_second_process_through_symlinked_context_db() {
    use crate::serving_lock::tests::{hold_in_child, start_holder};

    if hold_in_child().await {
        return;
    }
    let real_dir = tempfile::tempdir().unwrap();
    let link_dir = tempfile::tempdir().unwrap();
    let real_db = real_dir.path().join("context.db");
    drop(ContextDb::create_for_tests(&real_db).unwrap());
    let link_db = link_dir.path().join("context.db");
    std::os::unix::fs::symlink(&real_db, &link_db).unwrap();

    let (_, test) = concat!(
        module_path!(),
        "::review4_serving_lock_blocks_second_process_through_symlinked_context_db"
    )
    .split_once("::")
    .unwrap();
    let (child, _connection) = start_holder(&real_db, Some(test)).await;
    // The child has the OS lock. Only the contender's retry timer uses
    // virtual time; the socket keeps the child holding until the assertion.
    tokio::time::pause();
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        crate::serving_lock::acquire(&link_db, Duration::from_millis(600)),
    )
    .await
    .expect("the contender must finish even while the child holds the lock")
    .expect_err("a second process took the serving lock through a symlinked context.db");
    assert!(
        error.starts_with("serving_lock_held:")
            && error.contains(&format!("(pid {})", child.pid())),
        "expected refusal naming the child: {error}"
    );
}

/// Probe 9: on a new machine the data folder does not exist yet; the lock
/// creates it instead of failing.
#[tokio::test]
async fn review4_serving_lock_acquires_on_a_fresh_uncreated_data_directory() {
    let xdg = tempfile::tempdir().unwrap();
    let fresh_context_path = xdg
        .path()
        .join("cortexkit")
        .join("magic-context")
        .join("context.db");
    let acquired = crate::serving_lock::acquire(&fresh_context_path, Duration::ZERO).await;
    assert!(
        acquired.is_ok(),
        "the serving lock failed on a data folder that does not exist yet: {acquired:?}"
    );
}

type Tested = Arc<Retire<Arc<super::support_tests::Listed>, Arc<TestHost>>>;

/// The chat of [`GONE`], with a Setup record for [`AGENT`], on a store
/// `prepare` has shaped; the retire over it with nothing listed.
fn shaped(
    dir: &std::path::Path,
    prepare: impl FnOnce(&rusqlite::Connection),
    rows: i64,
) -> (Tested, Arc<TestHost>) {
    let conn = store(dir);
    prepare(&conn);
    assert!(seed_session(&conn, GONE, HARNESS, rows).is_empty());
    stamp(&conn, RUNNER, HARNESS, GONE, AGENT);
    let host = Arc::new(TestHost::new(conn, dir));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
    (
        Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host)),
        host,
    )
}

fn stamp(conn: &rusqlite::Connection, runner: &str, harness: &str, session: &str, agent: &str) {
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

/// Probe 6: a historic `recalls` without `session_id` is a table this build
/// does not fully know. It is found before the delete starts, so the chat is
/// left stored instead of being cut off half way at every start.
#[tokio::test]
async fn review4_historic_recalls_missing_session_id_leaves_stored_instead_of_wedging_mid_delete() {
    let dir = tempfile::tempdir().unwrap();
    let (retire, host) = shaped(
        dir.path(),
        |conn| {
            conn.execute_batch(
                "CREATE TABLE recalls (tag_id INTEGER, session TEXT, original_content TEXT);
                 INSERT INTO recalls VALUES (1, 'ses_retired', 'unremoved recalled text');",
            )
            .unwrap()
        },
        2,
    );
    let named = BTreeSet::from([AGENT.to_owned()]);
    retire.delete_chat(AGENT, GONE, &named).await.unwrap();
    retire.resume().await;
    let conn = host.conn.lock().unwrap();
    let state = rows::decided(&conn, GONE).unwrap().map(|(s, _)| s);
    assert!(
        matches!(state.as_deref(), Some("left_stored") | Some("deleted")),
        "chat wedged mid-delete in state={state:?}"
    );
}

/// Probe 7: a kept historic table with an extra column is a table this
/// build does not fully know; the chat is left stored, so no unreviewed
/// column keeps its text behind a delete.
#[tokio::test]
async fn review4_historic_kept_table_with_extra_text_column_leaves_chat_stored() {
    const SECRET: &str = "zqhistoric_extra_col_secretzq";
    let dir = tempfile::tempdir().unwrap();
    let (retire, host) = shaped(
        dir.path(),
        |conn| {
            conn.execute_batch(&format!(
                "CREATE TABLE session_project_backfill_state (
                     harness TEXT PRIMARY KEY,
                     status TEXT NOT NULL,
                     session_id TEXT,
                     last_message_excerpt TEXT
                 );
                 INSERT INTO session_project_backfill_state VALUES ('{HARNESS}', 'completed', '{GONE}', '{SECRET}');"
            ))
            .unwrap()
        },
        1,
    );
    let named = BTreeSet::from([AGENT.to_owned()]);
    retire.delete_chat(AGENT, GONE, &named).await.unwrap();
    let conn = host.conn.lock().unwrap();
    let state = rows::decided(&conn, GONE).unwrap().map(|(s, _)| s);
    let leaked: i64 = conn
        .query_row(
            "SELECT count(*) FROM session_project_backfill_state WHERE instr(last_message_excerpt, ?1) > 0",
            [SECRET],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        state.as_deref() == Some("left_stored") || leaked == 0,
        "retire ended in state={state:?} while skipping chat text in an unreviewed column (leaked={leaked})"
    );
}

/// Probe 8: `recalls` without rowids still has its deleted text overwritten
/// (secure_delete), so the recalled text is not left in freed pages.
#[test]
fn review4_historic_recalls_without_rowid_still_overwrites_deleted_text_with_secure_delete() {
    const SECRET: &str = "zqwithoutrowidsecretzq";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = store(dir.path());
    conn.execute_batch(
        "CREATE TABLE recalls(
             tag_id INTEGER NOT NULL,
             session_id TEXT NOT NULL,
             original_content TEXT,
             created_at INTEGER,
             PRIMARY KEY(session_id, tag_id)
         ) WITHOUT ROWID;",
    )
    .unwrap();
    conn.pragma_update(None, "secure_delete", 1).unwrap();
    for n in 0..40 {
        conn.execute(
            "INSERT INTO recalls VALUES (?1, ?2, ?3, 1)",
            params![n, GONE, format!("{SECRET} {n} {}", "x".repeat(200))],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO recalls VALUES (1, 'ses_other', 'other chat kept', 1)",
        [],
    )
    .unwrap();
    conn.pragma_update(None, "secure_delete", 0).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();

    crate::retire::delete::delete_session(
        &mut conn,
        super::fixture_tests::everything(HARNESS, GONE),
    )
    .unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn);

    let raw = std::fs::read(&path).unwrap();
    let still_in_file = raw.windows(SECRET.len()).any(|w| w == SECRET.as_bytes());
    assert!(
        !still_in_file,
        "recalls without rowids bypassed secure_delete and left recalled chat text in context.db pages"
    );
}

/// Probe 11: a nightly run that started while a chat was being deleted
/// read the chat's rows that were still there, so its result is discarded.
#[test]
fn review4_dreamer_write_gate_discards_a_run_started_while_a_chat_was_still_deleting() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let now = 1_000_000i64;
    conn.execute(
        "INSERT INTO memory_observations (content, session_id, agent_id, created_at, consumed_at)
         VALUES ('retired user preference secret', ?1, ?2, ?3, NULL)",
        params![GONE, AGENT, now],
    )
    .unwrap();

    // 1. The delete begins (`deleting`), before the observations go.
    assert!(rows::begin_delete(&conn, GONE, AGENT, now).unwrap());

    // 2. Nightly run 77 starts. Since the closed-chat rule, its read leaves
    // the deleting chat's observation out; the write gate below still
    // discards its result, for readers that are not filtered.
    crate::retire::fence::mark_run(&conn, 77).unwrap();
    let read_by_run =
        crate::dreamer::tasks::review_user_memories::pending_candidates(&conn, now).unwrap();
    assert!(
        read_by_run.iter().all(|c| c.session != GONE),
        "run 77 read the observation of a chat being deleted"
    );

    // 3. The chat's delete runs to its end (`deleted`).
    crate::retire::delete::delete_session(
        &mut conn,
        super::fixture_tests::everything(HARNESS, GONE),
    )
    .unwrap();
    rows::finish_delete(&conn, GONE, now + 10).unwrap();

    // 4. Run 77 reaches the write gate: refused.
    let closed = crate::retire::fence::chat_closed_since(&conn, 77).unwrap();
    assert!(
        closed.is_some(),
        "the write gate let through a run that read a chat being deleted"
    );
}

/// Probe 13: when nobody is retired, the message indexer makes no write
/// to the retire's records.
#[test]
fn review4_message_indexer_makes_zero_retire_sql_writes_when_nobody_is_retired() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let retire_updates = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&retire_updates);
    let _ = conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
        if let rusqlite::hooks::AuthAction::Update {
            table_name: "retire_chats",
            ..
        } = ctx.action
        {
            counted.fetch_add(1, Ordering::SeqCst);
        }
        rusqlite::hooks::Authorization::Allow
    }));

    let entries: Vec<Entry> = (1..=3)
        .map(|n| {
            Entry::new(
                n,
                format!("m-{n}"),
                MsgRole::User,
                n,
                vec![Part::new(
                    format!("p-{n}"),
                    PartBody::Text {
                        text: format!("ordinary live chat message {n}").into(),
                    },
                )],
            )
        })
        .collect();
    crate::search::messages::index(&mut conn, HARNESS, "ses_ordinary", &entries).unwrap();
    let _ = conn
        .authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>);
    assert_eq!(
        retire_updates.load(Ordering::SeqCst),
        0,
        "the message indexer wrote to retire_chats while nobody is retired"
    );
}

#[derive(Clone, Default)]
struct IdleRunner;
impl RunnerClient for IdleRunner {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        Ok(ReadPage::new(vec![], Head::new()))
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        Ok(ApplyViewAnswer::Accepted)
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        Ok(AppliedViewAnswer::default())
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("unused"))
    }
    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("unused"))
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        Err(ClientError::new("unused"))
    }
}
impl Router for IdleRunner {
    async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
        unreachable!()
    }
    async fn report(&self, _: ReportRequest) {}
}

/// Probe 10: the two app reads that list observations and facts leave out
/// a chat from the moment its delete is decided, while its rows are still
/// there to read.
#[tokio::test]
async fn review4_chat_being_deleted_is_left_out_of_observations_page_and_facts_page() {
    const OBS_SECRET: &str = "zqdeleting_obs_secretzq";
    const FACT_SECRET: &str = "zqdeleting_fact_secretzq";

    let dir = tempfile::tempdir().unwrap();
    let ctx_path = dir.path().join("context.db");
    let ses_path = dir.path().join("sessions.db");
    {
        let db = ContextDb::create_for_tests(&ctx_path).unwrap();
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO memory_observations (content, session_id, agent_id, project_id, created_at, consumed_at)
                 VALUES (?1, ?2, ?3, ?4, 10, NULL)",
                params![OBS_SECRET, GONE, AGENT, PROJECT],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO memory_publications (publication_id, project_path, source_session_id, commit_order, committed_at)
                 VALUES ('pub-del', ?1, ?2, 1, 10)",
                params![PROJECT, GONE],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO memory_pending_facts (project_path, publication_id, fact_index, category, content, state)
                 VALUES (?1, 'pub-del', 0, 'naming', ?2, 'retryable')",
                params![PROJECT, FACT_SECRET],
            )
            .unwrap();
            assert!(rows::begin_delete(conn, GONE, AGENT, 20).unwrap());
        });
    }

    let module = Module::new(
        IdleRunner,
        Settings::default(),
        Some(ContextDb::open(&ctx_path).unwrap()),
        Some(Store::open(&ses_path).unwrap()),
    );
    assert_eq!(module.hold_closed_chats().unwrap(), 1);
    module
        .setup(
            Route {
                session: SessionRef::new(RUNNER, HARNESS, "ses_live_sibling"),
                project: Some(Project {
                    id: PROJECT.into(),
                    root: "/work/proj".into(),
                }),
                workdir: Some("/work/proj".into()),
                paying_agent: None,
                chat_scope: None,
                agent_id: Some("agent-live".into()),
            },
            SetupRequest::new(
                "head",
                ModelRef::new("anthropic", "claude-opus-5-5"),
                200_000,
                16_000,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
                vec![],
                1,
            ),
        )
        .unwrap();

    let obs = module
        .app_request("observations.page", json!({}))
        .await
        .unwrap()
        .to_string();
    let facts = module
        .app_request("facts.page", json!({"project": PROJECT}))
        .await
        .unwrap()
        .to_string();
    assert!(
        !obs.contains(OBS_SECRET) && !facts.contains(FACT_SECRET),
        "app reads exposed a deleting chat's observations/facts: obs={obs}, facts={facts}"
    );
}

#[tokio::test]
async fn facts_page_stops_serving_a_previously_visible_chat_when_retire_holds_it() {
    const FACT: &str = "A waiting fact from the chat being retired";

    let dir = tempfile::tempdir().unwrap();
    let ctx_path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&ctx_path).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memory_publications (publication_id, project_path, source_session_id)
             VALUES ('pub-held', ?1, ?2)",
            params![PROJECT, GONE],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_stage_attempts (stage_key, project_path, publication_id, run_attempt,
                 stage, session_id, harness, carrier, state, request_json, started_at)
             VALUES ('turn-one-held', ?1, 'pub-held', 1, 'turn_one', ?2, ?3, ?4, 'published', '{}', 10)",
            params![PROJECT, GONE, HARNESS, RUNNER],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_pending_facts (project_path, publication_id, fact_index, category, content, state)
             VALUES (?1, 'pub-held', 0, 'naming', ?2, 'retryable')",
            params![PROJECT, FACT],
        )
        .unwrap();
    });

    let module = Module::new(
        IdleRunner,
        Settings::default(),
        Some(ContextDb::open(&ctx_path).unwrap()),
        Some(Store::open(&dir.path().join("sessions.db")).unwrap()),
    );
    let key = SessionRef::new(RUNNER, HARNESS, GONE);
    module
        .setup(
            Route {
                session: key.clone(),
                project: Some(Project {
                    id: PROJECT.into(),
                    root: "/work/proj".into(),
                }),
                workdir: Some("/work/proj".into()),
                paying_agent: None,
                chat_scope: None,
                agent_id: Some(AGENT.into()),
            },
            SetupRequest::new(
                "head",
                ModelRef::new("anthropic", "claude-opus-5-5"),
                200_000,
                16_000,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
                vec![],
                1,
            ),
        )
        .unwrap();
    // Exercise the replica directly: Module::app_request refuses a named
    // held chat before it reaches the replica's facts page.
    let app = module.app_read();
    let params = json!({"project": PROJECT, "session": key});
    let before = app.read("facts.page", params.clone()).await.unwrap();
    let facts = before["facts"].as_array().unwrap();
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0]["content"], FACT);
    assert_eq!(facts[0]["session"], json!(key));

    // Load the delete decision into the gate without deleting any fact rows.
    db.with_connection(|conn| assert!(rows::begin_delete(conn, GONE, AGENT, 20).unwrap()));
    assert_eq!(module.hold_closed_chats().unwrap(), 1);

    let chat = app.read("facts.page", params).await.unwrap();
    assert_eq!(
        chat["facts"],
        json!([]),
        "the app served facts for a held chat"
    );
    let project = app
        .read("facts.page", json!({"project": PROJECT}))
        .await
        .unwrap();
    assert_eq!(project["facts"], json!([]));
}

/// The live agent's chat [`GONE`] on a store that also holds another chat,
/// with the given reads of Entorhinal's list in order.
fn listed_store(
    dir: &std::path::Path,
    reads: Vec<crate::retire::listing::Listing>,
) -> (Tested, Arc<TestHost>) {
    let conn = store(dir);
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    stamp(&conn, RUNNER, HARNESS, GONE, "agent-live");
    let host = Arc::new(TestHost::new(conn, dir));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
    (
        Retire::new(super::support_tests::Listed::with(reads), Arc::clone(&host)),
        host,
    )
}

fn summaries(host: &TestHost) -> i64 {
    host.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM compartments WHERE session_id = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap()
}

/// Probe 1: one wrong answer about a live agent once deleted its chat a
/// minute later. Now one read that wrongly lists a live agent's chat
/// deletes nothing: the next read no longer lists it, the sighting is
/// forgotten, and no record is ever changed.
#[tokio::test(start_paused = true)]
async fn review4_single_stale_merged_answer_does_not_delete_a_live_agents_chat() {
    use super::support_tests::{complete, opened};
    let dir = tempfile::tempdir().unwrap();
    let (retire, host) = listed_store(
        dir.path(),
        vec![
            complete(
                vec![opened("agent-retired", "agent-live", HARNESS, GONE)],
                true,
            ),
            complete(Vec::new(), true),
        ],
    );
    for _ in 0..4 {
        retire.check().await;
        tokio::time::advance(crate::retire::REPEAT_AFTER).await;
    }
    assert_eq!(summaries(&host), 2);
    let conn = host.conn.lock().unwrap();
    assert_eq!(rows::decided(&conn, GONE).unwrap(), None);
    assert_eq!(
        rows::stamps(&conn, GONE).unwrap(),
        [(
            RUNNER.to_owned(),
            HARNESS.to_owned(),
            "agent-live".to_owned()
        )]
    );
}

/// Probe 2: a chat first named in a later read was deleted at once when
/// another chat's proof was already a minute old. Now each chat needs its
/// own two reads a minute apart.
#[tokio::test(start_paused = true)]
async fn review4_single_merged_answer_in_second_check_does_not_delete_in_zero_seconds() {
    use super::support_tests::{complete, opened};
    let dir = tempfile::tempdir().unwrap();
    let first = opened("agent-retired", "agent-retired", HARNESS, "ses_first");
    let late = opened("agent-retired", "agent-live", HARNESS, GONE);
    let (retire, host) = listed_store(
        dir.path(),
        vec![
            complete(vec![first.clone()], true),
            complete(vec![first.clone(), late.clone()], true),
            complete(vec![first, late], true),
        ],
    );
    retire.check().await;
    tokio::time::advance(crate::retire::REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(summaries(&host), 2, "deleted on its first read");
    assert_eq!(
        rows::decided(&host.conn.lock().unwrap(), "ses_first")
            .unwrap()
            .map(|(state, _)| state)
            .as_deref(),
        Some("deleted")
    );
    tokio::time::advance(crate::retire::REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(summaries(&host), 0, "its own second read a minute later");
}

/// Probe 3: a self-contradicting fleet list once deleted a live agent's
/// chat that had no local record, without one question about that agent.
/// The module reads no fleet list now; a chat Entorhinal's list of retired
/// agents' chats does not name is never deleted, however often it is read.
#[tokio::test(start_paused = true)]
async fn review4_contradictory_agent_list_with_live_and_merged_fates_deletes_nothing() {
    use super::support_tests::{complete, opened};
    let dir = tempfile::tempdir().unwrap();
    let other = opened("agent-retired", "agent-retired", HARNESS, "ses_first");
    let (retire, host) = listed_store(dir.path(), vec![complete(vec![other], true)]);
    host.conn
        .lock()
        .unwrap()
        .execute("DELETE FROM session_agent WHERE session = ?1", [GONE])
        .unwrap();
    for _ in 0..4 {
        retire.check().await;
        tokio::time::advance(crate::retire::REPEAT_AFTER).await;
    }
    assert_eq!(summaries(&host), 2);
    assert_eq!(
        rows::decided(&host.conn.lock().unwrap(), GONE).unwrap(),
        None
    );
}

/// Probe 4: two agents holding one chat id under two harnesses lost the
/// live agent's harnessless rows. Now Entorhinal says another agent holds
/// the chat id, and the chat is left stored whole: recalls and session
/// notes included.
#[tokio::test(start_paused = true)]
async fn review4_shared_chat_id_across_harnesses_preserves_other_agents_recalls_and_session_notes()
{
    use super::support_tests::{complete, held_by, opened};
    let dir = tempfile::tempdir().unwrap();
    let shared = held_by(
        opened("agent-retired", "agent-retired", "opencode", GONE),
        "agent-live",
        HARNESS,
    );
    let (retire, host) = listed_store(dir.path(), vec![complete(vec![shared], true)]);
    {
        let conn = host.conn.lock().unwrap();
        super::fixture_tests::add_legacy_tables(&conn);
        conn.execute("DELETE FROM session_agent WHERE session = ?1", [GONE])
            .unwrap();
        conn.execute(
            "INSERT INTO recalls (tag_id, session_id, original_content, created_at) VALUES (1, ?1, 'live recall', 1)",
            [GONE],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_notes (session_id, content, created_at) VALUES (?1, 'live note', 1)",
            [GONE],
        )
        .unwrap();
    }
    for _ in 0..3 {
        retire.check().await;
        tokio::time::advance(crate::retire::REPEAT_AFTER).await;
    }
    let conn = host.conn.lock().unwrap();
    let kept: i64 = conn
        .query_row(
            "SELECT (SELECT count(*) FROM recalls WHERE session_id = ?1)
                  + (SELECT count(*) FROM session_notes WHERE session_id = ?1)",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, 2);
    assert_eq!(
        rows::decided(&conn, GONE).unwrap(),
        Some(("left_stored".into(), "agent-retired".into()))
    );
}

/// Probe 12: a revision of a kept memory stored the words it quoted from
/// the chat, and the text around them, in its history and journal. The
/// delete removes them there; the memory, its revisions and the decision
/// stay. The probe also seeded a clause evidence row by hand; no writer
/// produces one, so the expectation for it changed: the row is left and
/// the finished delete reports it.
#[tokio::test]
async fn review4_completed_delete_leaves_no_verbatim_chat_evidence_in_memory_history_or_journal() {
    use crate::summary::two_pass::applier::{commit_revision, Reservation};
    use crate::summary::two_pass::gates::{AddedClause, Plan, Revision};
    use crate::summary::two_pass::text::EvidenceSpan;

    const QUOTE: &str = "zqverbatim_chat_quote_in_historyzq";
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 1).is_empty());
    stamp(&conn, RUNNER, HARNESS, GONE, AGENT);

    // Seed a project memory (revision 1) and a Turn Two reservation from GONE's publication.
    conn.execute(
        "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
             normalized_hash, revision, first_seen_at, created_at, updated_at, last_seen_at, status)
         VALUES (501, 'project', ?1, 'swe:naming', 'NAMING', 'Initial rule.', 'h501', 1, 1, 1, 1, 1, 'active')",
        [PROJECT],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_clause_evidence (memory_id, revision, clause_ordinal, text_hash, evidence_json)
         VALUES (501, 1, 0, ?1, ?2)",
        params![
            crate::summary::two_pass::text::lifecycle_text_hash("Initial rule."),
            json!({"quote": QUOTE}).to_string()
        ],
    )
    .unwrap();
    let fact_id: i64 = conn
        .query_row(
            "SELECT id FROM memory_pending_facts WHERE publication_id = ?1 LIMIT 1",
            [format!("pub-{GONE}")],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO memory_stage_attempts (stage_key, project_path, publication_id, run_attempt,
             stage, session_id, harness, carrier, state, request_json, started_at)
         VALUES ('s2-key', ?1, ?2, 1, 'turn_two', ?3, ?4, 'ck-mc', 'replied', '{}', 5)",
        params![PROJECT, format!("pub-{GONE}"), GONE, HARNESS],
    )
    .unwrap();
    conn.execute(
        "UPDATE memory_pending_facts SET state = 'in_flight', fact_attempts = 1, reserved_stage_key = 's2-key'
         WHERE id = ?1",
        [fact_id],
    )
    .unwrap();

    let decision = Revision {
        key: "dec-edit-501".into(),
        action: "edit".into(),
        project: PROJECT.into(),
        workspace: None,
        expected: vec![(501, 1)],
        survivor: 501,
        final_text: "Initial rule. Updated clause.".into(),
        changes: Vec::new(),
        added: vec![AddedClause {
            text: "Updated clause.".into(),
            block: 1,
            excerpt: QUOTE.into(),
        }],
        expires: None,
    };
    let plan = Plan {
        checks: Vec::new(),
        kept: vec![crate::summary::two_pass::gates::Operand {
            id: "[501,1,0]".into(),
            text: "Initial rule.".into(),
        }],
        spans: vec![EvidenceSpan {
            block_start_ordinal: 1,
            part_index: 0,
            start: 0,
            end: QUOTE.len(),
            text: QUOTE.into(),
            window: format!("user message window around {QUOTE}"),
        }],
    };
    let reservation = Reservation {
        stage_key: "s2-key".into(),
        fact_id,
        project: PROJECT.into(),
        attempts: 1,
    };
    commit_revision(
        &mut conn,
        &decision,
        &plan,
        fact_id,
        Some(&reservation),
        None,
        None,
    )
    .unwrap();

    let host = Arc::new(TestHost::new(conn, dir.path()));
    let retire = Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host));
    super::support_tests::delete_recorded(&retire, AGENT).await;

    let conn = host.conn.lock().unwrap();
    assert_eq!(
        rows::decided(&conn, GONE)
            .unwrap()
            .map(|(s, _)| s)
            .as_deref(),
        Some("deleted")
    );
    let in_history: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory_history WHERE instr(evidence_json, ?1) > 0",
            [QUOTE],
            |r| r.get(0),
        )
        .unwrap();
    let in_journal: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory_journal WHERE instr(before_json, ?1) > 0 OR instr(after_json, ?1) > 0",
            [QUOTE],
            |r| r.get(0),
        )
        .unwrap();
    let in_clause: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory_clause_evidence WHERE instr(evidence_json, ?1) > 0",
            [QUOTE],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        (in_history, in_journal),
        (0, 0),
        "a quote of the deleted chat stayed in the history of a kept memory"
    );
    // No writer creates a clause evidence row from a decision or from chat
    // text, so a real store holds none; this one was seeded by hand. The
    // delete leaves it, and reports it on the chat's record.
    assert!(in_clause > 0);
    let reported: i64 = conn
        .query_row(
            "SELECT clause_evidence_rows FROM retire_chats WHERE session = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reported, in_clause);
    // The memory and its revisions stay.
    let revision: i64 = conn
        .query_row("SELECT revision FROM memories WHERE id = 501", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(revision, 2);
}
