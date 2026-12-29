use super::tests::{key, replica, request};
use super::*;
use cortexkit_causes::Causes;

struct RefusedRead {
    cause: Option<&'static str>,
    method: &'static str,
    params: Value,
    refusal: Refusal,
    legacy: &'static str,
}

impl RefusedRead {
    fn read(
        replica: &mut Replica,
        cause: Option<&'static str>,
        method: &'static str,
        params: Value,
        legacy: &'static str,
    ) -> Self {
        let refusal = replica.read(method, &params).unwrap_err();
        Self {
            cause,
            method,
            params,
            refusal,
            legacy,
        }
    }
}

async fn deleting_chat_refusal(params: Value) -> Refusal {
    use crate::agent_data::{gate::Retired, journal::Journal};
    use crate::{child_scopes::ChildScopes, module::Module, transport::SubcRunnerClient};

    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::in_memory();
    journal.gate().hold_retired("old-chat", Retired::Deleting);
    let module = Module::with_journal(
        SubcRunnerClient::new(
            dir.path().join("no-daemon.json"),
            Arc::new(ChildScopes::new("test")),
        ),
        crate::pass::Settings::default(),
        None,
        None,
        Arc::new(journal),
        false,
    );
    module
        .app_request("context.head", params)
        .await
        .unwrap_err()
}

async fn refused_reads() -> Vec<RefusedRead> {
    let mut plain = replica(None);
    let mut no_session_store = replica(None);
    no_session_store.snapshots.clear();
    no_session_store.load_failed = true;
    let mut installed = replica(None);
    installed.snapshots.clear();
    installed.known.insert(key());
    let (_store_dir, _, context) = tests::summary_db(1);
    let mut summaries = replica(Some(context));
    let sessions = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&sessions.path().join("sessions.db")).unwrap();
    store
        .save(&key(), &crate::store::Durable::default())
        .unwrap();
    installed.store = Some(Connection::open(&store.path).unwrap());
    let mut unread = replica(None);
    unread.snapshots.clear();
    unread.known.insert(key());
    unread.load_failed = true;
    let mut unready = replica(None);
    unready.snapshots.get_mut(&key()).unwrap().ready = false;
    let mut duplicate = replica(None);
    duplicate
        .known
        .insert(SessionRef::new("other", "opencode2", "s"));

    let memory = fixture_tests::Fixture::new();
    let mut memories = memory.replica();
    memory
        .context()
        .execute(
            "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
             normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
         VALUES (100, 'project', ?1, 'swe:naming', 'NAMING', ?2, 'oversize', 1, 1, 1, 1)",
            params![fixture_tests::EMPTY, "x".repeat(REPLY_BUDGET)],
        )
        .unwrap();

    let mut head = head::ReadState::default();
    let view = |version, text| {
        use cortexkit_role_compaction::view::{Edit, View};
        View::seal(
            version,
            crate::summary::head::head_ops(text, crate::summary::head::M1_EMPTY, None)
                .into_iter()
                .map(|op| Edit::new(version, op))
                .collect(),
        )
    };
    head.record(&view(7, "The old context"), None, "provider/model");
    head.confirm(7);
    plain.heads.insert(key(), head);
    let before = plain.read("context.head", &request(json!({}))).unwrap();
    let prior_view = before["as_of"]["view"].as_u64().unwrap();
    assert_eq!(prior_view, 7);
    plain.heads.get_mut(&key()).unwrap().record(
        &view(8, "The new context"),
        None,
        "provider/model",
    );

    let deleting = json!({"session":SessionRef::new("app-alias", "mock", "old-chat")});
    use RefusedRead as R;
    vec![
        R::read(
            &mut plain,
            Some("memories_unreadable"),
            "projects.list",
            json!({}),
            r#"{"code":"store_unavailable","message":"The memory store could not be read."}"#,
        ),
        R::read(
            &mut no_session_store,
            Some("chats_unreadable"),
            "context.states",
            request(json!({"message_ids":["m1"]})),
            r#"{"code":"store_unavailable","message":"The session store could not be read."}"#,
        ),
        // Without the summaries nobody can say that this one is gone.
        R::read(
            &mut plain,
            Some("chats_unreadable"),
            "context.compartment",
            request(json!({"compartment_id":"1"})),
            r#"{"code":"compartment_not_found","message":"No compartment matches the id."}"#,
        ),
        R::read(
            &mut plain,
            Some("search_unreadable"),
            "context.search",
            json!({"query":"hello","scope":{"session":key()}}),
            r#"{"code":"store_unavailable","message":"The message search index could not be read."}"#,
        ),
        R::read(
            &mut installed,
            Some("chat_ready_with_next_message"),
            "session_data.read",
            request(json!({"section":"meta"})),
            r#"{"code":"store_unavailable","detail":{"reason":"waits_for_next_message"},"message":"The session is ready with its next message."}"#,
        ),
        // The next message doesn't help while the store can't be read.
        R::read(
            &mut unread,
            Some("chats_unreadable"),
            "session_data.read",
            request(json!({"section":"meta"})),
            r#"{"code":"store_unavailable","detail":{"reason":"waits_for_next_message"},"message":"The session is ready with its next message."}"#,
        ),
        R::read(
            &mut unready,
            Some("chat_not_started"),
            "context.states",
            request(json!({"message_ids":["m1"]})),
            r#"{"code":"store_unavailable","message":"The session transcript is not ready."}"#,
        ),
        R::read(
            &mut unready,
            Some("chat_not_started"),
            "session_data.read",
            request(json!({"section":"token_breakdown"})),
            r#"{"code":"store_unavailable","message":"The session transcript is not ready."}"#,
        ),
        R::read(
            &mut memories,
            Some("project_without_chats"),
            "memories.page",
            json!({"level":"project","owner":"pj-0000000000000000"}),
            r#"{"code":"project_unknown","message":"No session of this project has been set up with Magic Context."}"#,
        ),
        R::read(
            &mut memories,
            Some("project_without_chats"),
            "memories.page",
            json!({"level":"project","owner":"some other project reference"}),
            r#"{"code":"project_unknown","message":"No session of this project has been set up with Magic Context."}"#,
        ),
        R::read(
            &mut memories,
            None,
            "facts.page",
            json!({"project":"agent:staging-sample"}),
            r#"{"code":"project_unknown","message":"No session of this project has been set up with Magic Context."}"#,
        ),
        R::read(
            &mut memories,
            Some("memory_gone"),
            "memories.get",
            json!({"id":99999}),
            r#"{"code":"memory_not_found","message":"No memory matches the id."}"#,
        ),
        R::read(
            &mut summaries,
            Some("summary_gone"),
            "context.compartment",
            request(json!({"compartment_id":"99999"})),
            r#"{"code":"compartment_not_found","message":"No compartment matches the id."}"#,
        ),
        R::read(
            &mut plain,
            Some("chat_unknown"),
            "context.states",
            json!({"session":SessionRef::new("thalamus-harness", "opencode2", "missing"),"message_ids":["m1"]}),
            r#"{"code":"session_not_found","message":"No session matches the reference."}"#,
        ),
        R::read(
            &mut duplicate,
            Some("chat_not_unique"),
            "context.states",
            request(json!({"message_ids":["m1"]})),
            r#"{"code":"session_ambiguous","message":"More than one conversation matches the session."}"#,
        ),
        R {
            cause: Some("chat_being_deleted"),
            method: "context.head",
            refusal: deleting_chat_refusal(deleting.clone()).await,
            params: deleting,
            legacy: r#"{"code":"session_not_found","message":"No session matches the reference."}"#,
        },
        R::read(
            &mut plain,
            Some("head_changed_meanwhile"),
            "context.head_section",
            request(json!({"view":prior_view,"slot":"baseline","section":0})),
            r#"{"code":"head_changed","message":"The session head changed. Read context.head again."}"#,
        ),
        R::read(
            &mut plain,
            None,
            "context.head_section",
            request(json!({"view":999,"slot":"baseline","section":0})),
            r#"{"code":"head_changed","message":"The session head changed. Read context.head again."}"#,
        ),
        // An older version that this chat never confirmed didn't change.
        R::read(
            &mut plain,
            None,
            "context.head_section",
            request(json!({"view":3,"slot":"baseline","section":0})),
            r#"{"code":"head_changed","message":"The session head changed. Read context.head again."}"#,
        ),
        R::read(
            &mut memories,
            Some("answer_too_large"),
            "memories.page",
            json!({"level":"project","owner":fixture_tests::EMPTY}),
            r#"{"code":"reply_too_large","message":"One row of this read exceeds the frame budget."}"#,
        ),
        R::read(
            &mut plain,
            Some("function_unknown"),
            "context.not_a_method",
            json!({}),
            r#"{"code":"app_op_unavailable","message":"This app operation is not available."}"#,
        ),
        R::read(
            &mut plain,
            None,
            "context.states",
            json!({}),
            r#"{"code":"invalid_params","detail":{"field":"params"},"message":"Invalid params."}"#,
        ),
        R::read(
            &mut memories,
            None,
            "memories.page",
            json!({"level":"project","owner":fixture_tests::EMPTY,"cursor":"made-up"}),
            r#"{"code":"bad_cursor","message":"The cursor is not one this read made with these filters."}"#,
        ),
        R::read(
            &mut summaries,
            None,
            "context.search",
            json!({"query":"hello","scope":{"session":key()},"cursor":"made-up:3"}),
            r#"{"code":"cursor_invalid","message":"Search changed; restart the search."}"#,
        ),
    ]
}

#[tokio::test]
async fn app_read_cause_samples_preserve_legacy_app_read_refusals() {
    let list = causes::published_list();
    list.check().unwrap();
    let mut samples = BTreeMap::from([(list.file_name(), list.to_json().into_bytes())]);
    let mut seen = HashSet::new();
    for read in refused_reads().await {
        let error = json!(read.refusal);
        let label = format!("{} {:?} {}", read.method, read.cause, read.params);
        assert_eq!(
            tests::without_read_causes(error.clone()).to_string(),
            read.legacy,
            "{label}"
        );
        let Some(code) = read.cause else {
            assert!(error["detail"].get("causes").is_none(), "{label}");
            continue;
        };
        let wire = error["detail"]["causes"].as_array().expect(&label);
        assert_eq!(wire.len(), 1, "{label}");
        let parsed = Causes::from_detail(&error["detail"]).expect(&label);
        parsed.check().unwrap();
        let cause = parsed.first();
        assert_eq!(cause.code, code, "{label}");
        assert_eq!(cause.module, None, "{label}");
        assert_eq!(cause.started, None, "{label}");
        list.allows(cause).unwrap();
        if code == "project_without_chats" {
            let project = read.params["owner"].as_str().unwrap();
            if project.starts_with("pj-") {
                assert_eq!(
                    wire[0]["values"],
                    json!({"project":{"id":project}}),
                    "{label}"
                );
            } else {
                assert!(wire[0].get("values").is_none(), "{label}");
            }
        }
        if seen.insert(code) {
            let sample = json!({
                "request": {"method":read.method, "params":read.params},
                "response": {"error":error},
            });
            samples.insert(
                format!("{code}.json"),
                format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes(),
            );
        }
    }
    let active = list
        .causes
        .iter()
        .filter(|definition| !definition.retired)
        .map(|definition| definition.code.as_str())
        // The first start after a restore reports these to CortexKit through
        // restored-refused.json, not through an app-read response.
        .filter(|code| {
            !matches!(
                *code,
                crate::causes::STORE_UNREADABLE
                    | crate::causes::KEPT_NOT_WRITTEN
                    | crate::causes::FONSO_NOT_MADE_HERE
            )
        })
        // These stand in the summarizer's row of an ordinary answer. The
        // sample sets of that row have them.
        .filter(|code| {
            !matches!(
                *code,
                "summary_without_model" | "summary_approval_changed" | "summary_totals_missing"
            )
        })
        // This one stands in a search's ordinary answer and has its own set.
        .filter(|code| *code != "messages_lost")
        .collect::<HashSet<_>>();
    assert_eq!(
        seen, active,
        "every published cause needs an app read that sends it"
    );
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-causes-v4");
    for name in ["en.ftl", "steps.json"] {
        samples.insert(name.into(), std::fs::read(root.join(name)).unwrap());
    }
    tests::check_samples(&root, samples);
}
