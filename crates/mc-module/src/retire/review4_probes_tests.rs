//! The fourth independent review's probes, each under the reviewer's name.
//!
//! Probes 1 to 4 tested code that no longer exists (the module following
//! merges, reading the fleet's list of gone agents, and drawing ownership
//! from its own rows). Each keeps its scenario and asserts what the
//! decision on Entorhinal's list does with it now. Probes 5 to 13 are the
//! reviewer's fixtures.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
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
    let real_dir = tempfile::tempdir().unwrap();
    let link_dir = tempfile::tempdir().unwrap();
    let real_db = real_dir.path().join("context.db");
    drop(ContextDb::create_for_tests(&real_db).unwrap());
    let link_db = link_dir.path().join("context.db");
    std::os::unix::fs::symlink(&real_db, &link_db).unwrap();

    // A real child process holds the serving lock on `real_db`.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "serving_lock::tests::serving_lock_holder_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MC_SERVING_LOCK_TEST_DB", &real_db)
        .env("MC_SERVING_LOCK_TEST_HOLD_MS", "30000")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    while let Some(Ok(line)) = lines.next() {
        if line.contains("held ") {
            break;
        }
    }
    std::thread::spawn(move || for _ in lines {});

    let second = crate::serving_lock::acquire(&link_db, Duration::from_millis(600)).await;
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        second.is_err(),
        "a second process took the serving lock through a symlinked context.db"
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

    crate::retire::delete::delete_session(&mut conn, super::fixture_tests::everything(HARNESS, GONE))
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

    // 2. Nightly run 77 starts and reads the chat's observation.
    crate::retire::fence::mark_run(&conn, 77).unwrap();
    let read_by_run =
        crate::dreamer::tasks::review_user_memories::pending_candidates(&conn, now).unwrap();
    assert!(
        read_by_run.iter().any(|c| c.session == GONE),
        "expected run 77 to read the deleting chat's observation"
    );

    // 3. The chat's delete runs to its end (`deleted`).
    crate::retire::delete::delete_session(&mut conn, super::fixture_tests::everything(HARNESS, GONE))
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
    let _ = conn.authorizer(
        None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
    );
    assert_eq!(
        retire_updates.load(Ordering::SeqCst),
        0,
        "the message indexer wrote to retire_chats while nobody is retired"
    );
}

/// Probe 10: the two app reads that list observations and facts leave out
/// a chat from the moment its delete is decided, while its rows are still
/// there to read.
#[tokio::test]
async fn review4_chat_being_deleted_is_left_out_of_observations_page_and_facts_page() {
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
        async fn child_result(
            &self,
            _: &Child,
            _: RunResultRequest,
        ) -> Result<RunResult, ClientError> {
            Err(ClientError::new("unused"))
        }
    }
    impl Router for IdleRunner {
        async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
            unreachable!()
        }
        async fn report(&self, _: ReportRequest) {}
    }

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
