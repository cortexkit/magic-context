use super::*;
use cortexkit_role_compaction::{
    notice::{Conditions, Event},
    read::{Cursor, Head},
    ride::{RideAnswer, RideCause, RideRequest},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::{ModelRef, SetupRequest},
    view::ViewRefusal,
};

const NOW: i64 = 1_800_000_000_000;

fn database(dir: &std::path::Path) -> crate::context_db::ContextDb {
    let mut db = crate::context_db::ContextDb::create_for_tests(&dir.join("context.db")).unwrap();
    db.diagnostics = Arc::new(crate::diagnostics_findings::Events::at_test_time(NOW));
    db
}

async fn findings(handler: &Handler) -> Value {
    bind(
        handler,
        90,
        RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        },
        None,
        basal(),
        flow_scope(),
    )
    .await;
    let (code, response) = call(
        handler,
        90,
        json!({"method": crate::diagnostics_findings::OP}),
    )
    .await;
    assert_eq!(code, "ok");
    assert_eq!(response["result"]["generated_at_ms"], NOW);
    response["result"]["findings"].clone()
}

/// A module that holds one chat with one message, set up by its runner.
fn module_with_a_chat(
    dir: &std::path::Path,
    db: crate::context_db::ContextDb,
) -> (Handler, SessionRef, Cursor, Conditions) {
    let session = SessionRef::new("diagnostic-runner", "pi", "diagnostic-chat");
    let mut client = SubcRunnerClient::new(
        dir.join("no-daemon"),
        Arc::new(ChildScopes::new("diagnostic-flow")),
    );
    let entry = Entry::new(
        1,
        "message",
        cortexkit_role_compaction::read::Role::User,
        1,
        vec![],
    );
    let newest = Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone());
    let mut head = Head::new();
    head.newest = Some(newest.clone());
    client.test_runner_entries = Some((session.clone(), ReadPage::new(vec![entry], head)));
    let handler = Handler::new(Module::new(
        client,
        crate::pass::Settings::default(),
        Some(db),
        None,
    ));
    let route = Route {
        session: session.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let model = ModelRef::new("test", "model");
    let rules = ProviderRules::new(SignedParts::None, EditCost::Suffix);
    let mut request = SetupRequest::new(
        "head",
        model.clone(),
        100_000,
        1_000,
        rules.clone(),
        vec![],
        1,
    );
    request.newest = Some(newest.clone());
    handler.module.setup(route, request).unwrap();
    let conditions = Conditions::new(model, 100_000, 1_000, rules);
    (handler, session, newest, conditions)
}

#[tokio::test]
async fn diagnostics_flow_returns_a_refusal_published_by_its_own_module_session() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    // The ride's view needs something to show.
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories(level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status)
             VALUES ('global', 'self', 'mc:user-unsorted', 'USER_MEMORY',
                 'Prefers short answers', 'h-user', 1, 1, 1, 1, 'active')",
            [],
        )
    })
    .unwrap();
    let (handler, session, newest, conditions) = module_with_a_chat(dir.path(), db);
    let ride = RideRequest::new(vec![RideCause::ModelChange], 30_000, conditions.clone());
    let RideAnswer::View { view } = handler.module.ride(&session, ride).await.unwrap() else {
        panic!("the session needs to hand a view to the runner");
    };
    let mut notice = NoticeRequest::new(1, conditions);
    notice.newest = Some(newest);
    notice.events.push(Event::ViewRefused {
        version: view.version,
        refusal: ViewRefusal::BadChecksum,
    });
    handler.module.notice(&session, notice).unwrap();
    handler.module.idle_foreground(&session).await.unwrap();
    let findings = findings(&handler).await;
    assert_eq!(findings.as_array().unwrap().len(), 1, "{findings}");
    assert_eq!(findings[0]["check"], "view_refused");
    assert_eq!(
        findings[0]["key"],
        r#"["diagnostic-runner","pi","bad_checksum"]"#
    );
    assert_eq!(findings[0]["samples"][0]["chat_id"], session.session);
    assert_eq!(findings[0]["samples"][0]["view_version"], view.version);
}

#[tokio::test]
async fn diagnostics_flow_returns_the_index_failures_of_its_own_module() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER no_index BEFORE INSERT ON message_history_index
             BEGIN SELECT RAISE(ABORT, 'injected write failure'); END",
        )
    })
    .unwrap();
    let (handler, session, newest, conditions) = module_with_a_chat(dir.path(), db);
    for seq in 1..=3 {
        let mut notice = NoticeRequest::new(seq, conditions.clone());
        notice.newest = Some(newest.clone());
        handler.module.notice(&session, notice).unwrap();
        handler.module.idle_foreground(&session).await.unwrap();
        let error = handler.module.search_idle(&session).await.unwrap_err();
        assert!(error.contains("injected write failure"), "{error}");
    }
    let findings = findings(&handler).await;
    assert_eq!(findings.as_array().unwrap().len(), 1, "{findings}");
    assert_eq!(findings[0]["check"], "index_write_failures");
    assert!(findings[0]["count"].as_u64().unwrap() >= 3, "{findings}");
    assert_eq!(findings[0]["samples"][0]["chat_id"], session.session);
}

#[tokio::test]
async fn diagnostics_flow_reports_refused_reader_without_trying_the_writer() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let writer_reads = Arc::new(AtomicUsize::new(0));
    db.with_connection(|conn| {
        // The connection stays usable but an incompatible schema revision
        // causes a new background reader to refuse it on open.
        conn.execute("DELETE FROM schema_migrations", []).unwrap();
        conn.execute("INSERT INTO subagent_invocations (session_id,harness,subagent,task,started_at,ended_at,status,error)
            VALUES ('s','pi','historian','turn_one',?1-6,?1-5,'failed','timeout'),
                   ('s','pi','historian','turn_one',?1-4,?1-3,'failed','timeout'),
                   ('s','pi','historian','turn_one',?1-2,?1-1,'failed','timeout')", [NOW]).unwrap();
        let count = writer_reads.clone();
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(ctx.action, AuthAction::Read { .. } | AuthAction::Select) {
                count.fetch_add(1, Ordering::SeqCst);
            }
            Authorization::Allow
        })).unwrap();
    });
    let handler = Handler::new(Module::new(
        SubcRunnerClient::new(
            dir.path().join("no-daemon"),
            Arc::new(ChildScopes::new("diagnostic-reader")),
        ),
        crate::pass::Settings::default(),
        Some(db),
        None,
    ));
    writer_reads.store(0, Ordering::SeqCst);
    let findings = findings(&handler).await;
    let checks = findings
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["check"].as_str().unwrap(),
                f["key"].as_str().unwrap(),
                f["severity"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        checks,
        [
            ("evidence_unavailable", "nightly_task_failures", "error"),
            ("evidence_unavailable", "summary_failures", "error"),
        ]
    );
    assert_eq!(writer_reads.load(Ordering::SeqCst), 0);
}
