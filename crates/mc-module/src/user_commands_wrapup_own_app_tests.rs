use super::*;
use crate::context_db::ContextDb;
use mc_ports::own_app::test_support::Owner;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[path = "user_commands_wrapup_worker_review_tests.rs"]
mod review;

#[tokio::test(start_paused = true)]
async fn personal_wrapup_closes_after_publication_without_turn_two() {
    personal_wrapup(false, false).await;
}

#[tokio::test(start_paused = true)]
async fn personal_wrapup_uses_one_conversation_for_both_turns_beside_a_managed_chat() {
    personal_wrapup(true, true).await;
}

#[tokio::test(start_paused = true)]
async fn wrapup_history_saved_by_the_own_app_reaches_the_runner_without_a_notice() {
    let (views, at_end) = personal_wrapup(false, false).await;
    assert_eq!(views.len(), 1);
    assert_eq!(move_floor::cut_of(&views[0]), Some("m22"));
    assert_eq!(
        at_end, 1,
        "the runner can take the view without waiting for the app's task teardown"
    );
}

async fn personal_wrapup(two_turns: bool, with_managed: bool) -> (Vec<View>, usize) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&db_path).unwrap();
    let (session, _, mut settings) = wrapup::ready();
    settings.memory_enabled = two_turns;
    let mut replies = std::collections::HashMap::new();
    let saved_at_end = Arc::new(AtomicBool::new(false));
    let saved = saved_at_end.clone();
    let diagnostics = Arc::new(Mutex::new(Vec::new()));
    let stage_at_end = diagnostics.clone();
    let trace_at_end = Arc::new(Mutex::new(std::sync::Weak::<Trace>::new()));
    let task_trace = trace_at_end.clone();
    let offered_at_end = Arc::new(AtomicUsize::new(0));
    let offered = offered_at_end.clone();
    let owner = Owner::new(move |method, params| {
        let task = || params["task_id"].as_str().unwrap();
        Ok(match method {
            "personal.task_model" => json!({"result":{"choice":{
                "provider":"anthropic","model":"claude-haiku-5-5","sign_in":"fixture/account:one",
                "context":400_000,"output":32_000,"source":"configured"
            }}}),
            "personal.task_run" => {
                let messages = params["messages"].as_array().unwrap();
                let prompt = messages.last().unwrap()["text"].as_str().unwrap();
                let reply = if messages.len() == 1 {
                    let mut summary = mc_mock_runner::child::summarize(prompt);
                    if two_turns {
                        summary = summary.replace("</output>",
                            "<facts><PROJECT_RULES>\n* [at_compartment=1 messages=2-2] Check the parser.\n</PROJECT_RULES></facts></output>");
                    }
                    mc_mock_runner::child::turn_one_reply(&summary)
                } else {
                    let decisions = mc_mock_runner::child::facts_of(prompt).into_iter().map(|(id, _)|
                        format!(r#"{{"fact_id":{id},"action":"abstain","check":"no memory matches"}}"#)).collect::<Vec<_>>();
                    mc_mock_runner::child::turn_two_reply(&decisions)
                };
                assert!(replies.insert(task().to_owned(), reply).is_none());
                json!({"result":{"task_id":task(),"state":"running"}})
            }
            "personal.task_result" => json!({"result":{"task_id":task(),"state":"done",
                "text":replies[task()],"cut":false,
                "usage":{"input":100,"output":30,"cache_read":40,"cache_write":20}}}),
            "personal.task_end" => {
                let trace = task_trace.lock().unwrap().upgrade().unwrap();
                offered.store(
                    trace.runner.offered.lock().unwrap().len(),
                    Ordering::Relaxed,
                );
                let conn = rusqlite::Connection::open(&db_path).unwrap();
                let summaries = conn
                    .query_row(
                        "SELECT count(*) FROM compartments WHERE session_id='personal'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .unwrap();
                assert!(
                    summaries > 0,
                    "the conversation ended before its summary was saved"
                );
                if two_turns {
                    saved.store(
                        conn.query_row(
                            "SELECT count(*) FROM memory_decision_receipts r
                              JOIN memory_pending_facts f ON f.id = r.fact_id
                              JOIN memory_publications p ON p.publication_id = f.publication_id
                              WHERE p.source_session_id = 'personal'
                                AND json_extract(r.receipt_json,'$.reason') = 'abstain'",
                            [],
                            |row| row.get::<_, i64>(0),
                        )
                        .unwrap()
                            > 0,
                        Ordering::Relaxed,
                    );
                    *stage_at_end.lock().unwrap() = conn
                        .prepare(
                            "SELECT json_array(s.stage, s.state, s.reply_json, f.state, f.reason)
                           FROM memory_stage_attempts s
                           LEFT JOIN memory_pending_facts f ON f.publication_id=s.publication_id
                          WHERE s.session_id='personal' ORDER BY s.started_at, s.stage",
                        )
                        .unwrap()
                        .query_map([], |row| row.get::<_, String>(0))
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap();
                }
                json!({"result":{"ended":true}})
            }
            _ => panic!("unexpected call {method}"),
        })
    });
    let trace = Arc::new(Trace {
        complete: true,
        app: Some(owner),
        ..Trace::default()
    });
    *trace_at_end.lock().unwrap() = Arc::downgrade(&trace);
    *trace.runner.entries.lock().unwrap() = session.index.entries().to_vec();
    let module = crate::module::Module::new(SummaryClient(trace.clone()), settings, Some(db), None);
    let setup_chat = |name, personal| {
        let route = crate::personal::tests::route(
            dir.path(),
            name,
            personal,
            subc_protocol::scope::ScopeKind::Head,
        );
        let mut setup = crate::personal::tests::setup("head");
        setup.newest = session.index.entries().last().map(cursor);
        let key = route.session.clone();
        module.setup(route, setup).unwrap();
        key
    };
    let personal = setup_chat("personal", true);
    let managed = with_managed.then(|| setup_chat("managed", false));
    module.idle(&personal).await.unwrap();
    let personal_run = run_wrapup(&module, &personal, true);
    if let Some(managed) = &managed {
        tokio::join!(personal_run, run_wrapup(&module, managed, false));
    } else {
        personal_run.await;
    }
    module.idle(&personal).await.unwrap();
    if let Some(managed) = &managed {
        module.idle(managed).await.unwrap();
    }
    let calls = trace.app.as_ref().unwrap().calls();
    let methods: Vec<_> = calls.iter().map(|(method, _)| method.as_str()).collect();
    let mut expected = vec![
        "personal.task_model",
        "personal.task_run",
        "personal.task_result",
    ];
    if two_turns {
        expected.extend(["personal.task_run", "personal.task_result"]);
    }
    expected.push("personal.task_end");
    assert_eq!(methods, expected, "{:?}", diagnostics.lock().unwrap());
    if two_turns {
        assert_eq!(calls[1].1["conversation"], calls[3].1["conversation"]);
        assert_eq!(calls[1].1["messages"][0], calls[3].1["messages"][0]);
        assert!(
            saved_at_end.load(Ordering::Relaxed),
            "the conversation ended before its fact was durably decided: {:?}",
            diagnostics.lock().unwrap()
        );
    }
    assert_eq!(calls[0].1["chat"], "personal");
    assert_eq!(
        trace.selects.lock().unwrap().len(),
        usize::from(with_managed)
    );
    let children = trace.children.lock().unwrap();
    assert_eq!(children.len(), usize::from(with_managed));
    if let Some((_, request)) = children.first() {
        assert!(request.contains("[22]") || request.contains("-22]"));
        assert!(!request.contains("[23]"));
        assert!(!request.contains("Check the parser."));
    }
    let mut offered = trace.runner.offered.lock().unwrap();
    (
        std::mem::take(&mut *offered),
        offered_at_end.load(Ordering::Relaxed),
    )
}

async fn run_wrapup(
    module: &crate::module::Module<SummaryClient>,
    key: &SessionRef,
    personal: bool,
) {
    let caller = subc_protocol::Principal::Reserved {
        module_id: "occipital".into(),
    };
    let send = |body: Value| {
        let caller = &caller;
        async move {
            let body = serde_json::to_vec(&body).unwrap();
            if personal {
                module
                    .command_on_personal_chat(crate::user_commands::decode(&body).unwrap().unwrap())
                    .await
                    .unwrap()
            } else {
                module.command_request(caller, &body).await.unwrap()
            }
        }
    };
    let mut params = wire::ModulePreviewRequest::new(
        "wrapup",
        wire::Subject::session(wire::SessionRef::new(
            &key.runner,
            &key.harness,
            &key.session,
        )),
        Default::default(),
        wire::Caller::new("desktop", "operator_app"),
    );
    params.args.insert("messages_to_keep".into(), json!(2));
    let preview = send(json!({"method":"commands.preview","params":&params})).await;
    assert_eq!(preview["available"], true, "{preview}");
    let preview: wire::Preview = serde_json::from_value(preview).unwrap();
    let run = wire::ModuleRunRequest::new(params, preview.version, "personal-wrapup");
    let answer = send(json!({"method":"commands.run","params":run})).await;
    assert_eq!(answer["outcome"], "scheduled", "{answer}");
}
