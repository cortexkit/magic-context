use std::sync::{atomic::Ordering, Arc};
use std::time::Duration;

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role, SessionRef};
use rusqlite::{params, Connection};

use crate::context_db::ContextDb;
use crate::search::background::test_support::{entries, last_active, Fixture};

#[tokio::test]
async fn a_stalled_background_read_does_not_hold_rides_pre_user_or_another_session() {
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::notice::{Conditions, NoticeRequest};
    use cortexkit_role_compaction::ride::{RideCause, RideRequest};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
    let f = Fixture::new(3);
    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    let other = SessionRef::new("runner", "pi", "other");
    let model = ModelRef::new("test", "model");
    let rules = ProviderRules::new(SignedParts::None, EditCost::Suffix);
    for key in [&f.key, &other] {
        let setup = SetupRequest::new(
            "head",
            model.clone(),
            1_000_000,
            128_000,
            rules.clone(),
            vec![],
            1,
        )
        .with_newest(f.client.cursor().unwrap());
        module
            .setup(
                Route {
                    session: key.clone(),
                    project: None,
                    workdir: None,
                    paying_agent: None,
                    chat_scope: None,
                    agent_id: None,
                },
                setup,
            )
            .unwrap();
        module.idle(key).await.unwrap();
    }
    let pause = Arc::new(tokio::sync::Semaphore::new(0));
    *f.client.pause.lock().unwrap() = Some(pause.clone());
    let mut all = entries(4, "old");
    let added = all.pop().unwrap();
    f.client.entries.lock().unwrap().push(added.clone());
    let conditions: Conditions=serde_json::from_value(serde_json::json!({"model":model,"context_window":1000000,"output_reserve":128000,"rules":rules,"now":2,"last_prompt_tokens":436000})).unwrap();
    let mut request =
        NoticeRequest::new(1, conditions.clone()).with_newest(f.client.cursor().unwrap());
    request.entries = vec![added];
    module.notice(&f.key, request).unwrap();
    let gap_worker = f.worker();
    let gap = SessionRef::new("runner", "pi", "missing-archive");
    gap_worker.mark(&gap, f.client.mark(None));
    f.client.started.notified().await;
    tokio::time::timeout(Duration::from_millis(500), async {
        module.idle_foreground(&f.key).await.unwrap();
        for key in [&f.key, &other] {
            module
                .pre_user(key, "continue with the focused verification", 2)
                .await;
            module
                .ride(
                    key,
                    RideRequest::new(vec![RideCause::SurfaceChange], 500, conditions.clone()),
                )
                .await
                .unwrap();
        }
    })
    .await
    .expect("foreground work waited for a stalled background runner read");
    *f.client.pause.lock().unwrap() = None;
    pause.add_permits(1);
    module.search_idle(&f.key).await.unwrap();
    gap_worker.idle(&gap).await.unwrap();
}

#[tokio::test]
async fn stop_session_does_not_cancel_the_chat_search_index() {
    use crate::{module::Module, pass::Settings};

    let f = Fixture::new(1);
    let pause = Arc::new(tokio::sync::Semaphore::new(0));
    *f.client.pause.lock().unwrap() = Some(pause.clone());
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    f.client.started.notified().await;

    let module = Module::new((*f.client).clone(), Settings::default(), None, None);
    let key = cortexkit_role_tool_provider::stop_session::SessionKey::new(
        &f.key.runner,
        &f.key.harness,
        &f.key.session,
    );
    assert!(module
        .stop_session(key, "stop-index".into())
        .await
        .items
        .is_empty());
    *f.client.pause.lock().unwrap() = None;
    pause.add_permits(1);
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(1);
}

#[tokio::test]
async fn runner_activity_classifies_new_rows_from_the_session_preset() {
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};

    for (preset, expected) in [("worker", 1), ("reader", 1), ("head", 0)] {
        let f = Fixture::new(3);
        let module = Module::new(
            (*f.client).clone(),
            Settings::default(),
            Some(ContextDb::open(&f.path).unwrap()),
            None,
        );
        let route = Route {
            session: f.key.clone(),
            project: None,
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        };
        let setup = SetupRequest::new(
            preset,
            ModelRef::new("test", "model"),
            1_000_000,
            128_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        )
        .with_newest(f.client.cursor().unwrap());
        module.setup(route, setup).unwrap();
        module.idle_foreground(&f.key).await.unwrap();
        module.search_idle(&f.key).await.unwrap();

        let conn = Connection::open(&f.path).unwrap();
        let is_subagent: i64 = conn
            .query_row(
                "SELECT is_subagent FROM session_meta WHERE harness=?1 AND session_id=?2",
                params![f.key.harness, f.key.session],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(is_subagent, expected, "preset {preset}");
        assert_eq!(last_active(&conn, &f.key), Some(3));
    }
}

#[tokio::test]
async fn session_messages_never_enter_the_search_index() {
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};

    let f = Fixture::new(3);
    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    let route = Route {
        session: f.key.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let setup = SetupRequest::new(
        "session",
        ModelRef::new("test", "model"),
        1_000_000,
        128_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    )
    .with_newest(f.client.cursor().unwrap());
    module.setup(route, setup).unwrap();
    module.idle_foreground(&f.key).await.unwrap();
    module.search_idle(&f.key).await.unwrap();
    // The historian fence is ordered after earlier jobs on the context writer.
    assert!(module.historian_idle().await.is_none());

    f.assert_rows(0);
    let conn = Connection::open(&f.path).unwrap();
    let metadata = conn
        .query_row(
            "SELECT is_subagent FROM session_meta WHERE harness=?1 AND session_id=?2",
            params![f.key.harness, f.key.session],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(
        metadata,
        crate::preset::HistorySource::CleanSlate.column_value()
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM message_fts_rowid_map", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn a_suspended_session_posts_no_search_marks() {
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
    let f = Fixture::new(3);
    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    let route = Route {
        session: f.key.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    // A refused transcript read suspends compaction and must not independently
    // start a background retry on the very same permission refusal.
    f.client.refuse_read.store(1, Ordering::SeqCst);
    let setup = SetupRequest::new(
        "head",
        ModelRef::new("test", "model"),
        1_000_000,
        128_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    )
    .with_newest(f.client.cursor().unwrap());
    module.setup(route, setup).unwrap();
    module.idle_foreground(&f.key).await.unwrap();
    module.search_idle(&f.key).await.unwrap();
    assert_eq!(
        f.client.reads.load(Ordering::SeqCst),
        1,
        "suspended Setup still posted background search work"
    );
}

#[tokio::test]
async fn person_facing_setup_reprojects_existing_search_rows_without_changing_the_runner_digest() {
    use crate::search::messages;
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
    use serde_json::json;

    let f = Fixture::new(3);
    let tool = |name, input| {
        Part::new(
            "tool",
            PartBody::Tool(ToolPart::new("c", name, input, ToolStatus::Completed)),
        )
    };
    let text = || {
        Part::new(
            "text",
            PartBody::Text {
                text: "sent".into(),
            },
        )
    };
    let ordinary = Entry::new(
        1,
        "ordinary",
        Role::Assistant,
        0,
        vec![text(), tool("read", json!({"path":"a.rs"}))],
    );
    let spoken = Entry::new(
        2,
        "spoken",
        Role::Assistant,
        0,
        vec![
            text(),
            tool(
                "say",
                json!({"text":"The sapphire deployment is complete."}),
            ),
        ],
    );
    f.client.entries.lock().unwrap()[..2].clone_from_slice(&[ordinary.clone(), spoken.clone()]);
    let mut conn = Connection::open(&f.path).unwrap();
    let stored = |conn: &Connection, id: &str| -> (String, String, i64) {
        conn.query_row(
            "SELECT source_version,normalized_content_hash,updated_at FROM message_history_source WHERE session_id=?1 AND message_id=?2",
            params![f.key.session,id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap()
    };
    // Seed a row as an older build projected it: the index saw only the text part,
    // but stored the runner's digest for the whole message.
    let mut old = spoken.clone();
    old.parts.truncate(1);
    messages::index(&mut conn, &f.key.harness, &f.key.session, &[ordinary, old]).unwrap();
    conn.execute("UPDATE message_history_source SET updated_at=0", [])
        .unwrap();
    let before_ordinary = stored(&conn, "ordinary");
    let before_spoken = stored(&conn, "spoken");
    assert_eq!(before_spoken.0, spoken.digest.to_string());
    assert!(messages::app_page(
        &conn,
        &crate::storage_name::StorageId::own(&f.key.session),
        "sapphire",
        0,
        10
    )
    .is_empty());

    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    module
        .setup(
            Route {
                session: f.key.clone(),
                project: None,
                workdir: None,
                paying_agent: None,
                chat_scope: None,
                agent_id: None,
            },
            SetupRequest::new(
                "head",
                ModelRef::new("test", "model"),
                1_000_000,
                128_000,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
                vec![],
                1,
            )
            .with_newest(f.client.cursor().unwrap()),
        )
        .unwrap();
    module.idle(&f.key).await.unwrap();
    assert_eq!(
        messages::app_page(
            &conn,
            &crate::storage_name::StorageId::own(&f.key.session),
            "sapphire",
            0,
            10
        )
        .len(),
        1
    );
    let after_spoken = stored(&conn, "spoken");
    assert_eq!(after_spoken.0, before_spoken.0);
    assert_ne!(after_spoken.1, before_spoken.1);
    assert_eq!(stored(&conn, "ordinary"), before_ordinary);
}

#[tokio::test]
async fn setup_reconciles_an_older_changed_tool_even_when_the_tip_id_did_not_change() {
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
    let f = Fixture::new(5);
    let tool = |output: &str| {
        let mut tool = ToolPart::new(
            "call",
            "read",
            serde_json::json!({"path":"a.rs"}),
            ToolStatus::Completed,
        );
        tool.output = Some(output.into());
        tool.output_bytes = Some(output.len() as u64);
        Entry::new(
            3,
            "tool",
            Role::Assistant,
            3,
            vec![Part::new("tool-part", PartBody::Tool(tool))],
        )
    };
    f.client.entries.lock().unwrap()[2] = tool("old result");
    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    let setup = || {
        SetupRequest::new(
            "head",
            ModelRef::new("test", "model"),
            1_000_000,
            128_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        )
        .with_newest(f.client.cursor().unwrap())
    };
    let route = Route {
        session: f.key.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    module.setup(route.clone(), setup()).unwrap();
    module.idle(&f.key).await.unwrap();
    let tip = f.client.cursor().unwrap();
    f.client.entries.lock().unwrap()[2] = tool("updated result after interrupted notice");
    assert_eq!(f.client.cursor().unwrap(), tip);
    module.setup(route, setup()).unwrap();
    module.idle(&f.key).await.unwrap();
    let conn = Connection::open(&f.path).unwrap();
    let digest:String=conn.query_row("SELECT source_version FROM message_history_source WHERE session_id=?1 AND message_ordinal=3",[&f.key.session],|r|r.get(0)).unwrap();
    assert_eq!(
        digest,
        f.client.entries.lock().unwrap()[2].digest,
        "stale source digest survived Setup reconciliation"
    );
    let source: usize = conn
        .query_row("SELECT COUNT(*) FROM message_history_source", [], |r| {
            mc_base::storage_values::read_unsigned(r, 0)
        })
        .unwrap();
    let fts: usize = conn
        .query_row("SELECT COUNT(*) FROM message_history_fts", [], |r| {
            mc_base::storage_values::read_unsigned(r, 0)
        })
        .unwrap();
    assert_eq!(
        (source, fts),
        (5, 4),
        "tool-only output remains excluded from FTS, with one source row per entry"
    );
}

#[tokio::test]
async fn module_setup_makes_a_restored_sealed_part_searchable_again() {
    use crate::{module::Module, pass::Settings, route::Route, search::messages};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};

    let f = Fixture::new(4);
    f.client.seal(1..=2, "missing");
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    drop(worker);

    let conn = Connection::open(&f.path).unwrap();
    let matches = || {
        let mut numbers = messages::app_page(
            &conn,
            &crate::storage_name::StorageId::own(&f.key.session),
            "searchable",
            0,
            10,
        )
        .into_iter()
        .map(|hit| hit.number)
        .collect::<Vec<_>>();
        numbers.sort_unstable();
        numbers
    };
    assert_eq!(matches(), [3, 4]);
    f.client.restore_sealed_parts();

    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    let route = Route {
        session: f.key.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let setup = SetupRequest::new(
        "head",
        ModelRef::new("test", "model"),
        1_000_000,
        128_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    )
    .with_newest(f.client.cursor().unwrap());
    module.setup(route, setup).unwrap();
    module.idle_foreground(&f.key).await.unwrap();
    module.search_idle(&f.key).await.unwrap();

    assert_eq!(matches(), [1, 2, 3, 4]);
}
