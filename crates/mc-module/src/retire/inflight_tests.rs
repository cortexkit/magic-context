//! A chat whose rows are being deleted: nothing in flight writes for it
//! afterwards, and nothing serves it meanwhile. Adapted from the independent
//! review's probes, which asserted the unsafe results these tests forbid.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::notice::{Conditions, NoticeAnswer, NoticeRequest};
use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{
    Cursor, Entry, Head, ReadPage, ReadRequest, Role as MsgRole, Select, SessionRef,
};
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{states, FinalMessage, RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tokio::sync::Notify;

use super::fixture_tests::{everything, GONE, HARNESS, OTHER, PROJECT};
use crate::client::{Child, ClientError, EntorhinalRefusal, RunnerClient};
use crate::context_db::ContextDb;
use crate::module::Module;
use crate::pass::Settings;
use crate::retire::delete::{delete_session, interrupt};
use crate::retire::on_writer;
use crate::retire::rows;
use crate::route::{Project, Route};
use crate::routing::{self, Router};
use crate::store::Store;

const AGENT: &str = "agent_0000000000000004";

#[tokio::test]
async fn a_chat_being_deleted_is_unknown_to_context_reads_and_left_out_of_app_lists() {
    let dir = tempfile::tempdir().unwrap();
    let ctx_path = dir.path().join("context.db");
    let ses_path = dir.path().join("sessions.db");

    #[derive(Clone, Default)]
    struct DummyRunner;
    impl RunnerClient for DummyRunner {
        async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
            let entry = Entry::new(
                30,
                "m30",
                MsgRole::User,
                30,
                vec![Part::new(
                    "p30",
                    PartBody::Text {
                        text: "still-in-runner transcript line".into(),
                    },
                )],
            );
            let mut head = Head::new();
            head.newest = Some(Cursor::new(30, "m30", "d30"));
            Ok(ReadPage::new(vec![entry], head))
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
    impl Router for DummyRunner {
        async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
            unreachable!()
        }
        async fn report(&self, _: ReportRequest) {}
    }

    let key = SessionRef::new("thalamus-harness", HARNESS, GONE);
    let route = Route {
        session: key.clone(),
        project: Some(Project {
            id: PROJECT.into(),
            root: "/work/proj".into(),
        }),
        workdir: Some("/work/proj".into()),
        paying_agent: None,
        chat_scope: None,
        agent_id: Some(AGENT.into()),
    };
    let setup_req = SetupRequest::new(
        "head",
        ModelRef::new("anthropic", "claude-opus-5-5"),
        200_000,
        16_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    );

    // 1. Set up the session so `sessions.db` has `sessions` + `app_read_headers`, and seed 2 summaries + 2 FTS messages.
    {
        let db = ContextDb::create_for_tests(&ctx_path).unwrap();
        db.with_connection(|conn| {
            for seq in 1..=2 {
                conn.execute(
                    "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                         title, content, p1, p2, p3, p4, importance, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?7, ?7, ?7, 60, ?3)",
                    params![GONE, HARNESS, seq, seq * 10, seq * 10 + 9, format!("Title {seq}"), format!("Body {seq}")],
                )
                .unwrap();
            }
            super::fixture_tests::seed_messages(conn, GONE, HARNESS, 2);
        });
        let sstore = Store::open(&ses_path).unwrap();
        let module = Module::new(DummyRunner, Settings::default(), Some(db), Some(sstore));
        module.setup(route.clone(), setup_req.clone()).unwrap();
        module.idle(&key).await.unwrap();
        module.flush_app_snapshots().await;
        Connection::open(&ctx_path)
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO session_projects (session_id, harness, project_path, updated_at)
                 VALUES (?1, ?2, ?3, 1)",
                params![GONE, HARNESS, PROJECT],
            )
            .unwrap();
        Store::open(&ses_path)
            .unwrap()
            .save(
                &key,
                &crate::store::Durable {
                    preset: Some("head".into()),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    // Give the restarted app read the same durable project membership that a
    // resolved session would have.
    let context: crate::memory_profile::MemoryContext = serde_json::from_value(json!({
        "profile": {"state": "resolved"}, "project_id": PROJECT, "stamp": null
    }))
    .unwrap();
    Connection::open(&ses_path)
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO memory_contexts (runner, harness, session, context)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                key.runner,
                key.harness,
                key.session,
                serde_json::to_string(&context).unwrap()
            ],
        )
        .unwrap();

    // 2. Interrupt `delete_session` after 1 batch (`message_history_fts` deleted, while `compartments`
    //    AND `sessions.db` are STILL present — half-deleted state!).
    {
        let mut conn = Connection::open(&ctx_path).unwrap();
        rows::insert(
            &conn,
            &rows::Row {
                session: key.clone(),
                agent_id: AGENT.into(),
                role: rows::Role::Head,
            },
            1,
        )
        .unwrap();
        assert!(rows::begin_delete(&conn, &key.session, AGENT, 5).unwrap());
        interrupt::after(1);
        let res = delete_session(&mut conn, everything(HARNESS, GONE));
        interrupt::clear();
        assert_eq!(res.unwrap_err(), "interrupted");
    }

    // 3. Reopen `Module` (simulating either concurrent readers mid-delete or restart after crash before `clear_sessions_db`):
    let module = Module::new(
        DummyRunner,
        Settings::default(),
        Some(ContextDb::open(&ctx_path).unwrap()),
        Some(Store::open(&ses_path).unwrap()),
    );
    // Register project mapping as a restarted module or sibling session does so `context.summaries` resolves config:
    let sibling_route = Route {
        session: SessionRef::new("thalamus-harness", HARNESS, OTHER),
        project: Some(Project {
            id: PROJECT.into(),
            root: "/work/proj".into(),
        }),
        workdir: Some("/work/proj".into()),
        paying_agent: None,
        chat_scope: None,
        agent_id: Some("agent-live".into()),
    };
    module.setup(sibling_route, setup_req).unwrap();
    // A restarted module holds the chat ids a retire closed before it
    // serves anything.
    assert_eq!(module.hold_closed_chats().unwrap(), 1);

    // Context and app reads answer as for a chat the module does not hold.
    let refused = module
        .context_read()
        .read(
            &serde_json::to_vec(&json!({
                "method": "context.summaries",
                "params": {
                    "session": {"harness": HARNESS, "session": GONE},
                    "budget_tokens": 4096,
                    "newest": 5
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, "unknown_session");
    let refused = module
        .app_request(
            "session_data.read",
            json!({"session": {"harness": HARNESS, "session": GONE, "runner": "thalamus-harness"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, "session_not_found");

    // The app's list leaves it out.
    let app_sessions = module
        .app_read()
        .read("sessions.page", json!({"project": PROJECT}))
        .await
        .unwrap();
    let listed_ids: Vec<&str> = app_sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["session"]["session"].as_str())
        .collect();
    assert!(
        !listed_ids.contains(&GONE),
        "a chat being deleted was listed: {listed_ids:?}"
    );
}

// After the deletion the test waits a short real time for a late summary
// write. The fixture has no signal that the summary in flight has ended and
// can no longer write, other than the deletion itself.
#[tokio::test]
async fn a_notice_or_summary_in_flight_when_a_chat_is_deleted_writes_nothing_after() {
    #[derive(Clone, Default)]
    struct GatedRunner {
        entries: Arc<Mutex<Vec<Entry>>>,
        pause_read: Arc<AtomicBool>,
        read_entered: Arc<Notify>,
        read_release: Arc<Notify>,
        pause_child: Arc<AtomicBool>,
        child_entered: Arc<Notify>,
        child_release: Arc<Notify>,
        last_prompt: Arc<Mutex<String>>,
        context_session_answer: Arc<Mutex<Option<Result<Value, String>>>>,
    }

    impl RunnerClient for GatedRunner {
        async fn read(
            &self,
            _: &SessionRef,
            request: ReadRequest,
        ) -> Result<ReadPage, ClientError> {
            if self.pause_read.load(Ordering::SeqCst) {
                self.read_entered.notify_waiters();
                self.read_release.notified().await;
            }
            let entries = self.entries.lock().unwrap().clone();
            let mut head = Head::new();
            head.newest = entries
                .last()
                .map(|e| Cursor::new(e.ordinal, e.mid.clone(), e.digest.clone()));
            let selected = entries
                .into_iter()
                .filter(|e| match &request.select {
                    Select::After { after_ordinal, .. } => e.ordinal > after_ordinal.unwrap_or(0),
                    Select::Mids { mids } => mids.contains(&e.mid),
                    _ => true,
                })
                .collect();
            Ok(ReadPage::new(selected, head))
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
            Err(ClientError::new("no reminders"))
        }
        async fn send_child(
            &self,
            _: &Child,
            request: SendRequest,
        ) -> Result<SendReply, ClientError> {
            *self.last_prompt.lock().unwrap() = request.prompt.unwrap_or_default();
            if self.pause_child.load(Ordering::SeqCst) {
                self.child_entered.notify_waiters();
                self.child_release.notified().await;
            }
            let mut reply = SendReply::new(states::ACTIVE);
            reply.run_id = Some("run-1".into());
            Ok(reply)
        }
        async fn child_result(
            &self,
            _: &Child,
            _: RunResultRequest,
        ) -> Result<RunResult, ClientError> {
            let prompt = self.last_prompt.lock().unwrap().clone();
            let mut result = RunResult::new("run-1", states::COMPLETED);
            result.final_message = Some(FinalMessage {
                ordinal: 1,
                mid: "m-ans".into(),
                text: mc_mock_runner::child::turn_one_reply(&mc_mock_runner::child::summarize(
                    &prompt,
                )),
            });
            Ok(result)
        }
        async fn entorhinal_call(
            &self,
            _: &SessionRef,
            body: Vec<u8>,
        ) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
            let req: Value = serde_json::from_slice(&body).unwrap();
            match req["method"].as_str().unwrap_or_default() {
                "agent.resolve" => Some(Ok(serde_json::to_vec(&json!({
                    "result": {
                        "agent_id": AGENT,
                        "status": "retired",
                        "gone": {"reason": "deleted", "at": 10},
                        "merged_into": null,
                        "generation": 7,
                        "incarnation": "i"
                    }
                }))
                .unwrap())),
                // The retired agent's listing names no chat: the stamp alone
                // makes the chat a candidate.
                "agent.sessions" => Some(Ok(serde_json::to_vec(&json!({
                    "result": {"incarnation": "i", "next_cursor": null, "sessions": []}
                }))
                .unwrap())),
                "context.session" => match self.context_session_answer.lock().unwrap().clone()? {
                    Ok(val) => Some(Ok(serde_json::to_vec(&json!({"result": val})).unwrap())),
                    Err(code) => Some(Err(EntorhinalRefusal {
                        code,
                        message: "gone".into(),
                        detail: Some(json!({"reason": "deleted", "at": 10})),
                    })),
                },
                _ => None,
            }
        }
    }

    impl Router for GatedRunner {
        async fn select(
            &self,
            request: SelectRequest,
        ) -> Result<SelectAnswer, routing::RouteError> {
            let route = RouteRef::new("anthropic", "claude-opus-5-5");
            let runner = RunnerRef::new(
                request
                    .runners
                    .unwrap_or_else(|| vec!["thalamus-harness".into()])[0]
                    .clone(),
                route.clone(),
            );
            Ok(SelectAnswer::new(
                "dec-1",
                route,
                runner,
                200_000,
                16_000,
                u64::MAX,
                "test",
            ))
        }
        async fn report(&self, _: ReportRequest) {}
    }

    let make_entry = |ord: u64, words: usize| -> Entry {
        let role = if ord % 2 == 1 {
            MsgRole::User
        } else {
            MsgRole::Assistant
        };
        let body_text = (0..words)
            .map(|w| format!("unique_retired_chat_word_{ord}_{w}"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut p = Part::new(
            format!("p{ord}"),
            PartBody::Text {
                text: body_text.into(),
            },
        );
        p.tag = Some(ord);
        Entry::new(ord, format!("m{ord}"), role, ord, vec![p])
    };

    // --- Case 1 & 2 (`NoticeAnswer::SetupRequired` after idle drop, AND in-flight `Notice` race `BUG #9`) ---
    {
        let dir = tempfile::tempdir().unwrap();
        let ctx_path = dir.path().join("context.db");
        let ses_path = dir.path().join("sessions.db");
        drop(ContextDb::create_for_tests(&ctx_path).unwrap());
        let runner = GatedRunner::default();
        *runner.context_session_answer.lock().unwrap() = Some(Err("gone".into()));
        let module = Module::new(
            runner.clone(),
            Settings::default(),
            Some(ContextDb::open(&ctx_path).unwrap()),
            Some(Store::open(&ses_path).unwrap()),
        );
        let key = SessionRef::new("thalamus-harness", "pi", "ses-inflight-notice");
        let route = Route {
            session: key.clone(),
            project: Some(Project {
                id: PROJECT.into(),
                root: "/work/proj".into(),
            }),
            workdir: Some("/work/proj".into()),
            paying_agent: None,
            chat_scope: None,
            agent_id: Some(AGENT.into()),
        };
        let mut setup_req = SetupRequest::new(
            "worker",
            ModelRef::new("anthropic", "claude-opus-5-5"),
            100_000,
            10_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        );
        setup_req.statement_epoch = Some("ep-1".into());
        // Before retire: agent wasn't gone yet when session first set up.
        *runner.context_session_answer.lock().unwrap() = None;
        module.setup(route.clone(), setup_req).unwrap();
        module.idle(&key).await.unwrap();
        let retire = module.retire().unwrap();
        on_writer(&retire.host, |_| Ok(())).await.unwrap();

        // Start an in-flight `Job::Notice` paused inside `RunnerClient::read`!
        let last_entry = make_entry(1, 20);
        let newest_cursor = Cursor::new(
            last_entry.ordinal,
            last_entry.mid.clone(),
            last_entry.digest.clone(),
        );
        runner.entries.lock().unwrap().push(last_entry);
        runner.pause_read.store(true, Ordering::SeqCst);
        let entered = runner.read_entered.notified();
        let mut cond = Conditions::new(
            ModelRef::new("anthropic", "claude-opus-5-5"),
            100_000,
            10_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
        );
        cond.statement_epoch = Some("ep-1".into());
        cond.statement_seq = Some(2);
        let mut nreq = NoticeRequest::new(1, cond.clone());
        nreq.newest = Some(newest_cursor);
        assert_eq!(module.notice(&key, nreq).unwrap(), NoticeAnswer::Received);
        entered.await;

        // The agent was proven retired: its chats are deleted while the
        // notice is in flight. The delete waits for the worker.
        let deleting = tokio::spawn({
            let retire = Arc::clone(&retire);
            async move { super::support_tests::delete_recorded(&retire, AGENT).await }
        });
        // The retire holds the chat id first, then waits for its work.
        while retire.host.gate.retired(&key.session).is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // Meanwhile the chat is refused: a new notice is turned away.
        cond.statement_seq = Some(3);
        assert!(module.notice(&key, NoticeRequest::new(2, cond)).is_err());

        // The notice from before the retire finishes, then the delete.
        runner.pause_read.store(false, Ordering::SeqCst);
        runner.read_release.notify_waiters();
        deleting.await.unwrap();
        on_writer(&retire.host, |_| Ok(())).await.unwrap();

        let conn = Connection::open(&ctx_path).unwrap();
        let texts: i64 = conn
            .query_row(
                "SELECT count(*) FROM message_history_fts WHERE session_id = ?1",
                [&key.session],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            texts, 0,
            "the in-flight notice indexed text after the delete"
        );
        assert!(Store::open(&ses_path).unwrap().load(&key).is_none());
        assert_eq!(
            rows::decided(&conn, &key.session)
                .unwrap()
                .map(|(state, _)| state)
                .as_deref(),
            Some("deleted")
        );
    }

    // --- Case 3: In-flight `start_summary` (`BUG #10`) writes `historian_runs` & `subagent_invocations` after retire! ---
    {
        let dir = tempfile::tempdir().unwrap();
        let ctx_path = dir.path().join("context.db");
        let ses_path = dir.path().join("sessions.db");
        drop(ContextDb::create_for_tests(&ctx_path).unwrap());
        let runner = GatedRunner::default();
        for ord in 1..=14 {
            runner.entries.lock().unwrap().push(make_entry(ord, 120));
        }
        let module = Module::new(
            runner.clone(),
            Settings::default(),
            Some(ContextDb::open(&ctx_path).unwrap()),
            Some(Store::open(&ses_path).unwrap()),
        );
        let key = SessionRef::new("thalamus-harness", "pi", "ses-inflight-summary");
        let route = Route {
            session: key.clone(),
            project: Some(Project {
                id: PROJECT.into(),
                root: "/work/proj".into(),
            }),
            workdir: Some("/work/proj".into()),
            paying_agent: None,
            chat_scope: None,
            agent_id: Some(AGENT.into()),
        };
        let mut setup_req = SetupRequest::new(
            "head",
            ModelRef::new("anthropic", "claude-opus-5-5"),
            10_000,
            2_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        );
        setup_req.statement_epoch = Some("ep-sum".into());
        module.setup(route, setup_req).unwrap();
        module.idle(&key).await.unwrap();
        let retire = module.retire().unwrap();
        on_writer(&retire.host, |_| Ok(())).await.unwrap();
        // Trigger `start_summary` via high-pressure `Notice`, pausing inside `send_child`!
        runner.pause_child.store(true, Ordering::SeqCst);
        let child_entered = runner.child_entered.notified();
        let mut cond = Conditions::new(
            ModelRef::new("anthropic", "claude-opus-5-5"),
            10_000,
            2_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
        );
        cond.statement_epoch = Some("ep-sum".into());
        cond.statement_seq = Some(2);
        cond.last_prompt_tokens = Some(7_500);
        let mut nreq = NoticeRequest::new(1, cond);
        nreq.newest = runner
            .entries
            .lock()
            .unwrap()
            .last()
            .map(|e| Cursor::new(e.ordinal, e.mid.clone(), e.digest.clone()));
        module.notice(&key, nreq).unwrap();
        child_entered.await;

        // The chat is deleted while its summary waits for the model; the
        // delete waits for the summary run to end.
        let deleting = tokio::spawn({
            let retire = Arc::clone(&retire);
            async move { super::support_tests::delete_recorded(&retire, AGENT).await }
        });
        // The retire holds the chat id first, then waits for its work.
        while retire.host.gate.retired(&key.session).is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        runner.pause_child.store(false, Ordering::SeqCst);
        runner.child_release.notify_waiters();
        deleting.await.unwrap();
        on_writer(&retire.host, |_| Ok(())).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        on_writer(&retire.host, |_| Ok(())).await.unwrap();
        let conn = Connection::open(&ctx_path).unwrap();
        for table in ["historian_runs", "subagent_invocations", "compartments"] {
            let rows: i64 = conn
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE session_id = ?1"),
                    [&key.session],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                rows, 0,
                "{table}: the in-flight summary wrote after the delete"
            );
        }
        assert_eq!(
            rows::decided(&conn, &key.session)
                .unwrap()
                .map(|(state, _)| state)
                .as_deref(),
            Some("deleted")
        );
    }
}
